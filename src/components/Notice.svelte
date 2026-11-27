<!-- An inline message box with an icon (the tone is also said by the icon). -->
<script lang="ts">
  import type { Snippet } from "svelte";
  import Icon, { type IconName } from "./Icon.svelte";

  let {
    tone = "info",
    title,
    children,
  }: { tone?: "info" | "warning" | "error" | "success"; title?: string; children?: Snippet } =
    $props();

  const icons: Record<string, IconName> = {
    info: "info",
    warning: "warning",
    error: "error",
    success: "check",
  };
</script>

<div class="notice {tone}" role={tone === "error" ? "alert" : undefined}>
  <span class="ic"><Icon name={icons[tone]} /></span>
  <div class="body">
    {#if title}<strong>{title}</strong>{/if}
    {#if children}{@render children()}{/if}
  </div>
</div>

<style>
  .ic {
    padding-top: 2px;
  }
  .warning .ic {
    color: var(--warn);
  }
  .error .ic {
    color: var(--danger);
  }
  .success .ic {
    color: var(--ok);
  }
  .info .ic {
    color: var(--info);
  }
</style>
