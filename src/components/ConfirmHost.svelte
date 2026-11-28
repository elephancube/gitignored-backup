<!-- The open confirmation prompt of a run (spec 11.20), as a modal dialog.
     Always answerable: closing it answers Cancel. The answer kind matches the
     prompt (`set_up_with` only for set_up_encryption). -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { t, tn, num, dateTime } from "../lib/i18n/index.svelte";
  import { describeError, holdLabel, cloudLabel } from "../lib/labels";
  import Modal from "./Modal.svelte";
  import Notice from "./Notice.svelte";
  import PlanSummary from "./PlanSummary.svelte";
  import HeldRepos from "./HeldRepos.svelte";
  import PlanRows from "./PlanRows.svelte";
  import PassphraseFields from "./PassphraseFields.svelte";

  let prompt = $derived(app.prompt);
  let error = $state("");
  let sending = $state(false);
  let acknowledged = $state(false);
  let passphrase = $state("");
  let passphraseOk = $state(false);
  let noted = $state(false);

  // Reset the local answer state for each new prompt.
  let lastId = -1;
  $effect.pre(() => {
    const id = prompt?.id ?? -1;
    if (id !== lastId) {
      lastId = id;
      error = "";
      sending = false;
      acknowledged = false;
      passphrase = "";
      passphraseOk = false;
      noted = false;
    }
  });

  async function answer(a: api.ConfirmAnswer) {
    if (!prompt || sending) return;
    const id = prompt.id;
    sending = true;
    error = "";
    try {
      await api.answerConfirmation(id, a);
      if (app.prompt?.id === id) app.prompt = null;
    } catch (e) {
      if ((e as api.ApiError)?.kind === "not_found") {
        // The prompt was already answered or timed out: show what is open now.
        if (app.prompt?.id === id) app.prompt = null;
        void app.refreshPrompt();
      } else {
        error = describeError(e);
      }
    } finally {
      sending = false;
      passphrase = "";
    }
  }

  const cancel = () => void answer({ kind: "cancel" });
  const confirm = () => void answer({ kind: "confirm" });

  const fetchPage = (list: api.ListKind, offset: number, limit: number) =>
    api.confirmationPage(prompt!.id, list, offset, limit);

  let destructive = $derived(
    prompt?.request.kind === "review_plan" &&
      (prompt.request.reasons.includes("too_many_deletions") ||
        prompt.request.reasons.includes("sync_deletions")) &&
      prompt.request.summary.counts.delete > 0,
  );

  let encryption = $derived(
    prompt ? app.setting(prompt.request.setting_id)?.setting.encryption : undefined,
  );

  let settingStorage = $derived(
    prompt ? app.setting(prompt.request.setting_id)?.setting.passphrase_storage : undefined,
  );

  let title = $derived.by(() => {
    if (!prompt) return "";
    const name = prompt.request.setting_name;
    switch (prompt.request.kind) {
      case "create_backup":
        return t("prompt.create.title", { name });
      case "review_plan":
        return t("prompt.review.title", { name });
      case "take_over":
        return t("prompt.takeOver.title", { name });
      case "start_new_backup":
        return t("prompt.newBackup.title", { name });
      case "set_up_encryption":
        return t("prompt.encryption.title", { name });
      case "orphan_cleanup":
        return t("prompt.orphan.title", { name });
    }
  });
</script>

{#if prompt}
  {@const r = prompt.request}
  {#key prompt.id}
  <Modal
    {title}
    onclose={cancel}
    wide={r.kind === "review_plan" || r.kind === "orphan_cleanup"}
    tone={destructive || r.kind === "orphan_cleanup" ? "danger" : r.kind === "set_up_encryption" || r.kind === "take_over" ? "warning" : "normal"}
  >
    {#if r.kind === "create_backup"}
      <p>{t("prompt.create.body")}</p>
      <p class="path">{r.project_dir}</p>
      <p class="muted">{t("prompt.create.note")}</p>
    {:else if r.kind === "review_plan"}
      <p>{t("prompt.review.intro")}</p>
      <ul class="reasons">
        {#each r.reasons as reason (reason)}
          <li><strong>{t(`prompt.review.reason.${reason}`)}</strong> — {t(`prompt.review.reasonBody.${reason}`)}</li>
        {/each}
      </ul>
      <PlanSummary summary={r.summary} />
      {#if r.summary.new_secrets.length}
        <Notice tone="warning" title={tn("prompt.review.secretsTitle", r.summary.new_secrets.length)}>
          {#if encryption === "off" || encryption === undefined}
            {#if r.destination_cloud}
              <p><strong>{t("secrets.cloudPlain", { service: cloudLabel(r.destination_cloud) })}</strong></p>
            {/if}
            <p>{t("prompt.review.secretsBody")}</p>
          {:else}
            <p>{t(encryption === "all" ? "secrets.encryptedAll" : "secrets.encryptedSecrets")}</p>
          {/if}
          <ul class="secret-list">
            {#each r.summary.new_secrets.slice(0, 50) as s (s)}<li class="path">{s}</li>{/each}
          </ul>
          {#if r.summary.new_secrets.length > 50}
            <p class="muted">{t("common.andMore", { n: num(r.summary.new_secrets.length - 50) })}</p>
          {/if}
        </Notice>
      {/if}
      <h3 class="lists-title">{t("prompt.review.listsTitle")}</h3>
      <PlanRows
        actions={r.actions as api.Page<api.PlanAction>}
        items={r.items as api.Page<api.PlanItem>}
        fetch={fetchPage}
        deletions={destructive ? r.summary.counts.delete : null}
      />
      {#if destructive}
        <div class="ack">
          <p class="ack-count"><strong>{num(r.summary.counts.delete)}</strong> {t("prompt.review.ackCount")}</p>
          <label class="check">
            <input type="checkbox" bind:checked={acknowledged} />
            <span>{t("prompt.review.ack", { n: num(r.summary.counts.delete) })}</span>
          </label>
        </div>
      {/if}
    {:else if r.kind === "take_over"}
      <p>{t("prompt.takeOver.body")}</p>
      <dl class="kv">
        <dt>{t("identity.owner")}</dt><dd>{r.identity.owner_host}</dd>
        <dt>{t("identity.project")}</dt><dd>{r.identity.project_name}</dd>
        <dt>{t("identity.created")}</dt><dd>{dateTime(r.identity.created_at)}</dd>
        <dt>{t("identity.id")}</dt><dd class="mono">{r.identity.backup_id}</dd>
      </dl>
      <Notice tone="warning">{t("prompt.takeOver.warning")}</Notice>
    {:else if r.kind === "start_new_backup"}
      <p>{r.in_place ? t("prompt.newBackup.inPlace", { name: r.project_name }) : t("prompt.newBackup.newName", { name: r.project_name })}</p>
      <p class="muted">{t("prompt.newBackup.note")}</p>
    {:else if r.kind === "set_up_encryption"}
      <p>{t("prompt.encryption.body")}</p>
      <p class="path">{r.project_dir}</p>
      <Notice tone="warning" title={t("encryption.lossTitle")}>{t("encryption.lossBody")}</Notice>
      <PassphraseFields bind:value={passphrase} bind:valid={passphraseOk} min={r.min_passphrase_chars} />
      <p class="muted small-text">
        {settingStorage === "keychain" ? t("prompt.encryption.keychainOn") : t("prompt.encryption.keychainOff")}
      </p>
      <label class="check">
        <input type="checkbox" bind:checked={noted} />
        <span>{t("prompt.encryption.noted")}</span>
      </label>
    {:else if r.kind === "orphan_cleanup"}
      <p>{t("prompt.orphan.body", { n: num(r.actions.total) })}</p>
      {#if r.holds.length}
        <Notice tone="info" title={t("plan.holdsTitle")}>
          <ul>{#each r.holds as h, i (i)}<li>{holdLabel(h as { kind: string; count?: number })}</li>{/each}</ul>
        </Notice>
      {/if}
      <HeldRepos repos={r.held_repos ?? []} />
      {#if r.protected}<p class="muted">{t("prompt.orphan.protected", { n: num(r.protected) })}</p>{/if}
      <PlanRows actions={r.actions as api.Page<api.PlanAction>} items={r.items as api.Page<api.PlanItem>} fetch={fetchPage} />
      <div class="ack">
        <label class="check">
          <input type="checkbox" bind:checked={acknowledged} />
          <span>{t("prompt.orphan.ack", { n: num(r.actions.total) })}</span>
        </label>
      </div>
    {/if}

    {#if error}<Notice tone="error">{error}</Notice>{/if}

    {#snippet footer()}
      <button onclick={cancel} disabled={sending}>{t("common.cancel")}</button>
      {#if r.kind === "set_up_encryption"}
        <button
          class="primary"
          disabled={sending || !passphraseOk || !noted}
          onclick={() => void answer({ kind: "set_up_with", passphrase })}>{t("prompt.encryption.confirm")}</button
        >
      {:else if r.kind === "review_plan"}
        <button class={destructive ? "danger" : "primary"} disabled={sending || (destructive && !acknowledged)} onclick={confirm}>
          {destructive ? t("prompt.review.confirmDestructive", { n: num(r.summary.counts.delete) }) : t("prompt.review.confirm")}
        </button>
      {:else if r.kind === "orphan_cleanup"}
        <button class="danger" disabled={sending || !acknowledged || r.actions.total === 0} onclick={confirm}>
          {t("prompt.orphan.confirm", { n: num(r.actions.total) })}
        </button>
      {:else if r.kind === "create_backup"}
        <button class="primary" disabled={sending} onclick={confirm}>{t("prompt.create.confirm")}</button>
      {:else if r.kind === "take_over"}
        <button class="primary" disabled={sending} onclick={confirm}>{t("prompt.takeOver.confirm")}</button>
      {:else if r.kind === "start_new_backup"}
        <button class="primary" disabled={sending} onclick={confirm}>{t("prompt.newBackup.confirm")}</button>
      {/if}
    {/snippet}
  </Modal>
  {/key}
{/if}

<style>
  .reasons {
    padding-left: 18px;
    margin: 6px 0 12px;
  }
  .reasons li + li {
    margin-top: 4px;
  }
  .lists-title {
    margin: 14px 0 8px;
  }
  .ack-count {
    margin: 0 0 6px;
  }
  .ack-count strong {
    font-size: 1.5em;
    color: var(--danger);
    font-variant-numeric: tabular-nums;
  }
  .ack {
    margin-top: 12px;
    padding: 10px 12px;
    border: 1px solid var(--danger);
    border-radius: var(--radius-sm);
    background: var(--danger-soft);
  }
  .secret-list {
    max-height: 120px;
    overflow: auto;
    margin: 4px 0 0;
    padding-left: 18px;
  }
  .kv {
    margin: 10px 0;
  }
</style>
