<!-- The app shell: sidebar navigation, the current screen, the status bar,
     run prompts, dialogs and toasts. -->
<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { app } from "./lib/stores/app.svelte";
  import { router, type View } from "./lib/stores/router.svelte";
  import { t, num } from "./lib/i18n/index.svelte";
  import { announceFinished } from "./lib/actions";
  import Icon, { type IconName } from "./components/Icon.svelte";
  import StatusBar from "./components/StatusBar.svelte";
  import ConfirmHost from "./components/ConfirmHost.svelte";
  import DialogHost from "./components/DialogHost.svelte";
  import Toasts from "./components/Toasts.svelte";
  import Notice from "./components/Notice.svelte";
  import Dashboard from "./screens/Dashboard.svelte";
  import SettingsList from "./screens/SettingsList.svelte";
  import EditSetting from "./screens/EditSetting.svelte";
  import Preview from "./screens/Preview.svelte";
  import Running from "./screens/Running.svelte";
  import History from "./screens/History.svelte";
  import AppSettings from "./screens/AppSettings.svelte";
  import Restore from "./screens/Restore.svelte";

  type NavName = "dashboard" | "settings" | "running" | "history" | "restore" | "app-settings";
  const nav: { name: NavName; icon: IconName; label: () => string; view: () => View }[] = [
    { name: "dashboard", icon: "dashboard", label: () => t("nav.dashboard"), view: () => ({ name: "dashboard" }) },
    { name: "settings", icon: "settings", label: () => t("nav.settings"), view: () => ({ name: "settings" }) },
    { name: "running", icon: "running", label: () => t("nav.running"), view: () => ({ name: "running" }) },
    { name: "history", icon: "history", label: () => t("nav.history"), view: () => ({ name: "history", settingId: null }) },
    { name: "restore", icon: "restore", label: () => t("nav.restore"), view: () => ({ name: "restore", settingId: null }) },
    { name: "app-settings", icon: "app", label: () => t("nav.appSettings"), view: () => ({ name: "app-settings" }) },
  ];

  let current = $derived.by((): NavName => {
    const n = router.view.name;
    if (n === "edit" || n === "preview") return "settings";
    return n;
  });

  let reviewCount = $derived(app.settings.filter((s) => s.setting.needs_review).length);

  onMount(() => {
    let stop: (() => void) | undefined;
    void app.start().then((s) => (stop = s));
    return () => stop?.();
  });

  // A toast when a run ends (the Running screen shows the details).
  let announced: unknown = null;
  $effect(() => {
    const f = app.lastFinished;
    if (f && f !== announced) {
      announced = f;
      untrack(() => announceFinished(f));
    }
  });
</script>

<div class="shell">
  <nav class="sidebar" aria-label={t("nav.label")}>
    <div class="brand">
      <Icon name="folder" size={18} />
      <span>gitignored-backup</span>
    </div>
    <ul>
      {#each nav as item (item.name)}
        <li>
          <button
            class="nav-item"
            aria-current={current === item.name ? "page" : undefined}
            title={item.label()}
            onclick={() => router.go(item.view())}
          >
            <Icon name={item.icon} size={18} />
            <span class="label">{item.label()}</span>
            {#if item.name === "running" && app.status?.current}
              <span class="dot"><span class="visually-hidden">{t("status.running")}</span></span>
            {/if}
            {#if item.name === "settings" && reviewCount}
              <span class="count" title={t("settings.needsReview")}>{num(reviewCount)}<span class="visually-hidden"> {t("settings.needsReview")}</span></span>
            {/if}
          </button>
        </li>
      {/each}
    </ul>
  </nav>

  <main id="main" tabindex="-1">
    {#if app.configError && router.view.name !== "app-settings"}
      <div class="config-error">
        <Notice tone="error" title={t("config.unavailableTitle")}>
          <p>{t("config.unavailableBody")}</p>
          <p class="mono small-text">{app.configError}</p>
          <button class="small" onclick={() => router.go({ name: "app-settings" })}>{t("config.goToRecovery")}</button>
        </Notice>
      </div>
    {/if}
    {#key router.view}
      {#if router.view.name === "dashboard"}
        <Dashboard />
      {:else if router.view.name === "settings"}
        <SettingsList />
      {:else if router.view.name === "edit"}
        <EditSetting id={router.view.id} draft={router.view.draft} initialIssues={router.view.issues} />
      {:else if router.view.name === "preview"}
        <Preview id={router.view.id} />
      {:else if router.view.name === "running"}
        <Running />
      {:else if router.view.name === "history"}
        <History settingId={router.view.settingId} log={router.view.log} />
      {:else if router.view.name === "app-settings"}
        <AppSettings />
      {:else if router.view.name === "restore"}
        <Restore settingId={router.view.settingId} />
      {/if}
    {/key}
  </main>

  <div class="status-area"><StatusBar /></div>
</div>

<ConfirmHost />
<DialogHost />
<Toasts />

<style>
  .shell {
    display: grid;
    grid-template-columns: 200px minmax(0, 1fr);
    grid-template-rows: minmax(0, 1fr) auto;
    height: 100vh;
    overflow: hidden;
  }
  .sidebar {
    grid-row: 1;
    background: var(--bg-sidebar);
    border-right: 1px solid var(--border);
    padding: 12px 8px;
    overflow: auto;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 8px;
    font-weight: 600;
    padding: 4px 10px 14px;
    color: var(--text-2);
    font-size: 0.92em;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 2px;
  }
  .nav-item {
    width: 100%;
    justify-content: flex-start;
    gap: 10px;
    border: none;
    background: transparent;
    padding: 7px 10px;
    min-height: 36px;
    position: relative;
  }
  .nav-item:hover {
    background: var(--surface-hover);
  }
  .nav-item[aria-current="page"] {
    background: var(--surface);
    font-weight: 600;
    box-shadow: inset 3px 0 0 var(--accent);
  }
  .label {
    flex: 1;
    text-align: left;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--accent);
  }
  .count {
    font-size: 0.78em;
    min-width: 18px;
    padding: 0 5px;
    border-radius: 9px;
    background: var(--warn-soft);
    color: var(--warn);
    border: 1px solid var(--warn);
  }
  main {
    grid-row: 1;
    overflow: auto;
    outline: none;
    min-width: 0;
  }
  .config-error {
    padding: 16px 24px 0;
  }
  .status-area {
    grid-column: 1 / -1;
    grid-row: 2;
    min-width: 0;
  }
  @media (max-width: 900px) {
    .shell {
      grid-template-columns: 56px minmax(0, 1fr);
    }
    .label,
    .brand span {
      display: none;
    }
    .count {
      position: absolute;
      top: 2px;
      right: 2px;
    }
    .nav-item {
      justify-content: center;
      padding: 8px;
    }
    .dot {
      position: absolute;
      top: 6px;
      right: 8px;
    }
  }
</style>
