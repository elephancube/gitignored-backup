//! Encryption in the runner: setup on the first manual run, pinned
//! recipients, unattended encrypted runs, tampering and the local hash key.

use super::tests::*;
use super::*;

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::config::NotificationLevel;
use crate::crypto::{
    self, AGE_HEADER_PREFIX, IDENTITY_BACKUP_FILE, IDENTITY_FILE, RECIPIENT_FILE, SecretString,
};
use crate::dest::MANIFEST_FILE_NAME;
use crate::logger::LogStatus;
use crate::manifest::Manifest;
use crate::planner::{Compare, EncryptionPolicy, Trigger};

const PASS: &str = "correct horse battery";

fn pass() -> SecretString {
    SecretString::from(PASS.to_string())
}

fn is_age(path: &Path) -> bool {
    fs::read(path).unwrap().starts_with(AGE_HEADER_PREFIX)
}

fn manifest(fx: &Fx, s: &BackupSetting) -> Manifest {
    Manifest::load(&fx.meta(), s.backup_id.unwrap())
        .unwrap()
        .unwrap()
}

fn touch(path: &Path, secs: u64) {
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// First manual run with encryption on: the setup prompt is answered.
fn encrypted_first_run(compare: Compare) -> (Fx, BackupSetting) {
    let (fx, mut s) = fixture();
    s.encryption = EncryptionPolicy::All;
    s.compare = compare;
    let rec = Rec::default();
    rec.answer("setup", Decision::SetUpWith(pass()));
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert_eq!(rec.calls(), ["create", "setup", "review"]);
    (fx, s)
}

#[test]
fn first_manual_run_sets_up_encryption_and_encrypts() {
    let (fx, s) = encrypted_first_run(Compare::MtimeSize);
    let meta = fx.meta();
    for f in [IDENTITY_FILE, IDENTITY_BACKUP_FILE, RECIPIENT_FILE] {
        assert!(meta.join(f).is_file(), "{f}");
    }
    let on_disk = fs::read_to_string(meta.join(RECIPIENT_FILE)).unwrap();
    let pinned = s.encryption_recipient.clone().expect("recipient pinned");
    assert_eq!(on_disk.trim(), pinned);

    // Only .age files, all of them real age files.
    for name in ["ignored/a.txt", "ignored/b.txt", ".env"] {
        assert!(!fx.project().join(name).exists(), "{name} stored in plain");
        assert!(is_age(&fx.project().join(format!("{name}.age"))), "{name}");
    }
    // Keyed hashes only, and the local key exists.
    let m = manifest(&fx, &s);
    assert_eq!(m.len(), 3);
    for e in m.iter() {
        assert!(e.encrypted, "{}", e.path);
        let h = e.hash.as_deref().expect("hash recorded");
        assert!(crypto::is_keyed_hash(h), "{h}");
    }
    let raw = fs::read_to_string(meta.join(MANIFEST_FILE_NAME)).unwrap();
    let plain = crate::planner::hash_file(&fx.src.join("ignored/a.txt")).unwrap();
    assert!(!raw.contains(&plain), "no plain hash in the manifest");
    assert!(crypto::hash_key_path(&fx.config, s.id).is_file());

    // The pinned identity decrypts what was written.
    let id = crypto::unlock_identity(&meta, Some(&pinned), &pass()).unwrap();
    let restored = tempfile::tempdir().unwrap();
    let target = restored.path().join("a.txt");
    crypto::decrypt_file(&fx.project().join("ignored/a.txt.age"), &target, &id).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"alpha");
}

#[test]
fn scheduled_encrypted_run_needs_no_passphrase() {
    let (fx, mut s) = encrypted_first_run(Compare::MtimeSize);
    put(&fx.src, "ignored/a.txt", "alpha, changed");
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert!(rec.calls().is_empty(), "never asks");
    assert_eq!(out.report.unwrap().counts.updated, 1);
    assert!(is_age(&fx.project().join("ignored/a.txt.age")));
    assert!(!fx.project().join("ignored/a.txt").exists());
}

#[test]
fn encryption_not_set_up_fails_unattended_and_asks_on_manual() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    s.encryption = EncryptionPolicy::SecretsOnly;
    put(&fx.src, ".env", "TOKEN=changed");
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Failed);
    assert_eq!(out.reason, Some(OutcomeReason::EncryptionNotSetUp));
    assert!(out.should_notify(NotificationLevel::FailuresOnly));
    assert!(rec.calls().is_empty());
    assert!(!fx.project().join(".env.age").exists());
    assert!(!fx.meta().join(IDENTITY_FILE).exists());
    assert_eq!(
        last_local_end(&fx, &s).reason.as_deref(),
        Some("encryption_not_set_up")
    );

    // Manual: the prompt without a passphrase is a cancel.
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(rec.calls(), ["setup"]);
    assert_eq!(out.status, LogStatus::Cancelled);
    assert!(!out.should_notify(NotificationLevel::All));
    assert_eq!(s.encryption_recipient, None);

    // Manual with a passphrase: set up, pinned, the secret is encrypted.
    rec.answer("setup", Decision::SetUpWith(pass()));
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert!(s.encryption_recipient.is_some());
    assert_eq!(
        out.setting_update.encryption_recipient,
        s.encryption_recipient
    );
    assert!(is_age(&fx.project().join(".env.age")));
}

#[test]
fn tampered_recipient_fails_and_encrypts_nothing() {
    let (fx, mut s) = encrypted_first_run(Compare::MtimeSize);
    put(&fx.src, "ignored/a.txt", "alpha, changed");
    let before = fs::read(fx.project().join("ignored/a.txt.age")).unwrap();
    // A valid recipient of some other key.
    let other = tempfile::tempdir().unwrap();
    let foreign = crypto::identity::setup_with(other.path(), &pass(), 10, "x".into()).unwrap();
    fs::write(fx.meta().join(RECIPIENT_FILE), format!("{foreign}\n")).unwrap();

    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Failed, "{out:#?}");
    assert_eq!(out.reason, Some(OutcomeReason::EncryptionKeyMismatch));
    assert!(out.should_notify(NotificationLevel::FailuresOnly));
    assert_eq!(
        fs::read(fx.project().join("ignored/a.txt.age")).unwrap(),
        before
    );
    assert!(!fx.lock_exists());

    // Key files gone at the destination: also a mismatch, never re-created.
    fs::remove_file(fx.meta().join(RECIPIENT_FILE)).unwrap();
    fs::remove_file(fx.meta().join(IDENTITY_FILE)).unwrap();
    fs::remove_file(fx.meta().join(IDENTITY_BACKUP_FILE)).unwrap();
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.reason, Some(OutcomeReason::EncryptionKeyMismatch));
    assert!(
        rec.calls().is_empty(),
        "a pinned setting is never set up again"
    );
    assert!(!fx.meta().join(IDENTITY_FILE).exists());
}

#[test]
fn without_the_local_hash_key_encrypted_files_are_copied_again() {
    let (fx, mut s) = encrypted_first_run(Compare::Hash);
    let a = fx.src.join("ignored/a.txt");
    let rec = Rec::default();

    // With the key: same content, new mtime -> only the record is refreshed.
    touch(&a, 1_700_000_000);
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    let c = out.report.unwrap().counts;
    assert_eq!((c.refreshed, c.updated), (1, 0));
    let old_hash = manifest(&fx, &s)
        .get("ignored/a.txt")
        .unwrap()
        .hash
        .clone()
        .unwrap();

    // Another PC (no key file): never compared, copied again.
    fs::remove_file(crypto::hash_key_path(&fx.config, s.id)).unwrap();
    touch(&a, 1_700_000_100);
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    let c = out.report.unwrap().counts;
    assert_eq!((c.refreshed, c.updated), (0, 1));
    let new_hash = manifest(&fx, &s)
        .get("ignored/a.txt")
        .unwrap()
        .hash
        .clone()
        .unwrap();
    assert!(crypto::is_keyed_hash(&new_hash));
    assert_ne!(new_hash, old_hash, "hashed with the new local key");
    assert!(crypto::hash_key_path(&fx.config, s.id).is_file());
}
