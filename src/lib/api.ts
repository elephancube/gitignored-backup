// Typed wrappers for every IPC command and event of the backend
// (src-tauri/src/commands.rs, src-tauri/src/ui.rs).
//
// The types are written by hand to mirror the Rust serde types (snake_case
// keys everywhere, enums as snake_case strings or `{ kind: ... }` objects).
// Keep them in step when a Rust type changes. Timestamps are RFC 3339 text,
// UUIDs and paths are strings, sizes are numbers of bytes.

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

// ------------------------------------------------------------------ basics

export type Uuid = string;
export type Path = string;
export type Timestamp = string;

/** Every command rejects with one of these. */
export type ApiError =
  | { kind: "config_unavailable"; message: string }
  | { kind: "not_found"; what: string }
  | { kind: "invalid"; issues: Issue[] }
  | { kind: "invalid_input"; message: string }
  | { kind: "io"; message: string }
  | { kind: "busy" }
  | { kind: "cancelled" }
  | { kind: "shutting_down" }
  | { kind: "failed"; code: string; message: string };

/** Short human-readable text of an error. */
export function errorText(e: unknown): string {
  if (typeof e === "object" && e !== null && "kind" in e) {
    const err = e as ApiError;
    switch (err.kind) {
      case "invalid":
        return err.issues.map((i) => i.text).join("; ");
      case "not_found":
        return `not found: ${err.what}`;
      case "busy":
      case "cancelled":
      case "shutting_down":
        return err.kind;
      default:
        return err.message;
    }
  }
  return String(e);
}

function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  return invoke<T>(cmd, args);
}

// --------------------------------------------------------------- settings

export type Language = "auto" | "ja" | "en";
export type NotificationLevel = "all" | "failures_only" | "none";
export type RestoreConflict = "confirm" | "overwrite" | "skip";
export type Mode = "sync" | "overwrite";
export type Compare = "mtime_size" | "hash";
export type DestNewerPolicy = "overwrite" | "warn_skip";
export type EncryptionPolicy = "off" | "secrets_only" | "all";
export type PassphraseStorage = "keychain" | "ask_each_time";
export type Weekday = "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun";
export type Trigger = "manual" | "schedule" | "startup" | "watch";
export type LogStatus = "success" | "partial_failure" | "failed" | "cancelled" | "skipped";

export type Schedule =
  | { type: "manual" }
  | { type: "hourly"; minute: number }
  | { type: "daily"; hour: number; minute: number }
  | { type: "weekly"; weekday: Weekday; hour: number; minute: number }
  | { type: "on_startup" };

export interface PresetToggles {
  javascript: boolean;
  python: boolean;
  rust_java: boolean;
  other: boolean;
}

/** `config::BackupSetting`. */
export interface BackupSetting {
  id: Uuid;
  name: string;
  target_folder: Path;
  dest_root: Path;
  project_name: string;
  /** Set by runs only (the backend ignores it on save). */
  backup_id: Uuid | null;
  enabled: boolean;
  needs_review: boolean;
  /** Set by runs only. */
  first_run_done: boolean;
  mode: Mode;
  compare: Compare;
  mtime_tolerance_secs: number;
  dest_newer: DestNewerPolicy;
  schedule: Schedule;
  presets: PresetToggles;
  custom_excludes: string[];
  max_file_size: number | null;
  exclude_global_ignored: boolean;
  extra_secret_patterns: string[];
  delete_threshold_percent: number;
  delete_min_count: number;
  versions: boolean;
  version_generations: number;
  deleted_retention_days: number | null;
  encryption: EncryptionPolicy;
  passphrase_storage: PassphraseStorage;
  /** Pinned by runs only. */
  encryption_recipient: string | null;
  stale_warning: boolean;
  stale_warning_days: number;
  watch: boolean;
  watch_delay_minutes: number;
}

/** `config::AppSettings`. */
export interface AppSettings {
  auto_start: boolean;
  notification: NotificationLevel;
  log_retention_days: number;
  language: Language;
  restore_conflict: RestoreConflict;
  free_space_check: boolean;
  min_free_bytes: number;
  owner_id: Uuid;
  host_name_override: string | null;
}

export interface AppSettingsView {
  settings: AppSettings;
  /** Whether the login item is registered with the OS (null: unknown). */
  autostart_os_enabled: boolean | null;
  resolved_language: "en" | "ja";
  host_name: string;
}

/** Fields to change; absent ones stay. `host_name_override: ""` clears it. */
export interface AppSettingsPatch {
  auto_start?: boolean;
  notification?: NotificationLevel;
  log_retention_days?: number;
  language?: Language;
  restore_conflict?: RestoreConflict;
  free_space_check?: boolean;
  min_free_bytes?: number;
  host_name_override?: string;
}

/** A validation issue (`config::ConfigIssue` + severity + English text). */
export interface Issue {
  severity: "error" | "warning";
  text: string;
  setting_id: Uuid | null;
  /** `config::IssueKind` in snake_case, e.g. `dest_inside_target`. */
  kind: string;
  [extra: string]: unknown;
}

export interface SaveResult {
  saved: boolean;
  setting: BackupSetting;
  issues: Issue[];
}

export interface LastResult {
  status: LogStatus;
  reason: string | null;
  at: Timestamp;
}

export interface SettingSummary {
  setting: BackupSetting;
  next_run: Timestamp | null;
  last_result: LastResult | null;
  watching: boolean;
  watch_error: string | null;
  running: boolean;
}

export interface ImportReview {
  setting_id: Uuid;
  reasons: (string | { invalid: Record<string, unknown>[] })[];
}

export interface ImportResult {
  added: BackupSetting[];
  reviews: ImportReview[];
}

export interface AppInfo {
  version: string;
  config_dir: Path;
  platform: string;
  warnings: string[];
  config_error: string | null;
  can_reset_config: boolean;
  /** The OS UI language (what `auto` resolves to). */
  os_language: "en" | "ja";
}

export type CloudService = "google_drive" | "dropbox" | "one_drive" | "i_cloud_drive" | "other";

export type FolderPurpose = "target" | "destination" | "restore_target" | "backup";

// ------------------------------------------------------------ plan & lists

/** `deletions`: only the actions that move files to deleted/. */
export type ListKind = "actions" | "items" | "entries" | "skipped" | "deletions";

/** `planner::Action` (what the copier would do). */
export interface PlanAction {
  op: { kind: string; [k: string]: unknown };
  path: string;
  stored_name: string;
  size: number;
  encrypted: boolean;
  is_secret: boolean;
  reason: string;
  [k: string]: unknown;
}

/** `planner::PlanItem` (skip / warn / error note). */
export interface PlanItem {
  path: string;
  level: "skip" | "warn" | "error";
  issue: { kind: string; [k: string]: unknown };
  /** A scanned file that looks like a secret (absent when false). */
  is_secret?: boolean;
}

/** A page of a list; `rows` depends on `list`. */
export interface Page<T = unknown> {
  list: ListKind;
  offset: number;
  total: number;
  rows: T[];
}

export interface PlanCounts {
  add: number;
  update: number;
  refresh: number;
  create_dir: number;
  retire: number;
  delete: number;
  forget: number;
  unchanged: number;
  skip: number;
  warn: number;
  error: number;
}

/** Why one repository's deletions are held (spec 11.6). */
export type RepoHoldReason =
  | { kind: "missing" }
  | { kind: "unreadable"; message: string }
  | { kind: "no_ignored_files" }
  | { kind: "no_gitignore" }
  | { kind: "scan_warnings"; count: number };

/** A repository whose files are kept instead of moved aside. */
export interface RepoHold {
  /** Path below the target folder; "" is the target folder itself. */
  path: string;
  reasons: RepoHoldReason[];
  held: number;
}

/** One repository found in the target folder (spec 11.2). */
export interface PreviewRepo {
  /** Path below the target folder; "" is the target folder itself. */
  path: string;
  git_file: boolean;
  /** A nested repository that the repository holding it ignores. */
  ignored: boolean;
  file_count: number;
  total_size: number;
  secret_count: number;
  gitignore_found: boolean;
  warning_count: number;
  error: string | null;
}

export interface PlanSummary {
  first_run: boolean;
  mode: Mode;
  counts: PlanCounts;
  bytes_to_write: number;
  deletion: {
    holds: { kind: string }[];
    count: number;
    manifest_count: number;
    threshold_percent: number;
    min_count: number;
    exceeds_threshold: boolean;
    protected: string[];
    /** Repositories whose deletions are held (absent in older payloads). */
    held_repos?: RepoHold[];
  };
  verdict: { verdict: "proceed" | "needs_confirmation" | "abort"; reason?: { kind: string } };
  notes: { kind: string }[];
  new_secrets: string[];
  action_count: number;
  item_count: number;
}

export interface Preview {
  preview_id: number;
  setting_id: Uuid;
  scan: {
    file_count: number;
    empty_dir_count: number;
    total_size: number;
    secret_count: number;
    skipped_count: number;
    nested_repo_count: number;
  };
  gitignore_found: boolean;
  gitignore_count: number;
  global_excludes_file: Path | null;
  warnings: { path: string | null; message: string }[];
  /** Every repository found in the target folder, in path order. */
  repos: PreviewRepo[];
  /** The target is not a repository but lies inside this one (spec 11.2). */
  enclosing_repository: Path | null;
  secrets: string[];
  destination: { state: string; message: string | null; suggested_name: string | null };
  /** The destination is inside a cloud sync folder (11.16). */
  destination_cloud: CloudService | null;
  plan: PlanSummary | null;
  /** e.g. `case_sensitivity_assumed`, `manifest_missing`, `no_plan_destination`. */
  notes: string[];
  entries: Page;
  skipped: Page;
  actions: Page<PlanAction>;
  items: Page<PlanItem>;
}

/** `scanner::ScanEntry` (rows of the `entries` list). */
export interface ScanEntry {
  path: string;
  source_path: Path;
  kind: "file" | "empty_dir";
  size: number;
  mtime_ns: number;
  is_secret: boolean;
}

/** `scanner::SkipReason`. */
export type SkipReason =
  | { kind: "link" }
  | { kind: "preset"; category: "java_script" | "python" | "rust_java" | "other"; pattern: string }
  | { kind: "custom_pattern"; pattern: string }
  | { kind: "too_large"; size: number; limit: number }
  | { kind: "reserved_name" }
  | { kind: "unreadable"; message: string }
  | { kind: "invalid_name" }
  | { kind: "name_collision" };

/** `scanner::SkippedEntry` (rows of the `skipped` list). */
export interface SkippedEntry {
  path: string;
  is_dir: boolean;
  reason: SkipReason;
}

// --------------------------------------------------------- runs & status

export type WorkKind =
  | "backup"
  | "cleanup"
  | "take_over"
  | "new_backup"
  | "restore"
  | "change_passphrase"
  | "forget_repository";

export interface CurrentWork {
  kind: WorkKind;
  setting_id: Uuid | null;
  setting_name: string;
  trigger: Trigger | null;
  started_at: Timestamp;
}

export type Pause = { kind: "until"; until: Timestamp } | { kind: "until_resumed" };
export type PauseKind = "one_hour" | "rest_of_today" | "until_resumed";

export interface Status {
  paused: boolean;
  pause: Pause | null;
  not_before: Timestamp | null;
  current: CurrentWork | null;
  queued: number;
  watching: Uuid[];
  watch_errors: { setting_id: Uuid; message: string }[];
  pending_confirmation: number | null;
  language: "en" | "ja";
  /** Load problems and runtime warnings (a config load error first). */
  warnings: string[];
}

export interface RunCounts {
  added: number;
  updated: number;
  refreshed: number;
  dirs_created: number;
  moved_to_versions: number;
  moved_to_deleted: number;
  forgotten: number;
  skipped: number;
  failed: number;
  not_run: number;
  plan_errors: number;
  errors: number;
}

/** `runner::RunOutcome`. */
export interface RunOutcome {
  setting_id: Uuid;
  setting_name: string;
  run_id: string;
  trigger: Trigger;
  status: LogStatus;
  /** `runner::OutcomeReason`, e.g. `{ kind: "destination_unreachable" }`. */
  reason: { kind: string; [k: string]: unknown } | null;
  detail: string | null;
  started_at: Timestamp;
  ended_at: Timestamp;
  plan: Record<string, unknown> | null;
  report: {
    status: LogStatus;
    counts: RunCounts;
    bytes_written: number;
    cancelled: boolean;
    [k: string]: unknown;
  } | null;
  attention: {
    new_secrets: string[];
    destination_unreachable: boolean;
    stopped_by_deletion_threshold: boolean;
    insufficient_space: boolean;
    manifest_rebuilt: boolean;
    destination_changed: boolean;
    suggested_name: string | null;
    other_owner: BackupIdentity | null;
    lock_holder: string | null;
  };
  setting_update: Record<string, unknown>;
  local_log: Path | null;
  dest_log: Path | null;
  log_errors: string[];
}

export interface RunStartedEvent {
  kind: WorkKind;
  setting_id: Uuid;
  setting_name: string;
  trigger: Trigger;
}

export interface RunProgressEvent {
  setting_id: Uuid;
  path: string;
  op: string;
  bytes_done: number;
  bytes_total: number;
  actions_done: number;
  actions_total: number;
}

export interface RunFinishedEvent {
  kind: WorkKind;
  outcome: RunOutcome;
  notified: boolean;
}

/** `dest::BackupIdentity` (`backup.json`). */
export interface BackupIdentity {
  format: number;
  backup_id: Uuid;
  project_name: string;
  owner_host: string;
  owner_id: Uuid;
  created_at: Timestamp;
}

// ----------------------------------------------------------- confirmations

export type ReviewReason = "first_run" | "too_many_deletions" | "new_secrets" | "sync_deletions";

export type ConfirmRequest =
  | { kind: "create_backup"; setting_id: Uuid; setting_name: string; project_dir: Path }
  | {
      kind: "review_plan";
      setting_id: Uuid;
      setting_name: string;
      reasons: ReviewReason[];
      summary: PlanSummary;
      destination_cloud: CloudService | null;
      actions: Page<PlanAction>;
      items: Page<PlanItem>;
    }
  | { kind: "take_over"; setting_id: Uuid; setting_name: string; identity: BackupIdentity }
  | {
      kind: "start_new_backup";
      setting_id: Uuid;
      setting_name: string;
      project_name: string;
      in_place: boolean;
    }
  | {
      kind: "set_up_encryption";
      setting_id: Uuid;
      setting_name: string;
      project_dir: Path;
      min_passphrase_chars: number;
    }
  | {
      kind: "orphan_cleanup";
      setting_id: Uuid;
      setting_name: string;
      holds: { kind: string }[];
      held_repos: RepoHold[];
      protected: number;
      actions: Page<PlanAction>;
      items: Page<PlanItem>;
    };

export interface ConfirmEvent {
  id: number;
  request: ConfirmRequest;
}

export type ConfirmAnswer =
  | { kind: "confirm" }
  | { kind: "cancel" }
  | { kind: "set_up_with"; passphrase: string };

// ------------------------------------------------------ history & dashboard

export interface LogRef {
  setting_id: string;
  file_name: string;
}

export interface RunEntry {
  setting_id: string;
  setting_name: string;
  started_at: Timestamp;
  status: LogStatus | null;
  reason: string | null;
  counts: RunCounts;
  /** Secret-looking files in the run; `null` when unknown (a log written
   *  before the count was recorded, or a run without an end line). */
  secret_files: number | null;
  log: LogRef | null;
}

export interface LogPage {
  offset: number;
  total: number;
  /** `logger::LogBody`: `{ type: "run_start" | "file" | "warning" | "run_end", ... }`. */
  lines: ({ type: string } & Record<string, unknown>)[];
  skipped_lines: number;
}

export type Attention =
  | { kind: "failed_run"; setting_id: string; status: LogStatus; at: Timestamp }
  | { kind: "stopped_by_deletion_threshold"; setting_id: string; at: Timestamp }
  | { kind: "destination_unreachable"; setting_id: string; at: Timestamp }
  | {
      kind: "long_no_success";
      setting_id: string;
      days: number;
      never_succeeded: boolean;
      threshold_days: number;
    }
  | { kind: "secrets_warning"; setting_id: string; files: number };

export interface DayPoint {
  date: string;
  added: number;
  updated: number;
  retired: number;
  deleted: number;
  errors: number;
  runs: number;
  total_files: number;
  total_bytes: number;
}

export interface Dashboard {
  summary: {
    last_run: { setting_id: string; at: Timestamp; status: LogStatus; reason: string | null } | null;
    total_files: number;
    total_bytes: number;
    files_delta: number;
    bytes_delta: number;
  };
  series: DayPoint[];
  recent: RunEntry[];
  attention: Attention[];
  settings: {
    setting_id: Uuid;
    name: string;
    enabled: boolean;
    last_result: LastResult | null;
    next_run: Timestamp | null;
    total_files: number;
    files_delta: number;
  }[];
}

// ----------------------------------------------------------------- restore

export type RestorePoint =
  | { kind: "latest" }
  | { kind: "version"; id: string }
  | { kind: "deleted"; id: string };

export type Selection =
  | { kind: "all" }
  | { kind: "files"; files: { path: string; point: RestorePoint }[] };

export interface RestoreOpened {
  session_id: number;
  setting_id: Uuid | null;
  default_target: Path | null;
  keychain_passphrase: boolean;
  /** `restore::OpenedBackup` (identity, manifest status, warnings, `files`). */
  backup: {
    project_dir: Path;
    identity: BackupIdentity;
    pinned_recipient: string | null;
    encryption_set_up: boolean;
    warnings: { kind: string }[];
    manifest: { kind: "loaded" } | { kind: "listed"; reason: string };
    backup_in_progress: { host: string; started_at: Timestamp } | null;
    files: FileNode[];
    [k: string]: unknown;
  };
}

/** `restore::StoredFile`: the current copy of a file. */
export interface StoredFile {
  stored_name: string;
  target_name: string;
  size: number | null;
  mtime_ns: number;
  encrypted: boolean;
  hash: string | null;
  stored_size: number | null;
  stored_mtime_ns: number | null;
  stale: boolean;
  plain_name: string | null;
}

/** `restore::HistoryFile`: a previous version or a moved-aside copy. */
export interface HistoryFile {
  id: string;
  seq: number;
  plain_name: string | null;
  /** Local date and time without offset (`YYYY-MM-DDTHH:MM:SS`). */
  taken_at: string;
  rel_path: string;
  target_name: string;
  stored_size: number;
  mtime_ns: number;
  encrypted: boolean;
}

/** `restore::FileNode`. */
export interface FileNode {
  path: string;
  current: StoredFile | null;
  versions: HistoryFile[];
  deleted: HistoryFile[];
}

/** `restore::RestoreItem`. */
export interface RestoreItem {
  path: string;
  point: RestorePoint;
  source: string;
  target_name: string;
  encrypted: boolean;
  plain_name: string | null;
  size: number | null;
  stored_size: number;
  stored_mtime_ns: number;
  mtime_ns: number;
  target: { state: string; [k: string]: unknown };
  sameness: { kind: string; [k: string]: unknown };
  action: { kind: string; error?: { kind: string; [k: string]: unknown } };
}

/** `restore::RestorePlan` (items with `action`, `counts`, ...). */
export interface RestorePlan {
  target_root: Path;
  backup_id: Uuid;
  policy: RestoreConflict;
  items: RestoreItem[];
  counts: {
    write: number;
    replace: number;
    skip_identical: number;
    skip_by_policy: number;
    conflict: number;
    error: number;
  };
  [k: string]: unknown;
}

export type ConflictDecision = "overwrite" | "skip";

export interface Decisions {
  all: ConflictDecision | null;
  per_path: Record<string, ConflictDecision>;
}

/** `restore::RestoreReport`. */
export interface RestoreReport {
  status: "success" | "partial_failure" | "failed" | "cancelled";
  fatal: { kind: string; [k: string]: unknown } | null;
  items: {
    path: string;
    point: RestorePoint;
    target_name: string;
    encrypted: boolean;
    outcome: { kind: string; [k: string]: unknown };
    bytes_written: number;
  }[];
  counts: {
    restored: number;
    kept_old: number;
    skipped_identical: number;
    skipped_by_policy: number;
    skipped_undecided: number;
    failed: number;
    not_run: number;
  };
  bytes_written: number;
  warnings: { kind: string; [k: string]: unknown }[];
  cancelled: boolean;
}

export interface RestoreProgressEvent {
  session_id: number;
  path: string;
  bytes_done: number;
  bytes_total: number;
  items_done: number;
  items_total: number;
}

// ================================================================ commands

/** App version, config folder, load warnings, config load error. */
export const appInfo = () => call<AppInfo>("app_info");
/** What `resetConfig` recovered from the corrupt settings file. */
export interface ResetReport {
  salvaged_from: Path | null;
  owner_id_kept: boolean;
  /** Recovered settings come in disabled and needing review. */
  settings_recovered: number;
}

/** What `resetConfig` would recover, changing nothing (null: starting again is not possible). */
export const resetConfigPreview = () => call<ResetReport | null>("reset_config_preview");
/** After a corrupt config.json was set aside: start again (keeps the PC id and salvageable settings). */
export const resetConfig = () => call<ResetReport>("reset_config");
/** Quit (same as the tray's Quit: the run is cancelled safely). */
export const quitApp = () => call<void>("quit_app");

/** App-wide settings plus the OS login-item state. */
export const getAppSettings = () => call<AppSettingsView>("get_app_settings");
/** Change app settings (`auto_start` registers / removes the login item). */
export const updateAppSettings = (patch: AppSettingsPatch) =>
  call<AppSettingsView>("update_app_settings", { patch });

/** The settings list with next run / last result. */
export const listSettings = () => call<SettingSummary[]>("list_settings");
export const getSetting = (id: Uuid) => call<BackupSetting>("get_setting", { id });
/** Issues of an edited setting (nothing is saved). */
export const validateSetting = (setting: BackupSetting) =>
  call<Issue[]>("validate_setting", { setting });
/** Native folder picker; null when cancelled. */
export const pickFolder = (purpose: FolderPurpose) =>
  call<Path | null>("pick_folder", { purpose });
/** New setting with defaults (saved unless it has errors). */
export const createSetting = (target_folder: Path, dest_root: Path) =>
  call<SaveResult>("create_setting", { target_folder, dest_root });
/** Save an edited or new setting; run-owned fields are kept by the backend. */
export const saveSetting = (setting: BackupSetting) =>
  call<SaveResult>("save_setting", { setting });
export const duplicateSetting = (id: Uuid) => call<SaveResult>("duplicate_setting", { id });
export const deleteSetting = (id: Uuid) => call<void>("delete_setting", { id });
export const setSettingEnabled = (id: Uuid, enabled: boolean) =>
  call<BackupSetting>("set_setting_enabled", { id, enabled });
/** Export to a file chosen in a save dialog; returns its path or null. */
export const exportSettings = (ids: Uuid[] | null, include_destinations: boolean) =>
  call<Path | null>("export_settings", { ids, include_destinations });
/** Import from a file chosen in an open dialog; null when cancelled. */
export const importSettings = () => call<ImportResult | null>("import_settings");

/** Scan + dry plan for the preview screen (writes nothing). */
export const scanPreview = (id: Uuid) => call<Preview>("scan_preview", { id });
export const previewPage = (preview_id: number, list: ListKind, offset: number, limit: number) =>
  call<Page>("preview_page", { preview_id, list, offset, limit });

/** "Run this one only"; false when it was already queued. */
export const runNow = (id: Uuid) => call<boolean>("run_now", { id });
/** "Run all" (enabled settings in list order). */
export const runAll = () => call<boolean>("run_all");
/** Stop the current run (and answer its open prompt with Cancel). */
export const cancelRun = () => call<void>("cancel_run");
export const getStatus = () => call<Status>("get_status");
export const pause = (kind: PauseKind) => call<Status>("pause", { kind });
export const resume = () => call<Status>("resume");

/** The open prompt (call on start: it may have been sent before the window opened). */
export const pendingConfirmation = () => call<ConfirmEvent | null>("pending_confirmation");
/**
 * Answer prompt `id`: `set_up_with` only for `set_up_encryption` (a weak passphrase is
 * refused), `confirm` only for the other kinds, `cancel` for any. A refused answer leaves the
 * prompt open.
 */
export const answerConfirmation = (id: number, answer: ConfirmAnswer) =>
  call<void>("answer_confirmation", { id, answer });
/** Further pages of a prompt's actions / items. */
export const confirmationPage = (id: number, list: ListKind, offset: number, limit: number) =>
  call<Page>("confirmation_page", { id, list, offset, limit });

/** "Take over on this PC" (confirmed through a prompt). */
export const takeOver = (id: Uuid) => call<BackupIdentity>("take_over", { id });
/** "Forget this repository" (spec 11.6); true when it was in the list. */
export const forgetRepository = (id: Uuid, repoPath: string) =>
  call<boolean>("forget_repository", { id, repo_path: repoPath });
/** "Start as a new backup" (new name, or in place when null). */
export const startNewBackup = (id: Uuid, new_project_name: string | null) =>
  call<BackupSetting>("start_new_backup", { id, new_project_name });
/** "Clean up files no longer in scope" (Overwrite mode). */
export const cleanUpOrphans = (id: Uuid) => call<RunOutcome>("clean_up_orphans", { id });

/** Newest runs, newest first (one setting or all). */
export const history = (setting_id: Uuid | null, limit: number) =>
  call<RunEntry[]>("history", { setting_id, limit });
/** A page of one local log. */
/** `secretsOnly`: only the `file` lines of secret-looking files (`offset`
 *  and `total` then count those lines). */
export const readLog = (log: LogRef, offset: number, limit: number, secretsOnly = false) =>
  call<LogPage>("read_log", { log, offset, limit, secrets_only: secretsOnly });
/** Dashboard (overall when `setting_id` is null); days: 7, 30 or 90. */
export const dashboard = (setting_id: Uuid | null, days: 7 | 30 | 90) =>
  call<Dashboard>("dashboard", { setting_id, days });

/** Open a setting's backup for restore. */
export const restoreOpen = (setting_id: Uuid) =>
  call<RestoreOpened>("restore_open", { setting_id });
/** Open any backup folder (also another PC's) chosen in a picker. */
export const restoreOpenFolder = () => call<RestoreOpened | null>("restore_open_folder");
/** Plan a restore; `bulk`: everything after git clone. */
export const restorePlan = (
  session_id: number,
  selection: Selection,
  target: Path | null,
  bulk: boolean,
) => call<RestorePlan>("restore_plan", { session_id, selection, target, bulk });
/** Unlock the key for this session (null passphrase: use the keychain). */
export const restoreUnlock = (session_id: number, passphrase: string | null) =>
  call<void>("restore_unlock", { session_id, passphrase });
/** Execute the session's plan (progress: `restore-progress`). */
export const restoreExecute = (session_id: number, decisions: Decisions) =>
  call<RestoreReport>("restore_execute", { session_id, decisions });
export const restoreClose = (session_id: number) => call<void>("restore_close", { session_id });

/** The passphrase rule (rejects when too short). */
export const checkPassphrase = (passphrase: string) =>
  call<void>("check_passphrase", { passphrase });
export const changePassphrase = (id: Uuid, old: string, next: string) =>
  call<void>("change_passphrase", { id, old, new: next });
/** "Export the key" to a file chosen in a save dialog; null when cancelled. */
export const exportIdentity = (id: Uuid, passphrase: string) =>
  call<Path | null>("export_identity", { id, passphrase });
export const keychainStore = (id: Uuid, passphrase: string) =>
  call<void>("keychain_store", { id, passphrase });
export const keychainRemove = (id: Uuid) => call<void>("keychain_remove", { id });
export const keychainStatus = (id: Uuid) => call<boolean>("keychain_status", { id });

// ================================================================== events

export interface EventMap {
  "run-started": RunStartedEvent;
  /** At most ~10 per second. */
  "run-progress": RunProgressEvent;
  "run-finished": RunFinishedEvent;
  "confirm-request": ConfirmEvent;
  "confirm-closed": { id: number };
  "status-changed": Status;
  /** Refetch settings. */
  "config-changed": null;
  /** Refetch the dashboard's attention list. */
  "attention-changed": null;
  "restore-progress": RestoreProgressEvent;
}

/** Subscribe to a backend event; returns the unsubscribe function. */
export function on<K extends keyof EventMap>(
  event: K,
  handler: (payload: EventMap[K]) => void,
): Promise<UnlistenFn> {
  return listen<EventMap[K]>(event, (e) => handler(e.payload));
}
