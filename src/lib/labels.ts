// Text for the codes the backend sends (statuses, reasons, issues, errors).
// Every function falls back to the code (or the backend's English text) when
// the catalog has no entry, so a new backend code still shows something.

import type * as api from "./api";
import { ERROR_CODES } from "./errorCodes";
import { t, tn, tCode, bytes, num, dateTime, type Key } from "./i18n/index.svelte";

export function statusLabel(s: api.LogStatus | null | undefined): string {
  return s ? tCode("status", s, s) : t("status.unknown");
}

export function reasonLabel(code: string | null | undefined): string {
  if (!code) return "";
  return tCode("reason", code, code.replace(/_/g, " "));
}

/** Status and, when it says more, the reason: "Skipped: destination unreachable". */
export function resultLabel(r: { status: api.LogStatus | null; reason?: string | null } | null): string {
  if (!r) return t("status.never");
  const s = statusLabel(r.status);
  return r.reason ? t("common.statusWithReason", { status: s, reason: reasonLabel(r.reason) }) : s;
}

export function triggerLabel(tr: api.Trigger | null | undefined): string {
  return tr ? tCode("trigger", tr, tr) : "";
}

export function modeLabel(m: api.Mode): string {
  return t(m === "sync" ? "mode.sync" : "mode.overwrite");
}

export function workLabel(k: api.WorkKind): string {
  return tCode("work", k, k);
}

const WEEKDAYS: api.Weekday[] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
export const weekdays = WEEKDAYS;

export function weekdayLabel(d: api.Weekday): string {
  return t(`weekday.${d}` as Key);
}

const pad = (n: number) => String(n).padStart(2, "0");

export function scheduleLabel(s: api.Schedule): string {
  switch (s.type) {
    case "manual":
      return t("schedule.manual");
    case "hourly":
      return t("schedule.hourlyAt", { minute: pad(s.minute) });
    case "daily":
      return t("schedule.dailyAt", { time: `${pad(s.hour)}:${pad(s.minute)}` });
    case "weekly":
      return t("schedule.weeklyAt", {
        day: weekdayLabel(s.weekday),
        time: `${pad(s.hour)}:${pad(s.minute)}`,
      });
    case "on_startup":
      return t("schedule.onStartup");
  }
}

export function cloudLabel(c: api.CloudService): string {
  return tCode("cloud", c, c);
}

/** Why a file was skipped by the scan (preset, pattern, size, link, ...). */
export function skipReasonLabel(r: api.SkipReason): string {
  switch (r.kind) {
    case "preset":
      return t("skip.preset", { category: t(`preset.${r.category}` as Key), pattern: r.pattern });
    case "custom_pattern":
      return t("skip.custom_pattern", { pattern: r.pattern });
    case "too_large":
      return t("skip.too_large", { size: bytes(r.size), limit: bytes(r.limit) });
    case "unreadable":
      return t("skip.unreadable", { message: r.message });
    default:
      return tCode("skip", r.kind, r.kind);
  }
}

/** A planner item (skip / warn / error note). */
export function planIssueLabel(issue: { kind: string; [k: string]: unknown }): string {
  if (issue.kind === "scanner") {
    return skipReasonLabel(issue.reason as api.SkipReason);
  }
  const params: Record<string, string | number> = {};
  for (const [k, v] of Object.entries(issue)) {
    if (typeof v === "string" || typeof v === "number") params[k] = v;
  }
  return tCode("planIssue", issue.kind, issue.kind.replace(/_/g, " "), params);
}

export function planOpLabel(op: { kind: string }): string {
  return tCode("planOp", op.kind, op.kind);
}

export function actionReasonLabel(r: string): string {
  return tCode("actionReason", r, r);
}

export function fileOpLabel(op: string): string {
  return tCode("op", op, op);
}

export function holdLabel(h: { kind: string; count?: number }): string {
  return tCode("hold", h.kind, h.kind, { count: h.count ?? 0 });
}

/** Why one repository's files are kept (spec 11.6). */
export function repoHoldLabel(r: api.RepoHoldReason): string {
  return tCode("repoHold", r.kind, r.kind, {
    count: "count" in r ? r.count : 0,
    message: "message" in r ? r.message : "",
  });
}

/** A repository path below the target folder; "" is the folder itself. */
export function repoPathLabel(path: string): string {
  return path === "" ? t("repo.root") : path;
}

/** A validation issue: our own text for known kinds, else the backend's English. */
export function issueLabel(i: api.Issue): string {
  const params: Record<string, string | number> = {};
  for (const [k, v] of Object.entries(i)) {
    if (typeof v === "string" || typeof v === "number") params[k] = v;
  }
  if (typeof i.field === "string") params.field = tCode("field", i.field, i.field);
  return tCode("issue", i.kind, i.text, params);
}

export function destStateLabel(state: string, extra: { message?: string | null; suggested?: string | null }): string {
  return tCode("dest", state, state, {
    message: extra.message ?? "",
    suggested: extra.suggested ?? "",
  });
}

export function restoreActionLabel(a: { kind: string }): string {
  return tCode("restoreAction", a.kind, a.kind);
}

export function restoreErrorLabel(e: { kind: string; [k: string]: unknown }): string {
  const params: Record<string, string | number> = {};
  for (const [k, v] of Object.entries(e)) {
    if (typeof v === "string" || typeof v === "number") params[k] = v;
  }
  return tCode("restoreError", e.kind, e.kind.replace(/_/g, " "), params);
}

export function restoreOutcomeLabel(o: { kind: string; [k: string]: unknown }): string {
  if (o.kind === "failed" && o.error) return restoreErrorLabel(o.error as { kind: string });
  return tCode("restoreOutcome", o.kind, o.kind, { path: String(o.path ?? "") });
}

export function restoreFatalLabel(f: { kind: string; [k: string]: unknown }): string {
  return tCode("restoreFatal", f.kind, f.kind, {
    message: String(f.message ?? ""),
    path: String(f.path ?? ""),
  });
}

export function restoreWarningLabel(w: { kind: string; [k: string]: unknown }): string {
  return tCode("restoreWarning", w.kind, w.kind, {
    path: String(w.path ?? ""),
    kept_as: String(w.kept_as ?? ""),
    target_name: String(w.target_name ?? ""),
    host: String(w.host ?? ""),
    started_at: typeof w.started_at === "string" ? dateTime(w.started_at) : "",
    message: String(w.message ?? ""),
  });
}

export function openWarningLabel(w: { kind: string; [k: string]: unknown }): string {
  return tCode("openWarning", w.kind, w.kind, {
    path: String(w.path ?? w.name ?? ""),
    detail: String(w.error ?? w.reason ?? w.detail ?? ""),
  });
}

export function importReasonLabel(r: string | { invalid: Record<string, unknown>[] }): string {
  if (typeof r === "string") return tCode("importReason", r, r);
  const kinds = r.invalid.map((x) => tCode("issue", String(x.kind), String(x.kind))).join(", ");
  return t("importReason.invalid", { issues: kinds });
}

export function logWarningLabel(code: string): string {
  return tCode("logWarning", code, code.replace(/_/g, " "));
}

// ----------------------------------------------------------------- errors

const ERROR_CODE_SET = new Set<string>(ERROR_CODES);

/** Readable text of any API error, in the current language. */
export function describeError(e: unknown): string {
  if (typeof e === "object" && e !== null && "kind" in e) {
    const err = e as api.ApiError;
    switch (err.kind) {
      case "invalid":
        return t("error.invalid", { issues: err.issues.map(issueLabel).join(" · ") });
      case "not_found":
        return t("error.not_found", { what: err.what });
      case "busy":
      case "cancelled":
      case "shutting_down":
        return t(`error.${err.kind}`);
      case "config_unavailable":
      case "invalid_input":
      case "io":
        return t(`error.${err.kind}`, { message: err.message });
      case "failed":
        if (ERROR_CODE_SET.has(err.code)) {
          return t(`errorCode.${err.code}` as Key, { message: err.message });
        }
        return t("error.failed", { message: err.message });
    }
  }
  if (e instanceof Error) return e.message;
  return String(e);
}

/** Counts of a finished run, short: "12 added · 3 updated · 1 error". */
export function countsSummary(c: api.RunCounts | null | undefined): string {
  if (!c) return "";
  const parts: string[] = [];
  if (c.added) parts.push(t("counts.added", { n: num(c.added) }));
  if (c.updated) parts.push(t("counts.updated", { n: num(c.updated) }));
  if (c.moved_to_deleted) parts.push(t("counts.movedAside", { n: num(c.moved_to_deleted) }));
  if (c.moved_to_versions) parts.push(t("counts.versions", { n: num(c.moved_to_versions) }));
  if (c.errors || c.failed) parts.push(tn("counts.errors", c.errors || c.failed));
  return parts.length ? parts.join(" · ") : t("counts.noChanges");
}

export type NextRunReasonKind =
  | "running"
  | "disabled"
  | "needs_review"
  | "first_run"
  | "manual"
  | "on_startup";

/** Why a setting has no next run (`next_run` is null), or null when it has one.
 *  Mirrors the backend: automation is off unless enabled, first run done and
 *  not needing review; manual and on-startup schedules have no clock time. */
export function nextRunReason(
  s: Pick<api.SettingSummary, "setting" | "next_run" | "running">,
): { kind: NextRunReasonKind; label: string; hint?: string } | null {
  if (s.next_run) return null;
  const st = s.setting;
  const make = (kind: NextRunReasonKind) => ({
    kind,
    label: t(`settings.nextNone.${kind}` as Key),
    ...(kind === "first_run" ? { hint: t("settings.nextNone.first_run_hint") } : {}),
  });
  if (s.running) return make("running");
  if (!st.enabled) return make("disabled");
  if (st.needs_review) return make("needs_review");
  if (!st.first_run_done) return make("first_run");
  if (st.schedule.type === "manual") return make("manual");
  if (st.schedule.type === "on_startup") return make("on_startup");
  return null;
}
