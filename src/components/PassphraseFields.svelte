<!-- New passphrase + confirmation (rule: at least `min` characters, 11.13). -->
<script lang="ts">
  import { t, num } from "../lib/i18n/index.svelte";

  let {
    value = $bindable(""),
    valid = $bindable(false),
    min = 12,
    label,
  }: { value?: string; valid?: boolean; min?: number; label?: string } = $props();

  let confirm = $state("");
  let show = $state(false);
  const id = `pp-${Math.random().toString(36).slice(2)}`;

  let length = $derived([...value].length);
  let longEnough = $derived(length >= min);
  let matches = $derived(value === confirm);

  $effect(() => {
    valid = longEnough && matches && value.length > 0;
  });
  // Clearing from outside (after an answer) clears the confirmation too.
  $effect(() => {
    if (value === "") confirm = "";
  });
</script>

<div class="field">
  <label for="{id}-a">{label ?? t("passphrase.new")}</label>
  <input
    id="{id}-a"
    type={show ? "text" : "password"}
    bind:value
    autocomplete="new-password"
    spellcheck="false"
    aria-describedby="{id}-rule"
    aria-invalid={value.length > 0 && !longEnough}
  />
  <span id="{id}-rule" class={value.length && !longEnough ? "error-text" : "hint"}>
    {t("passphrase.rule", { min: num(min), n: num(length) })}
  </span>
</div>
<div class="field">
  <label for="{id}-b">{t("passphrase.confirm")}</label>
  <input
    id="{id}-b"
    type={show ? "text" : "password"}
    bind:value={confirm}
    autocomplete="new-password"
    spellcheck="false"
    aria-describedby="{id}-match"
    aria-invalid={confirm.length > 0 && !matches}
  />
  {#if confirm.length > 0 && !matches}
    <span id="{id}-match" class="error-text">{t("passphrase.mismatch")}</span>
  {:else}
    <span id="{id}-match" class="visually-hidden">{matches && confirm ? t("passphrase.matches") : ""}</span>
  {/if}
</div>
<label class="check show">
  <input type="checkbox" bind:checked={show} />
  <span>{t("passphrase.show")}</span>
</label>

<style>
  .show {
    margin-bottom: 12px;
  }
</style>
