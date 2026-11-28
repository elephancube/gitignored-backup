<!-- History (spec ch.8): runs with filters by setting, result and
     secret-looking files; the log of one run (read_log), line by line, with
     an option to list only the secret-looking files (paths only). -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { t, tn, num, bytes, dateTime, duration } from "../lib/i18n/index.svelte";
  import { describeError, fileOpLabel, logWarningLabel, resultLabel, countsSummary, triggerLabel, modeLabel, reasonLabel } from "../lib/labels";
  import StatusBadge from "../components/StatusBadge.svelte";
  import PagedList from "../components/PagedList.svelte";
  import Notice from "../components/Notice.svelte";
  import Icon from "../components/Icon.svelte";
  import { filterRuns, secretCount, type StatusFilter } from "../lib/history";

  let { settingId = null, log: openLog }: { settingId?: string | null; log?: api.LogRef } = $props();

  let filterSetting = $state<string>("");
  let filterStatus = $state<StatusFilter>("");
  let filterSecrets = $state(false);
  let runs = $state<api.RunEntry[]>([]);
  let loading = $state(true);
  let error = $state("");
  let selected = $state<api.LogRef | null>(null);
  let logFirst = $state<api.LogPage | null>(null);
  let logError = $state("");
  let secretsOnly = $state(false);
  let secretFirst = $state<api.LogPage | null>(null);

  $effect.pre(() => {
    filterSetting = settingId ?? "";
    if (openLog) selected = openLog;
  });

  $effect(() => {
    void app.dataVersion;
    const sid = filterSetting || null;
    loading = true;
    api
      .history(sid, 500)
      .then((r) => {
        runs = r;
        error = "";
      })
      .catch((e) => (error = describeError(e)))
      .finally(() => (loading = false));
  });

  let shown = $derived(filterRuns(runs, filterStatus, filterSecrets));

  $effect(() => {
    const ref = selected;
    logFirst = null;
    logError = "";
    if (!ref) return;
    api
      .readLog(ref, 0, 200)
      .then((p) => (logFirst = p))
      .catch((e) => (logError = describeError(e)));
  });

  // The filtered list is read separately (the backend filters, so a long log
  // is still paged); the unfiltered first page keeps the run's header.
  $effect(() => {
    const ref = selected;
    const only = secretsOnly;
    secretFirst = null;
    if (!ref || !only) return;
    api
      .readLog(ref, 0, 200, true)
      .then((p) => {
        if (selected === ref && secretsOnly) secretFirst = p;
      })
      .catch((e) => (logError = describeError(e)));
  });
  let listPage = $derived(secretsOnly ? secretFirst : logFirst);

  type Line = { type: string } & Record<string, unknown>;
  const s = (v: unknown) => (v === undefined || v === null ? "" : String(v));
  let start = $derived(logFirst?.lines.find((l) => l.type === "run_start") as Line | undefined);
  let end = $derived(logFirst && logFirst.total <= logFirst.lines.length ? (logFirst.lines.findLast((l) => l.type === "run_end") as Line | undefined) : undefined);
  let selectedRun = $derived(runs.find((r) => r.log && selected && r.log.file_name === selected.file_name && r.log.setting_id === selected.setting_id));

  const opTone = (op: string) => (op === "error" ? "danger" : op === "skip" ? "muted" : op === "move_deleted" ? "warn" : op === "add" ? "ok" : "info");
</script>

<div class="page wide">
  <div class="page-header">
    <h1>{t("history.title")}</h1>
    <div class="actions">
      <label class="visually-hidden" for="h-setting">{t("history.filterSetting")}</label>
      <select id="h-setting" bind:value={filterSetting}>
        <option value="">{t("dash.allSettings")}</option>
        {#each app.settings as st (st.setting.id)}<option value={st.setting.id}>{st.setting.name}</option>{/each}
      </select>
      <label class="visually-hidden" for="h-status">{t("history.filterStatus")}</label>
      <select id="h-status" bind:value={filterStatus}>
        <option value="">{t("history.allResults")}</option>
        {#each ["success", "partial_failure", "failed", "cancelled", "skipped"] as const as st (st)}
          <option value={st}>{t(`status.${st}`)}</option>
        {/each}
        <option value="running">{t("status.unknown")}</option>
      </select>
      <label class="check secrets-filter">
        <input type="checkbox" bind:checked={filterSecrets} />
        <span>{t("history.onlySecretRuns")}</span>
      </label>
    </div>
  </div>

  {#if error}<Notice tone="error">{error}</Notice>{/if}

  <div class="split" class:has-detail={!!selected}>
    <section class="card runs">
      {#if loading && !runs.length}
        <p class="muted">{t("common.loading")}</p>
      {:else if !shown.length}
        <p class="muted">{t("history.empty")}</p>
      {:else}
        <table class="list">
          <thead>
            <tr>
              <th>{t("history.when")}</th>
              <th>{t("settings.name")}</th>
              <th>{t("history.result")}</th>
              <th>{t("history.changes")}</th>
              <th class="num" title={t("history.secretsTitle")}>{t("history.secrets")}</th>
            </tr>
          </thead>
          <tbody>
            {#each shown as r, i (i)}
              {@const isSel = !!r.log && !!selected && r.log.file_name === selected.file_name && r.log.setting_id === selected.setting_id}
              {@const sc = secretCount(r)}
              <tr class:sel={isSel}>
                <td class="nowrap">
                  {#if r.log}
                    <button class="link" aria-pressed={isSel} onclick={() => (selected = r.log)}>{dateTime(r.started_at)}</button>
                  {:else}{dateTime(r.started_at)}{/if}
                </td>
                <td class="ellipsis">{r.setting_name}</td>
                <td><StatusBadge status={r.status} reason={r.reason} compact /></td>
                <td class="small-text">{r.status === "skipped" ? reasonLabel(r.reason) : countsSummary(r.counts)}</td>
                <td class="num nowrap">
                  {#if sc.kind === "unknown"}
                    <span class="muted" title={t("history.secretsUnknown")}>—</span>
                  {:else if sc.kind === "none"}
                    <span class="muted">0</span>
                  {:else}
                    <span class="secret-count" title={tn("history.secretsCount", sc.n)}><Icon name="secret" size={12} />{num(sc.n)}</span>
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
        <p class="muted small-text">{tn("history.count", shown.length)}</p>
      {/if}
    </section>

    {#if selected}
      <section class="card detail" aria-label={t("history.logTitle")}>
        <div class="row">
          <h2>{t("history.logTitle")}</h2>
          <span class="spacer"></span>
          <button class="ghost small" aria-label={t("common.close")} onclick={() => (selected = null)}><Icon name="x" size={14} /></button>
        </div>
        {#if logError}
          <Notice tone="error">{logError}</Notice>
        {:else if !logFirst}
          <p class="muted">{t("common.loading")}</p>
        {:else}
          {#if start}
            <dl class="kv">
              <dt>{t("history.setting")}</dt><dd>{s(start.setting_name)}</dd>
              <dt>{t("history.started")}</dt><dd>{dateTime(s(start.started_at), true)}</dd>
              <dt>{t("history.trigger")}</dt><dd>{triggerLabel(start.trigger as api.Trigger)} · {modeLabel(start.mode as api.Mode)}</dd>
              <dt>{t("history.pc")}</dt><dd>{s(start.host)}</dd>
              <dt>{t("history.source")}</dt><dd class="path">{s(start.target_folder)}</dd>
              <dt>{t("history.destination")}</dt><dd class="path">{s(start.destination)}</dd>
            </dl>
          {/if}
          {#if selectedRun}
            <p><StatusBadge status={selectedRun.status} reason={selectedRun.reason} /></p>
          {/if}
          {#if end}
            <p class="muted">
              {resultLabel({ status: end.status as api.LogStatus, reason: (end.reason as string) ?? null })}
              · {bytes(Number(end.bytes_written ?? 0))} · {duration(Number(end.duration_ms ?? 0))}
            </p>
            {#if end.detail}<p class="mono small-text">{s(end.detail)}</p>{/if}
          {/if}
          {#if logFirst.skipped_lines}<p class="muted small-text">{t("history.skippedLines", { n: num(logFirst.skipped_lines) })}</p>{/if}
          <label class="check log-filter">
            <input type="checkbox" bind:checked={secretsOnly} />
            <span>{t("history.onlySecretFiles")}</span>
          </label>
          {#if !listPage}
            <p class="muted">{t("common.loading")}</p>
          {:else}
          {#key `${selected.setting_id}/${selected.file_name}/${secretsOnly}`}
            {@const only = secretsOnly}
            <PagedList
              total={listPage.total}
              first={listPage.lines as Line[]}
              fetch={async (o, l) => (await api.readLog(selected!, o, l, only)).lines as Line[]}
              label={t("history.lines")}
              height={420}
              rowHeight={28}
            >
              {#snippet row(l: Line)}
                {#if l.type === "file"}
                  <span class="op {opTone(s(l.op))}">{fileOpLabel(s(l.op))}</span>
                  {#if l.is_secret}<span class="secret-mark" title={t("history.secretFile")} aria-label={t("history.secretFile")}><Icon name="secret" size={12} /></span>{/if}
                  <span class="path ellipsis" title={s(l.path)}>{s(l.path)}</span>
                  {#if l.encrypted}<Icon name="lock" size={12} />{/if}
                  <span class="spacer"></span>
                  {#if l.error}<span class="err ellipsis" title={s(l.error)}>{s(l.error)}</span>
                  {:else if l.detail || l.reason}<span class="muted small-text ellipsis" title={s(l.detail ?? l.reason)}>{s(l.detail ?? l.reason)}</span>{/if}
                  {#if l.size}<span class="muted small-text">{bytes(Number(l.size))}</span>{/if}
                {:else if l.type === "warning"}
                  <span class="op warn">{t("history.warning")}</span>
                  <span class="ellipsis" title={s(l.detail)}>{logWarningLabel(s(l.code))}{l.detail ? `: ${s(l.detail)}` : ""}</span>
                {:else if l.type === "run_start"}
                  <span class="op info">{t("history.start")}</span>
                  <span>{dateTime(s(l.started_at), true)} · {s(l.setting_name)}</span>
                {:else if l.type === "run_end"}
                  <span class="op info">{t("history.end")}</span>
                  <span class="ellipsis">{resultLabel({ status: l.status as api.LogStatus, reason: (l.reason as string) ?? null })} · {countsSummary(l.counts as api.RunCounts)}</span>
                {:else}
                  <span class="muted">{l.type}</span>
                {/if}
              {/snippet}
              {#snippet empty()}<p class="muted">{t("history.noSecretFiles")}</p>{/snippet}
            </PagedList>
          {/key}
          {/if}
        {/if}
      </section>
    {/if}
  </div>
</div>

<style>
  .page.wide {
    max-width: none;
  }
  .split {
    display: grid;
    grid-template-columns: 1fr;
    gap: 16px;
    align-items: start;
  }
  .split.has-detail {
    grid-template-columns: minmax(340px, 1fr) minmax(380px, 1.3fr);
  }
  @media (max-width: 1100px) {
    .split.has-detail {
      grid-template-columns: 1fr;
    }
  }
  .split .card + .card {
    margin-top: 0;
  }
  .runs {
    overflow: auto;
    max-height: calc(100vh - 170px);
  }
  tr.sel {
    background: var(--accent-soft);
  }
  .detail .kv {
    margin-bottom: 10px;
  }
  .op {
    flex: none;
    font-size: 0.8em;
    padding: 0 6px;
    border-radius: 3px;
    min-width: 84px;
    text-align: center;
    border: 1px solid currentColor;
  }
  .ok {
    color: var(--ok);
  }
  .info {
    color: var(--info);
  }
  .warn {
    color: var(--warn);
  }
  .danger,
  .err {
    color: var(--danger);
  }
  .muted.op {
    color: var(--text-2);
  }
  .err {
    font-size: 0.9em;
  }
  .secrets-filter {
    align-items: center;
    white-space: nowrap;
  }
  .log-filter {
    margin: 4px 0 8px;
  }
  .secret-count,
  .secret-mark {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    color: var(--warn);
  }
  .secret-mark {
    flex: none;
  }
</style>
