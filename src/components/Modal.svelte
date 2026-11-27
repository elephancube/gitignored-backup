<!-- A modal dialog on the native <dialog> element (focus is kept inside,
     Esc closes). Closing in any way calls `onclose` (for prompts: Cancel). -->
<script lang="ts">
  import type { Snippet } from "svelte";
  import Icon from "./Icon.svelte";
  import { t } from "../lib/i18n/index.svelte";

  let {
    title,
    onclose,
    children,
    footer,
    wide = false,
    tone = "normal",
  }: {
    title: string;
    onclose: () => void;
    children: Snippet;
    footer?: Snippet;
    wide?: boolean;
    tone?: "normal" | "danger" | "warning";
  } = $props();

  let dialog: HTMLDialogElement | undefined = $state();
  const titleId = `dlg-${Math.random().toString(36).slice(2)}`;

  // Closed only by unmounting: a dialog closed any other way (a form with
  // method="dialog", a browser quirk) is shown again, so that a prompt
  // can never stay open while invisible.
  let unmounting = false;
  $effect(() => {
    if (dialog && !dialog.open) dialog.showModal();
    return () => {
      unmounting = true;
      dialog?.close();
    };
  });

  function onDialogClose() {
    if (!unmounting && dialog && !dialog.open) dialog.showModal();
  }

  function cancel(e: Event) {
    e.preventDefault();
    onclose();
  }
</script>

<dialog bind:this={dialog} class:wide class={tone} aria-labelledby={titleId} oncancel={cancel} onclose={onDialogClose}>
  <header>
    <h2 id={titleId}>{title}</h2>
    <button class="ghost small close" onclick={onclose} aria-label={t("common.close")}>
      <Icon name="x" />
    </button>
  </header>
  <div class="content">
    {@render children()}
  </div>
  {#if footer}
    <footer>{@render footer()}</footer>
  {/if}
</dialog>

<style>
  dialog {
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 0;
    background: var(--surface);
    color: var(--text);
    box-shadow: var(--shadow-lg);
    width: min(560px, calc(100vw - 32px));
    max-height: calc(100vh - 48px);
    display: flex;
    flex-direction: column;
  }
  dialog:not([open]) {
    display: none;
  }
  dialog.wide {
    width: min(920px, calc(100vw - 32px));
  }
  dialog::backdrop {
    background: rgba(0, 0, 0, 0.35);
  }
  dialog.danger header {
    border-top: 4px solid var(--danger);
  }
  dialog.warning header {
    border-top: 4px solid var(--warn);
  }
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 14px 16px 8px 20px;
    border-radius: 8px 8px 0 0;
  }
  .content {
    padding: 4px 20px 16px;
    overflow: auto;
    min-height: 0;
  }
  footer {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    flex-wrap: wrap;
    padding: 12px 20px;
    border-top: 1px solid var(--border);
    background: var(--surface-2);
    border-radius: 0 0 8px 8px;
  }
</style>
