// @vitest-environment jsdom
//
// Smoke test of the whole UI against a mocked IPC: every screen renders with
// realistic backend data, a run prompt opens as a dialog and is answered
// with the right kind, and errors are shown. No network, no Tauri runtime.

import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import { mockIPC, clearMocks } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import App from "../App.svelte";
import { setLanguage } from "../lib/i18n/index.svelte";

const ID = "11111111-1111-4111-8111-111111111111";
const now = new Date().toISOString();

const setting = {
  id: ID,
  name: "myapp",
  target_folder: "C:/src/myapp",
  dest_root: "D:/backup",
  project_name: "myapp",
  backup_id: "22222222-2222-4222-8222-222222222222",
  enabled: true,
  needs_review: false,
  first_run_done: true,
  mode: "overwrite",
  compare: "mtime_size",
  mtime_tolerance_secs: 2,
  dest_newer: "overwrite",
  schedule: { type: "daily", hour: 12, minute: 0 },
  presets: { javascript: true, python: true, rust_java: true, other: true },
  custom_excludes: [],
  max_file_size: null,
  exclude_global_ignored: false,
  extra_secret_patterns: [],
  delete_threshold_percent: 30,
  delete_min_count: 10,
  versions: true,
  version_generations: 5,
  deleted_retention_days: null,
  encryption: "secrets_only",
  passphrase_storage: "keychain",
  encryption_recipient: "age1example",
  stale_warning: true,
  stale_warning_days: 7,
  watch: false,
  watch_delay_minutes: 5,
};

const counts = {
  added: 3, updated: 1, refreshed: 0, dirs_created: 0, moved_to_versions: 1, moved_to_deleted: 0,
  forgotten: 0, skipped: 0, failed: 0, not_run: 0, plan_errors: 0, errors: 0,
};
const planCounts = { add: 2, update: 1, refresh: 0, create_dir: 0, retire: 1, delete: 3, forget: 0, unchanged: 5, skip: 1, warn: 0, error: 0 };
const summary = {
  first_run: false, mode: "sync", counts: planCounts, bytes_to_write: 2048,
  deletion: {
    holds: [], count: 3, manifest_count: 8, threshold_percent: 30, min_count: 1, exceeds_threshold: true, protected: [],
    held_repos: [{ path: "tools/old", reasons: [{ kind: "missing" }], held: 4 }],
  },
  verdict: { verdict: "needs_confirmation", reason: { kind: "too_many_deletions" } },
  notes: [], new_secrets: [".env"], action_count: 2, item_count: 1,
};
const actionsPage = {
  list: "actions", offset: 0, total: 2,
  rows: [
    { op: { kind: "add" }, path: ".env", stored_name: ".env.age", size: 12, encrypted: true, is_secret: true, reason: "new" },
    { op: { kind: "move_to_deleted", deleted_path: "x" }, path: "old.txt", stored_name: "old.txt", size: 3, encrypted: false, is_secret: false, reason: "no_longer_backed_up" },
  ],
};
const itemsPage = { list: "items", offset: 0, total: 1, rows: [{ path: "big.bin", level: "skip", issue: { kind: "scanner", reason: { kind: "too_large", size: 9e9, limit: 5e8 }, is_dir: false } }] };

const calls: { cmd: string; args: unknown }[] = [];
const fail = new Set<string>();
let holdExecute: ((v: unknown) => void) | null = null;
let holding = false;

function handler(cmd: string, args: unknown): unknown {
  calls.push({ cmd, args });
  if (fail.has(cmd)) throw { kind: "failed", code: "wrong_passphrase", message: "wrong passphrase" };
  if (fail.has(`${cmd}:not_found`)) throw { kind: "not_found", what: "confirmation" };
  switch (cmd) {
    case "app_info":
      return { version: "0.0.1", config_dir: "C:/cfg", platform: "windows", warnings: [], config_error: null, can_reset_config: false };
    case "get_app_settings":
    case "update_app_settings":
      return {
        settings: { auto_start: true, notification: "failures_only", log_retention_days: 90, language: "en", restore_conflict: "confirm", free_space_check: true, min_free_bytes: 1 << 30, owner_id: "o", host_name_override: null },
        autostart_os_enabled: true, resolved_language: "en", host_name: "MYPC",
      };
    case "list_settings":
      return [{ setting, next_run: now, last_result: { status: "failed", reason: "owned_by_other_pc", at: now }, watching: false, watch_error: null, running: false }];
    case "get_setting":
      return setting;
    case "validate_setting":
      return [
        { severity: "warning", text: "uncertain", setting_id: ID, kind: "containment_uncertain" },
        { severity: "warning", text: "no repos", setting_id: ID, kind: "no_repositories_found" },
        { severity: "warning", text: "inside", setting_id: ID, kind: "target_inside_repository", repo_path: "C:/src" },
      ];
    case "get_status":
      return { paused: false, pause: null, not_before: null, current: null, queued: 0, watching: [], watch_errors: [], pending_confirmation: null, language: "en", warnings: ["no OS keychain"] };
    case "pending_confirmation":
      return null;
    case "keychain_status":
      return true;
    case "dashboard":
      return {
        summary: { last_run: { setting_id: ID, at: now, status: "success", reason: null }, total_files: 1284, total_bytes: 5e6, files_delta: 12, bytes_delta: -100 },
        series: [
          { date: "2026-11-26", added: 3, updated: 2, retired: 0, deleted: 1, errors: 0, runs: 2, total_files: 1270, total_bytes: 1 },
          { date: "2026-11-27", added: 0, updated: 0, retired: 0, deleted: 0, errors: 0, runs: 0, total_files: 1272, total_bytes: 1 },
          { date: "2026-11-28", added: 12, updated: 1, retired: 0, deleted: 0, errors: 1, runs: 1, total_files: 1284, total_bytes: 1 },
        ],
        recent: [{ setting_id: ID, setting_name: "myapp", started_at: now, status: "success", reason: null, counts, log: { setting_id: ID, file_name: "a.jsonl" } }],
        attention: [
          { kind: "failed_run", setting_id: ID, status: "failed", at: now },
          { kind: "long_no_success", setting_id: ID, days: 9, never_succeeded: false, threshold_days: 7 },
          { kind: "secrets_warning", setting_id: ID, files: 2 },
        ],
        settings: [{ setting_id: ID, name: "myapp", enabled: true, last_result: { status: "success", reason: null, at: now }, next_run: now, total_files: 1284, files_delta: 12 }],
      };
    case "history":
      return [
        { setting_id: ID, setting_name: "myapp", started_at: now, status: "partial_failure", reason: null, counts, secret_files: 1, log: { setting_id: ID, file_name: "a.jsonl" } },
        { setting_id: ID, setting_name: "myapp", started_at: "2026-11-01T08:00:00Z", status: "success", reason: null, counts, secret_files: null, log: { setting_id: ID, file_name: "b.jsonl" } },
      ];
    case "read_log":
      if ((args as { secrets_only?: boolean }).secrets_only) {
        return { offset: 0, total: 1, skipped_lines: 0, lines: [{ type: "file", op: "add", path: ".env", size: 1200, is_secret: true }] };
      }
      return {
        offset: 0, total: 4, skipped_lines: 0,
        lines: [
          { type: "run_start", run_id: "r", setting_id: ID, setting_name: "myapp", mode: "overwrite", trigger: "manual", host: "MYPC", target_folder: "C:/src/myapp", destination: "D:/backup/myapp", started_at: now, app_version: "0.0.1" },
          { type: "file", op: "add", path: ".env", size: 1200, is_secret: true },
          { type: "file", op: "error", path: "data/big.db", error: "access denied" },
          { type: "run_end", status: "partial_failure", counts, bytes_written: 4700, duration_ms: 12000, cancelled: false, ended_at: now },
        ],
      };
    case "scan_preview":
      return {
        preview_id: 7, setting_id: ID,
        scan: { file_count: 3, empty_dir_count: 0, total_size: 30, secret_count: 1, skipped_count: 1, nested_repo_count: 0 },
        gitignore_found: true, gitignore_count: 1, global_excludes_file: null, warnings: [],
        repos: [
          { path: "", git_file: false, ignored: false, file_count: 2, total_size: 20, secret_count: 1, gitignore_found: true, warning_count: 0, error: null },
          { path: "web/api", git_file: true, ignored: true, file_count: 1, total_size: 10, secret_count: 0, gitignore_found: false, warning_count: 1, error: null },
        ],
        enclosing_repository: "C:/src",
        secrets: [".env"], destination: { state: "ok", message: null, suggested_name: null }, destination_cloud: "google_drive",
        plan: summary, notes: ["case_sensitivity_assumed"],
        entries: { list: "entries", offset: 0, total: 3, rows: [
          { path: ".env", source_path: "x", kind: "file", size: 10, mtime_ns: 0, is_secret: true },
          { path: "config/local.json", source_path: "x", kind: "file", size: 10, mtime_ns: 0, is_secret: false },
          { path: "config/dev.json", source_path: "x", kind: "file", size: 10, mtime_ns: 0, is_secret: false },
        ] },
        skipped: { list: "skipped", offset: 0, total: 1, rows: [{ path: "node_modules", is_dir: true, reason: { kind: "preset", category: "java_script", pattern: "node_modules/" } }] },
        actions: actionsPage, items: itemsPage,
      };
    case "restore_open":
      return {
        session_id: 3, setting_id: ID, default_target: "C:/src/myapp", keychain_passphrase: false,
        backup: {
          project_dir: "D:/backup/myapp",
          identity: { format: 1, backup_id: "b", project_name: "myapp", owner_host: "MYPC", owner_id: "o", created_at: now },
          pinned_recipient: "age1example", encryption_set_up: true, warnings: [], manifest: { kind: "loaded" }, backup_in_progress: null,
          files: [
            { path: ".env", current: { stored_name: ".env.age", target_name: ".env", size: 10, mtime_ns: 0, encrypted: true, hash: null, stored_size: 200, stored_mtime_ns: 0, stale: false, plain_name: null },
              versions: [{ id: "20261126-083000", seq: 1, plain_name: null, taken_at: "2026-11-26T08:30:00", rel_path: "versions/.env/20261126-083000.age", target_name: ".env", stored_size: 200, mtime_ns: 0, encrypted: true }], deleted: [] },
            { path: "config/local.json", current: { stored_name: "config/local.json", target_name: "config/local.json", size: 10, mtime_ns: 0, encrypted: false, hash: null, stored_size: 10, stored_mtime_ns: 0, stale: false, plain_name: null }, versions: [], deleted: [] },
          ],
        },
      };
    case "restore_plan":
      return {
        target_root: "C:/src/myapp", backup_id: "b", policy: "confirm",
        items: [
          { path: ".env", point: { kind: "latest" }, source: ".env.age", target_name: ".env", encrypted: true, plain_name: null, size: 10, stored_size: 200, stored_mtime_ns: 0, mtime_ns: 0, target: { state: "file" }, sameness: { kind: "unknown" }, action: { kind: "conflict" } },
          { path: "config/local.json", point: { kind: "latest" }, source: "config/local.json", target_name: "config/local.json", encrypted: false, plain_name: null, size: 10, stored_size: 10, stored_mtime_ns: 0, mtime_ns: 0, target: { state: "absent" }, sameness: { kind: "not_applicable" }, action: { kind: "write" } },
        ],
        counts: { write: 1, replace: 0, skip_identical: 0, skip_by_policy: 0, conflict: 1, error: 0 },
      };
    case "restore_unlock":
      return null;
    case "restore_execute": {
      const report = {
        status: "success", fatal: null, bytes_written: 20, cancelled: false,
        items: [{ path: ".env", point: { kind: "latest" }, target_name: ".env", encrypted: true, outcome: { kind: "kept_old_as", path: ".env.before-restore-20261128-120000" }, bytes_written: 10 }],
        counts: { restored: 2, kept_old: 1, skipped_identical: 0, skipped_by_policy: 0, skipped_undecided: 0, failed: 0, not_run: 0 },
        warnings: [{ kind: "kept_file_not_ignored", path: ".env.before-restore-20261128-120000" }],
      };
      if (!holding) return report;
      return new Promise((resolve) => (holdExecute = () => resolve(report)));
    }
    case "restore_close":
    case "answer_confirmation":
      return null;
    case "run_now":
    case "forget_repository":
      return true;
    case "confirmation_page":
      if ((args as { list: string }).list === "deletions") {
        return { list: "deletions", offset: 0, total: 1, rows: [actionsPage.rows[1]] };
      }
      return actionsPage;
    default:
      return null;
  }
}

let target: HTMLElement;
let app: ReturnType<typeof mount>;

async function settle() {
  for (let i = 0; i < 6; i++) {
    await new Promise((r) => setTimeout(r, 0));
    await tick();
  }
  flushSync();
}

function byText(sel: string, text: string): HTMLElement {
  const el = [...target.querySelectorAll<HTMLElement>(sel)].find((e) => e.textContent?.includes(text));
  if (!el) throw new Error(`no ${sel} with "${text}" in: ${target.textContent?.slice(0, 400)}`);
  return el;
}

async function nav(label: string) {
  byText("nav button", label).click();
  await settle();
}

beforeAll(async () => {
  // jsdom has no modal dialogs.
  const proto = HTMLDialogElement.prototype as unknown as Record<string, unknown>;
  proto.showModal = function (this: HTMLDialogElement) {
    this.setAttribute("open", "");
  };
  proto.close = function (this: HTMLDialogElement) {
    this.removeAttribute("open");
  };
  // jsdom has no layout either.
  globalThis.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  mockIPC(handler, { shouldMockEvents: true });
  setLanguage("en");
  target = document.createElement("div");
  document.body.appendChild(target);
  app = mount(App, { target });
  await settle();
});

afterAll(() => {
  unmount(app);
  clearMocks();
});

describe("UI smoke test", () => {
  it("shows the dashboard with summary, attention and recent runs", () => {
    const text = target.textContent ?? "";
    expect(text).toContain("Dashboard");
    expect(text).toContain("1,284");
    expect(text).toContain("+12 since yesterday");
    expect(text).toContain("no successful backup for 9 days");
    expect(text).toContain("Take over on this PC");
    expect(text).toContain("no OS keychain");
    expect(target.querySelectorAll("svg g.day").length).toBe(3);
  });

  it("lists the settings with their actions", async () => {
    await nav("Backup settings");
    const text = target.textContent ?? "";
    expect(text).toContain("myapp");
    expect(text).toContain("Overwrite only");
    expect(text).toContain("Every day at 12:00");
  });

  it("edits a setting and shows backend warnings inline", async () => {
    byText("button", "myapp").click();
    await settle();
    await new Promise((r) => setTimeout(r, 400));
    await settle();
    const text = target.textContent ?? "";
    expect(text).toContain("Edit “myapp”");
    expect(text).toContain("node_modules/");
    expect(text).toContain("It cannot be checked whether the destination and the folder overlap");
    expect(text).toContain("Keep your passphrase and key safe");
    expect(calls.some((c) => c.cmd === "validate_setting")).toBe(true);
    // Any folder holding repositories is a valid target; none found yet is
    // only a warning, and the old "must be a repository root" text is gone.
    expect(text).toContain("A folder containing one or more Git repositories");
    expect(text).toContain("No Git repositories were found in this folder yet");
    expect(text).not.toContain("root of a Git repository");
    // A target inside a repository is pointed out prominently.
    expect(text).toContain("This folder is inside the Git repository C:/src");
  });

  it("shows the preview with the cloud warning and the tree", async () => {
    await nav("Backup settings");
    byText("button", "⋯").click();
    await settle();
    byText("button[role=menuitem]", "Preview").click();
    await settle();
    const text = target.textContent ?? "";
    expect(text).toContain("Preview: myapp");
    expect(text).toContain("The destination is in a Google Drive folder");
    expect(text).toContain("preset JavaScript: node_modules/");
    // The repositories found in the target folder.
    expect(text).toContain("Repositories (2)");
    expect(text).toContain("(the folder itself)");
    expect(text).toContain("web/api");
    expect(text).toContain("1 warning");
    expect(text).toContain("no .gitignore");
    expect(text).toContain("worktree or submodule");
    expect(text).not.toContain("Nested repositories");
    // Held repositories in the plan.
    expect(text).toContain("The files of these repositories are kept");
    expect(text).toContain("tools/old");
    expect(text).toContain("the repository is no longer found");
    expect(text).toContain("ignored by the outer repository");
    expect(text).toContain("This folder is inside a Git repository");
    // "Forget this repository" asks first, then calls the backend.
    byText("button", "Forget this repository").click();
    await settle();
    const dlg = document.querySelector("dialog[open]") as HTMLDialogElement;
    expect(dlg.textContent).toContain("follow the normal deletion rules");
    byText("dialog[open] button", "Forget the repository").click();
    await settle();
    const call = calls.filter((c) => c.cmd === "forget_repository").pop();
    expect(call?.args).toEqual({ id: ID, repo_path: "tools/old" });
  });

  it("shows history and a run log", async () => {
    await nav("History");
    byText("table button", ":").click();
    await settle();
    const text = target.textContent ?? "";
    expect(text).toContain("Run log");
    expect(text).toContain("access denied");
    // Secret-looking files: a count column ("—" for an old log), a marker
    // on the row, and filters for runs and for log lines.
    expect(target.querySelector('th[title="Secret-looking files in the run"]')).toBeTruthy();
    expect(target.querySelector('[title="1 secret-looking file"]')).toBeTruthy();
    expect(target.querySelector('[title="Not recorded in this log (older version)"]')).toBeTruthy();
    expect(target.querySelector('.secret-mark[title="Looks like a secret"]')).toBeTruthy();
    expect(target.querySelectorAll("table.list tbody tr").length).toBe(2);
    (byText("label", "Only runs with secret-looking files").querySelector("input") as HTMLInputElement).click();
    await settle();
    expect(target.querySelectorAll("table.list tbody tr").length).toBe(1);
    (byText("label", "Show only secret-looking files").querySelector("input") as HTMLInputElement).click();
    await settle();
    const last = calls.filter((c) => c.cmd === "read_log").pop();
    expect(last?.args).toMatchObject({ offset: 0, limit: 200, secrets_only: true });
    expect(target.textContent).not.toContain("access denied");
    expect(target.textContent).toContain(".env");
  });

  it("opens a review prompt as a dialog and needs an explicit acknowledgement", async () => {
    await emit("confirm-request", {
      id: 42,
      request: { kind: "review_plan", setting_id: ID, setting_name: "myapp", reasons: ["too_many_deletions", "new_secrets"], summary, destination_cloud: "dropbox", actions: actionsPage, items: itemsPage },
    });
    await settle();
    const dlg = document.querySelector("dialog[open]") as HTMLDialogElement;
    expect(dlg).toBeTruthy();
    expect(dlg.textContent).toContain("Many files would be moved aside");
    // Held repositories are listed in the review prompt.
    expect(dlg.textContent).toContain("tools/old");
    expect(dlg.textContent).toContain("4 kept");
    // The setting encrypts secret-looking files: no "plain text" claim.
    expect(dlg.textContent).not.toContain("plain text");
    expect(dlg.textContent).toContain("These files are encrypted with this setting.");
    // Destructive review: the deletions-only list is shown first.
    const tab = [...dlg.querySelectorAll('[role="tab"]')].find((b) => b.getAttribute("aria-selected") === "true");
    expect(tab?.textContent).toContain("Moves to deleted/ only (3)");
    expect(calls.some((c) => c.cmd === "confirmation_page" && (c.args as { list: string }).list === "deletions")).toBe(true);
    const confirm = [...dlg.querySelectorAll("button")].find((b) => b.textContent?.includes("move 3 files aside")) as HTMLButtonElement;
    expect(confirm.disabled).toBe(true);
    (dlg.querySelector(".ack input") as HTMLInputElement).click();
    await settle();
    expect(confirm.disabled).toBe(false);
    confirm.click();
    await settle();
    const ans = calls.filter((c) => c.cmd === "answer_confirmation").pop();
    expect(ans?.args).toEqual({ id: 42, answer: { kind: "confirm" } });
  });

  it("warns about plain text in the cloud only when encryption is off", async () => {
    setting.encryption = "off";
    await emit("config-changed", null);
    await settle();
    await emit("confirm-request", {
      id: 44,
      request: { kind: "review_plan", setting_id: ID, setting_name: "myapp", reasons: ["new_secrets"], summary: { ...summary, counts: { ...planCounts, delete: 0 } }, destination_cloud: "dropbox", actions: actionsPage, items: itemsPage },
    });
    await settle();
    const dlg = document.querySelector("dialog[open]") as HTMLDialogElement;
    expect(dlg.textContent).toContain("stored in Dropbox in plain text");
    (dlg.querySelector("button.close") as HTMLButtonElement).click();
    await settle();
    setting.encryption = "secrets_only";
    await emit("config-changed", null);
    await settle();
  });

  it("clears a prompt that is already gone (not_found)", async () => {
    await emit("confirm-request", {
      id: 45,
      request: { kind: "create_backup", setting_id: ID, setting_name: "myapp", project_dir: "D:/backup/myapp" },
    });
    await settle();
    fail.add("answer_confirmation:not_found");
    byText("dialog[open] button", "Create backup").click();
    await settle();
    fail.delete("answer_confirmation:not_found");
    expect(document.querySelector("dialog[open]")).toBeNull();
    expect(calls.filter((c) => c.cmd === "pending_confirmation").length).toBeGreaterThan(1);
  });

  it("answers an encryption prompt with set_up_with and Cancel on close", async () => {
    await emit("confirm-request", {
      id: 43,
      request: { kind: "set_up_encryption", setting_id: ID, setting_name: "myapp", project_dir: "D:/backup/myapp", min_passphrase_chars: 12 },
    });
    await settle();
    const dlg = document.querySelector("dialog[open]") as HTMLDialogElement;
    expect(dlg.textContent).toContain("cannot be recovered");
    // Closing the dialog answers Cancel.
    (dlg.querySelector("button.close") as HTMLButtonElement).click();
    await settle();
    const ans = calls.filter((c) => c.cmd === "answer_confirmation").pop();
    expect(ans?.args).toEqual({ id: 43, answer: { kind: "cancel" } });
  });

  it("restores with conflicts, a passphrase and the do-not-commit warning", async () => {
    await nav("Restore");
    byText("button", "Open").click();
    await settle();
    expect(target.textContent).toContain("Backup “myapp”");
    byText("button", "Check restore of 2 files").click();
    await settle();
    expect(target.textContent).toContain("Files that already exist (1)");
    byText(".tabs button", "Overwrite").click();
    const pass = target.querySelector("#r-pass") as HTMLInputElement;
    pass.value = "a passphrase of some length";
    pass.dispatchEvent(new Event("input"));
    await settle();
    byText("button.primary", "Restore").click();
    await settle();
    expect(calls.some((c) => c.cmd === "restore_unlock")).toBe(true);
    const exec = calls.filter((c) => c.cmd === "restore_execute").pop();
    expect(exec?.args).toEqual({ session_id: 3, decisions: { all: "overwrite", per_path: {} } });
    expect(target.textContent).toContain("Do not commit these files");
  });

  it("keeps the restore session while it runs and its result afterwards", async () => {
    byText("button", "Restore more").click();
    await settle();
    byText("button", "Check restore of 2 files").click();
    await settle();
    const pass = target.querySelector("#r-pass") as HTMLInputElement;
    pass.value = "a passphrase of some length";
    pass.dispatchEvent(new Event("input"));
    await settle();
    holding = true;
    const closes = calls.filter((c) => c.cmd === "restore_close").length;
    byText("button.primary", "Restore").click();
    await settle();
    // Navigation is refused with an explanation while the worker restores.
    await nav("Dashboard");
    expect(document.querySelector("dialog[open]")?.textContent).toContain("A restore is running");
    byText("dialog[open] button", "OK").click();
    await settle();
    expect(target.textContent).toContain("Check the restore");
    expect(calls.filter((c) => c.cmd === "restore_close").length).toBe(closes);
    holding = false;
    holdExecute?.(null);
    await settle();
    expect(target.textContent).toContain("Do not commit these files");
    // The result stays available: attention item and the Restore screen.
    await nav("Dashboard");
    expect(target.textContent).toContain("1 kept file is not ignored by Git");
    await nav("Restore");
    expect(target.textContent).toContain("Last restore: “myapp”");
    byText("button", "Dismiss").click();
    await settle();
    expect(target.textContent).not.toContain("Last restore");
    byText("button", "Open").click();
    await settle();
  });

  it("shows errors in a readable way", async () => {
    fail.add("restore_plan");
    byText("button", "Check restore of 2 files").click();
    await settle();
    expect(target.textContent).toContain("Wrong passphrase.");
    fail.delete("restore_plan");
  });

  it("switches to Japanese", async () => {
    setLanguage("ja");
    await settle();
    await nav("アプリ設定");
    expect(target.textContent).toContain("ログイン時に起動");
    setLanguage("en");
  });
});
