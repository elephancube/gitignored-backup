// Which screen is shown. No URLs: the webview may not navigate (11.17).

export type View =
  | { name: "dashboard" }
  | { name: "settings" }
  | { name: "edit"; id: string | null; draft?: import("../api").BackupSetting; issues?: import("../api").Issue[] }
  | { name: "preview"; id: string }
  | { name: "running" }
  | { name: "history"; settingId: string | null; log?: import("../api").LogRef }
  | { name: "app-settings" }
  | { name: "restore"; settingId: string | null };

class Router {
  view = $state<View>({ name: "dashboard" });
  /** Asked before leaving (unsaved edits); false keeps the view. */
  guard: (() => boolean | Promise<boolean>) | null = null;

  async go(v: View) {
    if (this.guard && !(await this.guard())) return;
    this.guard = null;
    this.view = v;
    queueMicrotask(() => document.getElementById("main")?.focus({ preventScroll: true }));
  }
}

export const router = new Router();
