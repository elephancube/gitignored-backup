<script lang="ts">
  import { toast } from "../lib/stores/toasts.svelte";
  import Icon, { type IconName } from "./Icon.svelte";
  import { t } from "../lib/i18n/index.svelte";

  const icons: Record<string, IconName> = {
    info: "info",
    success: "check",
    warning: "warning",
    error: "error",
  };
</script>

<div class="toasts" role="status" aria-live="polite">
  {#each toast.items as item (item.id)}
    <div class="toast {item.kind}" role={item.kind === "error" ? "alert" : undefined}>
      <span class="icon"><Icon name={icons[item.kind]} /></span>
      <div class="text">
        <span>{item.text}</span>
        {#if item.actions.length}
          <div class="row">
            {#each item.actions as a, i (i)}
              <button
                class="small"
                onclick={() => {
                  toast.dismiss(item.id);
                  a.run();
                }}>{a.label}</button
              >
            {/each}
          </div>
        {/if}
      </div>
      <button class="ghost small" aria-label={t("common.dismiss")} onclick={() => toast.dismiss(item.id)}>
        <Icon name="x" size={14} />
      </button>
    </div>
  {/each}
</div>

<style>
  .toasts {
    position: fixed;
    right: 16px;
    bottom: 44px;
    display: flex;
    flex-direction: column;
    gap: 8px;
    z-index: 50;
    width: min(400px, calc(100vw - 32px));
    pointer-events: none;
  }
  .toast {
    pointer-events: auto;
    display: flex;
    gap: 10px;
    align-items: flex-start;
    padding: 10px 8px 10px 12px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-left: 4px solid var(--info);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
  }
  .toast.success {
    border-left-color: var(--ok);
  }
  .toast.warning {
    border-left-color: var(--warn);
  }
  .toast.error {
    border-left-color: var(--danger);
  }
  .icon {
    padding-top: 2px;
  }
  .success .icon {
    color: var(--ok);
  }
  .warning .icon {
    color: var(--warn);
  }
  .error .icon {
    color: var(--danger);
  }
  .info .icon {
    color: var(--info);
  }
  .text {
    flex: 1;
    min-width: 0;
    display: grid;
    gap: 6px;
    word-break: break-word;
  }
</style>
