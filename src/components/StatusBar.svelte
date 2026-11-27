<!-- Bottom bar: what the app is doing (running / paused / waiting after a
     wake), the pause control, and runtime warnings from `status-changed`. -->
<script lang="ts">
  import * as api from "../lib/api";
  import { app } from "../lib/stores/app.svelte";
  import { router } from "../lib/stores/router.svelte";
  import { toast } from "../lib/stores/toasts.svelte";
  import { t, tn, num, dateTime, percent } from "../lib/i18n/index.svelte";
  import { describeError, workLabel } from "../lib/labels";
  import Icon from "./Icon.svelte";
  import { menu } from "../lib/menu";

  let s = $derived(app.status);
  let now = $state(Date.now());
  $effect(() => {
    const id = setInterval(() => (now = Date.now()), 15000);
    return () => clearInterval(id);
  });

  let waitingUntil = $derived(
    s?.not_before && new Date(s.not_before).getTime() > now ? s.not_before : null,
  );
  let pct = $derived.by(() => {
    const p = app.progress;
    if (!p) return null;
    if (p.bytes_total > 0) return p.bytes_done / p.bytes_total;
    return p.actions_total ? p.actions_done / p.actions_total : null;
  });
  let warnings = $derived([
    ...(s?.warnings ?? []),
    ...(s?.watch_errors ?? []).map((w) =>
      t("status.watchError", { name: app.settingName(w.setting_id), message: w.message }),
    ),
  ]);
  let showWarnings = $state(false);
  let pauseOpen = $state(false);
  let pauseButton: HTMLButtonElement | null = $state(null);

  async function doPause(kind: api.PauseKind) {
    pauseOpen = false;
    try {
      app.status = await api.pause(kind);
    } catch (e) {
      toast.error(describeError(e));
    }
  }
  async function doResume() {
    try {
      app.status = await api.resume();
    } catch (e) {
      toast.error(describeError(e));
    }
  }
</script>

<svelte:window onclick={() => (pauseOpen = false)} />

<footer class="statusbar">
  <div class="state" role="status" aria-live="polite">
    {#if s?.current}
      <button class="link-like" onclick={() => router.go({ name: "running" })}>
        <Icon name="running" size={14} />
        <span>
          {t("status.bar.running", { work: workLabel(s.current.kind), name: s.current.setting_name })}
          {#if pct !== null}— {percent(pct)}{/if}
        </span>
      </button>
      {#if s.queued}<span class="muted">· {t("status.bar.queued", { n: num(s.queued) })}</span>{/if}
    {:else if s?.paused}
      <span class="paused"><Icon name="pause" size={14} />
        {s.pause?.kind === "until" ? t("status.bar.pausedUntil", { time: dateTime(s.pause.until) }) : t("status.bar.paused")}
      </span>
    {:else}
      <span class="muted"><Icon name="check" size={14} /> {t("status.bar.idle")}</span>
    {/if}
    {#if waitingUntil && !s?.current}
      <span class="muted" title={t("status.bar.waitingHint")}>
        · <Icon name="clock" size={14} /> {t("status.bar.waiting", { time: dateTime(waitingUntil) })}
      </span>
    {/if}
    {#if s?.pending_confirmation != null && app.prompt?.id !== s.pending_confirmation}
      <button class="small" onclick={() => void app.refreshPrompt()}>{t("status.bar.openPrompt")}</button>
    {/if}
  </div>

  <div class="right">
    {#if warnings.length}
      <button
        class="small ghost warn"
        aria-expanded={showWarnings}
        aria-controls="status-warnings"
        onclick={() => (showWarnings = !showWarnings)}
      >
        <Icon name="warning" size={14} /> {tn("status.bar.warnings", warnings.length)}
      </button>
    {/if}
    {#if s?.paused}
      <button class="small" onclick={doResume}><Icon name="play" size={12} /> {t("status.bar.resume")}</button>
    {:else}
      <div class="pause">
        <button
          class="small"
          aria-haspopup="menu"
          aria-expanded={pauseOpen}
          bind:this={pauseButton}
          onclick={(e) => {
            e.stopPropagation();
            pauseOpen = !pauseOpen;
          }}><Icon name="pause" size={12} /> {t("status.bar.pause")}</button
        >
        {#if pauseOpen}
          <div class="menu" role="menu" aria-label={t("status.bar.pause")} use:menu={{ close: () => (pauseOpen = false), trigger: pauseButton }}>
            <button role="menuitem" tabindex="-1" class="ghost" onclick={() => doPause("one_hour")}>{t("pause.one_hour")}</button>
            <button role="menuitem" tabindex="-1" class="ghost" onclick={() => doPause("rest_of_today")}>{t("pause.rest_of_today")}</button>
            <button role="menuitem" tabindex="-1" class="ghost" onclick={() => doPause("until_resumed")}>{t("pause.until_resumed")}</button>
          </div>
        {/if}
      </div>
    {/if}
  </div>

  {#if showWarnings && warnings.length}
    <div class="warnings" id="status-warnings">
      <div class="row">
        <strong>{t("status.bar.warningsTitle")}</strong>
        <span class="spacer"></span>
        <button class="ghost small" aria-label={t("common.close")} onclick={() => (showWarnings = false)}><Icon name="x" size={14} /></button>
      </div>
      <ul>
        {#each warnings as w, i (i)}<li>{w}</li>{/each}
      </ul>
    </div>
  {/if}
</footer>

<style>
  .statusbar {
    position: relative;
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 3px 10px;
    min-height: 34px;
    border-top: 1px solid var(--border);
    background: var(--bg-sidebar);
    font-size: 0.9em;
  }
  .state {
    display: flex;
    gap: 6px;
    align-items: center;
    flex: 1;
    min-width: 0;
    overflow: hidden;
    white-space: nowrap;
  }
  .state > * {
    display: inline-flex;
    align-items: center;
    gap: 5px;
  }
  .link-like {
    border: none;
    background: none;
    min-height: 0;
    padding: 2px 4px;
    color: var(--accent);
  }
  .paused {
    color: var(--warn);
    font-weight: 600;
  }
  .right {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .warn {
    color: var(--warn);
  }
  .pause {
    position: relative;
  }
  .menu {
    position: absolute;
    right: 0;
    bottom: 32px;
    display: grid;
    min-width: 180px;
    padding: 4px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
    z-index: 30;
  }
  .menu button {
    justify-content: flex-start;
  }
  .warnings {
    position: absolute;
    right: 10px;
    bottom: 38px;
    width: min(520px, calc(100vw - 20px));
    max-height: 300px;
    overflow: auto;
    padding: 10px 12px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-left: 4px solid var(--warn);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
    z-index: 30;
  }
  .warnings ul {
    margin: 6px 0 0;
    padding-left: 18px;
  }
  .warnings li {
    word-break: break-word;
  }
</style>
