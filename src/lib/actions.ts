// User actions shared by several screens (run, follow-ups after a failed
// run, take over, start a new backup), with their feedback.

import * as api from "./api";
import { app } from "./stores/app.svelte";
import { router } from "./stores/router.svelte";
import { toast, type ToastAction } from "./stores/toasts.svelte";
import { dialogs } from "./stores/dialogs.svelte";
import { t } from "./i18n/index.svelte";
import { describeError, resultLabel, countsSummary, repoPathLabel } from "./labels";

export async function guarded<T>(f: () => Promise<T>): Promise<T | undefined> {
  try {
    return await f();
  } catch (e) {
    toast.error(describeError(e));
    return undefined;
  }
}

export async function runNow(id: string, show = true) {
  const queued = await guarded(() => api.runNow(id));
  if (queued === undefined) return;
  if (!queued) toast.info(t("run.alreadyQueued", { name: app.settingName(id) }));
  else if (show) await router.go({ name: "running" });
}

export async function runAll() {
  const queued = await guarded(() => api.runAll());
  if (queued === undefined) return;
  if (!queued) toast.info(t("run.nothingToRun"));
  else await router.go({ name: "running" });
}

export async function takeOver(id: string) {
  const ok = await guarded(() => api.takeOver(id));
  if (ok) toast.success(t("run.takenOver", { name: app.settingName(id) }));
  app.dataVersion++;
}

/** "Forget this repository" after a confirmation (spec 11.6). */
export async function forgetRepository(id: string, repoPath: string): Promise<boolean> {
  const ok = await dialogs.confirm({
    title: t("forget.title", { repo: repoPathLabel(repoPath) }),
    body: t("forget.body"),
    confirmLabel: t("forget.confirm"),
    danger: true,
  });
  if (!ok) return false;
  const done = await guarded(() => api.forgetRepository(id, repoPath));
  if (done === undefined) return false;
  toast.success(t("forget.done", { repo: repoPathLabel(repoPath) }));
  app.dataVersion++;
  return true;
}

export async function startNewBackup(id: string, inPlace: boolean, suggested?: string | null) {
  let name: string | null = null;
  if (!inPlace) {
    const s = app.setting(id)?.setting;
    name = await dialogs.ask({
      title: t("newBackup.askTitle"),
      body: t("newBackup.askBody"),
      confirmLabel: t("newBackup.askConfirm"),
      input: { label: t("edit.projectName"), value: suggested ?? `${s?.project_name ?? "backup"}-2` },
    });
    if (name === null) return;
    name = name.trim();
  }
  const r = await guarded(() => api.startNewBackup(id, name));
  if (r) toast.success(t("newBackup.done", { name: r.project_name }));
  await app.refreshSettings();
}

/** Uses another project name for the first run (name taken at the destination). */
export async function useSuggestedName(id: string, suggested: string) {
  const s = app.setting(id)?.setting;
  if (!s) return;
  const plain = JSON.parse(JSON.stringify(s)) as api.BackupSetting;
  const r = await guarded(() => api.saveSetting({ ...plain, project_name: suggested }));
  if (r?.saved) toast.success(t("newBackup.renamed", { name: suggested }));
  await app.refreshSettings();
}

/** Buttons that fix what made a run fail (spec 11.20 table). */
export function followUps(settingId: string, reason: { kind: string; [k: string]: unknown } | string | null, suggested?: string | null): ToastAction[] {
  const kind = typeof reason === "string" ? reason : reason?.kind;
  const sug =
    suggested ?? (typeof reason === "object" && reason && typeof reason.suggested_name === "string" ? reason.suggested_name : null);
  switch (kind) {
    case "owned_by_other_pc":
      return [{ label: t("followUp.takeOver"), run: () => void takeOver(settingId) }];
    case "identity_missing":
      return [
        { label: t("followUp.newInPlace"), run: () => void startNewBackup(settingId, true) },
        { label: t("followUp.newName"), run: () => void startNewBackup(settingId, false) },
      ];
    case "identity_mismatch":
    case "identity_corrupt":
      return [{ label: t("followUp.newName"), run: () => void startNewBackup(settingId, false) }];
    case "name_taken":
    case "foreign_content":
      return sug ? [{ label: t("followUp.useName", { name: sug }), run: () => void useSuggestedName(settingId, sug) }] : [];
    case "encryption_not_set_up":
      return [{ label: t("followUp.runManually"), run: () => void runNow(settingId) }];
    default:
      return [];
  }
}

const SILENT = new Set(["disabled", "previous_run_active", "first_run_required", "paused"]);

/** Toast for a finished run (manual runs and anything that needs attention). */
export function announceFinished(f: api.RunFinishedEvent) {
  const o = f.outcome;
  const name = o.setting_name;
  const actions = followUps(o.setting_id, o.reason, o.attention.suggested_name);
  const reason = o.reason?.kind ?? null;
  // Silent outcomes of unattended runs (11.9) are not announced.
  if (o.trigger !== "manual" && o.status === "skipped" && reason && SILENT.has(reason)) return;
  if (reason === "cancelled_by_user") {
    toast.info(t("run.cancelled", { name }));
    return;
  }
  const text = t("run.finished", {
    name,
    result: resultLabel({ status: o.status, reason }),
    counts: o.report ? countsSummary(o.report.counts) : "",
  });
  actions.push({ label: t("run.showHistory"), run: () => void router.go({ name: "history", settingId: o.setting_id }) });
  const kind = o.status === "success" ? "success" : o.status === "skipped" || o.status === "cancelled" ? "info" : o.status === "partial_failure" ? "warning" : "error";
  if (o.status === "success" && o.trigger !== "manual") return; // quiet for unattended successes
  toast.push(kind, text, actions);
}
