//! The confirmation bridge (spec 11.20): the runner's [`ConfirmHook`] is
//! called on the worker thread and blocks; the bridge sends the request to
//! the UI as an event, keeps it (so a window opened later can fetch it with
//! `pending_confirmation`) and waits for `answer_confirmation`.
//!
//! The hook always answers: the window closing, the app quitting, the cancel
//! button, or the timeout answer `Cancel`. A huge review plan is sent as a
//! summary plus the first page of each list; the rest is fetched with
//! `confirmation_page`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gitignored_backup_core::cloud::{self, CloudService};
use gitignored_backup_core::config::BackupSetting;
use gitignored_backup_core::crypto::{MIN_PASSPHRASE_CHARS, SecretString};
use gitignored_backup_core::dest::BackupIdentity;
use gitignored_backup_core::planner::{DeletionHold, RepoHold};
use gitignored_backup_core::runner::{ConfirmHook, ConfirmRequest, Decision, ReviewReason};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::dto::{FIRST_PAGE, ListKind, Page, PagedLists, Passphrase, PlanSummaryDto};
use crate::error::{ApiError, ApiResult};
use crate::ui::{Ui, emit, events};

/// How long a prompt waits before it answers `Cancel` by itself. While it is
/// open the destination lock is held but not refreshed (11.20); another PC
/// may take a lock older than 10 minutes over, which only makes this run fail
/// safely, so the limit is about not keeping a forgotten prompt forever.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// A request, as sent to the UI (a message, built once per prompt: the size
/// difference between variants does not matter).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfirmRequestDto {
    /// First run: create the backup at `project_dir`?
    CreateBackup {
        setting_id: Uuid,
        setting_name: String,
        project_dir: String,
    },
    /// Preview of a manual run (first run, threshold, new secrets, sync
    /// deletions). `actions` / `items`: first pages.
    ReviewPlan {
        setting_id: Uuid,
        setting_name: String,
        reasons: Vec<ReviewReason>,
        summary: PlanSummaryDto,
        /// The destination is inside a cloud sync folder (11.16).
        destination_cloud: Option<CloudService>,
        actions: Page,
        items: Page,
    },
    /// "Take over on this PC".
    TakeOver {
        setting_id: Uuid,
        setting_name: String,
        identity: BackupIdentity,
    },
    /// "Start as a new backup".
    StartNewBackup {
        setting_id: Uuid,
        setting_name: String,
        project_name: String,
        in_place: bool,
    },
    /// Encryption is on but not set up: answer `set_up_with`.
    SetUpEncryption {
        setting_id: Uuid,
        setting_name: String,
        project_dir: String,
        min_passphrase_chars: usize,
    },
    /// "Clean up files no longer in scope": move these to `deleted/`?
    OrphanCleanup {
        setting_id: Uuid,
        setting_name: String,
        holds: Vec<DeletionHold>,
        /// Repositories whose orphans are not listed (11.6).
        held_repos: Vec<RepoHold>,
        protected: usize,
        actions: Page,
        items: Page,
    },
}

/// Event payload of `confirm-request`.
#[derive(Debug, Clone, Serialize)]
pub struct ConfirmEvent {
    pub id: u64,
    pub request: ConfirmRequestDto,
}

/// The user's answer, as received from the UI.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfirmAnswer {
    Confirm,
    Cancel,
    SetUpWith { passphrase: Passphrase },
}

impl ConfirmAnswer {
    fn into_decision(self) -> Decision {
        match self {
            ConfirmAnswer::Confirm => Decision::Confirm,
            ConfirmAnswer::Cancel => Decision::Cancel,
            ConfirmAnswer::SetUpWith { passphrase } => Decision::SetUpWith(passphrase.0),
        }
    }
}

struct Pending {
    id: u64,
    /// The prompt wants a passphrase (`set_up_with`), not `confirm`.
    wants_passphrase: bool,
    request: ConfirmRequestDto,
    lists: Arc<PagedLists>,
    answer: Option<Decision>,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    pending: Option<Pending>,
    shutdown: bool,
}

#[derive(Default)]
pub struct ConfirmBridge {
    inner: Mutex<Inner>,
    cv: Condvar,
}

fn lock(m: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ConfirmBridge {
    /// Shows `request` and blocks until it is answered. Answers `Cancel` when
    /// the bridge is shut down, `cancel` is set, the window is closed
    /// ([`cancel_pending`](Self::cancel_pending)) or `timeout` passes.
    pub fn ask(
        &self,
        ui: &dyn Ui,
        request: ConfirmRequestDto,
        lists: PagedLists,
        cancel: &AtomicBool,
        timeout: Duration,
        on_change: &dyn Fn(),
    ) -> Decision {
        let id = {
            let mut g = lock(&self.inner);
            if g.shutdown || cancel.load(Ordering::SeqCst) {
                return Decision::Cancel;
            }
            g.next_id += 1;
            let id = g.next_id;
            g.pending = Some(Pending {
                id,
                wants_passphrase: matches!(request, ConfirmRequestDto::SetUpEncryption { .. }),
                request: request.clone(),
                lists: Arc::new(lists),
                answer: None,
            });
            id
        };
        // Prompts come from manual runs only: bring the window up.
        if !ui.has_window() {
            ui.show_window();
        }
        emit(ui, events::CONFIRM_REQUEST, &ConfirmEvent { id, request });
        on_change();

        let deadline = Instant::now() + timeout;
        let mut g = lock(&self.inner);
        let answer = loop {
            match g.pending.as_mut() {
                Some(p) if p.id == id => {
                    if let Some(a) = p.answer.take() {
                        break a;
                    }
                }
                // Withdrawn.
                _ => break Decision::Cancel,
            }
            let now = Instant::now();
            if g.shutdown || cancel.load(Ordering::SeqCst) || now >= deadline {
                break Decision::Cancel;
            }
            let wait = (deadline - now).min(Duration::from_millis(200));
            g = self
                .cv
                .wait_timeout(g, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        if g.pending.as_ref().is_some_and(|p| p.id == id) {
            g.pending = None;
        }
        drop(g);
        emit(ui, events::CONFIRM_CLOSED, &serde_json::json!({ "id": id }));
        on_change();
        answer
    }

    /// The UI's answer to prompt `id`. `set_up_with` answers only the
    /// encryption setup prompt (and its passphrase must pass the strength
    /// rule), `confirm` only the others; `cancel` answers any. A refused
    /// answer leaves the prompt open.
    pub fn answer(&self, id: u64, answer: ConfirmAnswer) -> ApiResult<()> {
        if let ConfirmAnswer::SetUpWith { passphrase } = &answer {
            gitignored_backup_core::crypto::check_passphrase_strength(&passphrase.0)
                .map_err(|e| ApiError::failed("weak_passphrase", e))?;
        }
        let mut g = lock(&self.inner);
        match g.pending.as_mut() {
            Some(p) if p.id == id && p.answer.is_none() => {
                match (&answer, p.wants_passphrase) {
                    (ConfirmAnswer::Confirm, true) => {
                        return Err(ApiError::input(
                            "this prompt needs a passphrase (set_up_with)",
                        ));
                    }
                    (ConfirmAnswer::SetUpWith { .. }, false) => {
                        return Err(ApiError::input("this prompt takes confirm or cancel"));
                    }
                    _ => {}
                }
                p.answer = Some(answer.into_decision());
                self.cv.notify_all();
                Ok(())
            }
            _ => Err(ApiError::not_found(format!("confirmation {id}"))),
        }
    }

    /// The window was closed: the open prompt (if any) answers `Cancel`.
    pub fn cancel_pending(&self) {
        let mut g = lock(&self.inner);
        if let Some(p) = g.pending.as_mut()
            && p.answer.is_none()
        {
            p.answer = Some(Decision::Cancel);
        }
        self.cv.notify_all();
    }

    /// The app is quitting: every prompt, now and later, answers `Cancel`.
    pub fn shutdown(&self) {
        lock(&self.inner).shutdown = true;
        self.cancel_pending();
    }

    /// The open prompt, for a window that opened after it was sent.
    pub fn pending(&self) -> Option<ConfirmEvent> {
        lock(&self.inner).pending.as_ref().map(|p| ConfirmEvent {
            id: p.id,
            request: p.request.clone(),
        })
    }

    pub fn pending_id(&self) -> Option<u64> {
        lock(&self.inner).pending.as_ref().map(|p| p.id)
    }

    /// A page of the open prompt's lists.
    pub fn page(&self, id: u64, list: ListKind, offset: usize, limit: usize) -> ApiResult<Page> {
        let lists = match lock(&self.inner).pending.as_ref() {
            Some(p) if p.id == id => Arc::clone(&p.lists),
            _ => return Err(ApiError::not_found(format!("confirmation {id}"))),
        };
        Ok(lists.page(list, offset, limit))
    }
}

/// Builds the UI form of a runner request (and the lists to page through).
pub fn to_dto(request: &ConfirmRequest<'_>) -> (ConfirmRequestDto, PagedLists) {
    let ids = |s: &BackupSetting| (s.id, s.name.clone());
    match request {
        ConfirmRequest::CreateBackup {
            setting,
            project_dir,
        } => {
            let (setting_id, setting_name) = ids(setting);
            (
                ConfirmRequestDto::CreateBackup {
                    setting_id,
                    setting_name,
                    project_dir: project_dir.display().to_string(),
                },
                PagedLists::default(),
            )
        }
        ConfirmRequest::ReviewPlan {
            setting,
            plan,
            reasons,
        } => {
            let (setting_id, setting_name) = ids(setting);
            let lists = PagedLists::of_plan(plan);
            (
                ConfirmRequestDto::ReviewPlan {
                    setting_id,
                    setting_name,
                    reasons: reasons.to_vec(),
                    summary: PlanSummaryDto::of(plan),
                    destination_cloud: cloud::detect(&setting.dest_root),
                    actions: lists.page(ListKind::Actions, 0, FIRST_PAGE),
                    items: lists.page(ListKind::Items, 0, FIRST_PAGE),
                },
                lists,
            )
        }
        ConfirmRequest::TakeOver { setting, identity } => {
            let (setting_id, setting_name) = ids(setting);
            (
                ConfirmRequestDto::TakeOver {
                    setting_id,
                    setting_name,
                    identity: (*identity).clone(),
                },
                PagedLists::default(),
            )
        }
        ConfirmRequest::StartNewBackup {
            setting,
            project_name,
            in_place,
        } => {
            let (setting_id, setting_name) = ids(setting);
            (
                ConfirmRequestDto::StartNewBackup {
                    setting_id,
                    setting_name,
                    project_name: project_name.to_string(),
                    in_place: *in_place,
                },
                PagedLists::default(),
            )
        }
        ConfirmRequest::SetUpEncryption {
            setting,
            project_dir,
        } => {
            let (setting_id, setting_name) = ids(setting);
            (
                ConfirmRequestDto::SetUpEncryption {
                    setting_id,
                    setting_name,
                    project_dir: project_dir.display().to_string(),
                    min_passphrase_chars: MIN_PASSPHRASE_CHARS,
                },
                PagedLists::default(),
            )
        }
        ConfirmRequest::OrphanCleanup { setting, cleanup } => {
            let (setting_id, setting_name) = ids(setting);
            let lists = PagedLists {
                actions: cleanup.actions.clone(),
                items: cleanup.items.clone(),
                ..PagedLists::default()
            };
            (
                ConfirmRequestDto::OrphanCleanup {
                    setting_id,
                    setting_name,
                    holds: cleanup.holds.clone(),
                    held_repos: cleanup.held_repos.clone(),
                    protected: cleanup.protected.len(),
                    actions: lists.page(ListKind::Actions, 0, FIRST_PAGE),
                    items: lists.page(ListKind::Items, 0, FIRST_PAGE),
                },
                lists,
            )
        }
    }
}

/// The [`ConfirmHook`] of a run: forwards every request to the bridge.
/// Remembers the passphrase of an encryption setup so that the app can store
/// it in the keychain once the run reports the new recipient.
pub struct BridgeHook<'a> {
    pub bridge: &'a ConfirmBridge,
    pub ui: &'a dyn Ui,
    pub cancel: Arc<AtomicBool>,
    pub timeout: Duration,
    pub setup_passphrase: Arc<Mutex<Option<SecretString>>>,
    /// Called when a prompt opens or closes (the status shows it).
    pub on_change: Box<dyn Fn() + 'a>,
}

impl ConfirmHook for BridgeHook<'_> {
    fn confirm(&mut self, request: ConfirmRequest<'_>) -> Decision {
        let (dto, lists) = to_dto(&request);
        let decision = self.bridge.ask(
            self.ui,
            dto,
            lists,
            &self.cancel,
            self.timeout,
            &*self.on_change,
        );
        if let Decision::SetUpWith(p) = &decision {
            *self
                .setup_passphrase
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(p.clone());
        }
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::TestUi;
    use std::thread;

    fn request() -> ConfirmRequestDto {
        ConfirmRequestDto::StartNewBackup {
            setting_id: Uuid::nil(),
            setting_name: "app".into(),
            project_name: "app-2".into(),
            in_place: false,
        }
    }

    fn wait_for_pending(bridge: &ConfirmBridge) -> u64 {
        for _ in 0..500 {
            if let Some(id) = bridge.pending_id() {
                return id;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("no prompt appeared");
    }

    #[test]
    fn answer_is_delivered_and_the_window_is_opened() {
        let bridge = Arc::new(ConfirmBridge::default());
        let ui = Arc::new(TestUi::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let (b, u, c) = (bridge.clone(), ui.clone(), cancel.clone());
        let t = thread::spawn(move || {
            b.ask(
                &*u,
                request(),
                PagedLists::default(),
                &c,
                Duration::from_secs(30),
                &|| {},
            )
        });
        let id = wait_for_pending(&bridge);
        assert!(bridge.pending().is_some());
        // A wrong id is refused and changes nothing.
        assert!(bridge.answer(id + 1, ConfirmAnswer::Confirm).is_err());
        bridge.answer(id, ConfirmAnswer::Confirm).unwrap();
        assert!(matches!(t.join().unwrap(), Decision::Confirm));
        assert!(bridge.pending().is_none());
        assert_eq!(ui.shown.load(Ordering::SeqCst), 1);
        assert_eq!(ui.events_named(events::CONFIRM_REQUEST).len(), 1);
        assert_eq!(ui.events_named(events::CONFIRM_CLOSED).len(), 1);
        // Answering again: the prompt is gone.
        assert!(bridge.answer(id, ConfirmAnswer::Cancel).is_err());
    }

    #[test]
    fn closing_the_window_answers_cancel() {
        let bridge = Arc::new(ConfirmBridge::default());
        let ui = Arc::new(TestUi::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let (b, u, c) = (bridge.clone(), ui.clone(), cancel.clone());
        let t = thread::spawn(move || {
            b.ask(
                &*u,
                request(),
                PagedLists::default(),
                &c,
                Duration::from_secs(30),
                &|| {},
            )
        });
        wait_for_pending(&bridge);
        bridge.cancel_pending();
        assert!(matches!(t.join().unwrap(), Decision::Cancel));
        assert!(bridge.pending().is_none());
    }

    #[test]
    fn timeout_cancel_flag_and_shutdown_answer_cancel() {
        let bridge = ConfirmBridge::default();
        let ui = TestUi::default();
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let d = bridge.ask(
            &ui,
            request(),
            PagedLists::default(),
            &cancel,
            Duration::from_millis(50),
            &|| {},
        );
        assert!(matches!(d, Decision::Cancel));
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(bridge.pending().is_none());

        // The cancel button (run cancel flag) answers an open prompt.
        let bridge = Arc::new(ConfirmBridge::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let (b, c) = (bridge.clone(), cancel.clone());
        let t = thread::spawn(move || {
            let ui = TestUi::default();
            b.ask(
                &ui,
                request(),
                PagedLists::default(),
                &c,
                Duration::from_secs(30),
                &|| {},
            )
        });
        wait_for_pending(&bridge);
        cancel.store(true, Ordering::SeqCst);
        assert!(matches!(t.join().unwrap(), Decision::Cancel));

        // After shutdown nothing is even shown.
        let bridge = ConfirmBridge::default();
        bridge.shutdown();
        let ui = TestUi::default();
        let d = bridge.ask(
            &ui,
            request(),
            PagedLists::default(),
            &AtomicBool::new(false),
            Duration::from_secs(30),
            &|| {},
        );
        assert!(matches!(d, Decision::Cancel));
        assert!(ui.events_named(events::CONFIRM_REQUEST).is_empty());
    }

    fn setup_request() -> ConfirmRequestDto {
        ConfirmRequestDto::SetUpEncryption {
            setting_id: Uuid::nil(),
            setting_name: "app".into(),
            project_dir: "dest/app".into(),
            min_passphrase_chars: MIN_PASSPHRASE_CHARS,
        }
    }

    #[test]
    fn answers_of_the_wrong_kind_keep_the_prompt_open() {
        let bridge = Arc::new(ConfirmBridge::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let (b, c) = (bridge.clone(), cancel.clone());
        let t = thread::spawn(move || {
            let ui = TestUi::default();
            b.ask(
                &ui,
                request(),
                PagedLists::default(),
                &c,
                Duration::from_secs(30),
                &|| {},
            )
        });
        let id = wait_for_pending(&bridge);
        let setup: ConfirmAnswer =
            serde_json::from_str(r#"{"kind":"set_up_with","passphrase":"correct horse battery"}"#)
                .unwrap();
        assert!(matches!(
            bridge.answer(id, setup),
            Err(ApiError::InvalidInput { .. })
        ));
        assert_eq!(bridge.pending_id(), Some(id));
        bridge.answer(id, ConfirmAnswer::Confirm).unwrap();
        assert!(matches!(t.join().unwrap(), Decision::Confirm));

        // The setup prompt refuses a plain confirm, takes cancel.
        let (b, c) = (bridge.clone(), cancel.clone());
        let t = thread::spawn(move || {
            let ui = TestUi::default();
            b.ask(
                &ui,
                setup_request(),
                PagedLists::default(),
                &c,
                Duration::from_secs(30),
                &|| {},
            )
        });
        let id = wait_for_pending(&bridge);
        assert!(matches!(
            bridge.answer(id, ConfirmAnswer::Confirm),
            Err(ApiError::InvalidInput { .. })
        ));
        bridge.answer(id, ConfirmAnswer::Cancel).unwrap();
        assert!(matches!(t.join().unwrap(), Decision::Cancel));
    }

    #[test]
    fn weak_setup_passphrase_keeps_the_prompt_open() {
        let bridge = Arc::new(ConfirmBridge::default());
        let ui = Arc::new(TestUi::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let (b, u, c) = (bridge.clone(), ui.clone(), cancel.clone());
        let t = thread::spawn(move || {
            b.ask(
                &*u,
                setup_request(),
                PagedLists::default(),
                &c,
                Duration::from_secs(30),
                &|| {},
            )
        });
        let id = wait_for_pending(&bridge);
        let weak: ConfirmAnswer =
            serde_json::from_str(r#"{"kind":"set_up_with","passphrase":"short"}"#).unwrap();
        assert!(bridge.answer(id, weak).is_err());
        assert_eq!(bridge.pending_id(), Some(id));
        let ok: ConfirmAnswer =
            serde_json::from_str(r#"{"kind":"set_up_with","passphrase":"correct horse battery"}"#)
                .unwrap();
        bridge.answer(id, ok).unwrap();
        assert!(matches!(t.join().unwrap(), Decision::SetUpWith(_)));
    }

    #[test]
    fn passphrase_debug_is_redacted() {
        let a: ConfirmAnswer =
            serde_json::from_str(r#"{"kind":"set_up_with","passphrase":"dummy-passphrase-123"}"#)
                .unwrap();
        assert!(!format!("{a:?}").contains("dummy-passphrase-123"));
    }
}
