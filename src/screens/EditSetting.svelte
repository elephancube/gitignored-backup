<!-- Edit setting (spec ch.3, 4, 5, 7, 9): folders, mode, schedule, exclusions,
     safeguards, versions, encryption, warnings and watching. Every change is
     validated by the backend; errors block saving, warnings do not. -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { router } from "../lib/stores/router.svelte";
  import { toast } from "../lib/stores/toasts.svelte";
  import { dialogs } from "../lib/stores/dialogs.svelte";
  import { t, tn, num } from "../lib/i18n/index.svelte";
  import { issueLabel, describeError, weekdays, weekdayLabel } from "../lib/labels";
  import { guarded, runNow } from "../lib/actions";
  import { PRESETS } from "../lib/presets";
  import Notice from "../components/Notice.svelte";
  import Icon from "../components/Icon.svelte";
  import EncryptionKey from "../components/EncryptionKey.svelte";

  let {
    id,
    draft: initialDraft,
    initialIssues = [],
  }: { id: string | null; draft?: api.BackupSetting; initialIssues?: api.Issue[] } = $props();

  let draft = $state<api.BackupSetting | null>(null);
  let original = $state("");
  let issues = $state<api.Issue[]>([]);
  let loadError = $state("");
  let saving = $state(false);
  let validating = $state(false);
  // A setting not stored yet (created with errors): saved by "Save".
  let isNew = $state(false);
  let excludesText = $state("");
  let secretsText = $state("");

  const MB = 1024 * 1024;

  async function load() {
    try {
      const s = initialDraft ?? (id ? await api.getSetting(id) : null);
      if (!s) throw new Error("no setting");
      isNew = !id;
      draft = $state.snapshot(s) as api.BackupSetting;
      original = isNew ? "" : JSON.stringify(draft);
      excludesText = s.custom_excludes.join("\n");
      secretsText = s.extra_secret_patterns.join("\n");
      issues = initialIssues;
    } catch (e) {
      loadError = describeError(e);
    }
  }
  void load();

  const lines = (s: string) =>
    s
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter((l) => l.length > 0);

  $effect(() => {
    if (!draft) return;
    draft.custom_excludes = lines(excludesText);
    draft.extra_secret_patterns = lines(secretsText);
  });

  let dirty = $derived(!!draft && (isNew || JSON.stringify(draft) !== original));

  // Validate after changes (debounced).
  let timer: ReturnType<typeof setTimeout> | undefined;
  let seq = 0;
  $effect(() => {
    if (!draft) return;
    const snapshot = $state.snapshot(draft) as api.BackupSetting;
    clearTimeout(timer);
    timer = setTimeout(async () => {
      const my = ++seq;
      validating = true;
      try {
        const r = await api.validateSetting(snapshot);
        if (my === seq) issues = r;
      } catch (e) {
        if (my === seq) toast.error(describeError(e));
      } finally {
        if (my === seq) validating = false;
      }
    }, 350);
    return () => clearTimeout(timer);
  });

  router.guard = async () => {
    if (!dirty) return true;
    return dialogs.confirm({
      title: t("edit.discardTitle"),
      body: t("edit.discardBody"),
      confirmLabel: t("edit.discard"),
      danger: true,
    });
  };

  // ------------------------------------------------------------ issues

  const FIELD_OF: Record<string, string> = {
    empty_name: "name",
    empty_target_folder: "target",
    target_unavailable: "target",
    no_repositories_found: "target",
    target_not_checked: "target",
    target_inside_repository: "target",
    target_inside_dest: "target",
    target_inside_other_destination: "target",
    empty_dest_root: "dest",
    dest_inside_target: "dest",
    containment_uncertain: "dest",
    duplicate_destination: "dest",
    nested_destination: "dest",
    destination_inside_other_target: "dest",
    invalid_project_name: "project",
    invalid_pattern: "excludes",
    threshold_out_of_range: "threshold",
    generations_zero: "generations",
    minute_out_of_range: "schedule",
    hour_out_of_range: "schedule",
  };
  function fieldOf(i: api.Issue): string {
    if (i.kind === "drive_relative_path") return i.field === "dest_root" ? "dest" : "target";
    if (i.kind === "zero_value") {
      const f = String(i.field);
      return f === "stale_warning_days" ? "stale" : f === "watch_delay_minutes" ? "watch" : f === "max_file_size" ? "maxsize" : "retention";
    }
    return FIELD_OF[i.kind] ?? "general";
  }
  let byField = $derived.by(() => {
    const m: Record<string, api.Issue[]> = {};
    for (const i of issues) (m[fieldOf(i)] ??= []).push(i);
    return m;
  });
  let errors = $derived(issues.filter((i) => i.severity === "error"));
  const has = (f: string) => (byField[f] ?? []).some((i) => i.severity === "error");

  // ---------------------------------------------------------- actions

  async function pick(which: "target" | "dest") {
    const p = await guarded(() => api.pickFolder(which === "target" ? "target" : "destination"));
    if (!p || !draft) return;
    if (which === "target") {
      draft.target_folder = p;
      const base = p.split(/[\\/]/).filter(Boolean).pop() ?? "";
      if (isNew && base) {
        if (!draft.name) draft.name = base;
        if (!draft.project_name) draft.project_name = base;
      }
    } else draft.dest_root = p;
  }

  async function save(thenRun = false) {
    if (!draft || saving) return;
    const before = original ? (JSON.parse(original) as api.BackupSetting) : null;
    if (draft.encryption !== "off" && (!before || before.encryption === "off") && !draft.encryption_recipient) {
      const ok = await dialogs.confirm({
        title: t("encryption.turnOnTitle"),
        body: t("encryption.turnOnBody"),
        confirmLabel: t("encryption.turnOnConfirm"),
      });
      if (!ok) return;
    }
    const rank = { off: 0, secrets_only: 1, all: 2 } as const;
    if (before && rank[draft.encryption] < rank[before.encryption]) {
      const ok = await dialogs.confirm({
        title: t("encryption.lowerTitle"),
        body: t(draft.encryption === "off" ? "encryption.lowerBodyOff" : "encryption.lowerBodySecrets"),
        confirmLabel: t("encryption.lowerConfirm"),
        danger: true,
      });
      if (!ok) return;
    }
    saving = true;
    try {
      const r = await api.saveSetting($state.snapshot(draft) as api.BackupSetting);
      issues = r.issues;
      if (r.saved) {
        draft = r.setting;
        original = JSON.stringify(r.setting);
        isNew = false;
        await app.refreshSettings();
        toast.success(t("edit.saved", { name: r.setting.name }));
        if (thenRun) {
          router.guard = null;
          await runNow(r.setting.id);
        }
      } else {
        toast.error(t("edit.notSaved"));
      }
    } catch (e) {
      const err = e as api.ApiError;
      if (err?.kind === "invalid") issues = err.issues;
      toast.error(describeError(e));
    } finally {
      saving = false;
    }
  }

  function setScheduleType(type: api.Schedule["type"]) {
    if (!draft) return;
    const cur = draft.schedule as { hour?: number; minute?: number; weekday?: api.Weekday };
    switch (type) {
      case "manual":
      case "on_startup":
        draft.schedule = { type };
        break;
      case "hourly":
        draft.schedule = { type, minute: cur.minute ?? 0 };
        break;
      case "daily":
        draft.schedule = { type, hour: cur.hour ?? 12, minute: cur.minute ?? 0 };
        break;
      case "weekly":
        draft.schedule = { type, weekday: cur.weekday ?? "mon", hour: cur.hour ?? 12, minute: cur.minute ?? 0 };
        break;
    }
  }

  const pad = (n: number) => String(n).padStart(2, "0");
  function timeOf(s: api.Schedule): string {
    return "hour" in s ? `${pad(s.hour)}:${pad(s.minute)}` : "12:00";
  }
  function setTime(v: string) {
    if (!draft) return;
    const m = /^(\d{1,2}):(\d{2})/.exec(v);
    if (!m) return;
    const s = draft.schedule;
    if (s.type === "daily" || s.type === "weekly") {
      s.hour = Number(m[1]);
      s.minute = Number(m[2]);
    }
  }

  const int = (v: string, min = 0) => Math.max(min, Math.floor(Number(v) || 0));
</script>

{#snippet issuesFor(field: string)}
  {#each byField[field] ?? [] as i, k (k)}
    <span class={i.severity === "error" ? "error-text" : "warn-text"} role={i.severity === "error" ? "alert" : undefined}>
      <Icon name={i.severity === "error" ? "error" : "warning"} size={13} />
      {issueLabel(i)}
    </span>
  {/each}
{/snippet}

<div class="page">
  <div class="page-header">
    <div>
      <button class="link back" onclick={() => router.go({ name: "settings" })}>← {t("nav.settings")}</button>
      <h1>{isNew || !draft ? t("edit.titleNew") : t("edit.title", { name: draft.name })}</h1>
    </div>
    <div class="actions">
      {#if draft && !isNew}
        <button onclick={() => router.go({ name: "preview", id: draft!.id })} disabled={dirty}>
          <Icon name="search" size={14} /> {t("settings.preview")}
        </button>
      {/if}
      <button onclick={() => void save(true)} disabled={!draft || saving || errors.length > 0}>
        <Icon name="play" size={14} /> {t("edit.saveAndRun")}
      </button>
      <button class="primary" onclick={() => void save()} disabled={!draft || saving || errors.length > 0 || !dirty}>
        {t("common.save")}
      </button>
    </div>
  </div>

  {#if loadError}
    <Notice tone="error">{loadError}</Notice>
  {:else if draft}
    {#if draft.needs_review}
      <Notice tone="warning" title={t("edit.needsReviewTitle")}>{t("edit.needsReviewBody")}</Notice>
    {/if}
    {#if isNew}
      <Notice tone="info">{t("edit.unsavedNew")}</Notice>
    {/if}
    <div class="status-line" aria-live="polite">
      {#if validating}<span class="muted">{t("edit.validating")}</span>
      {:else if errors.length}<span class="error-text"><Icon name="error" size={13} /> {tn("edit.errorsBlock", errors.length)}</span>
      {:else if dirty}<span class="muted">{t("edit.unsaved")}</span>{/if}
    </div>
    {#if byField.general?.length}
      <div class="field">{@render issuesFor("general")}</div>
    {/if}

    <form class="form" onsubmit={(e) => { e.preventDefault(); void save(); }}>
      <!-- ------------------------------------------------ basics -->
      <section class="card">
        <h2>{t("edit.basics")}</h2>
        <div class="field">
          <label for="f-name">{t("edit.name")}</label>
          <input id="f-name" type="text" bind:value={draft.name} aria-invalid={has("name")} />
          {@render issuesFor("name")}
        </div>
        <div class="field">
          <label for="f-target">{t("edit.target")}</label>
          <div class="picker">
            <input id="f-target" type="text" class="mono" bind:value={draft.target_folder} aria-invalid={has("target")} aria-describedby="f-target-hint" />
            <button type="button" onclick={() => void pick("target")}><Icon name="folder" size={14} /> {t("edit.choose")}</button>
          </div>
          <span class="hint" id="f-target-hint">{t("edit.targetHint")}</span>
          {#each issues.filter((i) => i.kind === "target_inside_repository") as i, k (k)}
            <Notice tone="warning" title={t("preview.insideRepoTitle")}>
              {t("preview.insideRepoBody", { repo: String(i.repo_path ?? "") })}
            </Notice>
          {/each}
          {@render issuesFor("target")}
        </div>
        <div class="field">
          <label for="f-dest">{t("edit.destination")}</label>
          <div class="picker">
            <input id="f-dest" type="text" class="mono" bind:value={draft.dest_root} aria-invalid={has("dest")} aria-describedby="f-dest-hint" />
            <button type="button" onclick={() => void pick("dest")}><Icon name="folder" size={14} /> {t("edit.choose")}</button>
          </div>
          <span class="hint" id="f-dest-hint">{t("edit.destinationHint")}</span>
          {@render issuesFor("dest")}
        </div>
        <div class="field">
          <label for="f-project">{t("edit.projectName")}</label>
          <input id="f-project" type="text" bind:value={draft.project_name} aria-invalid={has("project")} aria-describedby="f-project-hint" disabled={draft.first_run_done} />
          <span class="hint" id="f-project-hint">
            {draft.first_run_done ? t("edit.projectLocked") : t("edit.projectHint")}
            {#if draft.dest_root && draft.project_name}<br /><span class="path">{draft.dest_root}{draft.dest_root.includes("\\") ? "\\" : "/"}{draft.project_name}</span>{/if}
          </span>
          {@render issuesFor("project")}
        </div>
        <label class="check">
          <input type="checkbox" bind:checked={draft.enabled} />
          <span>{t("edit.enabled")}</span>
        </label>
      </section>

      <!-- ------------------------------------------------ mode -->
      <section class="card">
        <h2>{t("edit.mode")}</h2>
        <div class="radios" role="radiogroup" aria-label={t("edit.mode")}>
          <label class="check option">
            <input type="radio" name="mode" value="overwrite" bind:group={draft.mode} />
            <span><strong>{t("mode.overwrite")}</strong><br /><span class="muted">{t("edit.modeOverwriteHint")}</span></span>
          </label>
          <label class="check option">
            <input type="radio" name="mode" value="sync" bind:group={draft.mode} />
            <span><strong>{t("mode.sync")}</strong><br /><span class="muted">{t("edit.modeSyncHint")}</span></span>
          </label>
        </div>
        {#if draft.mode === "sync"}
          <Notice tone="info">{t("edit.syncExplain")}</Notice>
        {/if}
        <div class="grid2">
          <div class="field">
            <label for="f-compare">{t("edit.compare")}</label>
            <select id="f-compare" bind:value={draft.compare}>
              <option value="mtime_size">{t("edit.compareMtime")}</option>
              <option value="hash">{t("edit.compareHash")}</option>
            </select>
            <span class="hint">{t("edit.compareHint")}</span>
          </div>
          <div class="field">
            <label for="f-destnewer">{t("edit.destNewer")}</label>
            <select id="f-destnewer" bind:value={draft.dest_newer}>
              <option value="overwrite">{t("edit.destNewerOverwrite")}</option>
              <option value="warn_skip">{t("edit.destNewerSkip")}</option>
            </select>
          </div>
        </div>
      </section>

      <!-- ------------------------------------------------ schedule -->
      <section class="card">
        <h2>{t("edit.schedule")}</h2>
        <div class="row schedule">
          <label class="visually-hidden" for="f-sched">{t("edit.schedule")}</label>
          <select id="f-sched" value={draft.schedule.type} onchange={(e) => setScheduleType((e.currentTarget as HTMLSelectElement).value as api.Schedule["type"])}>
            <option value="manual">{t("schedule.manual")}</option>
            <option value="hourly">{t("schedule.hourly")}</option>
            <option value="daily">{t("schedule.daily")}</option>
            <option value="weekly">{t("schedule.weekly")}</option>
            <option value="on_startup">{t("schedule.onStartup")}</option>
          </select>
          {#if draft.schedule.type === "hourly"}
            <label for="f-minute">{t("edit.atMinute")}</label>
            <input id="f-minute" type="number" min="0" max="59" class="short" value={draft.schedule.minute}
              oninput={(e) => { if (draft!.schedule.type === "hourly") draft!.schedule.minute = int((e.currentTarget as HTMLInputElement).value); }} />
          {:else if draft.schedule.type === "weekly"}
            <label class="visually-hidden" for="f-day">{t("edit.weekday")}</label>
            <select id="f-day" bind:value={draft.schedule.weekday}>
              {#each weekdays as d (d)}<option value={d}>{weekdayLabel(d)}</option>{/each}
            </select>
          {/if}
          {#if draft.schedule.type === "daily" || draft.schedule.type === "weekly"}
            <label for="f-time">{t("edit.atTime")}</label>
            <input id="f-time" type="time" value={timeOf(draft.schedule)} onchange={(e) => setTime((e.currentTarget as HTMLInputElement).value)} />
          {/if}
        </div>
        {@render issuesFor("schedule")}
        <p class="hint muted">{t("edit.scheduleHint")}</p>
        <div class="grid2">
          <div class="field">
            <label class="check">
              <input type="checkbox" bind:checked={draft.watch} />
              <span>{t("edit.watch")}</span>
            </label>
            {#if draft.watch}
              <div class="row">
                <label for="f-watch">{t("edit.watchDelay")}</label>
                <input id="f-watch" type="number" min="1" class="short" value={draft.watch_delay_minutes}
                  oninput={(e) => (draft!.watch_delay_minutes = int((e.currentTarget as HTMLInputElement).value))} aria-invalid={has("watch")} />
                <span>{t("edit.minutes")}</span>
              </div>
            {/if}
            <span class="hint">{t("edit.watchHint")}</span>
            {@render issuesFor("watch")}
          </div>
          <div class="field">
            <label class="check">
              <input type="checkbox" bind:checked={draft.stale_warning} />
              <span>{t("edit.stale")}</span>
            </label>
            {#if draft.stale_warning}
              <div class="row">
                <label for="f-stale">{t("edit.staleDays")}</label>
                <input id="f-stale" type="number" min="1" class="short" value={draft.stale_warning_days}
                  oninput={(e) => (draft!.stale_warning_days = int((e.currentTarget as HTMLInputElement).value))} aria-invalid={has("stale")} />
                <span>{t("edit.days")}</span>
              </div>
            {/if}
            {@render issuesFor("stale")}
          </div>
        </div>
      </section>

      <!-- ------------------------------------------------ exclusions -->
      <section class="card">
        <h2>{t("edit.exclusions")}</h2>
        <p class="muted">{t("edit.exclusionsIntro")}</p>
        <div class="presets">
          {#each PRESETS as p (p.key)}
            <label class="check preset">
              <input type="checkbox" bind:checked={draft.presets[p.key]} />
              <span>
                <strong>{t(p.label)}</strong>
                <span class="patterns">{#each p.patterns as pat (pat)}<code>{pat}</code>{/each}</span>
              </span>
            </label>
          {/each}
        </div>
        <div class="field">
          <label for="f-excl">{t("edit.customExcludes")}</label>
          <textarea id="f-excl" rows="4" bind:value={excludesText} spellcheck="false" placeholder={"*.sqlite\nlarge-data/"} aria-describedby="f-excl-hint" aria-invalid={has("excludes")}></textarea>
          <span class="hint" id="f-excl-hint">{t("edit.customExcludesHint")}</span>
          {@render issuesFor("excludes")}
        </div>
        <div class="field">
          <label class="check">
            <input type="checkbox" checked={draft.max_file_size !== null}
              onchange={(e) => (draft!.max_file_size = (e.currentTarget as HTMLInputElement).checked ? 500 * MB : null)} />
            <span>{t("edit.maxSize")}</span>
          </label>
          {#if draft.max_file_size !== null}
            <div class="row">
              <input type="number" min="1" class="short" aria-label={t("edit.maxSizeMb")} value={Math.round(draft.max_file_size / MB)}
                oninput={(e) => (draft!.max_file_size = int((e.currentTarget as HTMLInputElement).value) * MB)} aria-invalid={has("maxsize")} />
              <span>MB</span>
            </div>
          {/if}
          {@render issuesFor("maxsize")}
        </div>
        <label class="check">
          <input type="checkbox" bind:checked={draft.exclude_global_ignored} />
          <span>{t("edit.globalExcludes")}<br /><span class="muted small-text">{t("edit.globalExcludesHint")}</span></span>
        </label>
        <details class="advanced">
          <summary>{t("edit.extraSecrets")}</summary>
          <div class="field">
            <label for="f-secrets" class="visually-hidden">{t("edit.extraSecrets")}</label>
            <textarea id="f-secrets" rows="3" bind:value={secretsText} spellcheck="false" placeholder={"*.secret\nprivate/*.json"}></textarea>
            <span class="hint">{t("edit.extraSecretsHint")}</span>
          </div>
        </details>
      </section>

      <!-- ------------------------------------------------ safety -->
      <section class="card">
        <h2>{t("edit.safety")}</h2>
        <div class="grid2">
          <div class="field">
            <label for="f-thr">{t("edit.threshold")}</label>
            <div class="row">
              <input id="f-thr" type="number" min="1" max="100" class="short" value={draft.delete_threshold_percent}
                oninput={(e) => (draft!.delete_threshold_percent = int((e.currentTarget as HTMLInputElement).value))} aria-invalid={has("threshold")} />
              <span>%</span>
            </div>
            {@render issuesFor("threshold")}
          </div>
          <div class="field">
            <label for="f-min">{t("edit.minCount")}</label>
            <input id="f-min" type="number" min="0" class="short" value={draft.delete_min_count}
              oninput={(e) => (draft!.delete_min_count = int((e.currentTarget as HTMLInputElement).value))} />
          </div>
        </div>
        <p class="hint muted">{t("edit.thresholdHint", { percent: draft.delete_threshold_percent, min: draft.delete_min_count })}</p>
        <div class="grid2">
          <div class="field">
            <label class="check">
              <input type="checkbox" bind:checked={draft.versions} />
              <span>{t("edit.versions")}</span>
            </label>
            {#if draft.versions}
              <div class="row">
                <label for="f-gen">{t("edit.generations")}</label>
                <input id="f-gen" type="number" min="1" class="short" value={draft.version_generations}
                  oninput={(e) => (draft!.version_generations = int((e.currentTarget as HTMLInputElement).value))} aria-invalid={has("generations")} />
              </div>
            {/if}
            <span class="hint">{t("edit.versionsHint")}</span>
            {@render issuesFor("generations")}
          </div>
          <div class="field">
            <span class="label" id="ret-label">{t("edit.retention")}</span>
            <div role="radiogroup" aria-labelledby="ret-label" class="radios">
              <label class="check"><input type="radio" name="ret" checked={draft.deleted_retention_days === null} onchange={() => (draft!.deleted_retention_days = null)} /><span>{t("edit.retentionForever")}</span></label>
              <label class="check"><input type="radio" name="ret" checked={draft.deleted_retention_days !== null} onchange={() => (draft!.deleted_retention_days = draft!.deleted_retention_days ?? 90)} /><span>{t("edit.retentionDays")}</span></label>
            </div>
            {#if draft.deleted_retention_days !== null}
              <div class="row">
                <input type="number" min="1" class="short" aria-label={t("edit.retentionDaysCount")} value={draft.deleted_retention_days}
                  oninput={(e) => (draft!.deleted_retention_days = int((e.currentTarget as HTMLInputElement).value))} aria-invalid={has("retention")} />
                <span>{t("edit.days")}</span>
              </div>
            {/if}
            {@render issuesFor("retention")}
          </div>
        </div>
      </section>

      <!-- ------------------------------------------------ encryption -->
      <section class="card">
        <h2>{t("edit.encryption")}</h2>
        <div class="radios" role="radiogroup" aria-label={t("edit.encryption")}>
          {#each ["off", "secrets_only", "all"] as const as p (p)}
            <label class="check option">
              <input type="radio" name="enc" value={p} bind:group={draft.encryption} />
              <span><strong>{t(`encryption.policy.${p}`)}</strong><br /><span class="muted">{t(`encryption.policyHint.${p}`)}</span></span>
            </label>
          {/each}
        </div>
        {#if draft.encryption !== "off"}
          <Notice tone="warning" title={t("encryption.lossTitle")}>{t("encryption.lossBody")}</Notice>
          <div class="field storage">
            <span class="label" id="pp-store">{t("encryption.storage")}</span>
            <div role="radiogroup" aria-labelledby="pp-store" class="radios">
              <label class="check"><input type="radio" name="store" value="keychain" bind:group={draft.passphrase_storage} /><span>{t("encryption.storeKeychain")}</span></label>
              <label class="check"><input type="radio" name="store" value="ask_each_time" bind:group={draft.passphrase_storage} /><span>{t("encryption.storeAsk")}</span></label>
            </div>
            <span class="hint">{t("encryption.storageHint")}</span>
          </div>
          {#if !draft.encryption_recipient}
            <p class="muted">{t("encryption.setupAtFirstRun")}</p>
          {/if}
        {/if}
        {#if draft.encryption_recipient && !isNew}
          <EncryptionKey setting={draft} />
        {/if}
      </section>
    </form>
  {/if}
</div>

<style>
  .back {
    font-size: 0.9em;
    margin-bottom: 4px;
  }
  .status-line {
    min-height: 22px;
    margin: -6px 0 8px;
  }
  .form :global(.card) {
    max-width: 860px;
  }
  .picker {
    display: flex;
    gap: 6px;
  }
  .picker input {
    flex: 1;
    min-width: 0;
  }
  .grid2 {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
    gap: 4px 24px;
    margin-top: 10px;
  }
  .radios {
    display: grid;
    gap: 8px;
    margin-bottom: 10px;
  }
  .option {
    padding: 8px 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
  }
  .option:has(input:checked) {
    border-color: var(--accent);
    background: var(--accent-soft);
  }
  .short {
    width: 90px;
  }
  .schedule {
    margin-bottom: 6px;
  }
  .presets {
    display: grid;
    gap: 8px;
    margin: 10px 0 14px;
  }
  .patterns {
    display: inline-flex;
    flex-wrap: wrap;
    gap: 4px;
    margin-left: 8px;
  }
  .patterns code {
    padding: 0 5px;
    border-radius: 3px;
    background: var(--muted-soft);
  }
  .advanced {
    margin-top: 12px;
  }
  .advanced summary {
    cursor: pointer;
    margin-bottom: 8px;
  }
  .storage {
    margin-top: 12px;
  }
  .error-text,
  .warn-text {
    display: flex;
    gap: 5px;
    align-items: flex-start;
  }
  .error-text {
    color: var(--danger);
    font-size: 0.9em;
  }
  .warn-text {
    color: var(--warn);
    font-size: 0.9em;
  }
</style>
