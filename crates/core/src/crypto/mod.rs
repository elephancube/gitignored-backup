//! Optional encryption of backed-up files (spec 9 / 11.13).
//!
//! Each encrypted backup has one age X25519 identity ([`identity`]). Files are
//! encrypted to its public recipient — no passphrase and no scrypt per file —
//! and the secret key is kept passphrase-encrypted in the managed folder.
//!
//! - [`Encryptor`]: the streaming interface the copier uses. [`AgeEncryptor`]
//!   writes standard age files to the backup's recipient (open them with
//!   `age -d -i identity.age file.age`); [`NoEncryptor`] makes every encrypted
//!   write fail cleanly when encryption is not set up.
//! - [`decrypt`] / [`decrypt_file`]: streaming decryption with an unlocked
//!   [`BackupIdentity`] for restore (11.14).
//! - [`check_passphrase_strength`]: the only strength rule is a minimum length
//!   (no breach lookups: the app never communicates).
//! - [`keychain`]: where the passphrase lives (OS keychain or "ask each time").
//!
//! Passphrases are always held in [`SecretString`] (zeroized on drop, Debug
//! prints a redaction marker), and [`BackupIdentity`] never prints its key.

pub mod hashkey;
pub mod identity;
pub mod keychain;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::iter;
use std::path::Path;
use std::rc::Rc;

use age::secrecy::ExposeSecret;
pub use age::secrecy::SecretString;

pub use hashkey::{
    HashKey, KEYED_HASH_PREFIX, hash_key_path, is_keyed_hash, load_hash_key,
    load_or_create_hash_key,
};
pub use identity::{
    BackupIdentity, IDENTITY_BACKUP_FILE, IDENTITY_FILE, IDENTITY_WORK_FACTOR, IdentityError,
    MAX_IDENTITY_FILE_BYTES, MAX_RECIPIENT_FILE_BYTES, MAX_UNLOCK_WORK_FACTOR, RECIPIENT_FILE,
    change_passphrase, check_identity_for_backup, check_pinned_recipient, export_identity,
    parse_recipient, setup_encryption, unlock_identity, unlock_identity_read_only,
    verify_passphrase,
};
pub use keychain::{
    AskEachTime, KEYCHAIN_SERVICE, KeychainError, KeychainSource, MemoryKeychain, OsKeychain,
    PassphraseSource, PassphraseStore, passphrase_source,
};

use crate::copier::fsops;

/// Streaming encryption of one file.
///
/// The copier passes a reader over the plaintext source (it hashes the bytes
/// as they are read) and a writer over the temporary destination file. An
/// implementation must read `reader` to the end and write the complete
/// ciphertext to `writer`; it must not buffer the whole file in memory.
/// An error aborts that file: the copier removes the temp file and reports
/// the action as failed.
pub trait Encryptor {
    fn encrypt(&self, reader: &mut dyn Read, writer: &mut dyn Write) -> io::Result<()>;
}

/// Used when encryption is not set up: every encrypted action fails with
/// `ErrorKind::Unsupported`, nothing is written.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoEncryptor;

impl Encryptor for NoEncryptor {
    fn encrypt(&self, _reader: &mut dyn Read, _writer: &mut dyn Write) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "encryption is not configured for this backup",
        ))
    }
}

/// Minimum passphrase length, in Unicode scalar values.
pub const MIN_PASSPHRASE_CHARS: usize = 12;

/// The first line of every age v1 file.
pub const AGE_HEADER_PREFIX: &[u8] = b"age-encryption.org/v1\n";

/// age plaintext chunk size; also the read buffer of [`decrypt`].
const CHUNK: usize = 64 * 1024;

/// Upper bound on the bytes read while parsing an age header (ours are about
/// 250 bytes) ...
pub const MAX_AGE_HEADER_BYTES: u64 = 64 * 1024;
/// ... and on its lines. age 0.12 re-parses the whole header after every
/// line it reads, so the cost grows with lines x bytes; both caps keep a
/// planted header cheap to reject.
pub const MAX_AGE_HEADER_LINES: u64 = 1024;

/// Reader that fails once more than [`MAX_AGE_HEADER_BYTES`] bytes or
/// [`MAX_AGE_HEADER_LINES`] newlines were read while `capped` is set (during
/// header parsing); unlimited afterwards. Read-ahead of the payload by the
/// buffer counts too, which is far below both caps.
pub(crate) struct HeaderCap<R> {
    inner: R,
    read: u64,
    lines: u64,
    capped: Rc<Cell<bool>>,
    exceeded: Rc<Cell<bool>>,
}

impl<R: Read> Read for HeaderCap<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.capped.get() {
            return self.inner.read(buf);
        }
        let left = MAX_AGE_HEADER_BYTES.saturating_sub(self.read);
        if left == 0 || self.lines > MAX_AGE_HEADER_LINES {
            self.exceeded.set(true);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "age header too large",
            ));
        }
        let max = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        let n = self.inner.read(&mut buf[..max])?;
        self.read += n as u64;
        self.lines += buf[..n].iter().filter(|&&b| b == b'\n').count() as u64;
        Ok(n)
    }
}

/// Why [`capped_decryptor`] failed.
pub(crate) enum HeaderError {
    TooLarge,
    Age(age::DecryptError),
}

/// Parses an age header within the caps above; the cap is lifted for the
/// payload.
pub(crate) fn capped_decryptor<R: Read>(
    reader: R,
) -> Result<age::Decryptor<BufReader<HeaderCap<R>>>, HeaderError> {
    let capped = Rc::new(Cell::new(true));
    let exceeded = Rc::new(Cell::new(false));
    let input = HeaderCap {
        inner: reader,
        read: 0,
        lines: 0,
        capped: capped.clone(),
        exceeded: exceeded.clone(),
    };
    match age::Decryptor::new_buffered(BufReader::new(input)) {
        Ok(d) => {
            capped.set(false);
            Ok(d)
        }
        Err(_) if exceeded.get() => Err(HeaderError::TooLarge),
        Err(e) => Err(HeaderError::Age(e)),
    }
}

/// age encryption to the backup's X25519 recipient, one age file per source
/// file. Holds only the public key. Build it with [`AgeEncryptor::for_backup`]
/// so the pinned recipient is checked against the managed folder.
#[derive(Debug, Clone)]
pub struct AgeEncryptor {
    recipient: age::x25519::Recipient,
}

impl AgeEncryptor {
    /// Unchecked constructor; outside this crate use
    /// [`AgeEncryptor::for_backup`], which checks the pin.
    pub(crate) fn new(recipient: age::x25519::Recipient) -> Self {
        Self { recipient }
    }

    /// The recipient string (`age1…`).
    pub fn recipient(&self) -> String {
        self.recipient.to_string()
    }
}

impl Encryptor for AgeEncryptor {
    fn encrypt(&self, reader: &mut dyn Read, writer: &mut dyn Write) -> io::Result<()> {
        let encryptor =
            age::Encryptor::with_recipients(iter::once(&self.recipient as &dyn age::Recipient))
                .map_err(|e| io::Error::other(format!("age: {e}")))?;
        // age encrypts in 64 KiB chunks: memory use does not depend on the
        // file size.
        let mut out = encryptor.wrap_output(writer)?;
        io::copy(reader, &mut out)?;
        // Writes the final (authenticated "last") chunk. Without it the file
        // is rejected as truncated.
        out.finish()?;
        Ok(())
    }
}

/// Why decrypting a backed-up file failed. Never contains key material or
/// plaintext.
#[derive(Debug, thiserror::Error)]
pub enum DecryptError {
    /// Encrypted to a different key than this backup's identity.
    #[error("the file was not encrypted with this backup's key")]
    WrongKey,
    /// Not an age file (or an age version this app does not know).
    #[error("not an age-encrypted file")]
    NotAgeFile,
    /// The age header is larger than [`MAX_AGE_HEADER_BYTES`].
    #[error("the age header is too large")]
    HeaderTooLarge,
    /// Truncated or modified ciphertext (authentication failed).
    #[error("the encrypted file is corrupted or truncated")]
    Corrupted,
    /// Reading the ciphertext failed.
    #[error("cannot read the encrypted file: {0}")]
    Read(io::Error),
    /// Writing the plaintext failed.
    #[error("cannot write the decrypted file: {0}")]
    Write(io::Error),
}

impl From<age::DecryptError> for DecryptError {
    fn from(e: age::DecryptError) -> Self {
        use age::DecryptError as E;
        match e {
            E::DecryptionFailed | E::KeyDecryptionFailed | E::NoMatchingKeys => Self::WrongKey,
            E::InvalidHeader | E::UnknownFormat => Self::NotAgeFile,
            // The file key was recovered but the header MAC does not match:
            // the header was modified.
            E::InvalidMac => Self::Corrupted,
            E::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof => Self::Corrupted,
            E::Io(e) => Self::Read(e),
            // Non-exhaustive upstream enum (plugin variants are compiled out).
            _ => Self::Corrupted,
        }
    }
}

/// Parses the header (within [`MAX_AGE_HEADER_BYTES`] /
/// [`MAX_AGE_HEADER_LINES`]) and unwraps the file key.
fn open_stream<R: Read>(
    reader: R,
    identity: &BackupIdentity,
) -> Result<age::stream::StreamReader<BufReader<HeaderCap<R>>>, DecryptError> {
    let decryptor = match capped_decryptor(reader) {
        Ok(d) => d,
        Err(HeaderError::TooLarge) => return Err(DecryptError::HeaderTooLarge),
        Err(HeaderError::Age(e)) => return Err(e.into()),
    };
    Ok(decryptor.decrypt(iter::once(identity.age_identity() as &dyn age::Identity))?)
}

/// Maps an error from reading the plaintext stream. The age stream reports
/// failed chunk authentication and a missing final chunk as `InvalidData` /
/// `UnexpectedEof`; anything else came from the underlying reader.
fn stream_error(e: io::Error) -> DecryptError {
    match e.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => DecryptError::Corrupted,
        _ => DecryptError::Read(e),
    }
}

/// Streams the plaintext of the age file in `reader` to `writer` and returns
/// the number of plaintext bytes. Memory use is constant (64 KiB chunks).
///
/// age authenticates each chunk separately, so when the ciphertext is
/// corrupted or truncated, the chunks before the damage have already been
/// written to `writer` when the error is returned. **The caller must write to
/// a temporary file and discard it on error** — [`decrypt_file`] does that.
pub fn decrypt(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    identity: &BackupIdentity,
) -> Result<u64, DecryptError> {
    let mut stream = open_stream(reader, identity)?;
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(stream_error(e)),
        };
        writer.write_all(&buf[..n]).map_err(DecryptError::Write)?;
        total += n as u64;
    }
}

/// Decrypts the age file `src` to `dest` without ever leaving partial
/// plaintext at `dest`: the plaintext goes to `.<name>.<uuid>.gbtmp` next to
/// `dest`, is fsynced, and is renamed to `dest` only after the whole file
/// authenticated. The rename never replaces an existing file (it fails with
/// `AlreadyExists` inside [`DecryptError::Write`]); the restore code decides
/// beforehand what to do with a file already at `dest` (11.14). On any error
/// the temporary file is removed. Returns the plaintext size. Setting the
/// modified time is left to the caller.
pub fn decrypt_file(
    src: &Path,
    dest: &Path,
    identity: &BackupIdentity,
) -> Result<u64, DecryptError> {
    let mut input = File::open(src).map_err(DecryptError::Read)?;
    let name = dest.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        DecryptError::Write(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination has no valid file name",
        ))
    })?;
    let tmp = dest.with_file_name(fsops::temp_name_for(name));
    let mut opts = File::options();
    opts.write(true).create_new(true);
    // Plaintext of a secret: owner-only until restore applies the recorded
    // mode.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut out = opts.open(&tmp).map_err(DecryptError::Write)?;
    let result = decrypt(&mut input, &mut out, identity)
        .and_then(|n| out.sync_all().map(|()| n).map_err(DecryptError::Write));
    drop(out);
    let result = result.and_then(|n| {
        fsops::rename_noreplace(&tmp, dest)
            .map(|()| n)
            .map_err(DecryptError::Write)
    });
    if result.is_err() {
        let _ = fsops::remove_file_force(&tmp);
    }
    result
}

/// A passphrase that is not accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WeakPassphrase {
    #[error("the passphrase must be at least {min} characters long")]
    TooShort { min: usize },
}

/// Only rule: at least [`MIN_PASSPHRASE_CHARS`] characters (Unicode scalar
/// values; spaces count). There is no dictionary or breach check: the app
/// never communicates.
pub fn check_passphrase_strength(passphrase: &SecretString) -> Result<(), WeakPassphrase> {
    if passphrase.expose_secret().chars().count() < MIN_PASSPHRASE_CHARS {
        return Err(WeakPassphrase::TooShort {
            min: MIN_PASSPHRASE_CHARS,
        });
    }
    Ok(())
}
