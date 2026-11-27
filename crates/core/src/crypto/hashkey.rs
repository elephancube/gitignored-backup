//! Keyed content hashes for encrypted files (spec 11.4 / 11.5).
//!
//! The destination manifest must not reveal anything about the plaintext of
//! encrypted files: a plain BLAKE3 of a short secret (an API key, a password
//! in `.env`) can be guessed offline by anyone who can read the destination.
//! For encrypted entries the manifest therefore stores
//! `k1:<hex BLAKE3 keyed hash>`, with a random 32-byte key per backup setting
//! that is kept only on this PC: `<app config dir>/keys/<setting id>.hashkey`.
//!
//! Without the local key (another PC after a take-over, a reinstall) keyed
//! hashes cannot be checked; the planner then treats the content as unknown
//! and copies the file again. A keyed hash is never compared with a plain one.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use age::secrecy::zeroize::Zeroize;
use uuid::Uuid;

use crate::copier::fsops;

/// Prefix of a keyed hash in the manifest `hash` field.
pub const KEYED_HASH_PREFIX: &str = "k1:";

/// Folder (below the app config dir) holding the hash keys.
pub const HASH_KEY_DIR: &str = "keys";

const KEY_LEN: usize = 32;

/// The per-setting hash key. Debug never shows it; zeroized on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct HashKey([u8; KEY_LEN]);

impl HashKey {
    /// A new random key (OS randomness).
    pub fn generate() -> io::Result<Self> {
        let mut k = [0u8; KEY_LEN];
        getrandom_fill(&mut k)?;
        Ok(Self(k))
    }

    #[cfg(test)]
    pub(crate) fn from_bytes(k: [u8; KEY_LEN]) -> Self {
        Self(k)
    }

    /// A keyed BLAKE3 hasher for this key.
    pub fn hasher(&self) -> blake3::Hasher {
        blake3::Hasher::new_keyed(&self.0)
    }

    /// `k1:<hex>` of a finished keyed hasher.
    pub fn format(hash: &blake3::Hash) -> String {
        format!("{KEYED_HASH_PREFIX}{}", hash.to_hex())
    }

    /// `k1:<hex>` of `data`.
    pub fn hash_bytes(&self, data: &[u8]) -> String {
        Self::format(&blake3::keyed_hash(&self.0, data))
    }

    /// `k1:<hex>` of the file at `path`.
    pub fn hash_file(&self, path: &Path) -> io::Result<String> {
        let mut h = self.hasher();
        h.update_reader(File::open(path)?)?;
        Ok(Self::format(&h.finalize()))
    }
}

impl Drop for HashKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for HashKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HashKey([REDACTED])")
    }
}

/// True for a `k1:` keyed hash value.
pub fn is_keyed_hash(hash: &str) -> bool {
    hash.starts_with(KEYED_HASH_PREFIX)
}

fn getrandom_fill(buf: &mut [u8]) -> io::Result<()> {
    getrandom::fill(buf).map_err(|e| io::Error::other(format!("OS random source: {e}")))
}

/// `<config_dir>/keys/<setting id>.hashkey`.
pub fn hash_key_path(config_dir: &Path, setting_id: Uuid) -> PathBuf {
    config_dir
        .join(HASH_KEY_DIR)
        .join(format!("{}.hashkey", setting_id.hyphenated()))
}

/// The stored key of `setting_id`, or `None` when there is none. A file of
/// the wrong size is an `InvalidData` error (never silently replaced).
pub fn load_hash_key(config_dir: &Path, setting_id: Uuid) -> io::Result<Option<HashKey>> {
    let path = hash_key_path(config_dir, setting_id);
    let mut f = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut buf = [0u8; KEY_LEN + 1];
    let mut n = 0;
    loop {
        match f.read(&mut buf[n..])? {
            0 => break,
            m => n += m,
        }
        if n == buf.len() {
            break;
        }
    }
    let res = if n == KEY_LEN {
        let mut k = [0u8; KEY_LEN];
        k.copy_from_slice(&buf[..KEY_LEN]);
        Ok(Some(HashKey(k)))
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the hash key file has the wrong size",
        ))
    };
    buf.zeroize();
    res
}

/// The stored key, or a new one written atomically (temp file created with
/// mode 0600 on Unix, then a no-replace rename; if another process created
/// the key meanwhile, that one is used).
pub fn load_or_create_hash_key(config_dir: &Path, setting_id: Uuid) -> io::Result<HashKey> {
    if let Some(k) = load_hash_key(config_dir, setting_id)? {
        return Ok(k);
    }
    let path = hash_key_path(config_dir, setting_id);
    let dir = path.parent().expect("has a parent");
    fs::create_dir_all(dir)?;
    let key = HashKey::generate()?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("utf-8 name");
    let tmp = path.with_file_name(fsops::temp_name_for(name));
    let res = (|| {
        let mut opts = File::options();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&key.0)?;
        f.sync_all()?;
        drop(f);
        fsops::rename_noreplace(&tmp, &path)
    })();
    match res {
        Ok(()) => {
            crate::dest::sync_parent_dir(&path);
            Ok(key)
        }
        Err(e) => {
            let _ = fsops::remove_file_force(&tmp);
            if e.kind() == io::ErrorKind::AlreadyExists
                && let Some(k) = load_hash_key(config_dir, setting_id)?
            {
                return Ok(k);
            }
            Err(e)
        }
    }
}
