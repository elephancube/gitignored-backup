<!-- Settings list (spec ch.8): every backup setting with its destination,
     mode, next run and last result; Run all / Add; per-row actions. -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { router } from "../lib/stores/router.svelte";
  import { toast } from "../lib/stores/toasts.svelte";
  import { dialogs } from "../lib/stores/dialogs.svelte";
  import { t, dateTime } from "../lib/i18n/index.svelte";
  import { modeLabel, scheduleLabel, describeError, nextRunReason } from "../lib/labels";
  import { runNow, runAll, guarded, followUps } from "../lib/actions";
  import StatusBadge from "../components/StatusBadge.svelte";
  import Icon from "../components/Icon.svelte";
  import Notice from "../components/Notice.svelte";
  import { menu } from "../lib/menu";

  let adding = $state(false);

  async function add() {
    adding = true;
    try {
      const target = await api.pickFolder("target");
      if (!target) return;
      const dest = await api.pickFolder("destination");
      if (!dest) return;
      const r = await api.createSetting(target, dest);
      await app.refreshSettings();
      if (r.saved) {
        toast.success(t("settings.created", { name: r.setting.name }));
        await router.go({ name: "edit", id: r.setting.id, issues: r.issues });
      } else {
        await router.go({ name: "edit", id: null, draft: r.setting, issues: r.issues });
      }
    } catch (e) {
      toast.error(describeError(e));
    } finally {
      adding = false;
    }
  }

  async function toggle(s: api.SettingSummary, enabled: boolean) {
    const r = await guarded(() => api.setSettingEnabled(s.setting.id, enabled));
    if (!r) {
      await app.refreshSettings();
      return;
    }
    await app.refreshSettings();
  }

  async function duplicate(s: api.SettingSummary) {
    const r = await guarded(() => api.duplicateSetting(s.setting.id));
    if (!r) return;
    await app.refreshSettings();
    if (r.saved) toast.success(t("settings.duplicated", { name: r.setting.name }));
    else await router.go({ name: "edit", id: null, draft: r.setting, issues: r.issues });
  }

  async function remove(s: api.SettingSummary) {
    const ok = await dialogs.confirm({
      title: t("settings.deleteTitle", { name: s.setting.name }),
      body: t("settings.deleteBody"),
      detail: s.setting.dest_root,
      confirmLabel: t("settings.deleteConfirm"),
      danger: true,
    });
    if (!ok) return;
    const r = await guarded(() => api.deleteSetting(s.setting.id));
    if (r !== undefined) toast.success(t("settings.deleted", { name: s.setting.name }));
    await app.refreshSettings();
  }

  async function cleanup(s: api.SettingSummary) {
    // The prompt (OrphanCleanup) lists the candidates; the call returns when done.
    const o = await guarded(() => api.cleanUpOrphans(s.setting.id));
    if (o && o.reason?.kind === "nothing_to_clean_up") toast.info(t("settings.nothingToClean", { name: s.setting.name }));
  }

  let menuFor = $state<string | null>(null);
  let menuTrigger = $state<HTMLElement | null>(null);
</script>

<svelte:window onclick={() => (menuFor = null)} />

<div class="page">
  <div class="page-header">
    <h1>{t("settings.title")}</h1>
    <div class="actions">
      <button onclick={() => void runAll()} disabled={!app.settings.some((s) => s.setting.enabled)}>
        <Icon name="play" size={14} /> {t("settings.runAll")}
      </button>
      <button class="primary" onclick={add} disabled={adding || !!app.configError}>
        <Icon name="plus" size={14} /> {t("settings.add")}
      </button>
    </div>
  </div>

  <p class="muted intro">{t("settings.intro")}</p>

  {#if !app.settings.length && app.settingsLoaded}
    <div class="card empty">
      <p>{t("settings.empty")}</p>
      <button class="primary" onclick={add} disabled={adding || !!app.configError}><Icon name="plus" size={14} /> {t("settings.add")}</button>
    </div>
  {:else}
    <div class="card table-card">
      <table class="list">
        <thead>
          <tr>
            <th class="col-toggle"><span class="visually-hidden">{t("settings.enabled")}</span></th>
            <th class="c-name">{t("settings.name")}</th>
            <th class="c-dest">{t("settings.destination")}</th>
            <th class="c-mode">{t("settings.mode")}</th>
            <th class="c-next">{t("settings.nextRun")}</th>
            <th class="c-last">{t("settings.lastResult")}</th>
            <th class="c-actions"><span class="visually-hidden">{t("settings.actions")}</span></th>
          </tr>
        </thead>
        <tbody>
          {#each app.settings as s (s.setting.id)}
            {@const st = s.setting}
            <tr class:disabled={!st.enabled}>
              <td class="col-toggle">
                <label class="switch" title={st.enabled ? t("settings.enabled") : t("settings.disabled")}>
                  <input
                    type="checkbox"
                    role="switch"
                    checked={st.enabled}
                    aria-label={t("settings.enabledFor", { name: st.name })}
                    onchange={(e) => void toggle(s, (e.currentTarget as HTMLInputElement).checked)}
                  />
                </label>
              </td>
              <td>
                <button class="link name" onclick={() => router.go({ name: "edit", id: st.id })}>{st.name}</button>
                <div class="muted small-text path ellipsis" title={st.target_folder}>{st.target_folder}</div>
                <div class="tags">
                  {#if st.needs_review}<span class="tag warn"><Icon name="warning" size={12} /> {t("settings.needsReview")}</span>{/if}
                  {#if st.encryption !== "off"}<span class="tag"><Icon name="lock" size={12} /> {t(`encryption.policy.${st.encryption}`)}</span>{/if}
                  {#if s.watching}<span class="tag"><Icon name="eye" size={12} /> {t("settings.watching")}</span>{/if}
                  {#if s.watch_error}<span class="tag warn" title={s.watch_error}><Icon name="warning" size={12} /> {t("settings.watchError")}</span>{/if}
                </div>
              </td>
              <td class="path-cell">
                <div class="path ellipsis" title={st.dest_root}>{st.dest_root}</div>
                <div class="muted small-text">{t("settings.projectFolder", { name: st.project_name })}</div>
              </td>
              <td>{modeLabel(st.mode)}</td>
              <td>
                {#if s.next_run}
                  <div>{dateTime(s.next_run)}</div>
                {:else}
                  {@const why = nextRunReason(s)}
                  {#if why?.kind === "first_run"}
                    <span class="tag info" title={why.hint}><Icon name="info" size={12} /> {why.label}</span>
                  {:else if why}
                    <div class="muted">{why.label}</div>
                  {:else}
                    <div>{t("settings.noNextRun")}</div>
                  {/if}
                {/if}
                <div class="muted small-text">{scheduleLabel(st.schedule)}</div>
              </td>
              <td>
                <StatusBadge status={s.last_result?.status} reason={s.last_result?.reason} running={s.running} compact />
                {#if s.last_result}<div class="muted small-text nowrap">{dateTime(s.last_result.at)}</div>{/if}
                {#each followUps(st.id, s.last_result?.reason ?? null) as f, i (i)}
                  <button class="small fu" onclick={f.run}>{f.label}</button>
                {/each}
              </td>
              <td class="actions-cell">
                <div class="row nowrap">
                  <button class={st.first_run_done || s.running ? "small" : "small primary"} onclick={() => void runNow(st.id)} disabled={!!app.configError}>
                    <Icon name="play" size={12} /> {t("settings.runNow")}
                  </button>
                  <div class="menu-wrap">
                    <button
                      class="small"
                      aria-haspopup="menu"
                      aria-expanded={menuFor === st.id}
                      aria-label={t("settings.moreFor", { name: st.name })}
                      onclick={(e) => {
                        e.stopPropagation();
                        menuTrigger = e.currentTarget as HTMLElement;
                        menuFor = menuFor === st.id ? null : st.id;
                      }}>⋯</button
                    >
                    {#if menuFor === st.id}
                      <div class="menu" role="menu" aria-label={t("settings.moreFor", { name: st.name })} use:menu={{ close: () => (menuFor = null), trigger: menuTrigger }}>
                        <button role="menuitem" tabindex="-1" class="ghost" onclick={() => router.go({ name: "preview", id: st.id })}><Icon name="search" size={14} /> {t("settings.preview")}</button>
                        <button role="menuitem" tabindex="-1" class="ghost" onclick={() => router.go({ name: "edit", id: st.id })}><Icon name="edit" size={14} /> {t("settings.edit")}</button>
                        <button role="menuitem" tabindex="-1" class="ghost" onclick={() => void duplicate(s)}><Icon name="copy" size={14} /> {t("settings.duplicate")}</button>
                        <button role="menuitem" tabindex="-1" class="ghost" onclick={() => router.go({ name: "history", settingId: st.id })}><Icon name="history" size={14} /> {t("settings.history")}</button>
                        <button role="menuitem" tabindex="-1" class="ghost" onclick={() => router.go({ name: "restore", settingId: st.id })} disabled={!st.backup_id}><Icon name="restore" size={14} /> {t("settings.restore")}</button>
                        {#if st.mode === "overwrite"}
                          <button role="menuitem" tabindex="-1" class="ghost" onclick={() => void cleanup(s)} disabled={!st.first_run_done} title={st.first_run_done ? "" : t("settings.cleanupNeedsBackup")}><Icon name="broom" size={14} /> {t("settings.cleanup")}</button>
                        {/if}
                        <button role="menuitem" tabindex="-1" class="ghost danger-text" onclick={() => void remove(s)}><Icon name="trash" size={14} /> {t("settings.delete")}</button>
                      </div>
                    {/if}
                  </div>
                </div>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    {#if app.settings.some((s) => s.setting.needs_review)}
      <div class="after"><Notice tone="warning">{t("settings.reviewHint")}</Notice></div>
    {/if}
  {/if}
</div>

<style>
  .intro {
    margin: -8px 0 14px;
  }
  .table-card {
    padding: 0;
    overflow: visible;
  }
  .table-card table {
    table-layout: fixed;
  }
  .table-card td {
    overflow: hidden;
  }
  .table-card td:has(.menu-wrap) {
    overflow: visible;
  }
  .c-name {
    width: 26%;
  }
  .c-dest {
    width: 22%;
  }
  .c-mode {
    width: 11%;
  }
  .c-next {
    width: 15%;
  }
  .c-last {
    width: 16%;
  }
  .c-actions {
    width: 150px;
  }
  tr.disabled td:not(.col-toggle):not(.actions-cell) {
    opacity: 0.65;
  }
  .col-toggle {
    width: 44px;
    text-align: center;
  }
  .name {
    font-weight: 600;
    font-size: 1em;
    text-align: left;
  }

  .tags {
    display: flex;
    gap: 4px;
    flex-wrap: wrap;
    margin-top: 3px;
  }
  .tag {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    font-size: 0.78em;
    padding: 0 6px;
    border-radius: 3px;
    background: var(--muted-soft);
    color: var(--text-2);
  }
  .tag.info {
    background: var(--info-soft);
    color: var(--info);
    font-weight: 600;
  }
  .tag.warn {
    background: var(--warn-soft);
    color: var(--warn);
  }
  .fu {
    margin-top: 4px;
    display: flex;
  }
  .actions-cell {
    text-align: right;
    width: 1%;
  }
  .menu-wrap {
    position: relative;
  }
  .menu {
    position: absolute;
    right: 0;
    top: 30px;
    z-index: 20;
    display: grid;
    min-width: 240px;
    padding: 4px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
  }
  .menu button {
    justify-content: flex-start;
  }
  .danger-text {
    color: var(--danger);
  }
  .empty {
    text-align: center;
  }
  .after {
    margin-top: 12px;
  }
</style>
