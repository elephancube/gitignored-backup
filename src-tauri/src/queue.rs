//! The worker's queue and its order (pure, tested without threads).
//!
//! Runs never overlap (spec ch.5): one worker thread takes one piece of work
//! at a time, in this order:
//!
//! 1. manual jobs (run this / run all / take over / new backup / cleanup /
//!    restore / passphrase change), first in first out;
//! 2. the next scheduled run (`scheduler::due_runs`, recomputed after every
//!    run);
//! 3. watch-triggered runs (`WatchManager::poll`), one setting at a time.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;

use gitignored_backup_core::config::BackupSetting;
use gitignored_backup_core::crypto::SecretString;
use gitignored_backup_core::dest::BackupIdentity;
use gitignored_backup_core::restore::{Decisions, RestoreReport};
use gitignored_backup_core::runner::RunOutcome;
use gitignored_backup_core::scheduler::DueRun;
use uuid::Uuid;

use crate::error::ApiResult;

/// Where a job sends its result (the command waiting for it).
pub type Reply<T> = Sender<ApiResult<T>>;

/// A manual job.
pub enum Job {
    /// "Run this one only".
    Run { setting_id: Uuid },
    /// "Run all": the enabled settings in list order; a cancel stops it.
    RunAll,
    TakeOver {
        setting_id: Uuid,
        reply: Reply<BackupIdentity>,
    },
    StartNewBackup {
        setting_id: Uuid,
        new_project_name: Option<String>,
        reply: Reply<BackupSetting>,
    },
    CleanUp {
        setting_id: Uuid,
        reply: Reply<RunOutcome>,
    },
    /// "Forget this repository" (11.6): `true` when it was in the list.
    ForgetRepository {
        setting_id: Uuid,
        repo_path: String,
        reply: Reply<bool>,
    },
    Restore {
        session_id: u64,
        decisions: Decisions,
        reply: Reply<RestoreReport>,
    },
    ChangePassphrase {
        setting_id: Uuid,
        old: SecretString,
        new: SecretString,
        reply: Reply<()>,
    },
}

impl Job {
    /// Same job already queued: a second "Run now" for the same setting (or a
    /// second "Run all") is dropped. Jobs with a reply are never merged.
    fn same_as(&self, other: &Job) -> bool {
        match (self, other) {
            (Job::Run { setting_id: a }, Job::Run { setting_id: b }) => a == b,
            (Job::RunAll, Job::RunAll) => true,
            _ => false,
        }
    }
}

/// Manual jobs and pending watch-triggered settings.
#[derive(Default)]
pub struct JobQueue {
    jobs: VecDeque<Job>,
    watch: VecDeque<Uuid>,
}

impl JobQueue {
    /// Queues `job`; `false` when the same job is already waiting.
    pub fn push(&mut self, job: Job) -> bool {
        if self.jobs.iter().any(|j| j.same_as(&job)) {
            return false;
        }
        self.jobs.push_back(job);
        true
    }

    pub fn has_jobs(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// Queues a watch-due setting (once).
    pub fn push_watch(&mut self, id: Uuid) {
        if !self.watch.contains(&id) {
            self.watch.push_back(id);
        }
    }

    /// Removes and returns every queued job (shutdown: their callers are
    /// answered).
    pub fn drain(&mut self) -> Vec<Job> {
        self.watch.clear();
        self.jobs.drain(..).collect()
    }
}

/// The next piece of work.
pub enum Work {
    Job(Job),
    Scheduled(DueRun),
    Watch(Uuid),
}

/// Picks the next piece of work in the order of the module docs.
/// `scheduled` is asked only when no manual job waits; `poll_watch` only when
/// neither a job nor a scheduled run is there and no watch run is pending.
pub fn next_work(
    queue: &mut JobQueue,
    scheduled: impl FnOnce() -> Option<DueRun>,
    poll_watch: impl FnOnce() -> Vec<Uuid>,
) -> Option<Work> {
    if let Some(job) = queue.jobs.pop_front() {
        return Some(Work::Job(job));
    }
    if let Some(due) = scheduled() {
        return Some(Work::Scheduled(due));
    }
    if queue.watch.is_empty() {
        for id in poll_watch() {
            queue.push_watch(id);
        }
    }
    queue.watch.pop_front().map(Work::Watch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitignored_backup_core::planner::Trigger;
    use time::OffsetDateTime;

    fn due(id: Uuid) -> DueRun {
        DueRun {
            setting_id: id,
            trigger: Trigger::Schedule,
            scheduled_for: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn describe(w: Option<Work>) -> String {
        match w {
            None => "none".into(),
            Some(Work::Job(Job::Run { setting_id })) => format!("run {setting_id}"),
            Some(Work::Job(Job::RunAll)) => "run all".into(),
            Some(Work::Job(_)) => "other job".into(),
            Some(Work::Scheduled(d)) => format!("scheduled {}", d.setting_id),
            Some(Work::Watch(id)) => format!("watch {id}"),
        }
    }

    #[test]
    fn manual_jobs_first_then_scheduled_then_watch() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut q = JobQueue::default();
        assert!(q.push(Job::Run { setting_id: a }));
        assert!(q.push(Job::RunAll));
        // A manual job wins even when something is scheduled; the scheduler
        // and the watcher are not even asked.
        let w = next_work(
            &mut q,
            || panic!("scheduler asked while a job waits"),
            || panic!("watcher asked while a job waits"),
        );
        assert_eq!(describe(w), format!("run {a}"));
        let w = next_work(&mut q, || Some(due(b)), Vec::new);
        assert_eq!(describe(w), "run all");
        // No job: the scheduled run comes before watch runs.
        let w = next_work(&mut q, || Some(due(b)), || panic!("watcher asked"));
        assert_eq!(describe(w), format!("scheduled {b}"));
        // Nothing scheduled: watch runs, one at a time, polled once.
        let mut polls = 0;
        let w = next_work(
            &mut q,
            || None,
            || {
                polls += 1;
                vec![c, a, c]
            },
        );
        assert_eq!(describe(w), format!("watch {c}"));
        let w = next_work(&mut q, || None, || panic!("polled again while pending"));
        assert_eq!(describe(w), format!("watch {a}"));
        assert_eq!(polls, 1);
        assert_eq!(describe(next_work(&mut q, || None, Vec::new)), "none");
    }

    #[test]
    fn a_new_manual_job_overtakes_pending_watch_runs() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut q = JobQueue::default();
        q.push_watch(a);
        q.push_watch(b);
        assert_eq!(
            describe(next_work(&mut q, || None, Vec::new)),
            format!("watch {a}")
        );
        q.push(Job::RunAll);
        assert_eq!(describe(next_work(&mut q, || None, Vec::new)), "run all");
        assert_eq!(
            describe(next_work(&mut q, || None, Vec::new)),
            format!("watch {b}")
        );
    }

    #[test]
    fn duplicate_manual_runs_are_merged() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut q = JobQueue::default();
        assert!(q.push(Job::Run { setting_id: a }));
        assert!(!q.push(Job::Run { setting_id: a }));
        assert!(q.push(Job::Run { setting_id: b }));
        assert!(q.push(Job::RunAll));
        assert!(!q.push(Job::RunAll));
        assert_eq!(q.len(), 3);
        let (tx, _rx) = std::sync::mpsc::channel();
        // Jobs with a reply are never merged.
        assert!(q.push(Job::CleanUp {
            setting_id: a,
            reply: tx.clone()
        }));
        assert!(q.push(Job::CleanUp {
            setting_id: a,
            reply: tx
        }));
        assert_eq!(q.len(), 5);
        assert_eq!(q.drain().len(), 5);
        assert!(!q.has_jobs());
    }
}
