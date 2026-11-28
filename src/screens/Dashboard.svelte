<!-- Dashboard (home, spec ch.8): summary, daily chart, per-setting status,
     attention list and the latest runs. -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { router } from "../lib/stores/router.svelte";
  import { t, tn, num, delta, bytes, dateTime, relative } from "../lib/i18n/index.svelte";
  import { describeError, resultLabel, nextRunReason } from "../lib/labels";
  import { runAll, followUps } from "../lib/actions";
  import DailyChart from "../components/DailyChart.svelte";
  import StatusBadge from "../components/StatusBadge.svelte";
  import Notice from "../components/Notice.svelte";
  import Icon, { type IconName } from "../components/Icon.svelte";

  let days = $state<7 | 30 | 90>(30);
  let scope = $state<string>("");
  let data = $state<api.Dashboard | null>(null);
  let error = $state("");
  let loading = $state(true);

  // Only the newest request is applied (the period or scope may change
  // while an older one is still on its way).
  let seq = 0;
  async function load() {
    const my = ++seq;
    try {
      const d = await api.dashboard(scope || null, days);
      if (my !== seq) return;
      data = d;
      error = "";
    } catch (e) {
      if (my === seq) error = describeError(e);
    } finally {
      if (my === seq) loading = false;
    }
  }

  $effect(() => {
    // Refetch when the period, the scope or the data change.
    void days;
    void scope;
    void app.dataVersion;
    void load();
  });

  interface AttnRow {
    icon: IconName;
    tone: "error" | "warning" | "info";
    text: string;
    settingId?: string;
    actions: { label: string; run: () => void }[];
  }

  let attention = $derived.by((): AttnRow[] => {
    const rows: AttnRow[] = [];
    const hist = (id: string) => ({
      label: t("dash.openHistory"),
      run: () => void router.go({ name: "history", settingId: id }),
    });
    for (const a of data?.attention ?? []) {
      const name = app.settingName(a.setting_id);
      const last = app.setting(a.setting_id)?.last_result ?? null;
      switch (a.kind) {
        case "failed_run":
          rows.push({
            icon: "error",
            tone: a.status === "failed" ? "error" : "warning",
            text: t("attention.failed_run", { name, result: resultLabel({ status: a.status, reason: last?.reason }), at: dateTime(a.at) }),
            settingId: a.setting_id,
            actions: [...followUps(a.setting_id, last?.reason ?? null), hist(a.setting_id)],
          });
          break;
        case "stopped_by_deletion_threshold":
          rows.push({
            icon: "warning",
            tone: "warning",
            text: t("attention.stopped_by_deletion_threshold", { name, at: dateTime(a.at) }),
            settingId: a.setting_id,
            actions: [
              { label: t("dash.preview"), run: () => void router.go({ name: "preview", id: a.setting_id }) },
              hist(a.setting_id),
            ],
          });
          break;
        case "destination_unreachable":
          rows.push({
            icon: "cloud",
            tone: "warning",
            text: t("attention.destination_unreachable", { name, at: dateTime(a.at) }),
            settingId: a.setting_id,
            actions: [hist(a.setting_id)],
          });
          break;
        case "long_no_success":
          rows.push({
            icon: "clock",
            tone: "warning",
            text: a.never_succeeded
              ? t("attention.never_succeeded", { name, days: num(a.days) })
              : t("attention.long_no_success", { name, days: num(a.days), threshold: num(a.threshold_days) }),
            settingId: a.setting_id,
            actions: [hist(a.setting_id)],
          });
          break;
        case "secrets_warning":
          rows.push({
            icon: "secret",
            tone: "warning",
            text: tn("attention.secrets_warning", a.files, { name }),
            settingId: a.setting_id,
            actions: [{ label: t("dash.preview"), run: () => void router.go({ name: "preview", id: a.setting_id }) }],
          });
          break;
      }
    }
    if (!scope) {
      const lr = app.lastRestore;
      const notIgnored = lr?.report.warnings.filter((w) => w.kind === "kept_file_not_ignored").length ?? 0;
      if (lr && notIgnored) {
        rows.push({
          icon: "warning",
          tone: "error",
          text: tn("attention.restoreNotIgnored", notIgnored, { name: lr.backup }),
          actions: [
            { label: t("dash.show"), run: () => void router.go({ name: "restore", settingId: null }) },
            { label: t("restore.dismiss"), run: () => (app.lastRestore = null) },
          ],
        });
      }
      for (const s of app.settings) {
        if (s.setting.needs_review) {
          rows.push({
            icon: "edit",
            tone: "warning",
            text: t("attention.needs_review", { name: s.setting.name }),
            settingId: s.setting.id,
            actions: [{ label: t("dash.review"), run: () => void router.go({ name: "edit", id: s.setting.id }) }],
          });
        }
      }
      for (const w of app.status?.watch_errors ?? []) {
        rows.push({
          icon: "eye",
          tone: "warning",
          text: t("status.watchError", { name: app.settingName(w.setting_id), message: w.message }),
          actions: [],
        });
      }
      for (const w of app.status?.warnings ?? []) {
        rows.push({ icon: "info", tone: "info", text: t("attention.runtime", { message: w }), actions: [] });
      }
    }
    return rows;
  });

  let lastRunName = $derived(data?.summary.last_run ? app.settingName(data.summary.last_run.setting_id) : "");
</script>

<div class="page">
  <div class="page-header">
    <h1>{t("dash.title")}</h1>
    <div class="actions">
      <label class="visually-hidden" for="dash-scope">{t("dash.scope")}</label>
      <select id="dash-scope" bind:value={scope}>
        <option value="">{t("dash.allSettings")}</option>
        {#each app.settings as s (s.setting.id)}
          <option value={s.setting.id}>{s.setting.name}</option>
        {/each}
      </select>
      <div class="tabs" role="group" aria-label={t("dash.period")}>
        {#each [7, 30, 90] as const as d (d)}
          <button aria-pressed={days === d} onclick={() => (days = d)}>{t("dash.days", { n: d })}</button>
        {/each}
      </div>
      <button class="primary" onclick={() => void runAll()} disabled={!app.settings.length}>
        <Icon name="play" size={14} /> {t("settings.runAll")}
      </button>
    </div>
  </div>

  {#if error}<Notice tone="error">{error}</Notice>{/if}

  {#if app.settingsLoaded && !app.settings.length && !app.configError}
    <div class="card welcome">
      <h2>{t("dash.welcomeTitle")}</h2>
      <p>{t("dash.welcomeBody")}</p>
      <button class="primary" onclick={() => router.go({ name: "settings" })}><Icon name="plus" size={14} /> {t("dash.welcomeAction")}</button>
    </div>
  {/if}

  {#if data}
    <section class="summary" aria-label={t("dash.summary")}>
      <div class="card stat">
        <span class="label">{t("dash.lastRun")}</span>
        {#if data.summary.last_run}
          <span class="value" title={dateTime(data.summary.last_run.at)}>{relative(data.summary.last_run.at)}</span>
          <span class="row">
            <StatusBadge status={data.summary.last_run.status} reason={data.summary.last_run.reason} compact />
            <span class="muted ellipsis">{lastRunName}</span>
          </span>
        {:else}
          <span class="value muted">{t("dash.noRunsYet")}</span>
        {/if}
      </div>
      <div class="card stat">
        <span class="label">{t("dash.totalFiles")}</span>
        <span class="value">{num(data.summary.total_files)}</span>
        <span class="muted">{t("dash.vsYesterday", { delta: delta(data.summary.files_delta) })}</span>
      </div>
      <div class="card stat">
        <span class="label">{t("dash.totalSize")}</span>
        <span class="value">{bytes(data.summary.total_bytes)}</span>
        <span class="muted">
          {t("dash.vsYesterday", {
            delta: (data.summary.bytes_delta >= 0 ? "+" : "−") + bytes(Math.abs(data.summary.bytes_delta)),
          })}
        </span>
      </div>
    </section>

    <section class="card">
      <h2>{t("chart.title")}</h2>
      <DailyChart series={data.series} />
    </section>

    <section class="card">
      <h2>{t("dash.attention")}</h2>
      {#if attention.length}
        <ul class="attn">
          {#each attention as a, i (i)}
            <li class={a.tone}>
              <span class="ic"><Icon name={a.icon} /></span>
              <span class="text">{a.text}</span>
              <span class="row">
                {#each a.actions as act, j (j)}
                  <button class="small" onclick={act.run}>{act.label}</button>
                {/each}
              </span>
            </li>
          {/each}
        </ul>
      {:else}
        <p class="muted"><Icon name="check" size={14} /> {t("dash.allGood")}</p>
      {/if}
    </section>

    <div class="two">
      <section class="card">
        <h2>{t("dash.perSetting")}</h2>
        {#if data.settings.length}
          <table class="list">
            <thead>
              <tr>
                <th>{t("settings.name")}</th>
                <th>{t("settings.lastResult")}</th>
                <th>{t("settings.nextRun")}</th>
                <th class="num">{t("dash.files")}</th>
              </tr>
            </thead>
            <tbody>
              {#each data.settings as s (s.setting_id)}
                <tr>
                  <td>
                    <button class="link" onclick={() => router.go({ name: "history", settingId: s.setting_id })}>{s.name}</button>
                    {#if !s.enabled}<span class="muted small-text">({t("settings.disabled")})</span>{/if}
                  </td>
                  <td><StatusBadge status={s.last_result?.status} reason={s.last_result?.reason} compact /></td>
                  <td class="nowrap">
                    {#if s.next_run}
                      {dateTime(s.next_run)}
                    {:else}
                      {@const full = app.settings.find((x) => x.setting.id === s.setting_id)}
                      {@const why = full ? nextRunReason(full) : null}
                      {#if why}<span class:muted={why.kind !== "first_run"} title={why.hint}>{why.label}</span>{:else}{t("settings.noNextRun")}{/if}
                    {/if}
                  </td>
                  <td class="num nowrap">{num(s.total_files)} <span class="muted">({delta(s.files_delta)})</span></td>
                </tr>
              {/each}
            </tbody>
          </table>
        {:else}
          <p class="muted">{t("dash.noSettings")}</p>
        {/if}
      </section>

      <section class="card">
        <h2>{t("dash.recent")}</h2>
        {#if data.recent.length}
          <table class="list">
            <thead>
              <tr>
                <th>{t("history.when")}</th>
                <th>{t("settings.name")}</th>
                <th>{t("history.result")}</th>
                <th class="num" title={t("history.addedUpdatedDeleted")}>{t("history.changes")}</th>
                <th class="num">{t("history.errors")}</th>
              </tr>
            </thead>
            <tbody>
              {#each data.recent.slice(0, 10) as r, i (i)}
                <tr>
                  <td class="nowrap">
                    {#if r.log}
                      <button class="link" onclick={() => router.go({ name: "history", settingId: null, log: r.log! })}>{dateTime(r.started_at)}</button>
                    {:else}{dateTime(r.started_at)}{/if}
                  </td>
                  <td class="ellipsis">{r.setting_name}</td>
                  <td><StatusBadge status={r.status} reason={r.reason} compact /></td>
                  <td class="num nowrap" title={t("history.addedUpdatedDeleted")}>
                    +{num(r.counts.added)} / ~{num(r.counts.updated)} / −{num(r.counts.moved_to_deleted)}
                  </td>
                  <td class="num" class:err={r.counts.errors > 0}>{num(r.counts.errors)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        {:else}
          <p class="muted">{t("dash.noRunsYet")}</p>
        {/if}
      </section>
    </div>
  {:else if loading}
    <p class="muted">{t("common.loading")}</p>
  {/if}
</div>

<style>
  .summary {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 16px;
    margin-bottom: 16px;
  }
  .summary .card + .card {
    margin-top: 0;
  }
  .stat {
    display: grid;
    gap: 4px;
    min-width: 0;
  }
  .stat .label {
    color: var(--text-2);
    font-size: 0.9em;
  }
  .stat .value {
    font-size: 1.6rem;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
  }
  .two {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 420px), 1fr));
    gap: 16px;
    margin-top: 16px;
  }
  .two .card {
    min-width: 0;
    overflow-x: auto;
  }
  .two .card + .card {
    margin-top: 0;
  }
  .attn {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 6px;
  }
  .attn li {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 10px;
    border-radius: var(--radius-sm);
    background: var(--surface-2);
    border-left: 3px solid var(--info);
    flex-wrap: wrap;
  }
  .attn li.error {
    border-left-color: var(--danger);
  }
  .attn li.warning {
    border-left-color: var(--warn);
  }
  .attn .ic {
    color: var(--text-2);
  }
  .attn li.error .ic {
    color: var(--danger);
  }
  .attn li.warning .ic {
    color: var(--warn);
  }
  .attn .text {
    flex: 1;
    min-width: 200px;
  }
  .err {
    color: var(--danger);
    font-weight: 600;
  }
  .welcome {
    margin-bottom: 16px;
    border-left: 4px solid var(--accent);
  }
  .welcome button {
    margin-top: 8px;
  }
</style>
