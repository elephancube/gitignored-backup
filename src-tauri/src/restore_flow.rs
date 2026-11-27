//! Restore (spec 11.14): open a backup into a session, plan, unlock with the
//! passphrase, execute on the worker with progress. The destination is only
//! read; the session keeps the opened backup, the last plan and the unlocked
//! identity in memory (never on disk, never sent to the UI).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gitignored_backup_core::crypto::{self, BackupIdentity, SecretString};
use gitignored_backup_core::restore::{
    self, Decisions, OpenedBackup, RestoreContext, RestoreKey, RestorePlan, RestoreProgress,
    RestoreReport, Selection,
};
use serde::Serialize;
use uuid::Uuid;

use crate::backend::{Backend, Throttle, lock};
use crate::dto::{RestoreProgressEvent, WorkKind};
use crate::error::{ApiError, ApiResult};
use crate::ui::{emit, events};

pub struct RestoreSession {
    pub setting_id: Option<Uuid>,
    pub opened: Arc<OpenedBackup>,
    pub plan: Option<RestorePlan>,
    pub identity: Option<BackupIdentity>,
    pub extra_secret_patterns: Vec<String>,
    pub default_target: Option<PathBuf>,
}

/// Open sessions (a few at most; the oldest is dropped).
#[derive(Default)]
pub struct RestoreSessions {
    map: BTreeMap<u64, RestoreSession>,
}

impl RestoreSessions {
    const KEEP: usize = 4;

    fn insert(&mut self, id: u64, s: RestoreSession) {
        self.map.insert(id, s);
        while self.map.len() > Self::KEEP {
            let first = *self.map.keys().next().expect("non-empty");
            self.map.remove(&first);
        }
    }
}

/// Result of `restore_open`.
#[derive(Debug, Clone, Serialize)]
pub struct RestoreOpened {
    pub session_id: u64,
    pub setting_id: Option<Uuid>,
    /// The original target folder (the default restore destination).
    pub default_target: Option<PathBuf>,
    /// Whether the setting keeps its passphrase in the keychain and one is
    /// stored.
    pub keychain_passphrase: bool,
    /// `restore::OpenedBackup`: identity, manifest status, warnings and the
    /// flat file list (`files`, each with `versions` / `deleted`).
    pub backup: serde_json::Value,
}

impl Backend {
    /// Opens the backup of a setting, or any project folder chosen by the
    /// user (backups of other PCs too).
    pub fn restore_open(
        &self,
        setting_id: Option<Uuid>,
        project_dir: Option<PathBuf>,
    ) -> ApiResult<RestoreOpened> {
        let setting = match setting_id {
            Some(id) => Some(self.setting(id)?.0),
            None => None,
        };
        let project_dir = match (&setting, project_dir) {
            (Some(s), _) => s.project_dir(),
            (None, Some(p)) => p,
            (None, None) => return Err(ApiError::input("no backup chosen")),
        };
        let pinned = setting
            .as_ref()
            .and_then(|s| s.encryption_recipient.clone());
        let opened = restore::open_backup(&project_dir, pinned.as_deref())
            .map_err(|e| ApiError::failed("open_backup", e))?;
        let backup = serde_json::to_value(&opened).map_err(ApiError::io)?;
        let keychain_passphrase = setting.as_ref().is_some_and(|s| {
            s.passphrase_storage == gitignored_backup_core::config::PassphraseStorage::Keychain
                && self
                    .keychain
                    .as_ref()
                    .is_some_and(|k| matches!(k.load_passphrase(s.id), Ok(Some(_))))
        });
        let id = self.next_id();
        let default_target = setting.as_ref().map(|s| s.target_folder.clone());
        lock(&self.restores).insert(
            id,
            RestoreSession {
                setting_id,
                opened: Arc::new(opened),
                plan: None,
                identity: None,
                extra_secret_patterns: setting
                    .as_ref()
                    .map(|s| s.extra_secret_patterns.clone())
                    .unwrap_or_default(),
                default_target: default_target.clone(),
            },
        );
        Ok(RestoreOpened {
            session_id: id,
            setting_id,
            default_target,
            keychain_passphrase,
            backup,
        })
    }

    fn session<T>(
        &self,
        id: u64,
        f: impl FnOnce(&mut RestoreSession) -> ApiResult<T>,
    ) -> ApiResult<T> {
        let mut s = lock(&self.restores);
        let session = s
            .map
            .get_mut(&id)
            .ok_or_else(|| ApiError::not_found(format!("restore session {id}")))?;
        f(session)
    }

    /// Plans the restore of `selection` (or "everything after git clone"
    /// with `bulk`) into `target` (default: the original target folder).
    /// Only reads.
    pub fn restore_plan(
        &self,
        session_id: u64,
        selection: Selection,
        target: Option<PathBuf>,
        bulk: bool,
    ) -> ApiResult<RestorePlan> {
        let (opened, setting_id, default_target) = self.session(session_id, |s| {
            Ok((
                Arc::clone(&s.opened),
                s.setting_id,
                s.default_target.clone(),
            ))
        })?;
        let target = target
            .or(default_target)
            .ok_or_else(|| ApiError::input("choose a folder to restore into"))?;
        let policy = self.config.read(|c| c.app.restore_conflict)?;
        let hash_key =
            setting_id.and_then(|id| crypto::load_hash_key(&self.config_dir, id).ok().flatten());
        let plan = if bulk {
            restore::plan_bulk_restore(&opened, &target, hash_key.as_ref())
        } else {
            restore::plan_restore(&opened, &selection, &target, policy, hash_key.as_ref())
        }
        .map_err(|e| ApiError::failed("restore_plan", e))?;
        self.session(session_id, |s| {
            s.plan = Some(plan.clone());
            Ok(())
        })?;
        Ok(plan)
    }

    /// Unlocks the backup's identity once (about 1.6 s), with the given
    /// passphrase or, when `None`, the one stored in the keychain. Read-only:
    /// nothing at the destination is repaired by a restore.
    pub fn restore_unlock(
        &self,
        session_id: u64,
        passphrase: Option<SecretString>,
    ) -> ApiResult<()> {
        let (opened, setting_id) =
            self.session(session_id, |s| Ok((Arc::clone(&s.opened), s.setting_id)))?;
        let passphrase = match passphrase {
            Some(p) => p,
            None => {
                let id = setting_id.ok_or_else(|| ApiError::input("enter the passphrase"))?;
                self.keychain
                    .as_ref()
                    .ok_or_else(|| ApiError::failed("keychain", "no OS keychain"))?
                    .load_passphrase(id)
                    .map_err(|e| ApiError::failed("keychain", e))?
                    .ok_or_else(|| ApiError::failed("keychain", "no passphrase is stored"))?
            }
        };
        let identity = crypto::unlock_identity_read_only(
            &opened.meta_dir,
            opened.pinned_recipient.as_deref(),
            &passphrase,
        )
        .map_err(|e| match e {
            crypto::IdentityError::WrongPassphrase => ApiError::failed("wrong_passphrase", e),
            e => ApiError::failed("identity", e),
        })?;
        self.session(session_id, |s| {
            s.identity = Some(identity);
            Ok(())
        })
    }

    pub fn restore_close(&self, session_id: u64) {
        lock(&self.restores).map.remove(&session_id);
    }

    /// Executes the session's last plan with the user's conflict answers
    /// (on the worker; the cancel button stops it).
    pub fn restore_execute(
        &self,
        session_id: u64,
        decisions: &Decisions,
    ) -> ApiResult<RestoreReport> {
        let (opened, plan, identity, patterns, setting_id) = self.session(session_id, |s| {
            let plan = s
                .plan
                .clone()
                .ok_or_else(|| ApiError::input("plan the restore first"))?;
            Ok((
                Arc::clone(&s.opened),
                plan,
                s.identity.clone(),
                s.extra_secret_patterns.clone(),
                s.setting_id,
            ))
        })?;
        let setting = setting_id.and_then(|id| self.setting(id).ok().map(|(s, _)| s));
        self.set_current(WorkKind::Restore, setting.as_ref(), None);
        let ui = Arc::clone(&self.ui);
        let mut throttle = Throttle::new(std::time::Duration::from_millis(100));
        let mut progress = move |p: RestoreProgress<'_>| {
            if throttle.ready(p.items_done + 1 >= p.items_total && p.bytes_done >= p.bytes_total) {
                emit(
                    &*ui,
                    events::RESTORE_PROGRESS,
                    &RestoreProgressEvent {
                        session_id,
                        path: p.path.to_string(),
                        bytes_done: p.bytes_done,
                        bytes_total: p.bytes_total,
                        items_done: p.items_done,
                        items_total: p.items_total,
                    },
                );
            }
        };
        let mut ctx = RestoreContext::new();
        ctx.key = identity.map(|i| RestoreKey::Identity(Box::new(i)));
        ctx.cancel = Arc::clone(&self.cancel);
        ctx.progress = Some(&mut progress);
        ctx.now = self.local_now();
        ctx.extra_secret_patterns = patterns;
        let report = restore::execute_restore(&opened, &plan, decisions, &mut ctx);
        drop(ctx);
        self.clear_current();
        Ok(report)
    }
}
