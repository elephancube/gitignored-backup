//! Crypto tests: temp folders and dummy passphrases only. Identity wrapping
//! uses a low scrypt work factor so the suite stays fast; one test uses the
//! real one.

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use uuid::Uuid;

use super::identity::{change_with, setup_with};
use super::*;
use crate::config::PassphraseStorage;
use crate::planner::Trigger;

/// Low work factor for tests (about a millisecond). Production uses
/// IDENTITY_WORK_FACTOR.
const TEST_WF: u8 = 10;

const GOOD: &str = "correct horse battery";
const BAD: &str = "wrong horse battery";
const CREATED: &str = "2026-11-28T12:00:00Z";

fn pass(s: &str) -> SecretString {
    SecretString::from(s.to_owned())
}

/// A managed folder with encryption set up (low work factor).
struct Setup {
    dir: TempDir,
    recipient: String,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let recipient = setup_with(dir.path(), &pass(GOOD), TEST_WF, CREATED.into()).unwrap();
        Self { dir, recipient }
    }

    fn meta(&self) -> &Path {
        self.dir.path()
    }

    fn encryptor(&self) -> AgeEncryptor {
        AgeEncryptor::for_backup(self.meta(), &self.recipient).unwrap()
    }

    fn identity(&self) -> BackupIdentity {
        unlock_identity(self.meta(), None, &pass(GOOD)).unwrap()
    }
}

fn encrypt_bytes(e: &AgeEncryptor, plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    e.encrypt(&mut &plain[..], &mut out).unwrap();
    out
}

fn decrypt_bytes(ct: &[u8], id: &BackupIdentity) -> Result<Vec<u8>, DecryptError> {
    let mut out = Vec::new();
    let n = decrypt(&mut &ct[..], &mut out, id)?;
    assert_eq!(n, out.len() as u64);
    Ok(out)
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The identity file plaintext, decrypted with the age crate directly.
fn identity_plaintext(path: &Path, p: &str) -> String {
    let ct = fs::read(path).unwrap();
    let d = age::Decryptor::new(&ct[..]).unwrap();
    assert!(d.is_scrypt());
    let id = age::scrypt::Identity::new(pass(p));
    let mut r = d
        .decrypt(std::iter::once(&id as &dyn age::Identity))
        .unwrap();
    let mut s = String::new();
    r.read_to_string(&mut s).unwrap();
    s
}

/// age `Callbacks` answering the passphrase prompt, as the CLI would.
#[derive(Clone)]
struct Prompt(String);

impl age::Callbacks for Prompt {
    fn display_message(&self, _: &str) {}
    fn confirm(&self, _: &str, _: &str, _: Option<&str>) -> Option<bool> {
        None
    }
    fn request_public_string(&self, _: &str) -> Option<String> {
        None
    }
    fn request_passphrase(&self, _: &str) -> Option<SecretString> {
        Some(pass(&self.0))
    }
}

/// Deterministic pseudo-random bytes generated on the fly (xorshift), so a
/// multi-MiB plaintext never exists in memory. Counts the bytes handed out.
struct GenReader {
    state: u64,
    left: u64,
    read: Arc<AtomicU64>,
}

impl GenReader {
    fn new(len: u64, seed: u64, read: Arc<AtomicU64>) -> Self {
        Self {
            state: seed | 1,
            left: len,
            read,
        }
    }
}

impl Read for GenReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        for b in &mut buf[..n] {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            *b = self.state as u8;
        }
        self.left -= n as u64;
        self.read.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
}

/// Reader that counts the bytes it hands out.
struct CountReader<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for CountReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
}

/// Passes writes through (or drops them when `inner` is `None`, hashing
/// instead), and records how much of the input had been read when the first
/// MiB of output arrived: proof that output is produced while input is still
/// being read, i.e. nothing buffers the whole file.
struct ProbeWriter<W> {
    inner: Option<W>,
    hasher: blake3::Hasher,
    written: u64,
    input_read: Arc<AtomicU64>,
    read_at_first_mib: Option<u64>,
    max_write: usize,
}

impl<W: Write> ProbeWriter<W> {
    fn new(inner: Option<W>, input_read: Arc<AtomicU64>) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            written: 0,
            input_read,
            read_at_first_mib: None,
            max_write: 0,
        }
    }
}

impl<W: Write> Write for ProbeWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = match &mut self.inner {
            Some(w) => w.write(buf)?,
            None => buf.len(),
        };
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        self.max_write = self.max_write.max(n);
        if self.read_at_first_mib.is_none() && self.written >= 1 << 20 {
            self.read_at_first_mib = Some(self.input_read.load(Ordering::SeqCst));
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Some(w) => w.flush(),
            None => Ok(()),
        }
    }
}

// ---------------------------------------------------------------- identity files

#[test]
fn setup_writes_identity_copies_and_recipient() {
    let s = Setup::new();
    assert_eq!(
        names(s.meta()),
        [IDENTITY_FILE, IDENTITY_BACKUP_FILE, RECIPIENT_FILE]
    );
    assert!(s.recipient.starts_with("age1"));
    assert_eq!(
        fs::read_to_string(s.meta().join(RECIPIENT_FILE)).unwrap(),
        format!("{}\n", s.recipient)
    );
    let a = fs::read(s.meta().join(IDENTITY_FILE)).unwrap();
    assert!(a.starts_with(AGE_HEADER_PREFIX));
    assert_eq!(a, fs::read(s.meta().join(IDENTITY_BACKUP_FILE)).unwrap());
    assert_eq!(s.identity().recipient(), s.recipient);
}

#[test]
fn identity_file_has_age_keygen_format_and_parses_with_age() {
    let s = Setup::new();
    let text = identity_plaintext(&s.meta().join(IDENTITY_FILE), GOOD);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{}", lines.len());
    assert_eq!(lines[0], format!("# created: {CREATED}"));
    assert_eq!(lines[1], format!("# public key: {}", s.recipient));
    assert!(lines[2].starts_with("AGE-SECRET-KEY-1"));
    assert!(text.ends_with('\n'));

    // age's identity-file parser (what `age -d -i <file>` uses after
    // decrypting) accepts it, and the key opens our files.
    let ct = encrypt_bytes(&s.encryptor(), b"payload");
    let ids = age::IdentityFile::from_buffer(text.as_bytes())
        .unwrap()
        .into_identities()
        .unwrap();
    assert_eq!(ids.len(), 1);
    let d = age::Decryptor::new(&ct[..]).unwrap();
    let mut out = Vec::new();
    d.decrypt(ids.iter().map(|i| i.as_ref() as &dyn age::Identity))
        .unwrap()
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(out, b"payload");

    // The passphrase-encrypted identity file as a whole, through age's
    // encrypted-identity support (the CLI's `-i identity.age` path).
    let wrapped = fs::read(s.meta().join(IDENTITY_FILE)).unwrap();
    let enc_id = age::encrypted::Identity::from_buffer(
        &wrapped[..],
        Some(IDENTITY_FILE.into()),
        Prompt(GOOD.into()),
        Some(MAX_UNLOCK_WORK_FACTOR),
    )
    .unwrap()
    .unwrap();
    let d = age::Decryptor::new(&ct[..]).unwrap();
    let mut out = Vec::new();
    d.decrypt(std::iter::once(&enc_id as &dyn age::Identity))
        .unwrap()
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(out, b"payload");
}

fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    names(dir)
        .into_iter()
        .map(|n| {
            let b = fs::read(dir.join(&n)).unwrap();
            (n, b)
        })
        .collect()
}

#[test]
fn setup_adopts_an_existing_identity_or_refuses_without_overwriting() {
    let s = Setup::new();
    let before = snapshot(s.meta());
    // Same passphrase: adopted, nothing rewritten.
    let r = setup_with(s.meta(), &pass(GOOD), TEST_WF, CREATED.into()).unwrap();
    assert_eq!(r, s.recipient);
    assert_eq!(snapshot(s.meta()), before);
    // Other passphrase: refused, nothing touched.
    let err = setup_with(s.meta(), &pass(BAD), TEST_WF, CREATED.into()).unwrap_err();
    assert!(
        matches!(err, IdentityError::ExistingKeyNotUnlocked),
        "{err:?}"
    );
    assert!(err.to_string().contains("by hand"), "{err}");
    assert_eq!(snapshot(s.meta()), before);

    // Junk leftovers (or only recipient.txt) are never overwritten.
    for name in [IDENTITY_FILE, IDENTITY_BACKUP_FILE, RECIPIENT_FILE] {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join(name), b"x").unwrap();
        let err = setup_with(d.path(), &pass(GOOD), TEST_WF, CREATED.into()).unwrap_err();
        assert!(
            matches!(err, IdentityError::ExistingKeyNotUnlocked),
            "{name}: {err:?}"
        );
        assert_eq!(snapshot(d.path()), [(name.to_owned(), b"x".to_vec())]);
    }
}

/// Setup renames `.bak`, `identity.age`, `recipient.txt` in that order. Each
/// crash state (a prefix of the three, plus leftover temps) is recovered by
/// running setup again with the same passphrase, or by an unlock.
#[test]
fn interrupted_setup_is_recovered_at_every_step() {
    let full = Setup::new();
    let all = snapshot(full.meta());
    let file = |n: &str| all.iter().find(|(m, _)| m == n).unwrap().1.clone();
    let prefixes: [&[&str]; 3] = [
        &[],
        &[IDENTITY_BACKUP_FILE],
        &[IDENTITY_BACKUP_FILE, IDENTITY_FILE],
    ];
    for (step, present) in prefixes.iter().enumerate() {
        for via_unlock in [false, true] {
            let d = tempfile::tempdir().unwrap();
            for n in *present {
                fs::write(d.path().join(n), file(n)).unwrap();
            }
            // A staged temp left by the crash.
            fs::write(d.path().join(".recipient.txt.0123.gbtmp"), b"t").unwrap();
            if present.is_empty() {
                // Nothing renamed yet: a fresh setup.
                let r = setup_with(d.path(), &pass(GOOD), TEST_WF, CREATED.into()).unwrap();
                assert!(AgeEncryptor::for_backup(d.path(), &r).is_ok());
                continue;
            }
            // A wrong passphrase never overwrites the partial state.
            let before = snapshot(d.path());
            assert!(setup_with(d.path(), &pass(BAD), TEST_WF, CREATED.into()).is_err());
            assert_eq!(snapshot(d.path()), before, "step {step}");
            // Encryption is refused until repaired (no recipient.txt).
            assert!(AgeEncryptor::for_backup(d.path(), &full.recipient).is_err());

            let r = if via_unlock {
                let id = unlock_identity(d.path(), Some(&full.recipient), &pass(GOOD)).unwrap();
                assert!(
                    id.repaired().contains(&RECIPIENT_FILE),
                    "{:?}",
                    id.repaired()
                );
                assert_eq!(id.repair_error(), None);
                id.recipient()
            } else {
                setup_with(d.path(), &pass(GOOD), TEST_WF, CREATED.into()).unwrap()
            };
            assert_eq!(r, full.recipient, "step {step}");
            for n in [IDENTITY_FILE, IDENTITY_BACKUP_FILE, RECIPIENT_FILE] {
                assert_eq!(
                    fs::read(d.path().join(n)).unwrap(),
                    file(n),
                    "step {step} {n}"
                );
            }
            AgeEncryptor::for_backup(d.path(), &full.recipient).unwrap();
        }
    }
}

#[test]
fn unlock_repairs_damaged_and_missing_files() {
    let s = Setup::new();
    let good = snapshot(s.meta());
    // Damaged primary, missing recipient.txt.
    fs::write(s.meta().join(IDENTITY_FILE), b"garbage").unwrap();
    fs::remove_file(s.meta().join(RECIPIENT_FILE)).unwrap();
    let id = unlock_identity(s.meta(), None, &pass(GOOD)).unwrap();
    assert_eq!(id.repaired(), [IDENTITY_FILE, RECIPIENT_FILE]);
    assert_eq!(snapshot(s.meta()), good);
    // Consistent now: nothing more to repair.
    assert!(s.identity().repaired().is_empty());
    // Missing .bak.
    fs::remove_file(s.meta().join(IDENTITY_BACKUP_FILE)).unwrap();
    assert_eq!(s.identity().repaired(), [IDENTITY_BACKUP_FILE]);
    assert_eq!(snapshot(s.meta()), good);
    // Oversized planted copy: replaced.
    fs::write(
        s.meta().join(IDENTITY_BACKUP_FILE),
        vec![b'a'; MAX_IDENTITY_FILE_BYTES as usize + 1],
    )
    .unwrap();
    assert_eq!(s.identity().repaired(), [IDENTITY_BACKUP_FILE]);
    assert_eq!(snapshot(s.meta()), good);
}

#[test]
fn unlock_checks_the_pin() {
    let s = Setup::new();
    let other = Setup::new();
    s.identity();
    unlock_identity(s.meta(), Some(&s.recipient), &pass(GOOD)).unwrap();
    let err = unlock_identity(s.meta(), Some(&other.recipient), &pass(GOOD)).unwrap_err();
    assert!(matches!(err, IdentityError::RecipientMismatch), "{err:?}");
    let err = unlock_identity(s.meta(), Some("age1nope"), &pass(GOOD)).unwrap_err();
    assert!(matches!(err, IdentityError::InvalidRecipient), "{err:?}");
    assert!(!verify_passphrase(
        s.meta(),
        Some(&other.recipient),
        &pass(GOOD)
    ));
    assert!(verify_passphrase(s.meta(), Some(&s.recipient), &pass(GOOD)));
    // Pin mismatch also blocks change and export.
    let err = change_with(
        s.meta(),
        Some(&other.recipient),
        &pass(GOOD),
        &pass("a brand new passphrase"),
        TEST_WF,
        CREATED.into(),
    )
    .unwrap_err();
    assert!(matches!(err, IdentityError::RecipientMismatch), "{err:?}");
    let out = tempfile::tempdir().unwrap();
    let err = export_identity(
        s.meta(),
        &other.recipient,
        &pass(GOOD),
        &out.path().join("k"),
    )
    .unwrap_err();
    assert!(matches!(err, IdentityError::RecipientMismatch), "{err:?}");
    assert!(names(out.path()).is_empty());
}

#[test]
fn oversized_recipient_or_identity_files_are_rejected() {
    let s = Setup::new();
    // recipient.txt over 1 KiB: not trusted (mismatch), not read whole.
    let mut big = format!("{}\n", s.recipient).into_bytes();
    big.resize(MAX_RECIPIENT_FILE_BYTES as usize + 1, b' ');
    fs::write(s.meta().join(RECIPIENT_FILE), &big).unwrap();
    assert!(matches!(
        AgeEncryptor::for_backup(s.meta(), &s.recipient).unwrap_err(),
        IdentityError::RecipientMismatch
    ));
    assert!(matches!(
        unlock_identity(s.meta(), None, &pass(GOOD)).unwrap_err(),
        IdentityError::RecipientMismatch
    ));
    // Both identity copies over 64 KiB.
    let d = tempfile::tempdir().unwrap();
    for n in [IDENTITY_FILE, IDENTITY_BACKUP_FILE] {
        fs::write(
            d.path().join(n),
            vec![b'a'; MAX_IDENTITY_FILE_BYTES as usize + 1],
        )
        .unwrap();
    }
    let err = unlock_identity(d.path(), None, &pass(GOOD)).unwrap_err();
    assert!(matches!(err, IdentityError::TooLarge { .. }), "{err:?}");
}

#[test]
fn setup_requires_a_strong_passphrase() {
    let d = tempfile::tempdir().unwrap();
    let err = setup_with(d.path(), &pass("short"), TEST_WF, CREATED.into()).unwrap_err();
    assert!(matches!(err, IdentityError::WeakPassphrase(_)), "{err:?}");
    assert!(names(d.path()).is_empty());
}

#[test]
fn unlock_with_wrong_passphrase_fails() {
    let s = Setup::new();
    let err = unlock_identity(s.meta(), None, &pass(BAD)).unwrap_err();
    assert!(matches!(err, IdentityError::WrongPassphrase), "{err:?}");
    assert!(verify_passphrase(s.meta(), None, &pass(GOOD)));
    assert!(!verify_passphrase(s.meta(), None, &pass(BAD)));
    let empty = tempfile::tempdir().unwrap();
    let err = unlock_identity(empty.path(), None, &pass(GOOD)).unwrap_err();
    assert!(matches!(err, IdentityError::NotSetUp), "{err:?}");
}

#[test]
fn unlock_falls_back_to_the_backup_copy() {
    let s = Setup::new();
    let primary = s.meta().join(IDENTITY_FILE);
    let good = fs::read(&primary).unwrap();

    // Corrupted payload, truncated, garbage, missing.
    let mut flipped = good.clone();
    let last = flipped.len() - 3;
    flipped[last] ^= 1;
    for bad in [
        flipped,
        good[..good.len() - 5].to_vec(),
        b"garbage".to_vec(),
    ] {
        fs::write(&primary, &bad).unwrap();
        assert_eq!(s.identity().recipient(), s.recipient);
        // Wrong passphrase is still reported as such.
        let err = unlock_identity(s.meta(), None, &pass(BAD)).unwrap_err();
        assert!(matches!(err, IdentityError::WrongPassphrase), "{err:?}");
    }
    fs::remove_file(&primary).unwrap();
    assert_eq!(s.identity().recipient(), s.recipient);

    // Both damaged: corrupted, not "wrong passphrase".
    fs::write(&primary, b"garbage").unwrap();
    fs::write(s.meta().join(IDENTITY_BACKUP_FILE), b"garbage").unwrap();
    let err = unlock_identity(s.meta(), None, &pass(GOOD)).unwrap_err();
    assert!(matches!(err, IdentityError::Corrupted), "{err:?}");
}

#[test]
fn identity_not_matching_recipient_file_is_rejected_on_unlock() {
    let s = Setup::new();
    let other = Setup::new();
    // Someone swapped the identity files for another key.
    for name in [IDENTITY_FILE, IDENTITY_BACKUP_FILE] {
        fs::copy(other.meta().join(name), s.meta().join(name)).unwrap();
    }
    let err = unlock_identity(s.meta(), None, &pass(GOOD)).unwrap_err();
    assert!(matches!(err, IdentityError::RecipientMismatch), "{err:?}");
}

#[test]
fn excessive_work_factor_is_rejected_without_running_scrypt() {
    // Wrapping at 2^23 would take many seconds: rewrite the work factor in
    // the stanza instead (it is checked before scrypt runs).
    let s = Setup::new();
    for name in [IDENTITY_FILE, IDENTITY_BACKUP_FILE] {
        let p = s.meta().join(name);
        let ct = fs::read(&p).unwrap();
        let text = String::from_utf8_lossy(&ct).into_owned();
        let line = text.lines().nth(1).unwrap();
        let (head, _) = line.rsplit_once(' ').unwrap();
        let forged = format!("{head} {}", MAX_UNLOCK_WORK_FACTOR + 1);
        let mut bad = ct.clone();
        let at = AGE_HEADER_PREFIX.len();
        bad.splice(at..at + line.len(), forged.bytes());
        fs::write(&p, bad).unwrap();
    }
    let t = Instant::now();
    let err = unlock_identity(s.meta(), None, &pass(GOOD)).unwrap_err();
    assert!(
        matches!(err, IdentityError::ExcessiveWork { required: 21 }),
        "{err:?}"
    );
    assert!(t.elapsed().as_secs() < 2);
    // The cap is exactly what setup writes (20 is accepted: see
    // real_work_factor_setup_unlock_and_timing).
    assert_eq!(MAX_UNLOCK_WORK_FACTOR, IDENTITY_WORK_FACTOR);
    assert_eq!(MAX_UNLOCK_WORK_FACTOR, 20);
}

#[test]
fn change_passphrase_rewraps_both_copies() {
    let s = Setup::new();
    let new = "a brand new passphrase";
    let err = change_with(
        s.meta(),
        None,
        &pass(BAD),
        &pass(new),
        TEST_WF,
        CREATED.into(),
    )
    .unwrap_err();
    assert!(matches!(err, IdentityError::WrongPassphrase), "{err:?}");
    let err = change_with(
        s.meta(),
        None,
        &pass(GOOD),
        &pass("short"),
        TEST_WF,
        CREATED.into(),
    )
    .unwrap_err();
    assert!(matches!(err, IdentityError::WeakPassphrase(_)), "{err:?}");

    let ct = encrypt_bytes(&s.encryptor(), b"before the change");
    change_with(
        s.meta(),
        None,
        &pass(GOOD),
        &pass(new),
        TEST_WF,
        CREATED.into(),
    )
    .unwrap();
    for name in [IDENTITY_FILE, IDENTITY_BACKUP_FILE] {
        // Same key, new passphrase, in both copies.
        let text = identity_plaintext(&s.meta().join(name), new);
        assert!(text.contains(&s.recipient));
    }
    assert!(matches!(
        unlock_identity(s.meta(), None, &pass(GOOD)).unwrap_err(),
        IdentityError::WrongPassphrase
    ));
    let id = unlock_identity(s.meta(), None, &pass(new)).unwrap();
    assert_eq!(id.recipient(), s.recipient);
    // Files encrypted before the change still open; the pin is unchanged.
    assert_eq!(decrypt_bytes(&ct, &id).unwrap(), b"before the change");
    AgeEncryptor::for_backup(s.meta(), &s.recipient).unwrap();
    assert_eq!(
        names(s.meta()),
        [IDENTITY_FILE, IDENTITY_BACKUP_FILE, RECIPIENT_FILE]
    );
}

/// After a change interrupted between the two writes, the copies are wrapped
/// with different passphrases. Whichever passphrase unlocks first makes both
/// copies equal to the one that worked (the other passphrase then stops
/// working).
#[test]
fn interrupted_passphrase_change_is_resynced_by_the_next_unlock() {
    let new = "a brand new passphrase";
    for unlock_with_new in [true, false] {
        let s = Setup::new();
        let other = tempfile::tempdir().unwrap();
        fs::copy(s.meta().join(IDENTITY_FILE), other.path().join("old")).unwrap();
        change_with(
            s.meta(),
            None,
            &pass(GOOD),
            &pass(new),
            TEST_WF,
            CREATED.into(),
        )
        .unwrap();
        // State after a stop: .bak replaced (new), identity.age not (old).
        fs::copy(other.path().join("old"), s.meta().join(IDENTITY_FILE)).unwrap();
        let (works, stale) = if unlock_with_new {
            (new, GOOD)
        } else {
            (GOOD, new)
        };
        let id = unlock_identity(s.meta(), None, &pass(works)).unwrap();
        assert_eq!(id.recipient(), s.recipient);
        assert_eq!(id.repaired().len(), 1, "{:?}", id.repaired());
        assert_eq!(
            fs::read(s.meta().join(IDENTITY_FILE)).unwrap(),
            fs::read(s.meta().join(IDENTITY_BACKUP_FILE)).unwrap()
        );
        assert!(!verify_passphrase(s.meta(), None, &pass(stale)));
        assert!(verify_passphrase(s.meta(), None, &pass(works)));
    }
}

#[test]
fn export_identity_copies_a_verified_encrypted_file() {
    let s = Setup::new();
    let out = tempfile::tempdir().unwrap();
    let dest = out.path().join("my-backup-key.age");
    let err = export_identity(s.meta(), &s.recipient, &pass(BAD), &dest).unwrap_err();
    assert!(matches!(err, IdentityError::WrongPassphrase), "{err:?}");
    assert!(names(out.path()).is_empty());
    export_identity(s.meta(), &s.recipient, &pass(GOOD), &dest).unwrap();
    assert_eq!(
        fs::read(&dest).unwrap(),
        fs::read(s.meta().join(IDENTITY_FILE)).unwrap()
    );
    // Never replaces.
    let err = export_identity(s.meta(), &s.recipient, &pass(GOOD), &dest).unwrap_err();
    assert!(
        matches!(&err, IdentityError::Io(e) if e.kind() == io::ErrorKind::AlreadyExists),
        "{err:?}"
    );
    // Recovery: the export alone unlocks the key.
    let lost = tempfile::tempdir().unwrap();
    fs::copy(&dest, lost.path().join(IDENTITY_FILE)).unwrap();
    assert_eq!(
        unlock_identity(lost.path(), None, &pass(GOOD))
            .unwrap()
            .recipient(),
        s.recipient
    );
    // Header intact but body damaged primary, good .bak: the .bak is
    // exported (a header check alone would have picked the broken copy).
    let bak = fs::read(s.meta().join(IDENTITY_BACKUP_FILE)).unwrap();
    let mut broken = bak.clone();
    let last = broken.len() - 3;
    broken[last] ^= 1;
    fs::write(s.meta().join(IDENTITY_FILE), &broken).unwrap();
    assert!(age::Decryptor::new(&broken[..]).unwrap().is_scrypt());
    let dest2 = out.path().join("second.age");
    export_identity(s.meta(), &s.recipient, &pass(GOOD), &dest2).unwrap();
    assert_eq!(fs::read(&dest2).unwrap(), bak);
    // Both broken: nothing exported.
    fs::write(s.meta().join(IDENTITY_BACKUP_FILE), &broken).unwrap();
    let err =
        export_identity(s.meta(), &s.recipient, &pass(GOOD), &out.path().join("3")).unwrap_err();
    assert!(matches!(err, IdentityError::Corrupted), "{err:?}");
    let empty = tempfile::tempdir().unwrap();
    assert!(matches!(
        export_identity(
            empty.path(),
            &s.recipient,
            &pass(GOOD),
            &out.path().join("x")
        )
        .unwrap_err(),
        IdentityError::NotSetUp
    ));
    assert_eq!(names(out.path()), ["my-backup-key.age", "second.age"]);
}

// ---------------------------------------------------------------- pinning

#[test]
fn pinned_recipient_mismatch_refuses_to_encrypt() {
    let s = Setup::new();
    let other = Setup::new();
    // Pin of another backup.
    let err = AgeEncryptor::for_backup(s.meta(), &other.recipient).unwrap_err();
    assert!(matches!(err, IdentityError::RecipientMismatch), "{err:?}");
    // Not a recipient at all.
    let err = AgeEncryptor::for_backup(s.meta(), "age1notarecipient").unwrap_err();
    assert!(matches!(err, IdentityError::InvalidRecipient), "{err:?}");
    // recipient.txt swapped for another key.
    fs::copy(
        other.meta().join(RECIPIENT_FILE),
        s.meta().join(RECIPIENT_FILE),
    )
    .unwrap();
    let err = AgeEncryptor::for_backup(s.meta(), &s.recipient).unwrap_err();
    assert!(matches!(err, IdentityError::RecipientMismatch), "{err:?}");
    // recipient.txt missing.
    fs::remove_file(s.meta().join(RECIPIENT_FILE)).unwrap();
    let err = AgeEncryptor::for_backup(s.meta(), &s.recipient).unwrap_err();
    assert!(matches!(err, IdentityError::RecipientMismatch), "{err:?}");
    // No identity at all.
    let empty = tempfile::tempdir().unwrap();
    let err = AgeEncryptor::for_backup(empty.path(), &s.recipient).unwrap_err();
    assert!(matches!(err, IdentityError::NotSetUp), "{err:?}");
    // The matching pin works and encrypts to exactly that key.
    let e = AgeEncryptor::for_backup(other.meta(), &other.recipient).unwrap();
    assert_eq!(e.recipient(), other.recipient);
}

// ---------------------------------------------------------------- files

#[test]
fn many_files_encrypt_fast_without_passphrase() {
    let s = Setup::new();
    let e = s.encryptor();
    let n = 200;
    let t = Instant::now();
    let cts: Vec<Vec<u8>> = (0..n)
        .map(|i| encrypt_bytes(&e, format!("KEY_{i}=dummy\n").as_bytes()))
        .collect();
    let per_file = t.elapsed() / n;
    eprintln!("x25519 encrypt: {per_file:?} per small file ({n} files)");
    // Milliseconds at most, not the hundreds of ms of per-file scrypt.
    assert!(per_file < Duration::from_millis(20), "{per_file:?}");

    let id = s.identity();
    let t = Instant::now();
    for (i, ct) in cts.iter().enumerate() {
        // X25519 stanza, no scrypt.
        assert!(String::from_utf8_lossy(ct).contains("\n-> X25519 "));
        assert_eq!(
            decrypt_bytes(ct, &id).unwrap(),
            format!("KEY_{i}=dummy\n").as_bytes()
        );
    }
    let per_file = t.elapsed() / n;
    eprintln!("x25519 decrypt: {per_file:?} per small file");
    assert!(per_file < Duration::from_millis(20), "{per_file:?}");
}

#[test]
fn round_trip_small_and_empty() {
    let s = Setup::new();
    let (e, id) = (s.encryptor(), s.identity());
    let chunk = vec![7u8; 64 * 1024];
    for plain in [&b""[..], b"x", b"SECRET=dummy-value\n", &chunk[..]] {
        let ct = encrypt_bytes(&e, plain);
        assert!(ct.starts_with(AGE_HEADER_PREFIX));
        assert_eq!(decrypt_bytes(&ct, &id).unwrap(), plain);
    }
    assert_ne!(encrypt_bytes(&e, b"same"), encrypt_bytes(&e, b"same"));
}

#[test]
fn large_file_is_streamed_both_ways() {
    const LEN: u64 = 24 << 20; // 24 MiB, never held in memory.
    let s = Setup::new();
    let dir = tempfile::tempdir().unwrap();
    let ct_path = dir.path().join("big.age");

    let read = Arc::new(AtomicU64::new(0));
    let mut src = GenReader::new(LEN, 42, read.clone());
    let file = io::BufWriter::new(fs::File::create(&ct_path).unwrap());
    let mut out = ProbeWriter::new(Some(file), read.clone());
    s.encryptor().encrypt(&mut src, &mut out).unwrap();
    out.flush().unwrap();
    assert_eq!(read.load(Ordering::SeqCst), LEN);
    let at = out.read_at_first_mib.unwrap();
    assert!(
        at < 2 << 20,
        "1 MiB of ciphertext only after {at} bytes read"
    );
    drop(out);
    let ct_len = fs::metadata(&ct_path).unwrap().len();
    // 16-byte tag per 64 KiB chunk, plus the header.
    assert!(ct_len > LEN && ct_len < LEN + LEN / 4096 + 1024, "{ct_len}");

    let ct_read = Arc::new(AtomicU64::new(0));
    let mut r = CountReader {
        inner: fs::File::open(&ct_path).unwrap(),
        read: ct_read.clone(),
    };
    let mut sink = ProbeWriter::new(None::<io::Sink>, ct_read.clone());
    let n = decrypt(&mut r, &mut sink, &s.identity()).unwrap();
    assert_eq!(n, LEN);
    assert_eq!(sink.written, LEN);
    let at = sink.read_at_first_mib.unwrap();
    assert!(
        at < 2 << 20,
        "1 MiB of plaintext only after {at} bytes read"
    );
    assert!(sink.max_write <= 64 * 1024);

    let mut expect = blake3::Hasher::new();
    io::copy(
        &mut GenReader::new(LEN, 42, Arc::new(AtomicU64::new(0))),
        &mut expect,
    )
    .unwrap();
    assert_eq!(sink.hasher.finalize(), expect.finalize());
}

#[test]
fn file_of_another_backup_or_not_age_is_rejected() {
    let s = Setup::new();
    let other = Setup::new();
    let ct = encrypt_bytes(&other.encryptor(), b"secret");
    let mut out = Vec::new();
    let err = decrypt(&mut &ct[..], &mut out, &s.identity()).unwrap_err();
    assert!(matches!(err, DecryptError::WrongKey), "{err:?}");
    assert!(out.is_empty());

    let err = decrypt_bytes(b"SECRET=plain text\n", &s.identity()).unwrap_err();
    assert!(matches!(err, DecryptError::NotAgeFile), "{err:?}");
    // A passphrase-mode age file is not one of ours either.
    let id_file = fs::read(s.meta().join(IDENTITY_FILE)).unwrap();
    let err = decrypt_bytes(&id_file, &s.identity()).unwrap_err();
    assert!(matches!(err, DecryptError::WrongKey), "{err:?}");
}

/// 200,000 bytes: three 64 KiB chunks plus a partial last one.
fn multi_chunk(s: &Setup) -> (Vec<u8>, Vec<u8>) {
    let plain: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let ct = encrypt_bytes(&s.encryptor(), &plain);
    (plain, ct)
}

/// Offset of the first payload byte (after the MAC line and the nonce).
fn payload_start(ct: &[u8]) -> usize {
    let mac = ct.windows(4).position(|w| w == b"\n---").unwrap() + 1;
    let eol = mac + ct[mac..].iter().position(|&b| b == b'\n').unwrap();
    eol + 1 + 16
}

#[test]
fn truncated_or_corrupted_ciphertext_fails() {
    let s = Setup::new();
    let id = s.identity();
    let (_, ct) = multi_chunk(&s);
    let chunk = 64 * 1024 + 16;
    let p = payload_start(&ct);
    for cut in [ct.len() - 1, ct.len() - 20, p + 3 * chunk, p - 4, 30] {
        let err = decrypt_bytes(&ct[..cut], &id).unwrap_err();
        assert!(
            matches!(err, DecryptError::Corrupted | DecryptError::NotAgeFile),
            "cut {cut}: {err:?}"
        );
    }
    for pos in [ct.len() - 100, ct.len() / 2, p + 10, p - 3, p - 20] {
        let mut bad = ct.clone();
        bad[pos] ^= 0x01;
        let err = decrypt_bytes(&bad, &id).unwrap_err();
        assert!(
            matches!(
                err,
                DecryptError::Corrupted | DecryptError::NotAgeFile | DecryptError::WrongKey
            ),
            "pos {pos}: {err:?}"
        );
    }
}

#[test]
fn decrypt_file_leaves_no_partial_plaintext() {
    let s = Setup::new();
    let id = s.identity();
    let dir = tempfile::tempdir().unwrap();
    let (plain, ct) = multi_chunk(&s);
    let src = dir.path().join("x.env.age");
    let dest = dir.path().join("x.env");

    // Corrupted last chunk: the first chunks decrypt fine, but nothing may
    // appear at `dest`, and the temp file is gone.
    let mut bad = ct.clone();
    let last = bad.len() - 10;
    bad[last] ^= 0xff;
    fs::write(&src, &bad).unwrap();
    let err = decrypt_file(&src, &dest, &id).unwrap_err();
    assert!(matches!(err, DecryptError::Corrupted), "{err:?}");
    assert_eq!(names(dir.path()), ["x.env.age"]);

    fs::write(&src, &ct[..ct.len() - 1]).unwrap();
    assert!(decrypt_file(&src, &dest, &id).is_err());
    assert_eq!(names(dir.path()), ["x.env.age"]);

    fs::write(&src, &ct).unwrap();
    let err = decrypt_file(&src, &dest, &Setup::new().identity()).unwrap_err();
    assert!(matches!(err, DecryptError::WrongKey), "{err:?}");
    assert_eq!(names(dir.path()), ["x.env.age"]);

    let n = decrypt_file(&src, &dest, &id).unwrap();
    assert_eq!(n, plain.len() as u64);
    assert_eq!(fs::read(&dest).unwrap(), plain);

    // Never replaces an existing file.
    fs::write(&dest, b"existing").unwrap();
    let err = decrypt_file(&src, &dest, &id).unwrap_err();
    assert!(
        matches!(&err, DecryptError::Write(e) if e.kind() == io::ErrorKind::AlreadyExists),
        "{err:?}"
    );
    assert_eq!(fs::read(&dest).unwrap(), b"existing");
    assert_eq!(names(dir.path()), ["x.env", "x.env.age"]);
}

#[test]
fn passphrase_strength_is_length_only() {
    assert_eq!(
        check_passphrase_strength(&pass("short")),
        Err(WeakPassphrase::TooShort {
            min: MIN_PASSPHRASE_CHARS
        })
    );
    assert!(check_passphrase_strength(&pass("")).is_err());
    assert!(check_passphrase_strength(&pass("elevenchars")).is_err());
    assert!(check_passphrase_strength(&pass("twelve chars")).is_ok());
    // Characters, not bytes: 11 kana (33 bytes) are too short, 12 are fine.
    assert!(check_passphrase_strength(&pass(&"あ".repeat(11))).is_err());
    assert!(check_passphrase_strength(&pass(&"あ".repeat(12))).is_ok());
}

// ---------------------------------------------------------------- no leaks

#[test]
fn no_secret_material_in_debug_or_errors() {
    let secret = "dummy-Secret-Passphrase-1234"; // gitleaks:allow
    let dir = tempfile::tempdir().unwrap();
    setup_with(dir.path(), &pass(secret), TEST_WF, CREATED.into()).unwrap();
    let id = unlock_identity(dir.path(), None, &pass(secret)).unwrap();
    let key_line = identity_plaintext(&dir.path().join(IDENTITY_FILE), secret)
        .lines()
        .nth(2)
        .unwrap()
        .to_owned();
    let key_body = &key_line["AGE-SECRET-KEY-1".len()..];

    let mut shown = format!("{id:?} {id:#?} {:?}", pass(secret));
    let kc = MemoryKeychain::new();
    kc.store_passphrase(Uuid::new_v4(), &pass(secret)).unwrap();
    shown += &format!("{kc:?}");
    let e = AgeEncryptor::for_backup(dir.path(), &id.recipient()).unwrap();
    shown += &format!("{e:?}");
    for err in [
        unlock_identity(dir.path(), None, &pass(BAD)).unwrap_err(),
        AgeEncryptor::for_backup(dir.path(), &Setup::new().recipient).unwrap_err(),
    ] {
        shown += &format!("{err} {err:?}");
    }
    fs::write(dir.path().join(IDENTITY_FILE), b"garbage").unwrap();
    fs::write(dir.path().join(IDENTITY_BACKUP_FILE), b"garbage").unwrap();
    let err = unlock_identity(dir.path(), None, &pass(secret)).unwrap_err();
    shown += &format!("{err} {err:?}");
    let ct = encrypt_bytes(&e, b"x");
    let err = decrypt_bytes(&ct[..ct.len() - 1], &id).unwrap_err();
    shown += &format!("{err} {err:?}");

    assert!(!shown.contains(secret), "{shown}");
    assert!(!shown.contains(key_body), "{shown}");
    assert!(
        !shown.to_ascii_uppercase().contains("AGE-SECRET-KEY"),
        "{shown}"
    );
    assert!(shown.contains("REDACTED"), "{shown}");
    // recipient.txt and the ciphertexts hold no secret either.
    let rec = fs::read_to_string(dir.path().join(RECIPIENT_FILE)).unwrap();
    assert!(!rec.to_ascii_uppercase().contains("SECRET"));
    assert!(!String::from_utf8_lossy(&ct).contains(key_body));
}

// ---------------------------------------------------------------- keychain

#[test]
fn memory_keychain_store_load_delete() {
    let kc = MemoryKeychain::new();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    assert!(kc.load_passphrase(a).unwrap().is_none());
    kc.store_passphrase(a, &pass("first passphrase")).unwrap();
    kc.store_passphrase(b, &pass("other passphrase")).unwrap();
    assert_eq!(
        kc.load_passphrase(a).unwrap().unwrap().expose_secret(),
        "first passphrase"
    );
    kc.store_passphrase(a, &pass("second passphrase")).unwrap();
    assert_eq!(
        kc.load_passphrase(a).unwrap().unwrap().expose_secret(),
        "second passphrase"
    );
    kc.delete_passphrase(a).unwrap();
    assert!(kc.load_passphrase(a).unwrap().is_none());
    kc.delete_passphrase(a).unwrap();
    assert_eq!(kc.len(), 1);
    assert!(kc.load_passphrase(b).unwrap().is_some());
}

#[test]
fn keychain_source_serves_every_trigger() {
    let kc = MemoryKeychain::new();
    let id = Uuid::new_v4();
    let src = KeychainSource::new(&kc);
    assert!(
        src.passphrase_for_run(id, Trigger::Schedule)
            .unwrap()
            .is_none()
    );
    kc.store_passphrase(id, &pass("stored passphrase")).unwrap();
    for t in [
        Trigger::Manual,
        Trigger::Schedule,
        Trigger::Startup,
        Trigger::Watch,
    ] {
        let p = src.passphrase_for_run(id, t).unwrap().unwrap();
        assert_eq!(p.expose_secret(), "stored passphrase");
    }
}

#[test]
fn ask_each_time_never_prompts_for_unattended_triggers() {
    let asked = std::cell::Cell::new(0);
    let prompt = |_: Uuid| {
        asked.set(asked.get() + 1);
        Some(pass("typed passphrase"))
    };
    let src = AskEachTime::new(&prompt);
    let id = Uuid::new_v4();
    for t in [Trigger::Schedule, Trigger::Startup, Trigger::Watch] {
        assert!(src.passphrase_for_run(id, t).unwrap().is_none(), "{t:?}");
    }
    assert_eq!(asked.get(), 0);
    let p = src
        .passphrase_for_run(id, Trigger::Manual)
        .unwrap()
        .unwrap();
    assert_eq!(p.expose_secret(), "typed passphrase");
    assert_eq!(asked.get(), 1);

    let cancel = |_: Uuid| None;
    let src = AskEachTime::new(&cancel);
    assert!(
        src.passphrase_for_run(id, Trigger::Manual)
            .unwrap()
            .is_none()
    );
}

#[test]
fn ask_each_time_does_not_block_scheduled_encryption() {
    // A scheduled run gets no passphrase, yet can still build the encryptor
    // from the pinned recipient and encrypt.
    let s = Setup::new();
    let prompt = |_: Uuid| -> Option<SecretString> { panic!("must not prompt") };
    let src = AskEachTime::new(&prompt);
    assert!(
        src.passphrase_for_run(Uuid::new_v4(), Trigger::Schedule)
            .unwrap()
            .is_none()
    );
    let ct = encrypt_bytes(&s.encryptor(), b"scheduled");
    assert_eq!(decrypt_bytes(&ct, &s.identity()).unwrap(), b"scheduled");
}

#[test]
fn passphrase_source_follows_the_setting() {
    let kc = MemoryKeychain::new();
    let id = Uuid::new_v4();
    kc.store_passphrase(id, &pass("stored passphrase")).unwrap();
    let prompt = |_: Uuid| Some(pass("typed passphrase"));

    let k = passphrase_source(PassphraseStorage::Keychain, &kc, &prompt);
    let p = k
        .passphrase_for_run(id, Trigger::Schedule)
        .unwrap()
        .unwrap();
    assert_eq!(p.expose_secret(), "stored passphrase");

    let a = passphrase_source(PassphraseStorage::AskEachTime, &kc, &prompt);
    assert!(
        a.passphrase_for_run(id, Trigger::Schedule)
            .unwrap()
            .is_none()
    );
    let p = a.passphrase_for_run(id, Trigger::Manual).unwrap().unwrap();
    assert_eq!(p.expose_secret(), "typed passphrase");

    assert!(keychain::is_unattended(Trigger::Watch));
    assert!(!keychain::is_unattended(Trigger::Manual));
}

/// Touches the real OS keychain: opt-in with `cargo test -- --ignored`.
/// Uses a random setting id and a dummy passphrase, and deletes the entry.
#[test]
#[ignore = "touches the OS keychain"]
fn os_keychain_store_load_delete() {
    let kc = OsKeychain::new().unwrap();
    let id = Uuid::new_v4();
    assert!(kc.load_passphrase(id).unwrap().is_none());
    kc.store_passphrase(id, &pass("dummy test passphrase"))
        .unwrap();
    let got = kc.load_passphrase(id);
    #[cfg(windows)]
    let persistence = kc.persistence_attribute(id);
    let del = kc.delete_passphrase(id);
    #[cfg(windows)]
    assert_eq!(persistence.unwrap().as_deref(), Some("Local"));
    assert_eq!(
        got.unwrap().unwrap().expose_secret(),
        "dummy test passphrase"
    );
    del.unwrap();
    assert!(kc.load_passphrase(id).unwrap().is_none());
    kc.delete_passphrase(id).unwrap();
}

// ---------------------------------------------------------------- real work factor

/// Setup, unlock and change with the real IDENTITY_WORK_FACTOR, and timings.
#[test]
fn real_work_factor_setup_unlock_and_timing() {
    let dir = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let recipient = setup_encryption(dir.path(), &pass(GOOD)).unwrap();
    let setup_t = t.elapsed();
    let text =
        String::from_utf8_lossy(&fs::read(dir.path().join(IDENTITY_FILE)).unwrap()).into_owned();
    let stanza = text.lines().nth(1).unwrap();
    assert!(stanza.starts_with("-> scrypt "), "{stanza}");
    assert!(
        stanza.ends_with(&format!(" {IDENTITY_WORK_FACTOR}")),
        "{stanza}"
    );
    let t = Instant::now();
    let id = unlock_identity(dir.path(), None, &pass(GOOD)).unwrap();
    let unlock_t = t.elapsed();
    assert_eq!(id.recipient(), recipient);
    eprintln!(
        "identity scrypt log_n={IDENTITY_WORK_FACTOR}: setup {setup_t:?}, unlock {unlock_t:?}"
    );
}

// ---------------------------------------------------------------- review gaps

#[test]
fn decrypt_file_truncated_exactly_at_a_chunk_boundary() {
    let s = Setup::new();
    let id = s.identity();
    let dir = tempfile::tempdir().unwrap();
    let (_, ct) = multi_chunk(&s);
    let p = payload_start(&ct);
    let chunk = 64 * 1024 + 16;
    let src = dir.path().join("x.age");
    let dest = dir.path().join("x");
    for full_chunks in [1, 2, 3] {
        // The file ends cleanly after N full (non-final) chunks: age must
        // reject it because the final chunk is missing.
        fs::write(&src, &ct[..p + full_chunks * chunk]).unwrap();
        let err = decrypt_file(&src, &dest, &id).unwrap_err();
        assert!(
            matches!(err, DecryptError::Corrupted),
            "{full_chunks}: {err:?}"
        );
        assert_eq!(names(dir.path()), ["x.age"]);
    }
}

#[test]
fn oversized_age_header_is_rejected() {
    let s = Setup::new();
    let id = s.identity();
    // A header line that never ends: rejected after MAX_AGE_HEADER_BYTES.
    let mut planted = AGE_HEADER_PREFIX.to_vec();
    planted.extend_from_slice(b"-> X25519 ");
    let read = Arc::new(AtomicU64::new(0));
    let mut r = CountReader {
        inner: (&planted[..]).chain(io::repeat(b'A')),
        read: read.clone(),
    };
    let err = decrypt(&mut r, &mut io::sink(), &id).unwrap_err();
    assert!(
        matches!(err, DecryptError::HeaderTooLarge | DecryptError::NotAgeFile),
        "{err:?}"
    );
    assert!(read.load(Ordering::SeqCst) <= MAX_AGE_HEADER_BYTES);
    // Many stanzas: also capped.
    let mut many = AGE_HEADER_PREFIX.to_vec();
    let stanza = b"-> X25519 AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\nAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n";
    while (many.len() as u64) < MAX_AGE_HEADER_BYTES + 1024 {
        many.extend_from_slice(stanza);
    }
    let err = decrypt_bytes(&many, &id).unwrap_err();
    assert!(
        matches!(err, DecryptError::HeaderTooLarge | DecryptError::NotAgeFile),
        "{err:?}"
    );
    // A normal file still decrypts (the cap is lifted after the header).
    let (plain, ct) = multi_chunk(&s);
    assert_eq!(decrypt_bytes(&ct, &id).unwrap(), plain);
}

#[cfg(unix)]
#[test]
fn decrypt_file_temp_and_hash_key_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let s = Setup::new();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("x.age");
    fs::write(&src, encrypt_bytes(&s.encryptor(), b"secret")).unwrap();
    let dest = dir.path().join("x");
    decrypt_file(&src, &dest, &s.identity()).unwrap();
    let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let cfg = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    load_or_create_hash_key(cfg.path(), id).unwrap();
    let mode = fs::metadata(hash_key_path(cfg.path(), id))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn hash_key_is_created_once_and_kept_locally() {
    let cfg = tempfile::tempdir().unwrap();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    assert!(load_hash_key(cfg.path(), a).unwrap().is_none());
    let k = load_or_create_hash_key(cfg.path(), a).unwrap();
    let path = hash_key_path(cfg.path(), a);
    assert_eq!(path, cfg.path().join("keys").join(format!("{a}.hashkey")));
    assert_eq!(fs::read(&path).unwrap().len(), 32);
    // Same key on reload / second create; another setting gets another key.
    assert_eq!(load_hash_key(cfg.path(), a).unwrap().unwrap(), k);
    assert_eq!(load_or_create_hash_key(cfg.path(), a).unwrap(), k);
    let kb = load_or_create_hash_key(cfg.path(), b).unwrap();
    assert_ne!(kb, k);
    assert_ne!(k.hash_bytes(b"x"), kb.hash_bytes(b"x"));
    // Keyed hash: prefixed, and not the plain BLAKE3.
    let h = k.hash_bytes(b"PASSWORD=hunter2");
    assert!(is_keyed_hash(&h));
    assert!(!h.contains(blake3::hash(b"PASSWORD=hunter2").to_hex().as_str()));
    // Hashing a file gives the same value.
    let f = cfg.path().join("f");
    fs::write(&f, b"PASSWORD=hunter2").unwrap();
    assert_eq!(k.hash_file(&f).unwrap(), h);
    // A damaged key file is an error, never silently replaced.
    fs::write(&path, b"short").unwrap();
    let err = load_or_create_hash_key(cfg.path(), a).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&path).unwrap(), b"short");
    // No temp files left behind; Debug never shows the key.
    let mut expected = vec![format!("{a}.hashkey"), format!("{b}.hashkey")];
    expected.sort();
    assert_eq!(names(&cfg.path().join("keys")), expected);
    let dbg = format!("{kb:?}");
    assert_eq!(dbg, "HashKey([REDACTED])");
}
