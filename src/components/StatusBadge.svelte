<!-- A run result: icon + text (never color alone). -->
<script lang="ts">
  import type * as api from "../lib/api";
  import Icon, { type IconName } from "./Icon.svelte";
  import { statusLabel, reasonLabel } from "../lib/labels";
  import { t } from "../lib/i18n/index.svelte";

  let {
    status,
    reason = null,
    running = false,
    compact = false,
  }: {
    status: api.LogStatus | null | undefined;
    reason?: string | null;
    running?: boolean;
    compact?: boolean;
  } = $props();

  const look: Record<string, { icon: IconName; tone: string }> = {
    success: { icon: "check", tone: "ok" },
    partial_failure: { icon: "warning", tone: "warn" },
    failed: { icon: "error", tone: "danger" },
    cancelled: { icon: "minus", tone: "muted" },
    skipped: { icon: "skip", tone: "muted" },
  };

  let l = $derived(
    running
      ? { icon: "running" as IconName, tone: "info" }
      : status
        ? (look[status] ?? { icon: "info" as IconName, tone: "muted" })
        : { icon: "minus" as IconName, tone: "muted" },
  );
  let text = $derived(running ? t("status.running") : status ? statusLabel(status) : t("status.never"));
  let reasonText = $derived(reason && !running ? reasonLabel(reason) : "");
</script>

<span class="badge {l.tone}" title={reasonText ? `${text}: ${reasonText}` : text}>
  <Icon name={l.icon} size={14} />
  <span>{text}</span>
  {#if reasonText && !compact}<span class="reason">· {reasonText}</span>{/if}
</span>

<style>
  .badge {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 1px 8px 1px 6px;
    border-radius: 999px;
    font-size: 0.9em;
    max-width: 100%;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .reason {
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .ok {
    background: var(--ok-soft);
    color: var(--ok);
  }
  .warn {
    background: var(--warn-soft);
    color: var(--warn);
  }
  .danger {
    background: var(--danger-soft);
    color: var(--danger);
  }
  .info {
    background: var(--info-soft);
    color: var(--info);
  }
  .muted {
    background: var(--muted-soft);
    color: var(--text-2);
  }
</style>
