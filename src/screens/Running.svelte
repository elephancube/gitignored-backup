<!-- Running (spec ch.8): progress bar, the file being processed, counts and
     Cancel. When nothing runs, the result of the last run. -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { router } from "../lib/stores/router.svelte";
  import { t, tn, num, bytes, dateTime, duration, percent } from "../lib/i18n/index.svelte";
  import { workLabel, triggerLabel, planOpLabel, countsSummary } from "../lib/labels";
  import { guarded, followUps } from "../lib/actions";
  import StatusBadge from "../components/StatusBadge.svelte";
  import Notice from "../components/Notice.svelte";
  import Icon from "../components/Icon.svelte";

  let cur = $derived(app.status?.current ?? null);
  let p = $derived(app.progress);
  let rp = $derived(cur?.kind === "restore" ? app.restoreProgress : null);
  let cancelling = $state(false);

  let now = $state(Date.now());
  $effect(() => {
    const id = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(id);
  });
  $effect(() => {
    if (!cur) cancelling = false;
  });

  let ratio = $derived.by(() => {
    if (rp) return rp.bytes_total > 0 ? rp.bytes_done / rp.bytes_total : rp.items_total ? rp.items_done / rp.items_total : null;
    if (!p) return null;
    if (p.bytes_total > 0) return p.bytes_done / p.bytes_total;
    return p.actions_total ? p.actions_done / p.actions_total : null;
  });

  async function cancel() {
    cancelling = true;
    await guarded(() => api.cancelRun());
  }

  let last = $derived(app.lastFinished?.outcome ?? null);
  let elapsed = $derived(cur ? Math.max(0, now - new Date(cur.started_at).getTime()) : 0);
</script>

<div class="page">
  <div class="page-header">
    <h1>{t("running.title")}</h1>
  </div>

  {#if cur}
    <section class="card running">
      <div class="row head">
        <Icon name="running" size={20} />
        <div class="what">
          <h2>{t("running.now", { work: workLabel(cur.kind), name: cur.setting_name })}</h2>
          <p class="muted">
            {#if cur.trigger}{triggerLabel(cur.trigger)}{" · "}{/if}{t("running.started", { time: dateTime(cur.started_at, true) })} · {duration(elapsed)}
          </p>
        </div>
        <span class="spacer"></span>
        <button class="danger" onclick={cancel} disabled={cancelling}>
          <Icon name="x" size={14} /> {cancelling ? t("running.cancelling") : t("common.cancel")}
        </button>
      </div>

      <div
        class="bar"
        role="progressbar"
        aria-label={t("running.progress")}
        aria-valuemin="0"
        aria-valuemax="100"
        aria-valuenow={ratio === null ? undefined : Math.round(ratio * 100)}
        aria-valuetext={ratio === null ? t("running.preparing") : percent(ratio)}
      >
        <div class="fill" class:indeterminate={ratio === null} style:width={ratio === null ? "30%" : `${ratio * 100}%`}></div>
      </div>

      <!-- Announced: the state and the progress in 10% steps, not every file. -->
      <span class="visually-hidden" aria-live="polite">
        {ratio === null ? t("running.preparing") : percent(Math.floor(ratio * 10) / 10)}
      </span>
      {#if rp}
        <dl class="kv">
          <dt>{t("running.file")}</dt><dd class="path">{rp.path || "—"}</dd>
          <dt>{t("running.items")}</dt><dd>{t("running.of", { done: num(rp.items_done), total: num(rp.items_total) })}</dd>
          <dt>{t("running.bytes")}</dt><dd>{t("running.of", { done: bytes(rp.bytes_done), total: bytes(rp.bytes_total) })}</dd>
        </dl>
      {:else if p}
        <dl class="kv">
          <dt>{t("running.file")}</dt><dd><span class="op">{planOpLabel({ kind: p.op })}</span> <span class="path">{p.path || "—"}</span></dd>
          <dt>{t("running.items")}</dt><dd>{t("running.of", { done: num(p.actions_done), total: num(p.actions_total) })}</dd>
          <dt>{t("running.bytes")}</dt><dd>{t("running.of", { done: bytes(p.bytes_done), total: bytes(p.bytes_total) })}</dd>
        </dl>
      {:else}
        <p class="muted">{t("running.preparing")}</p>
      {/if}
      {#if app.prompt}
        <Notice tone="info">{t("running.waitingForYou")}</Notice>
      {/if}
      {#if app.status?.queued}
        <p class="muted">{t("running.queued", { n: num(app.status.queued) })}</p>
      {/if}
      <p class="muted small-text">{t("running.cancelHint")}</p>
    </section>
  {:else}
    <section class="card">
      <p class="idle"><Icon name="check" size={16} /> {t("running.idle")}</p>
    </section>
  {/if}

  {#if last}
    <section class="card">
      <h2>{t("running.lastTitle")}</h2>
      <div class="row">
        <StatusBadge status={last.status} reason={last.reason?.kind} />
        <strong>{last.setting_name}</strong>
        <span class="muted">{triggerLabel(last.trigger)} · {dateTime(last.ended_at, true)}</span>
      </div>
      {#if last.detail}<p class="mono small-text">{last.detail}</p>{/if}
      {#if last.report}
        <p>{countsSummary(last.report.counts)} · {bytes(last.report.bytes_written)}
          · {duration(new Date(last.ended_at).getTime() - new Date(last.started_at).getTime())}</p>
      {/if}
      {#if last.attention.new_secrets.length}
        <Notice tone="warning">{tn("running.newSecrets", last.attention.new_secrets.length)}</Notice>
      {/if}
      {#if last.attention.manifest_rebuilt}<Notice tone="info">{t("running.manifestRebuilt")}</Notice>{/if}
      {#if last.attention.lock_holder}<Notice tone="info">{t("running.lockHolder", { holder: last.attention.lock_holder })}</Notice>{/if}
      {#if last.attention.other_owner}<Notice tone="warning">{t("running.otherOwner", { host: last.attention.other_owner.owner_host })}</Notice>{/if}
      {#each last.log_errors as e, i (i)}<Notice tone="warning">{t("running.logError", { message: e })}</Notice>{/each}
      <div class="row actions">
        {#each followUps(last.setting_id, last.reason, last.attention.suggested_name) as f, i (i)}
          <button onclick={f.run}>{f.label}</button>
        {/each}
        <button onclick={() => router.go({ name: "history", settingId: last!.setting_id })}>{t("run.showHistory")}</button>
      </div>
    </section>
  {/if}
</div>

<style>
  .head {
    flex-wrap: nowrap;
    margin-bottom: 12px;
  }
  .what {
    min-width: 0;
  }
  .what h2 {
    margin: 0;
  }
  .bar {
    height: 10px;
    border-radius: 5px;
    background: var(--muted-soft);
    overflow: hidden;
    margin: 6px 0 14px;
    border: 1px solid var(--border);
  }
  .fill {
    height: 100%;
    background: var(--accent);
    transition: width 0.2s ease;
  }
  .fill.indeterminate {
    animation: slide 1.4s ease-in-out infinite;
  }
  @keyframes slide {
    from {
      transform: translateX(-100%);
    }
    to {
      transform: translateX(340%);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .fill.indeterminate {
      animation: none;
    }
  }
  .op {
    font-size: 0.85em;
    padding: 0 6px;
    border: 1px solid var(--border-strong);
    border-radius: 3px;
  }
  .idle {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 0;
  }
  .actions {
    margin-top: 10px;
  }
</style>
