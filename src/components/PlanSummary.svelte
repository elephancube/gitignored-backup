<!-- The counts of a plan: what a run would add, update, move aside, ... -->
<script lang="ts">
  import type * as api from "../lib/api";
  import { t, num, bytes } from "../lib/i18n/index.svelte";
  import { holdLabel } from "../lib/labels";
  import Notice from "./Notice.svelte";
  import HeldRepos from "./HeldRepos.svelte";

  let { summary, onForget }: { summary: api.PlanSummary; onForget?: (path: string) => void } = $props();
  let c = $derived(summary.counts);
  let reason = $derived(summary.verdict.reason as Record<string, number> & { kind: string } | undefined);
</script>

<dl class="counts">
  <div><dt>{t("plan.add")}</dt><dd>{num(c.add)}</dd></div>
  <div><dt>{t("plan.update")}</dt><dd>{num(c.update)}</dd></div>
  <div class:attn={c.delete > 0}><dt>{t("plan.delete")}</dt><dd>{num(c.delete)}</dd></div>
  <div><dt>{t("plan.retire")}</dt><dd>{num(c.retire)}</dd></div>
  <div><dt>{t("plan.unchanged")}</dt><dd>{num(c.unchanged)}</dd></div>
  <div><dt>{t("plan.skip")}</dt><dd>{num(c.skip)}</dd></div>
  <div class:attn={c.warn > 0}><dt>{t("plan.warn")}</dt><dd>{num(c.warn)}</dd></div>
  <div class:attn={c.error > 0}><dt>{t("plan.error")}</dt><dd>{num(c.error)}</dd></div>
  <div><dt>{t("plan.bytes")}</dt><dd>{bytes(summary.bytes_to_write)}</dd></div>
</dl>
<p class="muted small-text">
  {t("plan.modeLine", { mode: t(summary.mode === "sync" ? "mode.sync" : "mode.overwrite") })}
  {#if summary.first_run}· {t("plan.firstRun")}{/if}
  {#if c.refresh}· {t("plan.refresh", { n: num(c.refresh) })}{/if}
  {#if c.create_dir}· {t("plan.createDir", { n: num(c.create_dir) })}{/if}
</p>

{#if summary.deletion.holds.length}
  <Notice tone="info" title={t("plan.holdsTitle")}>
    <ul>
      {#each summary.deletion.holds as h, i (i)}<li>{holdLabel(h as { kind: string; count?: number })}</li>{/each}
    </ul>
  </Notice>
{/if}
<HeldRepos repos={summary.deletion.held_repos ?? []} {onForget} />
{#if summary.deletion.exceeds_threshold}
  <Notice tone="warning" title={t("plan.thresholdTitle")}>
    {t("plan.thresholdBody", {
      count: num(summary.deletion.count),
      total: num(summary.deletion.manifest_count),
      percent: summary.deletion.threshold_percent,
      min: num(summary.deletion.min_count),
    })}
  </Notice>
{/if}
{#if reason?.kind === "insufficient_space"}
  <Notice tone="error" title={t("plan.spaceTitle")}>
    {t("plan.spaceBody", {
      free: bytes(reason.free_bytes),
      write: bytes(reason.bytes_to_write),
      min: bytes(reason.min_free_bytes),
    })}
  </Notice>
{/if}
{#each summary.notes as n, i (i)}
  {#if n.kind === "free_space_unknown"}<Notice tone="info">{t("plan.freeSpaceUnknown")}</Notice>{/if}
{/each}

<style>
  .counts {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(120px, 1fr));
    gap: 8px;
    margin: 0 0 8px;
  }
  .counts div {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 6px 10px;
    background: var(--surface-2);
  }
  .counts div.attn {
    border-color: var(--warn);
  }
  dt {
    color: var(--text-2);
    font-size: 0.85em;
  }
  dd {
    margin: 0;
    font-size: 1.15em;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
  }
  ul {
    margin: 4px 0 0;
    padding-left: 18px;
  }
</style>
