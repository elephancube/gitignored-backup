// Dummy backend for the README screenshots: every IPC command the screens
// call, answered with made-up data (user "alex" on "MY-PC"). Nothing here is
// real user data. Dev-only: used by scripts/screenshots, never by the app build.

const DEV = "11111111-1111-4111-8111-111111111111";
const SITE = "22222222-2222-4222-8222-222222222222";
const GAME = "33333333-3333-4333-8333-333333333333";
const DEST = "D:\\Backup\\gitignored-backup";

const MIN = 60_000;
const HOUR = 60 * MIN;
const DAY = 24 * HOUR;
const now = Date.now();
const ago = (ms: number) => new Date(now - ms).toISOString();

function baseSetting<T extends object>(over: T) {
  return {
    enabled: true,
    needs_review: false,
    first_run_done: true,
    mode: "overwrite",
    compare: "mtime_size",
    mtime_tolerance_secs: 2,
    dest_newer: "overwrite",
    schedule: { type: "daily", hour: 12, minute: 30 },
    presets: { javascript: true, python: true, rust_java: true, other: true },
    custom_excludes: [] as string[],
    max_file_size: 500 * 1024 * 1024,
    exclude_global_ignored: false,
    extra_secret_patterns: [] as string[],
    delete_threshold_percent: 30,
    delete_min_count: 10,
    versions: true,
    version_generations: 5,
    deleted_retention_days: null,
    encryption: "secrets_only",
    passphrase_storage: "keychain",
    encryption_recipient: "age1qyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqs3290gq",
    stale_warning: true,
    stale_warning_days: 7,
    watch: false,
    watch_delay_minutes: 5,
    dest_root: DEST,
    ...over,
  };
}

const settings = [
  baseSetting({
    id: DEV,
    name: "dev",
    target_folder: "C:\\Users\\alex\\dev",
    project_name: "dev",
    backup_id: "aaaaaaaa-0000-4000-8000-000000000001",
    custom_excludes: ["*.log", "tmp/"],
  }),
  baseSetting({
    id: SITE,
    name: "photo-site",
    target_folder: "C:\\Users\\alex\\projects\\photo-site",
    project_name: "photo-site",
    backup_id: "aaaaaaaa-0000-4000-8000-000000000002",
    mode: "sync",
    schedule: { type: "hourly", minute: 15 },
    watch: true,
  }),
  baseSetting({
    id: GAME,
    name: "game-assets",
    target_folder: "E:\\work\\game-assets",
    project_name: "game-assets",
    backup_id: "aaaaaaaa-0000-4000-8000-000000000003",
    schedule: { type: "weekly", weekday: "sat", hour: 21, minute: 0 },
    encryption: "off",
    versions: false,
  }),
];

const nameOf = (id: string) => settings.find((s) => s.id === id)?.name ?? "";

// Run times that agree with the schedules (local time of the browser).
function lastAt(hour: number, minute: number, weekday?: number): Date {
  const d = new Date(now);
  d.setHours(hour, minute, 4, 0);
  while (d.getTime() > now || (weekday !== undefined && d.getDay() !== weekday)) d.setDate(d.getDate() - 1);
  return d;
}
const siteLast = new Date(now);
siteLast.setMinutes(15, 3, 0);
if (siteLast.getTime() > now) siteLast.setHours(siteLast.getHours() - 1);
const devLast = lastAt(12, 30);
const gameLast = lastAt(21, 0, 6);
const iso = (d: Date, plusMs = 0) => new Date(d.getTime() + plusMs).toISOString();

const lastResults: Record<string, { status: string; reason: string | null; at: string }> = {
  [DEV]: { status: "success", reason: null, at: iso(devLast) },
  [SITE]: { status: "success", reason: null, at: iso(siteLast) },
  [GAME]: { status: "partial_failure", reason: null, at: iso(gameLast) },
};
const nextRuns: Record<string, string> = {
  [DEV]: iso(devLast, DAY),
  [SITE]: iso(siteLast, HOUR),
  [GAME]: iso(gameLast, 7 * DAY),
};

function counts(c: Partial<Record<string, number>>) {
  return {
    added: 0, updated: 0, refreshed: 0, dirs_created: 0, moved_to_versions: 0, moved_to_deleted: 0,
    forgotten: 0, skipped: 0, failed: 0, not_run: 0, plan_errors: 0, errors: 0, ...c,
  };
}

const runs = [
  { setting_id: SITE, started_at: iso(siteLast), status: "success", counts: counts({ updated: 2, moved_to_deleted: 1 }), secret_files: 0 },
  { setting_id: DEV, started_at: iso(devLast), status: "success", counts: counts({ added: 3, updated: 2, moved_to_versions: 2 }), secret_files: 4 },
  { setting_id: SITE, started_at: iso(siteLast, -3 * HOUR), status: "success", counts: counts({ added: 1 }), secret_files: 0 },
  { setting_id: DEV, started_at: iso(devLast, -DAY), status: "success", counts: counts({ updated: 1, moved_to_versions: 1 }), secret_files: 1 },
  { setting_id: DEV, started_at: iso(devLast, -2 * DAY), status: "success", counts: counts({ added: 1, updated: 3, moved_to_versions: 3 }), secret_files: 2 },
  { setting_id: GAME, started_at: iso(gameLast), status: "partial_failure", counts: counts({ added: 14, updated: 6, failed: 1, errors: 1 }), secret_files: 0 },
  { setting_id: DEV, started_at: iso(devLast, -3 * DAY), status: "success", counts: counts({ added: 9 }), secret_files: 6 },
]
  .sort((x, y) => y.started_at.localeCompare(x.started_at))
  .map((r, i) => ({
  ...r,
  setting_name: nameOf(r.setting_id),
  reason: null,
  log: { setting_id: r.setting_id, file_name: `run-${i}.jsonl` },
}));

function series(days: number) {
  const out = [];
  let total = 180;
  for (let i = days - 1; i >= 0; i--) {
    const d = new Date(now - i * DAY);
    const date = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
    const k = days - i;
    const added = [0, 3, 1, 0, 6, 2, 0, 1, 9, 0, 2, 4, 1, 3, 0, 5, 1][k % 17];
    const updated = [2, 1, 4, 0, 3, 1, 2, 5, 1, 0, 3, 2, 6, 1, 2][k % 15];
    const deleted = k % 6 === 4 ? 1 + (k % 2) : 0;
    const errors = d.toDateString() === gameLast.toDateString() ? 1 : 0;
    total += added - deleted;
    out.push({
      date, added, updated, retired: Math.min(updated, 1), deleted, errors,
      runs: added + updated > 0 ? 1 + (k % 3) : 1, total_files: total, total_bytes: total * 42_000,
    });
  }
  // End at the total shown in the summary.
  const shift = 1_284 - out[out.length - 1].total_files;
  for (const d of out) {
    d.total_files += shift;
    d.total_bytes = d.total_files * 37_850;
  }
  return out;
}

// ------------------------------------------------------------------ preview

const entries = [
  ["web-app/.env", 412, true],
  ["web-app/.env.local", 286, true],
  ["web-app/config/app.local.json", 1_840, false],
  ["web-app/public/uploads/sample-01.jpg", 284_112, false],
  ["web-app/public/uploads/sample-02.jpg", 301_558, false],
  ["api/.env", 630, true],
  ["api/certs/dev.key", 1_704, true],
  ["api/certs/dev.crt", 1_310, false],
  ["api/config/database.local.yml", 522, false],
  ["tools/cli/.env", 198, true],
  ["tools/cli/settings.local.toml", 744, false],
] as const;

const entryRows = entries.map(([path, size, is_secret]) => ({
  path,
  source_path: `C:\\Users\\alex\\dev\\${path.replaceAll("/", "\\")}`,
  kind: "file",
  size,
  mtime_ns: 0,
  is_secret,
}));

const actionRows = [
  { op: { kind: "add" }, path: "web-app/.env.local", stored_name: "web-app/.env.local.age", size: 286, encrypted: true, is_secret: true, reason: "new" },
  { op: { kind: "add" }, path: "api/config/database.local.yml", stored_name: "api/config/database.local.yml", size: 522, encrypted: false, is_secret: false, reason: "new" },
  { op: { kind: "update" }, path: "web-app/config/app.local.json", stored_name: "web-app/config/app.local.json", size: 1_840, encrypted: false, is_secret: false, reason: "changed" },
];

const skippedRows = [
  { path: "web-app/node_modules", is_dir: true, reason: { kind: "preset", category: "java_script", pattern: "node_modules/" } },
  { path: "web-app/dist", is_dir: true, reason: { kind: "preset", category: "java_script", pattern: "dist/" } },
  { path: "api/.venv", is_dir: true, reason: { kind: "preset", category: "python", pattern: ".venv/" } },
  { path: "tools/cli/target", is_dir: true, reason: { kind: "preset", category: "rust_java", pattern: "target/" } },
  { path: "api/logs/debug.log", is_dir: false, reason: { kind: "custom_pattern", pattern: "*.log" } },
];

const pages: Record<string, unknown[]> = {
  entries: entryRows,
  skipped: skippedRows,
  actions: actionRows,
  items: [],
};

function page(list: string, offset = 0, limit = 200) {
  const rows = pages[list] ?? [];
  return { list, offset, total: rows.length, rows: rows.slice(offset, offset + limit) };
}

const sizeOf = (prefix: string) =>
  entries.filter(([p]) => p.startsWith(prefix + "/")).reduce((a, [, s]) => a + s, 0);
const countOf = (prefix: string, secret = false) =>
  entries.filter(([p, , s]) => p.startsWith(prefix + "/") && (!secret || s)).length;

function repo(path: string) {
  return {
    path, git_file: false, ignored: false, file_count: countOf(path), total_size: sizeOf(path),
    secret_count: countOf(path, true), gitignore_found: true, warning_count: 0, error: null,
  };
}

const preview = {
  preview_id: 1,
  setting_id: DEV,
  scan: {
    file_count: entries.length,
    empty_dir_count: 0,
    total_size: entries.reduce((a, [, s]) => a + s, 0),
    secret_count: entries.filter(([, , s]) => s).length,
    skipped_count: skippedRows.length,
    nested_repo_count: 0,
  },
  gitignore_found: true,
  gitignore_count: 4,
  global_excludes_file: null,
  warnings: [],
  repos: [repo("api"), repo("tools/cli"), repo("web-app")],
  enclosing_repository: null,
  secrets: entries.filter(([, , s]) => s).map(([p]) => p),
  destination: { state: "ok", message: null, suggested_name: null },
  destination_cloud: null,
  plan: {
    first_run: false,
    mode: "overwrite",
    counts: { add: 2, update: 1, refresh: 0, create_dir: 0, retire: 1, delete: 0, forget: 0, unchanged: 8, skip: 0, warn: 0, error: 0 },
    bytes_to_write: 2_648,
    deletion: { holds: [], count: 0, manifest_count: 9, threshold_percent: 30, min_count: 10, exceeds_threshold: false, protected: [], held_repos: [] },
    verdict: { verdict: "proceed" },
    notes: [],
    new_secrets: ["web-app/.env.local"],
    action_count: actionRows.length,
    item_count: 0,
  },
  notes: [],
  entries: page("entries"),
  skipped: page("skipped"),
  actions: page("actions"),
  items: page("items"),
};

// ------------------------------------------------------------------ restore

function stored(path: string, size: number, encrypted: boolean) {
  return {
    stored_name: encrypted ? `${path}.age` : path, target_name: path, size, mtime_ns: 0, encrypted,
    hash: null, stored_size: encrypted ? size + 210 : size, stored_mtime_ns: 0, stale: false, plain_name: null,
  };
}
function version(path: string, daysAgo: number, encrypted: boolean, seq: number) {
  const d = new Date(now - daysAgo * DAY);
  const id = `${d.getFullYear()}${String(d.getMonth() + 1).padStart(2, "0")}${String(d.getDate()).padStart(2, "0")}-123000`;
  return {
    id, seq, plain_name: null, taken_at: d.toISOString().slice(0, 19), rel_path: `versions/${path}/${id}${encrypted ? ".age" : ""}`,
    target_name: path, stored_size: 600, mtime_ns: 0, encrypted,
  };
}

const restoreFiles = entries
  .filter(([p]) => !p.includes("uploads"))
  .map(([path, size, secret]) => ({
    path,
    current: stored(path, size, secret),
    versions: path.endsWith("/.env") ? [version(path, 4, secret, 1), version(path, 1, secret, 2)] : [],
    deleted: [],
  }));

// ------------------------------------------------------------------ handler

export function makeHandler(lang: "en" | "ja") {
  const appSettings = {
    settings: {
      auto_start: true, notification: "failures_only", log_retention_days: 90, language: lang,
      restore_conflict: "confirm", free_space_check: true, min_free_bytes: 1 << 30,
      owner_id: "owner-dummy", host_name_override: null,
    },
    autostart_os_enabled: true,
    resolved_language: lang,
    host_name: "MY-PC",
  };

  return (cmd: string, args: unknown): unknown => {
    const a = (args ?? {}) as Record<string, unknown>;
    switch (cmd) {
      case "app_info":
        return { version: "1.0.0", config_dir: "C:\\Users\\alex\\AppData\\Roaming\\gitignored-backup", platform: "windows", warnings: [], config_error: null, can_reset_config: false, os_language: lang };
      case "get_app_settings":
      case "update_app_settings":
        return appSettings;
      case "list_settings":
        return settings.map((s) => ({
          setting: s, next_run: nextRuns[s.id], last_result: lastResults[s.id],
          watching: s.watch, watch_error: null, running: false,
        }));
      case "get_setting":
        return settings.find((s) => s.id === a.id) ?? settings[0];
      case "validate_setting":
        return [];
      case "get_status":
        return { paused: false, pause: null, not_before: null, current: null, queued: 0, watching: [SITE], watch_errors: [], pending_confirmation: null, language: lang, warnings: [] };
      case "pending_confirmation":
        return null;
      case "keychain_status":
        return true;
      case "dashboard": {
        const id = a.setting_id as string | null;
        const s = series((a.days as number) ?? 30);
        const recent = runs.filter((r) => !id || r.setting_id === id).slice(0, 5);
        return {
          summary: { last_run: { setting_id: SITE, at: lastResults[SITE].at, status: "success", reason: null }, total_files: 1_284, total_bytes: 48_600_000, files_delta: 12, bytes_delta: 182_000 },
          series: s,
          recent,
          attention: [{ kind: "failed_run", setting_id: GAME, status: "partial_failure", at: lastResults[GAME].at }],
          settings: [
            { setting_id: DEV, name: "dev", enabled: true, last_result: lastResults[DEV], next_run: nextRuns[DEV], total_files: 11, files_delta: 3 },
            { setting_id: SITE, name: "photo-site", enabled: true, last_result: lastResults[SITE], next_run: nextRuns[SITE], total_files: 942, files_delta: 1 },
            { setting_id: GAME, name: "game-assets", enabled: true, last_result: lastResults[GAME], next_run: nextRuns[GAME], total_files: 331, files_delta: 8 },
          ].filter((x) => !id || x.setting_id === id),
        };
      }
      case "history": {
        const id = a.setting_id as string | null;
        return runs.filter((r) => !id || r.setting_id === id);
      }
      case "read_log":
        return {
          offset: 0, total: 3, skipped_lines: 0,
          lines: [
            { type: "run_start", run_id: "r", setting_id: DEV, setting_name: "dev", mode: "overwrite", trigger: "schedule", host: "MY-PC", target_folder: "C:\\Users\\alex\\dev", destination: `${DEST}\\dev`, started_at: runs[1].started_at, app_version: "1.0.0" },
            { type: "file", op: "add", path: "web-app/.env.local", size: 286, is_secret: true },
            { type: "run_end", status: "success", counts: runs[1].counts, bytes_written: 2648, duration_ms: 1400, cancelled: false, ended_at: runs[1].started_at },
          ],
        };
      case "scan_preview":
        return preview;
      case "preview_page":
      case "confirmation_page":
        return page(a.list as string, a.offset as number, a.limit as number);
      case "restore_open":
        return {
          session_id: 1, setting_id: DEV, default_target: "C:\\Users\\alex\\dev", keychain_passphrase: true,
          backup: {
            project_dir: `${DEST}\\dev`,
            identity: { format: 1, backup_id: settings[0].backup_id, project_name: "dev", owner_host: "MY-PC", owner_id: "owner-dummy", created_at: ago(60 * DAY) },
            pinned_recipient: settings[0].encryption_recipient, encryption_set_up: true, warnings: [], manifest: { kind: "loaded" }, backup_in_progress: null,
            files: restoreFiles,
          },
        };
      case "restore_close":
      case "answer_confirmation":
      case "restore_unlock":
        return null;
      default:
        console.warn("unmocked command", cmd, args);
        return null;
    }
  };
}
