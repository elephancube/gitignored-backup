<!-- The result of a restore (11.14), with the kept files that Git does not
     ignore shown prominently ("do not commit this"). -->
<script lang="ts">
  import type { Snippet } from "svelte";
  import type * as api from "../lib/api";
  import { t, num, bytes } from "../lib/i18n/index.svelte";
  import { restoreFatalLabel, restoreWarningLabel, restoreOutcomeLabel } from "../lib/labels";
  import Notice from "./Notice.svelte";
  import Icon from "./Icon.svelte";

  let { report, actions }: { report: api.RestoreReport; actions?: Snippet } = $props();

  let keptNotIgnored = $derived(report.warnings.filter((w) => w.kind === "kept_file_not_ignored"));
  let otherWarnings = $derived(report.warnings.filter((w) => w.kind !== "kept_file_not_ignored"));
  let failedItems = $derived(report.items.filter((i) => i.outcome.kind === "failed"));
  let keptOld = $derived(report.items.filter((i) => i.outcome.kind === "kept_old_as"));
  let tone = $derived(
    report.status === "success"
      ? "success"
      : report.status === "partial_failure"
        ? "warning"
        : report.status === "cancelled"
          ? "info"
          : "error",
  ) as "success" | "warning" | "info" | "error";
</script>

<Notice {tone} title={t(`restore.status.${report.status}`)}>
  {#if report.fatal}<p>{restoreFatalLabel(report.fatal)}</p>{/if}
  <p>
    {t("restore.reportCounts", {
      restored: num(report.counts.restored),
      kept: num(report.counts.kept_old),
      skipped: num(report.counts.skipped_identical + report.counts.skipped_by_policy + report.counts.skipped_undecided),
      failed: num(report.counts.failed),
    })} · {bytes(report.bytes_written)}
  </p>
</Notice>
{#if keptNotIgnored.length}
  <div class="danger-box" role="alert">
    <h3><Icon name="warning" size={16} /> {t("restore.notIgnoredTitle")}</h3>
    <p>{t("restore.notIgnoredBody")}</p>
    <ul>{#each keptNotIgnored as w, i (i)}<li class="path">{String(w.path ?? "")}</li>{/each}</ul>
  </div>
{/if}
{#if keptOld.length}
  <h3 class="sub">{t("restore.keptTitle", { n: num(keptOld.length) })}</h3>
  <ul class="list-small">
    {#each keptOld.slice(0, 100) as k, i (i)}<li><span class="path">{k.target_name}</span> → <span class="path">{String(k.outcome.path ?? "")}</span></li>{/each}
  </ul>
{/if}
{#each otherWarnings as w, i (i)}<Notice tone="warning">{restoreWarningLabel(w)}</Notice>{/each}
{#if failedItems.length}
  <h3 class="sub">{t("restore.failedTitle", { n: num(failedItems.length) })}</h3>
  <ul class="list-small">
    {#each failedItems.slice(0, 200) as f, i (i)}<li><span class="path">{f.target_name}</span>: {restoreOutcomeLabel(f.outcome)}</li>{/each}
  </ul>
{/if}
{#if actions}<div class="row actions">{@render actions()}</div>{/if}

<style>
  .danger-box {
    margin: 12px 0;
    padding: 12px 14px;
    border: 2px solid var(--danger);
    border-radius: var(--radius);
    background: var(--danger-soft);
  }
  .danger-box h3 {
    display: flex;
    gap: 6px;
    align-items: center;
    color: var(--danger);
  }
  .sub {
    margin: 14px 0 6px;
  }
  .list-small {
    max-height: 200px;
    overflow: auto;
    padding-left: 18px;
  }
  .actions {
    margin-top: 14px;
  }
</style>
