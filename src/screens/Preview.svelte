<!-- Scan results / preview (spec ch.8): what a run would back up and do,
     without writing anything (scan_preview). Large lists are fetched page
     by page; the tree is rendered virtually. -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { router } from "../lib/stores/router.svelte";
  import { t, tn, tCode, num, bytes } from "../lib/i18n/index.svelte";
  import { describeError, skipReasonLabel, destStateLabel, cloudLabel, repoPathLabel } from "../lib/labels";
  import { runNow, forgetRepository } from "../lib/actions";
  import { buildTree, visibleRows, type TreeNode } from "../lib/tree";
  import Notice from "../components/Notice.svelte";
  import Icon from "../components/Icon.svelte";
  import PlanSummary from "../components/PlanSummary.svelte";
  import PlanRows from "../components/PlanRows.svelte";
  import VirtualList from "../components/VirtualList.svelte";

  let { id }: { id: string } = $props();

  let preview = $state<api.Preview | null>(null);
  let error = $state("");
  let scanning = $state(false);
  let entries = $state<api.ScanEntry[]>([]);
  let entriesLoaded = $state(false);
  let skipped = $state<api.SkippedEntry[]>([]);
  let expanded = $state(new Set<string>());

  const MAX_ROWS = 200_000;

  async function fetchAll<T>(pid: number, list: api.ListKind, first: api.Page): Promise<T[]> {
    const out = [...(first.rows as T[])];
    while (out.length < first.total && out.length < MAX_ROWS) {
      const p = await api.previewPage(pid, list, out.length, 1000);
      if (!p.rows.length) break;
      out.push(...(p.rows as T[]));
    }
    return out;
  }

  async function scan() {
    scanning = true;
    error = "";
    entriesLoaded = false;
    try {
      const p = await api.scanPreview(id);
      preview = p;
      const [e, s] = await Promise.all([
        fetchAll<api.ScanEntry>(p.preview_id, "entries", p.entries),
        fetchAll<api.SkippedEntry>(p.preview_id, "skipped", p.skipped),
      ]);
      entries = e;
      skipped = s;
      entriesLoaded = true;
      // Open the first level when it is small.
      const top = new Set<string>();
      const tree = buildTree(e, (x) => x.path);
      if ((tree.children?.size ?? 0) <= 8) for (const c of tree.children!.values()) if (c.children) top.add(c.path);
      expanded = top;
    } catch (err) {
      error = describeError(err);
    } finally {
      scanning = false;
    }
  }
  void scan();

  let setting = $derived(app.setting(id)?.setting);
  let tree = $derived(
    buildTree(entries, (x) => x.path, (x) => x.size, (x) => x.is_secret) as TreeNode<api.ScanEntry>,
  );
  let rows = $derived(visibleRows(tree, expanded));

  function toggle(path: string) {
    const next = new Set(expanded);
    if (next.has(path)) next.delete(path);
    else next.add(path);
    expanded = next;
  }

  let skipGroups = $derived.by(() => {
    const m = new Map<string, { label: string; count: number }>();
    for (const s of skipped) {
      const key = s.reason.kind === "preset" || s.reason.kind === "custom_pattern" ? `${s.reason.kind}:${s.reason.pattern}` : s.reason.kind;
      const g = m.get(key) ?? { label: skipReasonLabel(s.reason), count: 0 };
      g.count++;
      m.set(key, g);
    }
    return [...m.values()].sort((a, b) => b.count - a.count);
  });

  let destTone = $derived(
    !preview ? "info" : ["ok", "first_run"].includes(preview.destination.state) ? "info" : ["destination_missing", "unreachable"].includes(preview.destination.state) ? "warning" : "error",
  ) as "info" | "warning" | "error";

  let plainSecrets = $derived(!!preview && preview.secrets.length > 0 && setting?.encryption === "off");
</script>

<div class="page">
  <div class="page-header">
    <div>
      <button class="link back" onclick={() => router.go({ name: "settings" })}>← {t("nav.settings")}</button>
      <h1>{t("preview.title", { name: setting?.name ?? "" })}</h1>
    </div>
    <div class="actions">
      <button onclick={() => router.go({ name: "edit", id })}><Icon name="edit" size={14} /> {t("settings.edit")}</button>
      <button onclick={() => void scan()} disabled={scanning}><Icon name="search" size={14} /> {t("preview.rescan")}</button>
      <button class="primary" onclick={() => void runNow(id)} disabled={scanning || !!app.status?.current}>
        <Icon name="play" size={14} /> {t("settings.runNow")}
      </button>
    </div>
  </div>
  <p class="muted intro">{t("preview.intro")}</p>

  {#if error}<Notice tone="error">{error}</Notice>{/if}
  {#if scanning && !preview}<p class="muted" aria-live="polite">{t("preview.scanning")}</p>{/if}

  {#if preview}
    {@const sc = preview.scan}
    <section class="card">
      <h2>{t("preview.scanTitle")}</h2>
      <dl class="stats">
        <div><dt>{t("preview.files")}</dt><dd>{num(sc.file_count)}</dd></div>
        <div><dt>{t("preview.size")}</dt><dd>{bytes(sc.total_size)}</dd></div>
        <div><dt>{t("preview.emptyDirs")}</dt><dd>{num(sc.empty_dir_count)}</dd></div>
        <div class:attn={sc.secret_count > 0}><dt>{t("preview.secrets")}</dt><dd>{num(sc.secret_count)}</dd></div>
        <div><dt>{t("preview.skipped")}</dt><dd>{num(sc.skipped_count)}</dd></div>
        <div><dt>{t("preview.gitignores")}</dt><dd>{num(preview.gitignore_count)}</dd></div>
      </dl>
      {#if preview.enclosing_repository}
        <Notice tone="warning" title={t("preview.insideRepoTitle")}>
          {t("preview.insideRepoBody", { repo: preview.enclosing_repository })}
        </Notice>
      {/if}
      {#if !preview.repos.length}
        <Notice tone="warning">{t("preview.noRepos")}</Notice>
      {:else if !preview.gitignore_found}
        <Notice tone="warning">{t("preview.noGitignore")}</Notice>
      {/if}
      {#if preview.global_excludes_file}
        <p class="muted small-text">{t("preview.globalExcludes")} <span class="path">{preview.global_excludes_file}</span>
          {setting?.exclude_global_ignored ? t("preview.globalExcluded") : t("preview.globalIncluded")}</p>
      {/if}
    </section>

    {#if preview.repos.length}
      <section class="card">
        <h2>{t("preview.reposTitle", { n: num(preview.repos.length) })}</h2>
        <p class="muted">{t("preview.reposBody")}</p>
        <table class="list compact repos">
          <thead>
            <tr>
              <th>{t("preview.repoPath")}</th>
              <th class="num">{t("preview.repoFiles")}</th>
              <th class="num">{t("preview.repoSize")}</th>
              <th>{t("preview.repoNotes")}</th>
            </tr>
          </thead>
          <tbody>
            {#each preview.repos as r (r.path)}
              <tr>
                <td class="path">{repoPathLabel(r.path)}</td>
                <td class="num">{num(r.file_count)}</td>
                <td class="num">{bytes(r.total_size)}</td>
                <td class="small-text">
                  {#if r.error}
                    <span class="warn-text">{t("preview.repoError", { message: r.error })}</span>
                  {:else}
                    {#if r.warning_count}<span class="warn-text">{tn("preview.repoWarnings", r.warning_count)}</span>{/if}
                    {#if !r.gitignore_found}<span class="muted">{t("preview.repoNoGitignore")}</span>{/if}
                    {#if r.secret_count}<span class="secret-tag"><Icon name="secret" size={12} /> {num(r.secret_count)}</span>{/if}
                    {#if r.git_file}<span class="muted">{t("preview.repoGitFile")}</span>{/if}
                    {#if r.ignored}<span class="muted">{t("preview.repoIgnored")}</span>{/if}
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </section>
    {/if}

    <section class="card">
      <h2>{t("preview.destTitle")}</h2>
      <Notice tone={destTone}>
        {destStateLabel(preview.destination.state, { message: preview.destination.message, suggested: preview.destination.suggested_name })}
      </Notice>
      {#if preview.destination_cloud}
        <p class="cloud"><Icon name="cloud" size={14} /> {t("preview.cloud", { service: cloudLabel(preview.destination_cloud) })}</p>
      {/if}
    </section>

    {#if preview.secrets.length}
      <section class="card secrets">
        <h2><Icon name="secret" size={16} /> {tn("preview.secretsTitle", preview.secrets.length)}</h2>
        {#if plainSecrets && preview.destination_cloud}
          <Notice tone="error" title={t("secrets.cloudPlain", { service: cloudLabel(preview.destination_cloud) })}>{t("secrets.cloudPlainBody")}</Notice>
        {:else if plainSecrets}
          <Notice tone="warning">{t("secrets.plainBody")}</Notice>
        {:else}
          <Notice tone="info">{t(setting?.encryption === "all" ? "secrets.encryptedAll" : "secrets.encryptedSecrets")}</Notice>
        {/if}
        <p class="muted">{t("secrets.choices")}</p>
        <ul class="secret-list">
          {#each preview.secrets.slice(0, 200) as s (s)}<li class="path">{s}</li>{/each}
        </ul>
        {#if preview.secrets.length > 200}<p class="muted">{t("common.andMore", { n: num(preview.secrets.length - 200) })}</p>{/if}
        <button onclick={() => router.go({ name: "edit", id })}>{t("secrets.changeSettings")}</button>
      </section>
    {/if}

    {#if preview.plan}
      <section class="card">
        <h2>{t("preview.planTitle")}</h2>
        <PlanSummary
          summary={preview.plan}
          onForget={setting?.backup_id ? (p) => void forgetRepository(id, p).then((ok) => { if (ok) void scan(); }) : undefined}
        />
        <PlanRows
          actions={preview.actions as api.Page<api.PlanAction>}
          items={preview.items as api.Page<api.PlanItem>}
          fetch={(list, o, l) => api.previewPage(preview!.preview_id, list, o, l)}
        />
      </section>
    {:else}
      <section class="card"><p class="muted">{t("preview.noPlan")}</p></section>
    {/if}

    <section class="card">
      <div class="row">
        <h2>{t("preview.treeTitle")}</h2>
        <span class="spacer"></span>
        <button class="small" onclick={() => (expanded = new Set(rows.filter((r) => r.isDir).map((r) => r.node.path).concat([...expanded])))}>{t("tree.expand")}</button>
        <button class="small" onclick={() => (expanded = new Set())}>{t("tree.collapse")}</button>
      </div>
      {#if !entriesLoaded}
        <p class="muted">{t("common.loading")}</p>
      {:else if !entries.length}
        <p class="muted">{t("preview.noFiles")}</p>
      {:else}
        {#if entries.length < sc.file_count + sc.empty_dir_count}
          <p class="muted small-text">{t("preview.truncated", { n: num(entries.length) })}</p>
        {/if}
        <VirtualList count={rows.length} item={(i) => rows[i]} label={t("preview.treeTitle")} height={380} rowHeight={28}>
          {#snippet row(r)}
            <span class="tree-row" style:padding-left="{r.depth * 18}px">
              {#if r.isDir}
                <button class="ghost small twisty" aria-expanded={expanded.has(r.node.path)} aria-label={r.node.path} onclick={() => toggle(r.node.path)}>
                  <Icon name={expanded.has(r.node.path) ? "chevronDown" : "chevronRight"} size={14} />
                  <Icon name="folder" size={14} />
                  <span>{r.node.name}</span>
                </button>
                <span class="muted small-text">{t("tree.folderInfo", { n: num(r.node.files), size: bytes(r.node.size) })}</span>
                {#if r.node.flagged}<span class="secret-tag"><Icon name="secret" size={12} /> {num(r.node.flagged)}</span>{/if}
              {:else}
                <span class="leaf"><Icon name={r.node.value?.kind === "empty_dir" ? "folder" : "file"} size={14} /> {r.node.name}</span>
                {#if r.node.value?.is_secret}<span class="secret-tag"><Icon name="secret" size={12} /> {t("plan.secret")}</span>{/if}
                <span class="spacer"></span>
                <span class="muted small-text">{r.node.value?.kind === "empty_dir" ? t("tree.emptyDir") : bytes(r.node.size)}</span>
              {/if}
            </span>
          {/snippet}
        </VirtualList>
      {/if}
    </section>

    <section class="card">
      <h2>{t("preview.skippedTitle", { n: num(skipped.length) })}</h2>
      {#if skipGroups.length}
        <table class="list compact">
          <tbody>
            {#each skipGroups as g, i (i)}
              <tr><td>{g.label}</td><td class="num">{num(g.count)}</td></tr>
            {/each}
          </tbody>
        </table>
        <details>
          <summary>{t("preview.skippedList")}</summary>
          <VirtualList count={skipped.length} item={(i) => skipped[i]} label={t("preview.skippedList")} height={260}>
            {#snippet row(s)}
              <Icon name={s.is_dir ? "folder" : "file"} size={14} />
              <span class="path ellipsis">{s.path}{s.is_dir ? "/" : ""}</span>
              <span class="spacer"></span>
              <span class="muted small-text">{skipReasonLabel(s.reason)}</span>
            {/snippet}
          </VirtualList>
        </details>
      {:else}
        <p class="muted">{t("preview.noSkipped")}</p>
      {/if}
    </section>

    {#if preview.warnings.length || preview.notes.length}
      <section class="card">
        <h2>{t("preview.warningsTitle")}</h2>
        <ul>
          {#each preview.warnings as w, i (i)}<li>{#if w.path}<span class="path">{w.path}</span>: {/if}{w.message}</li>{/each}
          {#each preview.notes as n (n)}<li class="muted">{tCode("previewNote", n, n)}</li>{/each}
        </ul>
      </section>
    {/if}
  {/if}
</div>

<style>
  .back {
    font-size: 0.9em;
    margin-bottom: 4px;
  }
  .intro {
    margin: -8px 0 14px;
  }
  .stats {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(130px, 1fr));
    gap: 8px;
    margin: 0 0 10px;
  }
  .stats div {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 6px 10px;
    background: var(--surface-2);
  }
  .stats div.attn {
    border-color: var(--warn);
  }
  dt {
    color: var(--text-2);
    font-size: 0.85em;
  }
  dd {
    margin: 0;
    font-size: 1.15em;
    font-weight: 600;
  }
  .cloud {
    display: flex;
    align-items: center;
    gap: 6px;
    margin-top: 8px;
  }
  .secrets h2 {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .secret-list {
    max-height: 160px;
    overflow: auto;
    padding-left: 18px;
  }
  .tree-row {
    display: flex;
    align-items: center;
    gap: 6px;
    width: 100%;
    min-width: 0;
  }
  .twisty {
    min-height: 24px;
    padding: 0 4px;
    gap: 4px;
  }
  .leaf {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding-left: 24px;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .secret-tag {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    font-size: 0.78em;
    padding: 0 5px;
    border-radius: 3px;
    background: var(--warn-soft);
    color: var(--warn);
  }
  table.compact td {
    padding: 4px 8px;
  }
  details summary {
    cursor: pointer;
    margin: 10px 0 6px;
  }
</style>
