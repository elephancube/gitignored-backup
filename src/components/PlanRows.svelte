<!-- Paged lists of a plan: the actions (what would be done) and the items
     (skips, warnings, errors), with a switch between them. -->
<script lang="ts">
  import type * as api from "../lib/api";
  import PagedList from "./PagedList.svelte";
  import Icon from "./Icon.svelte";
  import { t, num, bytes } from "../lib/i18n/index.svelte";
  import { planOpLabel, actionReasonLabel, planIssueLabel } from "../lib/labels";

  let {
    actions,
    items,
    fetch,
    height = 260,
    deletions = null,
  }: {
    actions: api.Page<api.PlanAction>;
    items: api.Page<api.PlanItem>;
    fetch: (list: api.ListKind, offset: number, limit: number) => Promise<api.Page>;
    height?: number;
    /** Number of moves to deleted/: shows a tab with only those (destructive reviews). */
    deletions?: number | null;
  } = $props();

  type Tab = "deletions" | "actions" | "items";
  let tab = $state<Tab>("actions");
  $effect.pre(() => {
    if (deletions) tab = "deletions";
  });
  const uid = Math.random().toString(36).slice(2);
  let tabs = $derived<Tab[]>(deletions ? ["deletions", "actions", "items"] : ["actions", "items"]);

  function onTabKey(e: KeyboardEvent) {
    const i = tabs.indexOf(tab);
    let next = i;
    if (e.key === "ArrowRight") next = (i + 1) % tabs.length;
    else if (e.key === "ArrowLeft") next = (i - 1 + tabs.length) % tabs.length;
    else if (e.key === "Home") next = 0;
    else if (e.key === "End") next = tabs.length - 1;
    else return;
    e.preventDefault();
    tab = tabs[next];
    document.getElementById(`tab-${uid}-${tab}`)?.focus();
  }

  const tone = (k: string) =>
    k === "move_to_deleted" ? "warn" : k === "add" ? "ok" : k === "update" ? "info" : "muted";
  const levelTone = (l: string) => (l === "error" ? "danger" : l === "warn" ? "warn" : "muted");
</script>

<div class="tabs" role="tablist" aria-label={t("plan.lists")} tabindex="-1" onkeydown={onTabKey}>
  {#each tabs as k (k)}
    <button
      role="tab"
      id="tab-{uid}-{k}"
      aria-selected={tab === k}
      aria-controls="panel-{uid}"
      tabindex={tab === k ? 0 : -1}
      onclick={() => (tab = k)}
    >
      {#if k === "deletions"}{t("plan.deletionsTab", { n: num(deletions ?? 0) })}
      {:else if k === "actions"}{t("plan.actionsTab", { n: num(actions.total) })}
      {:else}{t("plan.itemsTab", { n: num(items.total) })}{/if}
    </button>
  {/each}
</div>

<div class="list" role="tabpanel" id="panel-{uid}" aria-labelledby="tab-{uid}-{tab}">
  {#if tab === "deletions"}
    <PagedList
      total={deletions ?? 0}
      fetch={async (o, l) => (await fetch("deletions", o, l)).rows as api.PlanAction[]}
      label={t("plan.deletionsLabel")}
      {height}
    >
      {#snippet row(a: api.PlanAction)}
        <span class="op warn">{planOpLabel(a.op)}</span>
        <span class="path ellipsis" title={a.path}>{a.path}</span>
        <span class="spacer"></span>
        {#if a.size}<span class="muted small-text num">{bytes(a.size)}</span>{/if}
      {/snippet}
    </PagedList>
  {:else if tab === "actions"}
    <PagedList
      total={actions.total}
      first={actions.rows}
      fetch={async (o, l) => (await fetch("actions", o, l)).rows as api.PlanAction[]}
      label={t("plan.actionsLabel")}
      {height}
    >
      {#snippet row(a: api.PlanAction)}
        <span class="op {tone(a.op.kind)}">{planOpLabel(a.op)}</span>
        <span class="path ellipsis" title={a.path}>{a.path}</span>
        {#if a.is_secret}<span class="tag warn" title={t("plan.secret")}><Icon name="secret" size={12} />{t("plan.secret")}</span>{/if}
        {#if a.encrypted}<span class="tag" title={t("plan.encrypted")}><Icon name="lock" size={12} />{t("plan.encrypted")}</span>{/if}
        <span class="spacer"></span>
        <span class="muted small-text">{actionReasonLabel(a.reason)}</span>
        {#if a.size}<span class="muted small-text num">{bytes(a.size)}</span>{/if}
      {/snippet}
      {#snippet empty()}<p class="empty">{t("plan.noActions")}</p>{/snippet}
    </PagedList>
  {:else}
    <PagedList
      total={items.total}
      first={items.rows}
      fetch={async (o, l) => (await fetch("items", o, l)).rows as api.PlanItem[]}
      label={t("plan.itemsLabel")}
      {height}
    >
      {#snippet row(it: api.PlanItem)}
        <span class="op {levelTone(it.level)}">{t(`plan.level.${it.level}`)}</span>
        <span class="path ellipsis" title={it.path}>{it.path}</span>
        <span class="spacer"></span>
        <span class="muted small-text ellipsis" title={planIssueLabel(it.issue)}>{planIssueLabel(it.issue)}</span>
      {/snippet}
      {#snippet empty()}<p class="empty">{t("plan.noItems")}</p>{/snippet}
    </PagedList>
  {/if}
</div>

<style>
  .list {
    margin-top: 8px;
  }
  .op {
    flex: none;
    font-size: 0.82em;
    padding: 0 6px;
    border-radius: 3px;
    min-width: 92px;
    text-align: center;
    border: 1px solid currentColor;
  }
  .ok {
    color: var(--ok);
  }
  .info {
    color: var(--info);
  }
  .warn {
    color: var(--warn);
  }
  .danger {
    color: var(--danger);
  }
  .muted {
    color: var(--text-2);
  }
  .tag {
    display: inline-flex;
    gap: 3px;
    align-items: center;
    font-size: 0.8em;
    padding: 0 5px;
    border-radius: 3px;
    background: var(--muted-soft);
  }
  .tag.warn {
    background: var(--warn-soft);
  }
  .path {
    min-width: 0;
    flex: 0 1 auto;
  }
</style>
