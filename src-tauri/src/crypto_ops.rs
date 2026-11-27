//! Encryption operations that need the passphrase (11.13): change it, export
//! the key, keep it in the OS keychain. Passphrases arrive as
//! [`crate::dto::Passphrase`] (already a `SecretString`) and are never
//! logged or stored anywhere but the keychain.

use std::path::Path;

use gitignored_backup_core::config::{AppSettings, BackupSetting};
use gitignored_backup_core::crypto::{self, IdentityError, SecretString};
use gitignored_backup_core::dest::{self, LockError, SystemClock};
use uuid::Uuid;

use crate::backend::Backend;
use crate::error::{ApiError, ApiResult};

fn identity_error(e: IdentityError) -> ApiError {
    let code = match &e {
        IdentityError::WrongPassphrase => "wrong_passphrase",
        IdentityError::NotSetUp => "encryption_not_set_up",
        IdentityError::RecipientMismatch => "recipient_mismatch",
        IdentityError::WeakPassphrase(_) => "weak_passphrase",
        _ => "identity",
    };
    ApiError::failed(code, e)
}

fn pinned(s: &BackupSetting) -> ApiResult<&str> {
    s.encryption_recipient
        .as_deref()
        .ok_or_else(|| ApiError::failed("encryption_not_set_up", "encryption is not set up"))
}

impl Backend {
    /// Re-wraps the backup's identity with a new passphrase, under the
    /// destination lock (run on the worker, so no run of this app overlaps).
    /// The keychain copy follows when one is stored.
    pub fn change_passphrase(
        &self,
        s: &BackupSetting,
        app: &AppSettings,
        old: &SecretString,
        new: &SecretString,
    ) -> ApiResult<()> {
        crypto::check_passphrase_strength(new)
            .map_err(|e| ApiError::failed("weak_passphrase", e))?;
        let pin = pinned(s)?;
        let meta = dest::meta_dir(&s.dest_root, &s.project_name).map_err(ApiError::io)?;
        let host = crate::locale::host_name(app);
        let lock = match dest::acquire_lock(&meta, &host, app.owner_id, &SystemClock) {
            Ok(a) => a.guard,
            Err(e @ (LockError::Held(_) | LockError::Busy | LockError::Lost)) => {
                return Err(ApiError::failed("lock_busy", e));
            }
            Err(e) => return Err(ApiError::failed("destination", e)),
        };
        let r = crypto::change_passphrase(&meta, Some(pin), old, new).map_err(identity_error);
        drop(lock);
        r?;
        if let Some(kc) = &self.keychain
            && matches!(kc.load_passphrase(s.id), Ok(Some(_)))
            && let Err(e) = kc.store_passphrase(s.id, new)
        {
            return Err(ApiError::failed("keychain", e));
        }
        Ok(())
    }

    /// "Export the key": copies the passphrase-protected identity to `to`
    /// (never replacing a file). Reads the destination only.
    pub fn export_identity(&self, id: Uuid, passphrase: &SecretString, to: &Path) -> ApiResult<()> {
        let (s, _) = self.setting(id)?;
        let meta = dest::meta_dir(&s.dest_root, &s.project_name).map_err(ApiError::io)?;
        crypto::export_identity(&meta, pinned(&s)?, passphrase, to).map_err(identity_error)
    }

    /// Stores the passphrase in the OS keychain after checking that it
    /// unlocks the backup (read-only check; when encryption is not set up
    /// yet only the strength rule applies).
    pub fn keychain_store(&self, id: Uuid, passphrase: &SecretString) -> ApiResult<()> {
        let (s, _) = self.setting(id)?;
        crypto::check_passphrase_strength(passphrase)
            .map_err(|e| ApiError::failed("weak_passphrase", e))?;
        if let Some(pin) = s.encryption_recipient.as_deref() {
            let meta = dest::meta_dir(&s.dest_root, &s.project_name).map_err(ApiError::io)?;
            crypto::unlock_identity_read_only(&meta, Some(pin), passphrase)
                .map_err(identity_error)?;
        }
        self.keychain()?
            .store_passphrase(id, passphrase)
            .map_err(|e| ApiError::failed("keychain", e))
    }

    pub fn keychain_remove(&self, id: Uuid) -> ApiResult<()> {
        self.keychain()?
            .delete_passphrase(id)
            .map_err(|e| ApiError::failed("keychain", e))
    }

    /// Whether a passphrase is stored for the setting.
    pub fn keychain_has(&self, id: Uuid) -> ApiResult<bool> {
        self.keychain()?
            .load_passphrase(id)
            .map(|p| p.is_some())
            .map_err(|e| ApiError::failed("keychain", e))
    }

    fn keychain(&self) -> ApiResult<&dyn crypto::PassphraseStore> {
        self.keychain
            .as_deref()
            .ok_or_else(|| ApiError::failed("keychain", "no OS keychain on this platform"))
    }
}
