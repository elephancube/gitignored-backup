<!-- The backup's encryption key (11.13): export it, change the passphrase,
     keep the passphrase in the OS keychain or remove it. -->
<script lang="ts">
  import * as api from "../lib/api";
  import { toast } from "../lib/stores/toasts.svelte";
  import { dialogs } from "../lib/stores/dialogs.svelte";
  import { t } from "../lib/i18n/index.svelte";
  import { describeError } from "../lib/labels";
  import Modal from "./Modal.svelte";
  import Notice from "./Notice.svelte";
  import PassphraseFields from "./PassphraseFields.svelte";
  import Icon from "./Icon.svelte";

  let { setting }: { setting: api.BackupSetting } = $props();

  let stored = $state<boolean | null>(null);
  let busy = $state(false);
  let changing = $state(false);
  let oldPass = $state("");
  let newPass = $state("");
  let newOk = $state(false);
  let changeError = $state("");

  async function refresh() {
    try {
      stored = await api.keychainStatus(setting.id);
    } catch {
      stored = null;
    }
  }
  $effect(() => {
    void setting.id;
    void refresh();
  });

  async function askPassphrase(title: string, confirmLabel: string): Promise<string | null> {
    return dialogs.ask({
      title,
      confirmLabel,
      password: { label: t("passphrase.current") },
    });
  }

  async function exportKey() {
    const p = await askPassphrase(t("key.exportTitle"), t("key.export"));
    if (!p) return;
    busy = true;
    try {
      const path = await api.exportIdentity(setting.id, p);
      if (path) toast.success(t("key.exported", { path }));
    } catch (e) {
      toast.error(describeError(e));
    } finally {
      busy = false;
    }
  }

  async function store() {
    const p = await askPassphrase(t("key.storeTitle"), t("key.store"));
    if (!p) return;
    try {
      await api.keychainStore(setting.id, p);
      toast.success(t("key.stored"));
    } catch (e) {
      toast.error(describeError(e));
    }
    await refresh();
  }

  async function removeStored() {
    const ok = await dialogs.confirm({
      title: t("key.removeTitle"),
      body: t("key.removeBody"),
      confirmLabel: t("key.remove"),
    });
    if (!ok) return;
    try {
      await api.keychainRemove(setting.id);
      toast.success(t("key.removed"));
    } catch (e) {
      toast.error(describeError(e));
    }
    await refresh();
  }

  async function change() {
    busy = true;
    changeError = "";
    try {
      await api.changePassphrase(setting.id, oldPass, newPass);
      changing = false;
      toast.success(t("key.changed"));
    } catch (e) {
      changeError = describeError(e);
    } finally {
      busy = false;
      oldPass = "";
      newPass = "";
    }
  }
</script>

<div class="key">
  <h3><Icon name="key" size={15} /> {t("key.title")}</h3>
  <dl class="kv">
    <dt>{t("key.recipient")}</dt>
    <dd class="mono ellipsis" title={setting.encryption_recipient ?? ""}>{setting.encryption_recipient}</dd>
    <dt>{t("key.keychain")}</dt>
    <dd>{stored === null ? t("key.keychainUnknown") : stored ? t("key.keychainStored") : t("key.keychainNone")}</dd>
  </dl>
  <p class="muted small-text">{t("key.exportHint")}</p>
  <div class="row">
    <button type="button" onclick={exportKey} disabled={busy}>{t("key.export")}…</button>
    <button type="button" onclick={() => (changing = true)} disabled={busy}>{t("key.change")}…</button>
    {#if stored}
      <button type="button" onclick={removeStored}>{t("key.remove")}</button>
    {:else if stored === false}
      <button type="button" onclick={store}>{t("key.store")}…</button>
    {/if}
  </div>
</div>

{#if changing}
  <Modal title={t("key.changeTitle")} onclose={() => (changing = false)}>
    <p>{t("key.changeBody")}</p>
    <div class="field">
      <label for="old-pass">{t("passphrase.current")}</label>
      <input id="old-pass" type="password" bind:value={oldPass} autocomplete="current-password" />
    </div>
    <PassphraseFields bind:value={newPass} bind:valid={newOk} label={t("passphrase.new")} />
    {#if changeError}<Notice tone="error">{changeError}</Notice>{/if}
    {#snippet footer()}
      <button onclick={() => (changing = false)}>{t("common.cancel")}</button>
      <button class="primary" disabled={busy || !oldPass || !newOk} onclick={change}>{t("key.change")}</button>
    {/snippet}
  </Modal>
{/if}

<style>
  .key {
    margin-top: 14px;
    padding-top: 12px;
    border-top: 1px solid var(--border);
  }
  h3 {
    display: flex;
    align-items: center;
    gap: 6px;
    margin-bottom: 8px;
  }
  .kv {
    margin-bottom: 8px;
  }
</style>
