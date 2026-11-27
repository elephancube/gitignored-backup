//! Per-backup age identity (spec 11.13).
//!
//! Each encrypted backup has one age X25519 identity. Files are encrypted to
//! its public recipient, so backing up needs no passphrase; the secret key is
//! stored passphrase-encrypted in the managed folder:
//!
//! - `identity.age`: an age file (scrypt, work factor [`IDENTITY_WORK_FACTOR`])
//!   whose plaintext is an identity file in `age-keygen` format
//!   (`# created: …`, `# public key: age1…`, `AGE-SECRET-KEY-1…`). The age CLI
//!   reads it directly: `age -d -i identity.age file.age` asks for the
//!   passphrase.
//! - `identity.age.bak`: a second copy, used when `identity.age` is missing or
//!   damaged.
//! - `recipient.txt`: the public recipient (`age1…`), for visibility. The
//!   authoritative copy is pinned in the local backup setting
//!   (`BackupSetting::encryption_recipient`); [`AgeEncryptor::for_backup`]
//!   refuses to encrypt when the managed folder disagrees with the pin.
//!
//! The passphrase is needed only to set up, to change the passphrase, to
//! export the key and to unlock the identity for restore. A successful unlock
//! repairs a missing or damaged copy and a missing `recipient.txt`, and makes
//! both copies identical again (wrapped with the passphrase that worked).
//!
//! All writes to the managed folder must be done while holding the
//! destination lock (11.3); the functions here do not take it.

use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::iter;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use age::secrecy::zeroize::{Zeroize, Zeroizing};
use age::secrecy::{ExposeSecret, SecretString};

use super::{AgeEncryptor, WeakPassphrase, check_passphrase_strength};
use crate::copier::fsops;
use crate::dest::retry_sharing;

/// The encrypted identity in the managed folder.
pub const IDENTITY_FILE: &str = "identity.age";
/// Its second copy.
pub const IDENTITY_BACKUP_FILE: &str = "identity.age.bak";
/// The public recipient, for visibility (the pin lives in the local setting).
pub const RECIPIENT_FILE: &str = "recipient.txt";

/// scrypt work factor (`log2 N`) of the identity wrapping. Paid once per
/// setup / unlock / passphrase change, not per file.
pub const IDENTITY_WORK_FACTOR: u8 = 20;

/// Highest scrypt work factor accepted when unlocking: the value this app
/// writes. Anything higher is rejected before scrypt runs, so a crafted file
/// in the destination cannot make an unlock spend minutes and GiBs of RAM.
pub const MAX_UNLOCK_WORK_FACTOR: u8 = IDENTITY_WORK_FACTOR;

/// Size limits for files anyone with write access to the destination can
/// plant. A real identity file is about 300 bytes; a recipient line 63.
pub const MAX_IDENTITY_FILE_BYTES: u64 = 64 * 1024;
pub const MAX_RECIPIENT_FILE_BYTES: u64 = 1024;
/// Decrypted identity text (a real one is about 150 bytes).
const MAX_IDENTITY_TEXT_BYTES: usize = 4096;

const RENAME_RETRY: Duration = Duration::from_secs(2);

/// A failure of an identity operation. Never contains key material or the
/// passphrase.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// No `identity.age` / `identity.age.bak` in the managed folder.
    #[error("encryption is not set up for this backup (no identity file)")]
    NotSetUp,
    /// Setup found key files that this passphrase does not unlock (or only a
    /// `recipient.txt`). They are never overwritten.
    #[error(
        "this backup already has encryption key files that cannot be unlocked with this \
         passphrase; enter the passphrase used for them, or, if they are not needed, remove \
         identity.age, identity.age.bak and recipient.txt from the managed folder by hand"
    )]
    ExistingKeyNotUnlocked,
    /// The passphrase does not unlock the identity.
    #[error("wrong passphrase")]
    WrongPassphrase,
    /// The identity file is damaged, truncated or not an identity file.
    #[error("the identity file is corrupted")]
    Corrupted,
    /// A file in the managed folder is larger than allowed.
    #[error("{file} is too large")]
    TooLarge { file: &'static str },
    /// The identity file asks for more scrypt work than allowed.
    #[error("the identity file requires an excessive scrypt work factor ({required})")]
    ExcessiveWork { required: u8 },
    /// `recipient.txt` or the unlocked identity does not match the pinned
    /// recipient (or each other).
    #[error("the backup's encryption key does not match the key pinned in the settings")]
    RecipientMismatch,
    /// The pinned recipient string is not an age X25519 recipient.
    #[error("invalid age recipient")]
    InvalidRecipient,
    #[error(transparent)]
    WeakPassphrase(#[from] WeakPassphrase),
    #[error("identity file I/O error: {0}")]
    Io(#[from] io::Error),
}

/// An unlocked backup identity (the secret key). Debug shows only the public
/// recipient and what the unlock repaired.
#[derive(Clone)]
pub struct BackupIdentity {
    inner: age::x25519::Identity,
    repaired: Vec<&'static str>,
    repair_error: Option<String>,
}

impl BackupIdentity {
    fn new(inner: age::x25519::Identity) -> Self {
        Self {
            inner,
            repaired: Vec::new(),
            repair_error: None,
        }
    }

    /// The public recipient (`age1…`).
    pub fn recipient(&self) -> String {
        self.inner.to_public().to_string()
    }

    /// Managed-folder files the unlock rewrote (missing, damaged or
    /// differently wrapped copies, a missing `recipient.txt`).
    pub fn repaired(&self) -> &[&'static str] {
        &self.repaired
    }

    /// Why a repair failed (e.g. a read-only destination). The unlock itself
    /// still succeeded.
    pub fn repair_error(&self) -> Option<&str> {
        self.repair_error.as_deref()
    }

    pub(crate) fn age_identity(&self) -> &age::x25519::Identity {
        &self.inner
    }
}

impl std::fmt::Debug for BackupIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupIdentity")
            .field("recipient", &self.recipient())
            .field("secret", &"[REDACTED]")
            .field("repaired", &self.repaired)
            .finish()
    }
}

/// Parses a recipient string (`age1…`).
pub fn parse_recipient(s: &str) -> Result<age::x25519::Recipient, IdentityError> {
    age::x25519::Recipient::from_str(s.trim()).map_err(|_| IdentityError::InvalidRecipient)
}

fn canonical_pin(pinned: &str) -> Result<String, IdentityError> {
    Ok(parse_recipient(pinned)?.to_string())
}

// ---------------------------------------------------------------- setup

/// Sets up encryption for a backup and returns the recipient to pin in the
/// setting. The passphrase must pass [`check_passphrase_strength`].
///
/// - Nothing there yet: generates an identity, stages `identity.age.bak`,
///   `identity.age` and `recipient.txt` as temp files (fsynced), then renames
///   them in that order (never replacing). A crash leaves a prefix of the
///   three, which the next setup or unlock repairs.
/// - Key files already there (a finished or interrupted setup, another PC):
///   if a copy unlocks with this passphrase, the identity is adopted and the
///   missing files are recreated; otherwise
///   [`IdentityError::ExistingKeyNotUnlocked`] (nothing is overwritten).
pub fn setup_encryption(
    meta_dir: &Path,
    passphrase: &SecretString,
) -> Result<String, IdentityError> {
    setup_with(meta_dir, passphrase, IDENTITY_WORK_FACTOR, now_rfc3339())
}

pub(crate) fn setup_with(
    meta_dir: &Path,
    passphrase: &SecretString,
    work_factor: u8,
    created: String,
) -> Result<String, IdentityError> {
    check_passphrase_strength(passphrase)?;
    let exists = |name: &str| fs::symlink_metadata(meta_dir.join(name)).is_ok();
    if [IDENTITY_FILE, IDENTITY_BACKUP_FILE, RECIPIENT_FILE]
        .iter()
        .any(|n| exists(n))
    {
        if !exists(IDENTITY_FILE) && !exists(IDENTITY_BACKUP_FILE) {
            // Only recipient.txt: the key is gone.
            return Err(IdentityError::ExistingKeyNotUnlocked);
        }
        return match unlock_identity(meta_dir, None, passphrase) {
            Ok(id) => match id.repair_error {
                Some(e) => Err(IdentityError::Io(io::Error::other(e))),
                None => Ok(id.recipient()),
            },
            Err(
                IdentityError::WrongPassphrase
                | IdentityError::Corrupted
                | IdentityError::NotSetUp
                | IdentityError::ExcessiveWork { .. }
                | IdentityError::TooLarge { .. },
            ) => Err(IdentityError::ExistingKeyNotUnlocked),
            Err(e) => Err(e),
        };
    }
    let id = BackupIdentity::new(age::x25519::Identity::generate());
    let recipient = id.recipient();
    let wrapped = wrap_identity(&id, &created, passphrase, work_factor)?;
    let recipient_line = format!("{recipient}\n");
    let files: [(&str, &[u8]); 3] = [
        (IDENTITY_BACKUP_FILE, &wrapped),
        (IDENTITY_FILE, &wrapped),
        (RECIPIENT_FILE, recipient_line.as_bytes()),
    ];
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let res = (|| {
        for (name, bytes) in files {
            let path = meta_dir.join(name);
            let tmp = stage(&path, bytes)?;
            staged.push((tmp, path));
        }
        for (tmp, path) in &staged {
            retry_sharing(RENAME_RETRY, || fsops::rename_noreplace(tmp, path))?;
        }
        Ok::<(), io::Error>(())
    })();
    for (tmp, _) in &staged {
        if tmp.exists() {
            let _ = fsops::remove_file_force(tmp);
        }
    }
    res?;
    crate::dest::sync_parent_dir(&meta_dir.join(IDENTITY_FILE));
    Ok(recipient)
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

/// Encrypts the identity file text (age-keygen format) with the passphrase.
fn wrap_identity(
    id: &BackupIdentity,
    created: &str,
    passphrase: &SecretString,
    work_factor: u8,
) -> Result<Vec<u8>, IdentityError> {
    let mut recipient = age::scrypt::Recipient::new(passphrase.clone());
    recipient.set_work_factor(work_factor);
    let encryptor = age::Encryptor::with_recipients(iter::once(&recipient as &dyn age::Recipient))
        .map_err(|e| io::Error::other(format!("age: {e}")))?;
    let mut out = Vec::new();
    let mut w = encryptor.wrap_output(&mut out)?;
    // Written piece by piece so the secret key is not copied into a buffer of
    // ours. (age's StreamWriter holds the plaintext chunk in its own buffer
    // until it is encrypted; that buffer is upstream's and not zeroized by us.)
    writeln!(w, "# created: {created}")?;
    writeln!(w, "# public key: {}", id.recipient())?;
    w.write_all(id.inner.to_string().expose_secret().as_bytes())?;
    w.write_all(b"\n")?;
    w.finish()?;
    Ok(out)
}

// ---------------------------------------------------------------- unlock

/// Reads a file of at most `limit` bytes; `None` when missing.
fn read_limited(
    path: &Path,
    limit: u64,
    file: &'static str,
) -> Result<Option<Vec<u8>>, IdentityError> {
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    f.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(IdentityError::TooLarge { file });
    }
    Ok(Some(bytes))
}

fn read_identity_copy(
    meta_dir: &Path,
    name: &'static str,
) -> Result<Option<Vec<u8>>, IdentityError> {
    read_limited(&meta_dir.join(name), MAX_IDENTITY_FILE_BYTES, name)
}

/// Decrypts one wrapped identity with the passphrase.
fn unlock_bytes(
    wrapped: &[u8],
    passphrase: &SecretString,
) -> Result<age::x25519::Identity, IdentityError> {
    let decryptor = match super::capped_decryptor(wrapped) {
        Ok(d) => d,
        Err(super::HeaderError::TooLarge) => return Err(IdentityError::Corrupted),
        Err(super::HeaderError::Age(e)) => return Err(map_unlock_error(e)),
    };
    if !decryptor.is_scrypt() {
        return Err(IdentityError::Corrupted);
    }
    let mut id = age::scrypt::Identity::new(passphrase.clone());
    id.set_max_work_factor(MAX_UNLOCK_WORK_FACTOR);
    let mut stream = decryptor
        .decrypt(iter::once(&id as &dyn age::Identity))
        .map_err(map_unlock_error)?;
    // Fixed, zeroized buffer: never reallocated, so no stray copies of the key.
    let mut buf = Zeroizing::new([0u8; MAX_IDENTITY_TEXT_BYTES]);
    let mut n = 0;
    loop {
        if n == buf.len() {
            let mut probe = Zeroizing::new([0u8; 1]);
            return match stream.read(&mut probe[..]) {
                Ok(0) => parse_identity_text(&buf[..n]),
                Ok(_) => Err(IdentityError::Corrupted),
                Err(_) => Err(IdentityError::Corrupted),
            };
        }
        match stream.read(&mut buf[n..]) {
            Ok(0) => return parse_identity_text(&buf[..n]),
            Ok(m) => n += m,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(IdentityError::Corrupted),
        }
    }
}

fn map_unlock_error(e: age::DecryptError) -> IdentityError {
    use age::DecryptError as E;
    match e {
        E::DecryptionFailed | E::KeyDecryptionFailed | E::NoMatchingKeys => {
            IdentityError::WrongPassphrase
        }
        E::ExcessiveWork { required, .. } => IdentityError::ExcessiveWork { required },
        E::Io(e) if e.kind() != io::ErrorKind::UnexpectedEof => IdentityError::Io(e),
        _ => IdentityError::Corrupted,
    }
}

/// Parses identity-file text like age does (blank and `#` lines ignored);
/// exactly one X25519 secret key is expected.
fn parse_identity_text(text: &[u8]) -> Result<age::x25519::Identity, IdentityError> {
    let mut found = None;
    for line in text.lines() {
        let mut line = line.map_err(|_| IdentityError::Corrupted)?;
        let t = line.trim_end_matches('\r');
        if t.is_empty() || t.starts_with('#') {
            line.zeroize();
            continue;
        }
        let parsed = age::x25519::Identity::from_str(t);
        line.zeroize();
        match (parsed, &found) {
            (Ok(id), None) => found = Some(id),
            _ => return Err(IdentityError::Corrupted),
        }
    }
    found.ok_or(IdentityError::Corrupted)
}

/// Rank of an error when both copies fail: the most useful one is reported
/// (a wrong passphrase over "this copy is missing / damaged").
fn rank(e: &IdentityError) -> u8 {
    match e {
        IdentityError::NotSetUp => 0,
        IdentityError::Corrupted | IdentityError::TooLarge { .. } => 1,
        // A copy that unlocked but holds another key is the most telling.
        IdentityError::RecipientMismatch => 3,
        _ => 2,
    }
}

/// The key, the wrapped bytes that unlocked, and the bytes of both copies as
/// found (`None` = missing or unreadable).
type Unlocked = (age::x25519::Identity, Vec<u8>, [Option<Vec<u8>>; 2]);

/// Unlocks the first copy that works and that `accept` takes (the pin and
/// `recipient.txt` check): a copy that unlocks to another key does not stop
/// the other copy from being tried.
fn unlock_any(
    meta_dir: &Path,
    passphrase: &SecretString,
    accept: &dyn Fn(&age::x25519::Identity) -> Result<(), IdentityError>,
) -> Result<Unlocked, IdentityError> {
    let mut found: [Option<Vec<u8>>; 2] = [None, None];
    let mut best: Option<IdentityError> = None;
    let mut hit = None;
    for (i, name) in [IDENTITY_FILE, IDENTITY_BACKUP_FILE]
        .into_iter()
        .enumerate()
    {
        let attempt = match read_identity_copy(meta_dir, name) {
            Ok(Some(bytes)) => {
                let r = if hit.is_none() {
                    Some(unlock_bytes(&bytes, passphrase).and_then(|id| accept(&id).map(|()| id)))
                } else {
                    None
                };
                found[i] = Some(bytes);
                r
            }
            Ok(None) => Some(Err(IdentityError::NotSetUp)),
            Err(e) => Some(Err(e)),
        };
        match attempt {
            Some(Ok(id)) => hit = Some((id, i)),
            Some(Err(e)) if best.as_ref().is_none_or(|b| rank(&e) > rank(b)) => {
                best = Some(e);
            }
            _ => {}
        }
    }
    match hit {
        Some((id, i)) => {
            let working = found[i].clone().expect("unlocked copy was read");
            Ok((id, working, found))
        }
        None => Err(best.unwrap_or(IdentityError::NotSetUp)),
    }
}

/// Unlocks the backup identity with the passphrase: tries `identity.age`,
/// then `identity.age.bak` (one scrypt run per copy tried, about 1.6 s each on
/// a current desktop CPU). The key must match `pinned` (when given) and an
/// existing `recipient.txt`, else [`IdentityError::RecipientMismatch`].
///
/// On success it repairs the managed folder (best effort; see
/// [`BackupIdentity::repaired`] / [`BackupIdentity::repair_error`]): a copy
/// that is missing, damaged, or different from the one that unlocked (e.g.
/// wrapped with another passphrase after an interrupted change) is replaced
/// by the working copy, and a missing `recipient.txt` is recreated. The caller
/// must hold the destination lock.
pub fn unlock_identity(
    meta_dir: &Path,
    pinned: Option<&str>,
    passphrase: &SecretString,
) -> Result<BackupIdentity, IdentityError> {
    let (mut id, working, found, on_disk) = unlock_checked(meta_dir, pinned, passphrase)?;
    let recipient = id.recipient();

    let mut repair = || -> io::Result<()> {
        for (i, name) in [IDENTITY_FILE, IDENTITY_BACKUP_FILE]
            .into_iter()
            .enumerate()
        {
            match &found[i] {
                Some(bytes) if *bytes == working => {}
                Some(_) => {
                    crate::dest::atomic_write(&meta_dir.join(name), &working)?;
                    id.repaired.push(name);
                }
                None => {
                    let path = meta_dir.join(name);
                    if fs::symlink_metadata(&path).is_ok() {
                        // Present but unreadable / too large: replace.
                        crate::dest::atomic_write(&path, &working)?;
                    } else {
                        write_new(&path, &working)?;
                    }
                    id.repaired.push(name);
                }
            }
        }
        if on_disk.is_none() {
            write_new(
                &meta_dir.join(RECIPIENT_FILE),
                format!("{recipient}\n").as_bytes(),
            )?;
            id.repaired.push(RECIPIENT_FILE);
        }
        Ok(())
    };
    if let Err(e) = repair() {
        id.repair_error = Some(e.to_string());
    }
    Ok(id)
}

/// The unlocked identity, the wrapped bytes that unlocked, both copies as
/// found, and `recipient.txt` (trimmed) if present.
type Checked = (
    BackupIdentity,
    Vec<u8>,
    [Option<Vec<u8>>; 2],
    Option<String>,
);

/// Unlock plus the pin / `recipient.txt` checks shared by
/// [`unlock_identity`] and [`unlock_identity_read_only`]. Writes nothing.
fn unlock_checked(
    meta_dir: &Path,
    pinned: Option<&str>,
    passphrase: &SecretString,
) -> Result<Checked, IdentityError> {
    let pin = pinned.map(canonical_pin).transpose()?;
    let on_disk = read_recipient_file(meta_dir)?;
    let accept = |key: &age::x25519::Identity| {
        let recipient = key.to_public().to_string();
        if pin.as_ref().is_some_and(|p| *p != recipient)
            || on_disk.as_ref().is_some_and(|r| *r != recipient)
        {
            Err(IdentityError::RecipientMismatch)
        } else {
            Ok(())
        }
    };
    let (key, working, found) = unlock_any(meta_dir, passphrase, &accept)?;
    Ok((BackupIdentity::new(key), working, found, on_disk))
}

/// Like [`unlock_identity`] (same pin and `recipient.txt` checks) but never
/// writes to the managed folder: no repair is attempted, so it needs no
/// lock. Used by restore (11.14), which must not modify the destination
/// (the backup may belong to another PC and be read-only for this one).
pub fn unlock_identity_read_only(
    meta_dir: &Path,
    pinned: Option<&str>,
    passphrase: &SecretString,
) -> Result<BackupIdentity, IdentityError> {
    unlock_checked(meta_dir, pinned, passphrase).map(|(id, ..)| id)
}

/// Checks an identity unlocked earlier against the backup: it must match
/// `pinned` (when given) and an existing `recipient.txt`. Writes nothing.
pub fn check_identity_for_backup(
    meta_dir: &Path,
    pinned: Option<&str>,
    identity: &BackupIdentity,
) -> Result<(), IdentityError> {
    let recipient = identity.recipient();
    if let Some(p) = pinned
        && canonical_pin(p)? != recipient
    {
        return Err(IdentityError::RecipientMismatch);
    }
    match read_recipient_file(meta_dir)? {
        Some(r) if r != recipient => Err(IdentityError::RecipientMismatch),
        _ => Ok(()),
    }
}

/// True when the passphrase unlocks the backup identity (and it matches the
/// pin when given). Repairs like [`unlock_identity`].
pub fn verify_passphrase(meta_dir: &Path, pinned: Option<&str>, passphrase: &SecretString) -> bool {
    unlock_identity(meta_dir, pinned, passphrase).is_ok()
}

// ---------------------------------------------------------------- recipient check

/// `recipient.txt`, trimmed; `None` when missing. Larger than
/// [`MAX_RECIPIENT_FILE_BYTES`] or not UTF-8 counts as a mismatch.
fn read_recipient_file(meta_dir: &Path) -> Result<Option<String>, IdentityError> {
    match read_limited(
        &meta_dir.join(RECIPIENT_FILE),
        MAX_RECIPIENT_FILE_BYTES,
        RECIPIENT_FILE,
    ) {
        Ok(Some(bytes)) => {
            let s = String::from_utf8(bytes).map_err(|_| IdentityError::RecipientMismatch)?;
            Ok(Some(s.trim().to_owned()))
        }
        Ok(None) => Ok(None),
        Err(IdentityError::TooLarge { .. }) => Err(IdentityError::RecipientMismatch),
        Err(e) => Err(e),
    }
}

/// Checks the managed folder against the pinned recipient before encrypting:
/// the pin must parse, an identity file (or its copy) must exist, and
/// `recipient.txt` must exist and equal the pin. The encrypted identity
/// itself can only be compared when it is unlocked ([`unlock_identity`]).
pub fn check_pinned_recipient(
    meta_dir: &Path,
    pinned: &str,
) -> Result<age::x25519::Recipient, IdentityError> {
    let recipient = parse_recipient(pinned)?;
    let canonical = recipient.to_string();
    let has_identity = [IDENTITY_FILE, IDENTITY_BACKUP_FILE]
        .iter()
        .any(|n| meta_dir.join(n).is_file());
    if !has_identity {
        return Err(IdentityError::NotSetUp);
    }
    match read_recipient_file(meta_dir)? {
        Some(r) if r == canonical => Ok(recipient),
        // Different, or missing next to an identity: not trusted.
        _ => Err(IdentityError::RecipientMismatch),
    }
}

impl AgeEncryptor {
    /// The encryptor for a backup whose recipient is pinned in its setting,
    /// after checking the managed folder ([`check_pinned_recipient`]). The
    /// only public constructor.
    pub fn for_backup(meta_dir: &Path, pinned: &str) -> Result<Self, IdentityError> {
        Ok(Self::new(check_pinned_recipient(meta_dir, pinned)?))
    }
}

// ---------------------------------------------------------------- change / export

/// Re-wraps the identity with a new passphrase. Unlocks with `old` (and
/// checks the pin when given), then replaces `identity.age.bak` and
/// `identity.age` one after the other, each atomically. If interrupted
/// between the two, either passphrase still unlocks, and the next unlock
/// makes both copies equal to the one that worked.
///
/// This does not revoke copies of the identity wrapped with the old
/// passphrase that were made earlier (exports, old copies of the
/// destination); rotating the key is not in v1.0.
pub fn change_passphrase(
    meta_dir: &Path,
    pinned: Option<&str>,
    old: &SecretString,
    new: &SecretString,
) -> Result<(), IdentityError> {
    change_with(
        meta_dir,
        pinned,
        old,
        new,
        IDENTITY_WORK_FACTOR,
        now_rfc3339(),
    )
}

pub(crate) fn change_with(
    meta_dir: &Path,
    pinned: Option<&str>,
    old: &SecretString,
    new: &SecretString,
    work_factor: u8,
    created: String,
) -> Result<(), IdentityError> {
    check_passphrase_strength(new)?;
    let id = unlock_identity(meta_dir, pinned, old)?;
    let wrapped = wrap_identity(&id, &created, new, work_factor)?;
    crate::dest::atomic_write(&meta_dir.join(IDENTITY_BACKUP_FILE), &wrapped)?;
    crate::dest::atomic_write(&meta_dir.join(IDENTITY_FILE), &wrapped)?;
    Ok(())
}

/// Copies the encrypted identity to `dest` for the user's own safekeeping
/// (recovery when the destination's copies are lost). Each copy
/// (`identity.age`, then `identity.age.bak`) is fully unlocked with the
/// passphrase and must match the pin; the first that does is exported. Never
/// replaces an existing file at `dest`. The exported file is still
/// passphrase-protected and works with `age -d -i <file>`.
pub fn export_identity(
    meta_dir: &Path,
    pinned: &str,
    passphrase: &SecretString,
    dest: &Path,
) -> Result<(), IdentityError> {
    let pin = canonical_pin(pinned)?;
    let mut best = IdentityError::NotSetUp;
    for name in [IDENTITY_FILE, IDENTITY_BACKUP_FILE] {
        let err = match read_identity_copy(meta_dir, name) {
            Ok(Some(bytes)) => match unlock_bytes(&bytes, passphrase) {
                Ok(id) if id.to_public().to_string() == pin => {
                    return Ok(write_new(dest, &bytes)?);
                }
                Ok(_) => IdentityError::RecipientMismatch,
                Err(e) => e,
            },
            Ok(None) => IdentityError::NotSetUp,
            Err(e) => e,
        };
        if rank(&err) > rank(&best) {
            best = err;
        }
    }
    Err(best)
}

// ---------------------------------------------------------------- files

/// Writes `bytes` to a new temp file next to `path` (fsynced) and returns it.
fn stage(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no valid file name")
    })?;
    let tmp = path.with_file_name(fsops::temp_name_for(name));
    let res = (|| {
        let mut f = File::options().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    match res {
        Ok(()) => Ok(tmp),
        Err(e) => {
            let _ = fsops::remove_file_force(&tmp);
            Err(e)
        }
    }
}

/// Writes `bytes` to a new file at `path` (temp file + fsync + no-replace
/// rename). Fails with `AlreadyExists` if `path` exists.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = stage(path, bytes)?;
    let res = retry_sharing(RENAME_RETRY, || fsops::rename_noreplace(&tmp, path));
    if res.is_err() {
        let _ = fsops::remove_file_force(&tmp);
    } else {
        crate::dest::sync_parent_dir(path);
    }
    res
}
