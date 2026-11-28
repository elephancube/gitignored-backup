// App-wide state over api.ts: fetched once on start and kept current by the
// backend events (status, settings, runs, prompts, restore progress).

import * as api from "../api";
import { setLanguage, setOsLanguage } from "../i18n/index.svelte";
import { toast } from "./toasts.svelte";
import { describeError } from "../labels";

class AppState {
  info = $state<api.AppInfo | null>(null);
  status = $state<api.Status | null>(null);
  settings = $state<api.SettingSummary[]>([]);
  settingsLoaded = $state(false);
  appSettings = $state<api.AppSettingsView | null>(null);
  /** The config could not be loaded (the backend refuses most commands). */
  configError = $state<string | null>(null);
  /** Work started by the worker (cleared when it finishes). */
  started = $state<api.RunStartedEvent | null>(null);
  progress = $state<api.RunProgressEvent | null>(null);
  lastFinished = $state<api.RunFinishedEvent | null>(null);
  prompt = $state<api.ConfirmEvent | null>(null);
  restoreProgress = $state<api.RestoreProgressEvent | null>(null);
  /** A restore is executing on the worker (its session must stay open). */
  restoreRunning = $state(false);
  /** The last restore result, kept until dismissed (it may warn about kept
   * files that Git does not ignore). */
  lastRestore = $state<{ report: api.RestoreReport; backup: string; target: string; at: string } | null>(null);
  /** Bumped when runs finish or attention changes: views refetch. */
  dataVersion = $state(0);

  settingName(id: string | null | undefined): string {
    if (!id) return "";
    return this.settings.find((s) => s.setting.id === id)?.setting.name ?? id.slice(0, 8);
  }

  setting(id: string | null | undefined): api.SettingSummary | undefined {
    return this.settings.find((s) => s.setting.id === id);
  }

  get busy(): boolean {
    return !!this.status?.current;
  }

  async refreshSettings() {
    try {
      this.settings = await api.listSettings();
      this.configError = null;
    } catch (e) {
      if (isConfigUnavailable(e)) this.configError = (e as { message: string }).message;
      else toast.error(describeError(e));
    } finally {
      this.settingsLoaded = true;
    }
  }

  async refreshStatus() {
    try {
      this.status = await api.getStatus();
    } catch {
      /* the status bar keeps the last one */
    }
  }

  async refreshAppSettings() {
    try {
      this.appSettings = await api.getAppSettings();
      setLanguage(this.appSettings.settings.language);
    } catch (e) {
      if (isConfigUnavailable(e)) this.configError = (e as { message: string }).message;
    }
  }

  async refreshInfo() {
    try {
      this.info = await api.appInfo();
      setOsLanguage(this.info.os_language);
      if (this.info.config_error) this.configError = this.info.config_error;
    } catch {
      /* shown elsewhere */
    }
  }

  async refreshPrompt() {
    try {
      this.prompt = await api.pendingConfirmation();
    } catch {
      /* none */
    }
  }

  async start(): Promise<() => void> {
    const subs = [
      api.on("status-changed", (s) => {
        this.status = s;
      }),
      api.on("config-changed", () => {
        void this.refreshSettings();
        void this.refreshAppSettings();
        this.dataVersion++;
      }),
      api.on("attention-changed", () => {
        this.dataVersion++;
      }),
      api.on("run-started", (e) => {
        this.started = e;
        this.progress = null;
      }),
      api.on("run-progress", (p) => {
        this.progress = p;
      }),
      api.on("run-finished", (f) => {
        this.lastFinished = f;
        this.started = null;
        this.progress = null;
        this.dataVersion++;
        void this.refreshSettings();
      }),
      api.on("confirm-request", (c) => {
        this.prompt = c;
      }),
      api.on("confirm-closed", (c) => {
        if (this.prompt?.id === c.id) this.prompt = null;
      }),
      api.on("restore-progress", (p) => {
        this.restoreProgress = p;
      }),
    ];
    // Listen first, so that a prompt sent meanwhile is not missed.
    await Promise.all(subs);
    await Promise.all([this.refreshInfo(), this.refreshAppSettings()]);
    await Promise.all([this.refreshSettings(), this.refreshStatus(), this.refreshPrompt()]);
    // Unlistening is asynchronous; a listener that is already gone is fine.
    return () => subs.forEach((u) => void u.then((f) => Promise.resolve().then(f)).catch(() => {}));
  }
}

export function isConfigUnavailable(e: unknown): boolean {
  return typeof e === "object" && e !== null && (e as { kind?: string }).kind === "config_unavailable";
}

export const app = new AppState();
