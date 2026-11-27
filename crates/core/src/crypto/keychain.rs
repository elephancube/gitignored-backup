//! Where the encryption passphrase lives (spec 11.13).
//!
//! - [`PassphraseStore`]: per-setting storage. [`OsKeychain`] uses Windows
//!   Credential Manager / the macOS login Keychain (keyring-core with the
//!   native store crates; no other backend is linked). [`MemoryKeychain`] is
//!   an in-memory fake for tests and for callers that must not touch the OS.
//! - [`PassphraseSource`]: how an operation that unlocks the backup identity
//!   (restore, passphrase change, verification) gets the passphrase.
//!   [`KeychainSource`] loads the stored passphrase; [`AskEachTime`] prompts
//!   the user, but never for unattended triggers (schedule, startup, watch).
//!   Backup runs themselves need no passphrase: files are encrypted to the
//!   identity's public recipient, so "ask each time" does not stop scheduled
//!   encrypted backups.
//!
//! Keychain entries: service [`KEYCHAIN_SERVICE`], account = the backup
//! setting's local `id` (UUID, hyphenated lowercase). The setting id is used
//! rather than the `backup_id` because it exists from the moment the setting
//! is created (the `backup_id` is only assigned by the first successful run,
//! and encryption can be set up before it), it is local to this PC like the
//! keychain itself, and it never changes, while the `backup_id` belongs to the
//! destination and can be shared with settings on other PCs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use age::secrecy::{ExposeSecret, SecretString};
use keyring_core::{CredentialStore, Entry};
use uuid::Uuid;

use crate::config::PassphraseStorage;
use crate::planner::Trigger;

/// Keychain service name of every entry this app creates.
pub const KEYCHAIN_SERVICE: &str = "io.github.elephancube.gitignored-backup";

/// A keychain failure. The messages never contain the passphrase or the
/// stored bytes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeychainError {
    /// No OS keychain backend on this platform (only Windows and macOS have
    /// one).
    #[error("the OS keychain is not supported on this platform")]
    Unsupported,
    /// The keychain is locked or access was denied.
    #[error("cannot access the OS keychain: {0}")]
    NoAccess(String),
    /// The stored value is not valid UTF-8 text.
    #[error("the stored passphrase is not valid text")]
    BadData,
    /// Any other error from the keychain.
    #[error("OS keychain error: {0}")]
    Platform(String),
}

impl From<keyring_core::Error> for KeychainError {
    fn from(e: keyring_core::Error) -> Self {
        use keyring_core::Error as E;
        // Variants carrying stored bytes are mapped without them.
        match e {
            E::NoStorageAccess(p) => Self::NoAccess(p.to_string()),
            E::PlatformFailure(p) => Self::Platform(p.to_string()),
            E::BadEncoding(_) | E::BadDataFormat(..) => Self::BadData,
            E::TooLong(attr, limit) => {
                Self::Platform(format!("{attr} is longer than the keychain limit {limit}"))
            }
            E::Invalid(param, reason) => Self::Platform(format!("invalid {param}: {reason}")),
            E::NoDefaultStore | E::NotSupportedByStore(_) => Self::Unsupported,
            E::Ambiguous(_) => Self::Platform("more than one matching keychain entry".into()),
            E::NoEntry => Self::Platform("no keychain entry".into()),
            _ => Self::Platform("unexpected keychain error".into()),
        }
    }
}

/// Per-setting passphrase storage, keyed by the backup setting id.
pub trait PassphraseStore: Send + Sync {
    /// Stores (or replaces) the passphrase of `setting_id`.
    fn store_passphrase(
        &self,
        setting_id: Uuid,
        passphrase: &SecretString,
    ) -> Result<(), KeychainError>;

    /// The stored passphrase, or `None` when there is none.
    fn load_passphrase(&self, setting_id: Uuid) -> Result<Option<SecretString>, KeychainError>;

    /// Removes the passphrase. Succeeds when nothing was stored.
    fn delete_passphrase(&self, setting_id: Uuid) -> Result<(), KeychainError>;
}

/// The OS keychain: Windows Credential Manager (generic credential, target
/// `<account>.<service>`, local persistence) or the macOS login Keychain
/// (generic password).
pub struct OsKeychain {
    store: Arc<CredentialStore>,
}

impl std::fmt::Debug for OsKeychain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OsKeychain").finish_non_exhaustive()
    }
}

impl OsKeychain {
    /// Opens the platform keychain. [`KeychainError::Unsupported`] on
    /// platforms other than Windows and macOS.
    pub fn new() -> Result<Self, KeychainError> {
        Ok(Self {
            store: platform_store()?,
        })
    }

    fn entry(&self, setting_id: Uuid) -> Result<Entry, KeychainError> {
        Ok(Entry::new_in_store_with_modifiers(
            &self.store,
            KEYCHAIN_SERVICE,
            &setting_id.hyphenated().to_string(),
            &entry_modifiers(),
        )?)
    }
}

/// Windows: `persistence = Local` keeps the credential on this PC. The
/// store's default (`Enterprise`) would roam it with a domain profile.
#[cfg(windows)]
fn entry_modifiers() -> HashMap<&'static str, &'static str> {
    HashMap::from([("persistence", "Local")])
}

#[cfg(not(windows))]
fn entry_modifiers() -> HashMap<&'static str, &'static str> {
    HashMap::new()
}

impl OsKeychain {
    /// Windows: the stored credential's persistence type (tests only).
    #[cfg(all(test, windows))]
    pub(crate) fn persistence_attribute(
        &self,
        setting_id: Uuid,
    ) -> Result<Option<String>, KeychainError> {
        let attrs = self.entry(setting_id)?.get_attributes()?;
        Ok(attrs.get("persistence").cloned())
    }
}

#[cfg(windows)]
fn platform_store() -> Result<Arc<CredentialStore>, KeychainError> {
    Ok(windows_native_keyring_store::Store::new()?)
}

#[cfg(target_os = "macos")]
fn platform_store() -> Result<Arc<CredentialStore>, KeychainError> {
    Ok(apple_native_keyring_store::keychain::Store::new()?)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn platform_store() -> Result<Arc<CredentialStore>, KeychainError> {
    Err(KeychainError::Unsupported)
}

impl PassphraseStore for OsKeychain {
    fn store_passphrase(
        &self,
        setting_id: Uuid,
        passphrase: &SecretString,
    ) -> Result<(), KeychainError> {
        Ok(self
            .entry(setting_id)?
            .set_password(passphrase.expose_secret())?)
    }

    fn load_passphrase(&self, setting_id: Uuid) -> Result<Option<SecretString>, KeychainError> {
        match self.entry(setting_id)?.get_password() {
            Ok(p) => Ok(Some(SecretString::from(p))),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn delete_passphrase(&self, setting_id: Uuid) -> Result<(), KeychainError> {
        match self.entry(setting_id)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// In-memory [`PassphraseStore`] (tests; never touches the OS).
#[derive(Default)]
pub struct MemoryKeychain {
    entries: Mutex<HashMap<Uuid, SecretString>>,
}

impl MemoryKeychain {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, SecretString>> {
        // A panic while holding the lock cannot leave the map inconsistent.
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Number of stored passphrases.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl std::fmt::Debug for MemoryKeychain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryKeychain")
            .field("entries", &self.len())
            .finish()
    }
}

impl PassphraseStore for MemoryKeychain {
    fn store_passphrase(
        &self,
        setting_id: Uuid,
        passphrase: &SecretString,
    ) -> Result<(), KeychainError> {
        self.lock().insert(setting_id, passphrase.clone());
        Ok(())
    }

    fn load_passphrase(&self, setting_id: Uuid) -> Result<Option<SecretString>, KeychainError> {
        Ok(self.lock().get(&setting_id).cloned())
    }

    fn delete_passphrase(&self, setting_id: Uuid) -> Result<(), KeychainError> {
        self.lock().remove(&setting_id);
        Ok(())
    }
}

/// True for triggers that run without the user at the screen (schedule,
/// startup, watch): nothing may prompt for a passphrase.
pub fn is_unattended(trigger: Trigger) -> bool {
    trigger != Trigger::Manual
}

/// Supplies the passphrase of a setting for an operation that unlocks its
/// identity. Not needed for backup runs (they encrypt to the public
/// recipient).
pub trait PassphraseSource {
    /// `Ok(None)`: no passphrase available (not stored, the prompt was
    /// cancelled, or an unattended trigger that must not prompt); the
    /// operation is not performed.
    fn passphrase_for_run(
        &self,
        setting_id: Uuid,
        trigger: Trigger,
    ) -> Result<Option<SecretString>, KeychainError>;
}

/// Loads the stored passphrase (any trigger).
pub struct KeychainSource<'a> {
    store: &'a dyn PassphraseStore,
}

impl<'a> KeychainSource<'a> {
    pub fn new(store: &'a dyn PassphraseStore) -> Self {
        Self { store }
    }
}

impl PassphraseSource for KeychainSource<'_> {
    fn passphrase_for_run(
        &self,
        setting_id: Uuid,
        _trigger: Trigger,
    ) -> Result<Option<SecretString>, KeychainError> {
        self.store.load_passphrase(setting_id)
    }
}

/// "Enter every time": calls `prompt` for manual runs (the UI asks the user;
/// `None` = cancelled). Unattended runs get `None` without prompting.
pub struct AskEachTime<'a> {
    prompt: &'a dyn Fn(Uuid) -> Option<SecretString>,
}

impl<'a> AskEachTime<'a> {
    pub fn new(prompt: &'a dyn Fn(Uuid) -> Option<SecretString>) -> Self {
        Self { prompt }
    }
}

impl PassphraseSource for AskEachTime<'_> {
    fn passphrase_for_run(
        &self,
        setting_id: Uuid,
        trigger: Trigger,
    ) -> Result<Option<SecretString>, KeychainError> {
        if is_unattended(trigger) {
            return Ok(None);
        }
        Ok((self.prompt)(setting_id))
    }
}

/// The source matching a setting's [`PassphraseStorage`].
pub fn passphrase_source<'a>(
    storage: PassphraseStorage,
    store: &'a dyn PassphraseStore,
    prompt: &'a dyn Fn(Uuid) -> Option<SecretString>,
) -> Box<dyn PassphraseSource + 'a> {
    match storage {
        PassphraseStorage::Keychain => Box::new(KeychainSource::new(store)),
        PassphraseStorage::AskEachTime => Box::new(AskEachTime::new(prompt)),
    }
}
