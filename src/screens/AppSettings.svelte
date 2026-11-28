<!-- App settings (spec ch.8, 9): auto-start, notifications, log retention,
     language, restore conflicts, free-space check; settings export/import;
     "Start again" when config.json could not be loaded; about. -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { router } from "../lib/stores/router.svelte";
  import { toast } from "../lib/stores/toasts.svelte";
  import { dialogs } from "../lib/stores/dialogs.svelte";
  import { i18n, setLanguage, t, tn, num } from "../lib/i18n/index.svelte";
  import { describeError, importReasonLabel } from "../lib/labels";
  import Notice from "../components/Notice.svelte";

  let view = $derived(app.appSettings);
  let st = $derived(view?.settings);
  let saving = $state(false);
  let includeDest = $state(true);
  let importResult = $state<api.ImportResult | null>(null);
  let resetPreview = $state<api.ResetReport | null>(null);
  let resetDone = $state<api.ResetReport | null>(null);
  let hostName = $state("");

  $effect(() => {
    hostName = view?.settings.host_name_override ?? "";
  });

  $effect(() => {
    if (app.configError && app.info?.can_reset_config) {
      api.resetConfigPreview().then((p) => (resetPreview = p)).catch(() => (resetPreview = null));
    }
  });

  async function patch(p: api.AppSettingsPatch) {
    saving = true;
    try {
      app.appSettings = await api.updateAppSettings(p);
      setLanguage(app.appSettings.settings.language);
    } catch (e) {
      toast.error(describeError(e));
      await app.refreshAppSettings();
    } finally {
      saving = false;
    }
  }

  const GB = 1024 * 1024 * 1024;

  async function doExport() {
    try {
      const path = await api.exportSettings(null, includeDest);
      if (path) toast.success(t("app.exported", { path }));
    } catch (e) {
      toast.error(describeError(e));
    }
  }

  async function doImport() {
    try {
      const r = await api.importSettings();
      if (!r) return;
      importResult = r;
      await app.refreshSettings();
      toast.success(t("app.imported", { n: num(r.added.length) }));
    } catch (e) {
      toast.error(describeError(e));
    }
  }

  function reviewsOf(id: string) {
    return importResult?.reviews.find((r) => r.setting_id === id)?.reasons ?? [];
  }

  async function startAgain() {
    const ok = await dialogs.confirm({
      title: t("config.resetTitle"),
      body: t("config.resetBody"),
      confirmLabel: t("config.resetConfirm"),
      danger: true,
    });
    if (!ok) return;
    try {
      resetDone = await api.resetConfig();
      app.configError = null;
      await Promise.all([app.refreshInfo(), app.refreshAppSettings(), app.refreshSettings(), app.refreshStatus()]);
      toast.success(t("config.resetDone"));
    } catch (e) {
      toast.error(describeError(e));
    }
  }
</script>

<div class="page">
  <div class="page-header"><h1>{t("app.title")}</h1></div>

  {#if app.configError}
    <section class="card">
      <h2>{t("config.unavailableTitle")}</h2>
      <Notice tone="error">
        <p>{t("config.unavailableBody")}</p>
        <p class="mono small-text">{app.configError}</p>
      </Notice>
      {#if app.info?.can_reset_config}
        <p>{t("config.resetIntro")}</p>
        {#if resetPreview}
          <ul>
            <li>{resetPreview.salvaged_from ? t("config.salvagedFrom", { path: resetPreview.salvaged_from }) : t("config.nothingSalvaged")}</li>
            <li>{resetPreview.owner_id_kept ? t("config.ownerKept") : t("config.ownerNew")}</li>
            <li>{tn("config.settingsToRecover", resetPreview.settings_recovered)}</li>
          </ul>
        {/if}
        <button class="danger" onclick={startAgain}>{t("config.resetConfirm")}</button>
      {:else}
        <p class="muted">{t("config.cannotReset")}</p>
      {/if}
    </section>
  {/if}

  {#if resetDone}
    <Notice tone="success" title={t("config.resetDone")}>
      <p>{tn("config.settingsRecovered", resetDone.settings_recovered)}
        {resetDone.settings_recovered ? t("config.reviewRecovered") : ""}</p>
      {#if resetDone.settings_recovered}<button class="small" onclick={() => router.go({ name: "settings" })}>{t("nav.settings")}</button>{/if}
    </Notice>
  {/if}

  {#if st && view}
    <section class="card">
      <h2>{t("app.general")}</h2>
      <div class="field">
        <label class="check">
          <input type="checkbox" checked={st.auto_start} disabled={saving} onchange={(e) => void patch({ auto_start: (e.currentTarget as HTMLInputElement).checked })} />
          <span>{t("app.autoStart")}</span>
        </label>
        <span class="hint">
          {t("app.autoStartHint")}
          {#if view.autostart_os_enabled !== null && view.autostart_os_enabled !== st.auto_start}
            <br /><span class="warn-text">{t("app.autoStartMismatch")}</span>
          {/if}
        </span>
      </div>
      <div class="grid2">
        <div class="field">
          <label for="a-lang">{t("app.language")}</label>
          <select id="a-lang" value={st.language} onchange={(e) => void patch({ language: (e.currentTarget as HTMLSelectElement).value as api.Language })}>
            <option value="auto">{t("app.languageAuto", { lang: i18n.autoLang === "ja" ? "日本語" : "English" })}</option>
            <option value="en">English</option>
            <option value="ja">日本語</option>
          </select>
          <span class="hint">{t("app.languageHint")}</span>
        </div>
        <div class="field">
          <label for="a-notif">{t("app.notifications")}</label>
          <select id="a-notif" value={st.notification} onchange={(e) => void patch({ notification: (e.currentTarget as HTMLSelectElement).value as api.NotificationLevel })}>
            <option value="all">{t("app.notifAll")}</option>
            <option value="failures_only">{t("app.notifFailures")}</option>
            <option value="none">{t("app.notifNone")}</option>
          </select>
        </div>
        <div class="field">
          <label for="a-logs">{t("app.logRetention")}</label>
          <div class="row">
            <input id="a-logs" type="number" min="1" class="short" value={st.log_retention_days}
              onchange={(e) => void patch({ log_retention_days: Math.max(1, Math.floor(Number((e.currentTarget as HTMLInputElement).value) || 1)) })} />
            <span>{t("edit.days")}</span>
          </div>
          <span class="hint">{t("app.logRetentionHint")}</span>
        </div>
        <div class="field">
          <label for="a-conflict">{t("app.restoreConflict")}</label>
          <select id="a-conflict" value={st.restore_conflict} onchange={(e) => void patch({ restore_conflict: (e.currentTarget as HTMLSelectElement).value as api.RestoreConflict })}>
            <option value="confirm">{t("app.conflictConfirm")}</option>
            <option value="overwrite">{t("app.conflictOverwrite")}</option>
            <option value="skip">{t("app.conflictSkip")}</option>
          </select>
          <span class="hint">{t("app.restoreConflictHint")}</span>
        </div>
      </div>
      <div class="field">
        <label class="check">
          <input type="checkbox" checked={st.free_space_check} onchange={(e) => void patch({ free_space_check: (e.currentTarget as HTMLInputElement).checked })} />
          <span>{t("app.freeSpace")}</span>
        </label>
        {#if st.free_space_check}
          <div class="row">
            <label for="a-free">{t("app.freeSpaceMin")}</label>
            <input id="a-free" type="number" min="0" step="0.5" class="short" value={Math.round((st.min_free_bytes / GB) * 10) / 10}
              onchange={(e) => void patch({ min_free_bytes: Math.max(0, Math.round(Number((e.currentTarget as HTMLInputElement).value) * GB)) })} />
            <span>GB</span>
          </div>
        {/if}
      </div>
      <div class="field">
        <label for="a-host">{t("app.hostName")}</label>
        <div class="row">
          <input id="a-host" type="text" bind:value={hostName} placeholder={view.host_name} />
          <button onclick={() => void patch({ host_name_override: hostName.trim() })} disabled={(st.host_name_override ?? "") === hostName.trim()}>{t("common.apply")}</button>
        </div>
        <span class="hint">{t("app.hostNameHint", { name: view.host_name })}</span>
      </div>
    </section>

    <section class="card">
      <h2>{t("app.transfer")}</h2>
      <p class="muted">{t("app.transferIntro")}</p>
      <div class="row">
        <label class="check">
          <input type="checkbox" bind:checked={includeDest} />
          <span>{t("app.includeDest")}</span>
        </label>
      </div>
      <div class="row buttons">
        <button onclick={doExport} disabled={!app.settings.length}>{t("app.export")}…</button>
        <button onclick={doImport}>{t("app.import")}…</button>
      </div>
      {#if importResult}
        <h3 class="sub">{t("app.importResult", { n: num(importResult.added.length) })}</h3>
        {#if importResult.added.length}
          <table class="list">
            <thead><tr><th>{t("settings.name")}</th><th>{t("app.importState")}</th></tr></thead>
            <tbody>
              {#each importResult.added as s (s.id)}
                {@const reasons = reviewsOf(s.id)}
                <tr>
                  <td><button class="link" onclick={() => router.go({ name: "edit", id: s.id })}>{s.name}</button></td>
                  <td>
                    {#if reasons.length}
                      <span class="warn-text">{t("app.importNeedsReview")}</span>
                      <ul class="reasons">{#each reasons as r, i (i)}<li>{importReasonLabel(r)}</li>{/each}</ul>
                    {:else}
                      {t("app.importReady")}
                    {/if}
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
          <p class="muted small-text">{t("app.importNote")}</p>
        {/if}
      {/if}
    </section>
  {/if}

  {#if app.info}
    <section class="card">
      <h2>{t("app.about")}</h2>
      <dl class="kv">
        <dt>{t("app.version")}</dt><dd>{app.info.version}</dd>
        <dt>{t("app.platform")}</dt><dd>{app.info.platform}</dd>
        <dt>{t("app.configDir")}</dt><dd class="path">{app.info.config_dir}</dd>
      </dl>
      {#if app.info.warnings.length}
        <Notice tone="warning" title={t("app.loadWarnings")}>
          <ul>{#each app.info.warnings as w, i (i)}<li>{w}</li>{/each}</ul>
        </Notice>
      {/if}
      <p class="muted small-text">{t("app.offline")}</p>
      <p class="muted small-text">{t("app.readme")} <span class="mono">README.md</span></p>
    </section>
  {/if}
</div>

<style>
  .grid2 {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
    gap: 4px 24px;
  }
  .short {
    width: 100px;
  }
  .buttons {
    margin-top: 10px;
  }
  .sub {
    margin: 16px 0 8px;
  }
  .reasons {
    margin: 2px 0 0;
    padding-left: 18px;
    font-size: 0.9em;
  }
  .warn-text {
    color: var(--warn);
  }
  .card {
    max-width: 860px;
  }
</style>
