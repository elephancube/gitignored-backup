<!-- Restore (spec 9, 11.14): choose a backup, pick files and their restore
     points in a tree, choose the target, decide conflicts, unlock encrypted
     files with the passphrase, run with progress, show the report. Files at
     the restore destination are never deleted. -->
<script lang="ts">
  import { onDestroy } from "svelte";
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { toast } from "../lib/stores/toasts.svelte";
  import { t, num, bytes, dateTime, localStamp, percent } from "../lib/i18n/index.svelte";
  import {
    describeError,
    openWarningLabel,
    restoreActionLabel,
    restoreErrorLabel,
  } from "../lib/labels";
  import { buildTree, visibleRows, type TreeNode } from "../lib/tree";
  import VirtualList from "../components/VirtualList.svelte";
  import Notice from "../components/Notice.svelte";
  import Icon from "../components/Icon.svelte";
  import RestoreReportView from "../components/RestoreReportView.svelte";
  import { router } from "../lib/stores/router.svelte";
  import { dialogs } from "../lib/stores/dialogs.svelte";

  let { settingId = null }: { settingId?: string | null } = $props();

  type Step = "choose" | "select" | "plan" | "running" | "done";
  let step = $state<Step>("choose");
  let opened = $state<api.RestoreOpened | null>(null);
  let error = $state("");
  let busy = $state(false);

  // --------------------------------------------------------------- open

  let destroyed = false;

  async function close() {
    // Never while the worker executes the session's plan.
    if (opened && !app.restoreRunning) {
      const id = opened.session_id;
      opened = null;
      await api.restoreClose(id).catch(() => {});
    }
  }
  onDestroy(() => {
    destroyed = true;
    void close();
  });

  async function openSetting(id: string) {
    await openWith(() => api.restoreOpen(id));
  }
  async function openFolder() {
    await openWith(() => api.restoreOpenFolder());
  }
  async function openWith(f: () => Promise<api.RestoreOpened | null>) {
    busy = true;
    error = "";
    try {
      const o = await f();
      if (!o) return;
      if (destroyed) {
        // Left the screen while the backup was opening.
        await api.restoreClose(o.session_id).catch(() => {});
        return;
      }
      await close();
      opened = o;
      initSelection(o);
      targetMode = o.default_target ? "original" : "other";
      otherTarget = "";
      plan = null;
      report = null;
      step = "select";
    } catch (e) {
      error = describeError(e);
    } finally {
      busy = false;
    }
  }

  $effect.pre(() => {
    if (settingId) void openSetting(settingId);
  });

  // ---------------------------------------------------------- selection

  let files = $derived((opened?.backup.files ?? []) as api.FileNode[]);
  /** Selected files and their restore point. */
  let chosen = $state(new Map<string, api.RestorePoint>());
  let expanded = $state(new Set<string>());
  let filter = $state("");

  function initSelection(o: api.RestoreOpened) {
    const m = new Map<string, api.RestorePoint>();
    for (const f of o.backup.files) if (f.current) m.set(f.path, { kind: "latest" });
    chosen = m;
    expanded = new Set();
  }

  let shownFiles = $derived(filter ? files.filter((f) => f.path.toLowerCase().includes(filter.toLowerCase())) : files);
  let tree = $derived(
    buildTree(shownFiles, (f) => f.path, (f) => f.current?.size ?? f.current?.stored_size ?? 0) as TreeNode<api.FileNode>,
  );
  let rows = $derived(visibleRows(tree, filter ? new Set(allDirs(tree)) : expanded));

  function allDirs(n: TreeNode<api.FileNode>): string[] {
    const out: string[] = [];
    const walk = (x: TreeNode<api.FileNode>) => {
      if (x.children) {
        if (x.path) out.push(x.path);
        for (const c of x.children.values()) walk(c);
      }
    };
    walk(n);
    return out;
  }

  // Selected count per folder (for the folder checkboxes).
  let selectedIn = $derived.by(() => {
    const m = new Map<string, number>();
    for (const p of chosen.keys()) {
      const parts = p.split("/");
      for (let i = 1; i < parts.length; i++) {
        const k = parts.slice(0, i).join("/");
        m.set(k, (m.get(k) ?? 0) + 1);
      }
    }
    return m;
  });

  function defaultPoint(f: api.FileNode): api.RestorePoint | null {
    if (f.current) return { kind: "latest" };
    if (f.deleted.length) return { kind: "deleted", id: f.deleted[f.deleted.length - 1].id };
    if (f.versions.length) return { kind: "version", id: f.versions[f.versions.length - 1].id };
    return null;
  }

  function toggleFile(f: api.FileNode, on: boolean) {
    const m = new Map(chosen);
    if (on) {
      const p = defaultPoint(f);
      if (p) m.set(f.path, p);
    } else m.delete(f.path);
    chosen = m;
  }

  function toggleFolder(n: TreeNode<api.FileNode>, on: boolean) {
    const m = new Map(chosen);
    const walk = (x: TreeNode<api.FileNode>) => {
      if (x.value) {
        if (on) {
          if (x.value.current && !m.has(x.value.path)) m.set(x.value.path, { kind: "latest" });
        } else m.delete(x.value.path);
      }
      if (x.children) for (const c of x.children.values()) walk(c);
    };
    walk(n);
    chosen = m;
  }

  function selectAllCurrent(on: boolean) {
    const m = new Map<string, api.RestorePoint>();
    if (on) for (const f of files) if (f.current) m.set(f.path, { kind: "latest" });
    chosen = m;
  }

  function pointKey(p: api.RestorePoint | undefined): string {
    if (!p) return "";
    return p.kind === "latest" ? "latest" : `${p.kind}:${p.id}`;
  }
  function setPoint(f: api.FileNode, key: string) {
    const m = new Map(chosen);
    if (key === "latest") m.set(f.path, { kind: "latest" });
    else {
      const i = key.indexOf(":");
      const kind = key.slice(0, i) as "version" | "deleted";
      m.set(f.path, { kind, id: key.slice(i + 1) });
    }
    chosen = m;
  }

  function toggleExpand(path: string) {
    const next = new Set(expanded);
    if (next.has(path)) next.delete(path);
    else next.add(path);
    expanded = next;
  }

  let currentPaths = $derived(new Set(files.filter((f) => f.current).map((f) => f.path)));
  let isAll = $derived(
    chosen.size === currentPaths.size &&
      [...chosen.entries()].every(([p, pt]) => pt.kind === "latest" && currentPaths.has(p)),
  );

  // ------------------------------------------------------------- target

  let targetMode = $state<"original" | "other">("original");
  let otherTarget = $state("");
  let target = $derived(targetMode === "original" ? (opened?.default_target ?? null) : otherTarget || null);

  async function pickTarget() {
    try {
      const p = await api.pickFolder("restore_target");
      if (p) {
        otherTarget = p;
        targetMode = "other";
      }
    } catch (e) {
      toast.error(describeError(e));
    }
  }

  // --------------------------------------------------------------- plan

  let plan = $state<api.RestorePlan | null>(null);
  let decisions = $state<Record<string, api.ConflictDecision>>({});
  let decideAll = $state<api.ConflictDecision | null>(null);
  let passphrase = $state("");
  let useKeychain = $state(true);

  async function makePlan(bulk: boolean) {
    if (!opened) return;
    busy = true;
    error = "";
    try {
      const selection: api.Selection = isAll && !bulk
        ? { kind: "all" }
        : { kind: "files", files: [...chosen.entries()].map(([path, point]) => ({ path, point })) };
      plan = await api.restorePlan(opened.session_id, selection, target, bulk);
      decisions = {};
      decideAll = null;
      step = "plan";
    } catch (e) {
      error = describeError(e);
    } finally {
      busy = false;
    }
  }

  let conflicts = $derived(plan?.items.filter((i) => i.action.kind === "conflict") ?? []);
  let needsKey = $derived(
    !!plan &&
      plan.items.some(
        (i) => i.encrypted && i.plain_name === null && ["write", "replace", "conflict"].includes(i.action.kind),
      ),
  );
  let undecided = $derived(conflicts.filter((c) => !decisions[c.path] && !decideAll).length);
  let writes = $derived(plan ? plan.counts.write + plan.counts.replace : 0);

  // -------------------------------------------------------------- execute

  let report = $state<api.RestoreReport | null>(null);

  async function execute() {
    if (!opened || !plan) return;
    busy = true;
    error = "";
    try {
      if (needsKey) {
        const viaKeychain = opened.keychain_passphrase && useKeychain && !passphrase;
        await api.restoreUnlock(opened.session_id, viaKeychain ? null : passphrase);
      }
      passphrase = "";
      step = "running";
      app.restoreProgress = null;
      app.restoreRunning = true;
      router.guard = blockWhileRunning;
      const backup = opened.backup.identity.project_name;
      const target = plan.target_root;
      report = await api.restoreExecute(opened.session_id, { all: decideAll, per_path: $state.snapshot(decisions) });
      app.lastRestore = { report, backup, target, at: new Date().toISOString() };
      step = "done";
    } catch (e) {
      error = describeError(e);
      if (step === "running") step = "plan";
    } finally {
      busy = false;
      if (app.restoreRunning) {
        app.restoreRunning = false;
        router.guard = null;
        if (destroyed) void close();
      }
    }
  }

  /** Navigation guard while restoring: explain and stay. */
  async function blockWhileRunning(): Promise<boolean> {
    await dialogs.ask({
      title: t("restore.busyTitle"),
      body: t("restore.busyBody"),
      confirmLabel: t("common.ok"),
    });
    return false;
  }

  let prog = $derived(opened && app.restoreProgress?.session_id === opened.session_id ? app.restoreProgress : null);
  let progRatio = $derived(prog ? (prog.bytes_total ? prog.bytes_done / prog.bytes_total : prog.items_total ? prog.items_done / prog.items_total : 0) : null);


  const restorable = $derived(app.settings.filter((s) => s.setting.backup_id));
  const actionTone = (k: string) => (k === "error" ? "danger" : k === "conflict" ? "warn" : k.startsWith("skip") ? "muted" : "ok");
</script>

<div class="page wide">
  <div class="page-header">
    <h1>{t("restore.title")}</h1>
    {#if step !== "choose"}
      <div class="actions">
        <button disabled={step === "running" || busy} onclick={async () => { await close(); step = "choose"; }}>{t("restore.chooseOther")}</button>
      </div>
    {/if}
  </div>

  {#if error}<Notice tone="error">{error}</Notice>{/if}

  {#if step === "choose" && app.lastRestore}
    <section class="card">
      <h2>{t("restore.lastTitle", { name: app.lastRestore.backup })}</h2>
      <p class="muted small-text">{dateTime(app.lastRestore.at)} · <span class="path">{app.lastRestore.target}</span></p>
      <RestoreReportView report={app.lastRestore.report}>
        {#snippet actions()}
          <button onclick={() => (app.lastRestore = null)}>{t("restore.dismiss")}</button>
        {/snippet}
      </RestoreReportView>
    </section>
  {/if}

  {#if step === "choose"}
    <section class="card">
      <h2>{t("restore.chooseTitle")}</h2>
      <p class="muted">{t("restore.chooseIntro")}</p>
      {#if restorable.length}
        <table class="list">
          <tbody>
            {#each restorable as s (s.setting.id)}
              <tr>
                <td><strong>{s.setting.name}</strong><div class="muted small-text path">{s.setting.dest_root}</div></td>
                <td class="num"><button onclick={() => void openSetting(s.setting.id)} disabled={busy}>{t("restore.open")}</button></td>
              </tr>
            {/each}
          </tbody>
        </table>
      {:else}
        <p class="muted">{t("restore.noSettings")}</p>
      {/if}
      <div class="row other">
        <button onclick={openFolder} disabled={busy}><Icon name="folder" size={14} /> {t("restore.openFolder")}…</button>
        <span class="muted small-text">{t("restore.openFolderHint")}</span>
      </div>
    </section>
  {/if}

  {#if opened && step !== "choose"}
    {@const b = opened.backup}
    <section class="card">
      <h2>{t("restore.backupTitle", { name: b.identity.project_name })}</h2>
      <dl class="kv">
        <dt>{t("restore.folder")}</dt><dd class="path">{b.project_dir}</dd>
        <dt>{t("identity.owner")}</dt><dd>{b.identity.owner_host}</dd>
        <dt>{t("identity.created")}</dt><dd>{dateTime(b.identity.created_at)}</dd>
        <dt>{t("restore.filesCount")}</dt><dd>{num(files.length)}</dd>
        <dt>{t("restore.encryption")}</dt><dd>{b.encryption_set_up ? t("restore.encryptionOn") : t("restore.encryptionOff")}</dd>
      </dl>
      {#if b.manifest.kind === "listed"}<Notice tone="info">{t("restore.listed")}</Notice>{/if}
      {#if b.backup_in_progress}
        <Notice tone="warning">{t("restore.inProgress", { host: b.backup_in_progress.host, time: dateTime(b.backup_in_progress.started_at) })}</Notice>
      {/if}
      {#each b.warnings as w, i (i)}<Notice tone="warning">{openWarningLabel(w)}</Notice>{/each}
    </section>
  {/if}

  {#if opened && step === "select"}
    <section class="card">
      <h2>{t("restore.targetTitle")}</h2>
      <div class="radios" role="radiogroup" aria-label={t("restore.targetTitle")}>
        <label class="check">
          <input type="radio" name="target" value="original" bind:group={targetMode} disabled={!opened.default_target} />
          <span>{t("restore.targetOriginal")}{#if opened.default_target}<br /><span class="path muted">{opened.default_target}</span>{/if}</span>
        </label>
        <label class="check">
          <input type="radio" name="target" value="other" bind:group={targetMode} />
          <span>{t("restore.targetOther")}{#if otherTarget}<br /><span class="path muted">{otherTarget}</span>{/if}</span>
        </label>
        <div><button class="small" onclick={pickTarget}><Icon name="folder" size={14} /> {t("edit.choose")}…</button></div>
      </div>
      <p class="muted small-text">{t("restore.neverDeletes")}</p>
      <div class="row">
        <button class="primary" disabled={busy || !target || chosen.size === 0} onclick={() => void makePlan(false)}>
          {t("restore.planSelected", { n: num(chosen.size) })}
        </button>
        <button disabled={busy || !opened.default_target || targetMode !== "original"} onclick={() => void makePlan(true)} title={t("restore.bulkHint")}>
          {t("restore.bulk")}
        </button>
      </div>
      <p class="muted small-text">{t("restore.bulkHint")}</p>
    </section>

    <section class="card">
      <div class="row">
        <h2>{t("restore.filesTitle")}</h2>
        <span class="spacer"></span>
        <label class="visually-hidden" for="r-filter">{t("restore.filter")}</label>
        <input id="r-filter" type="text" placeholder={t("restore.filter")} bind:value={filter} />
        <button class="small" onclick={() => selectAllCurrent(true)}>{t("restore.selectAll")}</button>
        <button class="small" onclick={() => selectAllCurrent(false)}>{t("restore.selectNone")}</button>
      </div>
      <p class="muted small-text">{t("restore.filesHint")}</p>
      {#if !files.length}
        <p class="muted">{t("restore.empty")}</p>
      {:else}
        <VirtualList count={rows.length} item={(i) => rows[i]} label={t("restore.filesTitle")} height={420} rowHeight={34}>
          {#snippet row(r)}
            <span class="tree-row" style:padding-left="{r.depth * 18}px">
              {#if r.isDir}
                {@const sel = selectedIn.get(r.node.path) ?? 0}
                <input
                  type="checkbox"
                  aria-label={t("restore.selectFolder", { name: r.node.path })}
                  checked={sel > 0 && sel >= r.node.files}
                  indeterminate={sel > 0 && sel < r.node.files}
                  onchange={(e) => toggleFolder(r.node, (e.currentTarget as HTMLInputElement).checked)}
                />
                <button class="ghost small twisty" aria-expanded={expanded.has(r.node.path) || !!filter} onclick={() => toggleExpand(r.node.path)}>
                  <Icon name={expanded.has(r.node.path) || filter ? "chevronDown" : "chevronRight"} size={14} />
                  <Icon name="folder" size={14} /> {r.node.name}
                </button>
                <span class="muted small-text">{t("restore.folderInfo", { sel: num(sel), n: num(r.node.files) })}</span>
              {:else if r.node.value}
                {@const f = r.node.value}
                <input
                  type="checkbox"
                  aria-label={t("restore.selectFile", { name: f.path })}
                  checked={chosen.has(f.path)}
                  disabled={!defaultPoint(f)}
                  onchange={(e) => toggleFile(f, (e.currentTarget as HTMLInputElement).checked)}
                />
                <span class="leaf ellipsis" title={f.path}><Icon name="file" size={14} /> {r.node.name}</span>
                {#if f.current?.encrypted}<Icon name="lock" size={12} />{/if}
                {#if !f.current}<span class="tag warn">{t("restore.onlyHistory")}</span>{/if}
                <span class="spacer"></span>
                {#if f.versions.length || f.deleted.length || !f.current}
                  <label class="visually-hidden" for="pt-{r.node.path}">{t("restore.point", { name: f.path })}</label>
                  <select
                    id="pt-{r.node.path}"
                    class="point"
                    value={pointKey(chosen.get(f.path)) || pointKey(defaultPoint(f) ?? undefined)}
                    onchange={(e) => setPoint(f, (e.currentTarget as HTMLSelectElement).value)}
                  >
                    {#if f.current}<option value="latest">{t("restore.latest")}</option>{/if}
                    {#each [...f.versions].reverse() as v (v.id)}
                      <option value="version:{v.id}">{t("restore.version", { time: localStamp(v.taken_at) })}</option>
                    {/each}
                    {#each [...f.deleted].reverse() as d (d.id)}
                      <option value="deleted:{d.id}">{t("restore.deleted", { time: localStamp(d.taken_at) })}</option>
                    {/each}
                  </select>
                {:else}
                  <span class="muted small-text">{t("restore.latest")}</span>
                {/if}
                <span class="muted small-text size">{f.current?.size != null ? bytes(f.current.size) : ""}</span>
              {/if}
            </span>
          {/snippet}
        </VirtualList>
      {/if}
    </section>
  {/if}

  {#if opened && plan && (step === "plan" || step === "running")}
    <section class="card">
      <h2>{t("restore.planTitle")}</h2>
      <p class="muted">{t("restore.into")} <span class="path">{plan.target_root}</span></p>
      <dl class="counts">
        <div><dt>{t("restoreAction.write")}</dt><dd>{num(plan.counts.write)}</dd></div>
        <div><dt>{t("restoreAction.replace")}</dt><dd>{num(plan.counts.replace)}</dd></div>
        <div class:attn={plan.counts.conflict > 0}><dt>{t("restoreAction.conflict")}</dt><dd>{num(plan.counts.conflict)}</dd></div>
        <div><dt>{t("restoreAction.skip_identical")}</dt><dd>{num(plan.counts.skip_identical)}</dd></div>
        <div><dt>{t("restoreAction.skip_by_policy")}</dt><dd>{num(plan.counts.skip_by_policy)}</dd></div>
        <div class:attn={plan.counts.error > 0}><dt>{t("restoreAction.error")}</dt><dd>{num(plan.counts.error)}</dd></div>
      </dl>
      {#if plan.counts.replace || conflicts.length}
        <Notice tone="info">{t("restore.keptExplain")}</Notice>
      {/if}

      {#if conflicts.length}
        <h3 class="sub">{t("restore.conflictsTitle", { n: num(conflicts.length) })}</h3>
        <p class="muted">{t("restore.conflictsIntro")}</p>
        <div class="row">
          <span>{t("restore.forAll")}</span>
          <div class="tabs" role="group" aria-label={t("restore.forAll")}>
            <button aria-pressed={decideAll === "overwrite"} onclick={() => (decideAll = decideAll === "overwrite" ? null : "overwrite")}>{t("restore.overwrite")}</button>
            <button aria-pressed={decideAll === "skip"} onclick={() => (decideAll = decideAll === "skip" ? null : "skip")}>{t("restore.skip")}</button>
          </div>
          {#if undecided}<span class="warn-text">{t("restore.undecided", { n: num(undecided) })}</span>{/if}
        </div>
        <VirtualList count={conflicts.length} item={(i) => conflicts[i]} label={t("restore.conflictsTitle", { n: num(conflicts.length) })} height={240} rowHeight={34}>
          {#snippet row(c)}
            <span class="path ellipsis" title={c.target_name}>{c.target_name}</span>
            <span class="muted small-text">{c.sameness.kind === "unknown" ? t("restore.mayDiffer") : t("restore.differs")}</span>
            <span class="spacer"></span>
            <label class="visually-hidden" for="dec-{c.path}">{t("restore.decision", { name: c.target_name })}</label>
            <select
              id="dec-{c.path}"
              value={decisions[c.path] ?? ""}
              onchange={(e) => {
                const v = (e.currentTarget as HTMLSelectElement).value as api.ConflictDecision | "";
                const next = { ...decisions };
                if (v) next[c.path] = v;
                else delete next[c.path];
                decisions = next;
              }}
            >
              <option value="">{decideAll ? t("restore.followAll", { choice: t(decideAll === "overwrite" ? "restore.overwrite" : "restore.skip") }) : t("restore.undecidedOption")}</option>
              <option value="overwrite">{t("restore.overwrite")}</option>
              <option value="skip">{t("restore.skip")}</option>
            </select>
          {/snippet}
        </VirtualList>
      {/if}

      {#if plan.items.length}
        <details class="items">
          <summary>{t("restore.allItems", { n: num(plan.items.length) })}</summary>
          <VirtualList count={plan.items.length} item={(i) => plan!.items[i]} label={t("restore.allItems", { n: num(plan.items.length) })} height={260}>
            {#snippet row(it)}
              <span class="op {actionTone(it.action.kind)}">{restoreActionLabel(it.action)}</span>
              <span class="path ellipsis" title={it.target_name}>{it.target_name}</span>
              {#if it.encrypted}<Icon name="lock" size={12} />{/if}
              <span class="spacer"></span>
              {#if it.action.error}<span class="err small-text ellipsis">{restoreErrorLabel(it.action.error)}</span>{/if}
            {/snippet}
          </VirtualList>
        </details>
      {/if}

      {#if needsKey}
        <div class="key">
          <h3><Icon name="lock" size={15} /> {t("restore.passTitle")}</h3>
          <p class="muted">{t("restore.passBody")}</p>
          {#if opened.keychain_passphrase}
            <label class="check"><input type="checkbox" bind:checked={useKeychain} /> <span>{t("restore.useKeychain")}</span></label>
          {/if}
          {#if !opened.keychain_passphrase || !useKeychain}
            <div class="field">
              <label for="r-pass">{t("passphrase.current")}</label>
              <input id="r-pass" type="password" bind:value={passphrase} autocomplete="current-password" />
            </div>
          {/if}
        </div>
      {/if}

      <div class="row run">
        <button onclick={() => { step = "select"; plan = null; }} disabled={busy}>{t("common.back")}</button>
        <button
          class="primary"
          disabled={busy || (writes === 0 && conflicts.length === 0) || (needsKey && !passphrase && !(opened.keychain_passphrase && useKeychain))}
          onclick={execute}
        >
          {t("restore.run")}
        </button>
      </div>
      {#if step === "running"}
        <div class="progress" aria-live="polite">
          <div class="bar" role="progressbar" aria-label={t("running.progress")} aria-valuemin="0" aria-valuemax="100" aria-valuenow={progRatio === null ? undefined : Math.round(progRatio * 100)}>
            <div class="fill" style:width="{(progRatio ?? 0) * 100}%"></div>
          </div>
          <p class="muted small-text">
            {#if prog}{t("running.of", { done: num(prog.items_done), total: num(prog.items_total) })} · {percent(progRatio ?? 0)} · <span class="path">{prog.path}</span>{:else}{t("running.preparing")}{/if}
          </p>
          <button class="danger small" onclick={() => void api.cancelRun()}>{t("common.cancel")}</button>
        </div>
      {/if}
    </section>
  {/if}

  {#if report && step === "done"}
    <section class="card">
      <h2>{t("restore.reportTitle")}</h2>
      <RestoreReportView {report}>
        {#snippet actions()}
          <button onclick={() => { step = "select"; plan = null; report = null; }}>{t("restore.again")}</button>
        {/snippet}
      </RestoreReportView>
    </section>
  {/if}
</div>

<style>
  .page.wide {
    max-width: 1100px;
  }
  .other {
    margin-top: 14px;
  }
  .radios {
    display: grid;
    gap: 8px;
    margin-bottom: 8px;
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
    min-width: 0;
  }
  .point {
    min-height: 26px;
    padding: 1px 4px;
    max-width: 260px;
  }
  .size {
    min-width: 64px;
    text-align: right;
  }
  .tag {
    font-size: 0.78em;
    padding: 0 5px;
    border-radius: 3px;
    background: var(--muted-soft);
  }
  .tag.warn {
    background: var(--warn-soft);
    color: var(--warn);
  }
  .counts {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(140px, 1fr));
    gap: 8px;
    margin: 8px 0;
  }
  .counts div {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 6px 10px;
    background: var(--surface-2);
  }
  .counts div.attn {
    border-color: var(--warn);
  }
  .counts dt {
    color: var(--text-2);
    font-size: 0.85em;
  }
  .counts dd {
    margin: 0;
    font-size: 1.15em;
    font-weight: 600;
  }
  .sub {
    margin: 14px 0 6px;
  }
  .items {
    margin-top: 12px;
  }
  .items summary {
    cursor: pointer;
    margin-bottom: 6px;
  }
  .op {
    flex: none;
    font-size: 0.8em;
    padding: 0 6px;
    border-radius: 3px;
    min-width: 100px;
    text-align: center;
    border: 1px solid currentColor;
  }
  .ok {
    color: var(--ok);
  }
  .warn,
  .warn-text {
    color: var(--warn);
  }
  .danger,
  .err {
    color: var(--danger);
  }
  .muted.op {
    color: var(--text-2);
  }
  .key {
    margin-top: 14px;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
  }
  .key h3 {
    display: flex;
    gap: 6px;
    align-items: center;
  }
  .run {
    margin-top: 14px;
  }
  .bar {
    height: 10px;
    border-radius: 5px;
    background: var(--muted-soft);
    overflow: hidden;
    margin: 12px 0 6px;
  }
  .fill {
    height: 100%;
    background: var(--accent);
  }
</style>
