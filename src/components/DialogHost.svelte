<script lang="ts">
  import { dialogs } from "../lib/stores/dialogs.svelte";
  import { t } from "../lib/i18n/index.svelte";
  import Modal from "./Modal.svelte";

  let d = $derived(dialogs.current);
  let text = $state("");
  let shown: unknown = null;
  $effect.pre(() => {
    if (d !== shown) {
      shown = d;
      text = d?.input?.value ?? "";
    }
  });

  let canSubmit = $derived(!d?.input && !d?.password ? true : text.trim().length > 0);

  function submit(e?: Event) {
    e?.preventDefault();
    if (!canSubmit) return;
    const v = d?.input || d?.password ? text : "";
    text = "";
    dialogs.close(v);
  }
</script>

{#if d}
  <Modal title={d.title} onclose={() => dialogs.close(null)} tone={d.danger ? "danger" : "normal"}>
    <form id="ask-form" onsubmit={submit}>
      {#if d.body}<p>{d.body}</p>{/if}
      {#if d.detail}<p class="path">{d.detail}</p>{/if}
      {#if d.input}
        <div class="field">
          <label for="ask-input">{d.input.label}</label>
          <!-- svelte-ignore a11y_autofocus -->
          <input id="ask-input" type="text" bind:value={text} autofocus spellcheck="false" />
          {#if d.input.hint}<span class="hint">{d.input.hint}</span>{/if}
        </div>
      {/if}
      {#if d.password}
        <div class="field">
          <label for="ask-pass">{d.password.label}</label>
          <!-- svelte-ignore a11y_autofocus -->
          <input id="ask-pass" type="password" bind:value={text} autofocus autocomplete="current-password" />
          {#if d.password.hint}<span class="hint">{d.password.hint}</span>{/if}
        </div>
      {/if}
    </form>
    {#snippet footer()}
      <button type="button" onclick={() => dialogs.close(null)}>{t("common.cancel")}</button>
      <button type="submit" form="ask-form" class={d.danger ? "danger" : "primary"} disabled={!canSubmit}>
        {d.confirmLabel}
      </button>
    {/snippet}
  </Modal>
{/if}
