<!-- Repositories whose files are kept instead of being moved aside (spec
     11.6): the repository vanished, has no .gitignore or no ignored files,
     or its scan had warnings. The other repositories are synced as usual. -->
<script lang="ts">
  import type * as api from "../lib/api";
  import { t, num } from "../lib/i18n/index.svelte";
  import { repoHoldLabel, repoPathLabel } from "../lib/labels";
  import Notice from "./Notice.svelte";

  let { repos, onForget }: { repos: api.RepoHold[]; onForget?: (path: string) => void } = $props();
</script>

{#if repos.length}
  <Notice tone="info" title={t("plan.heldReposTitle")}>
    <ul class="held-repos">
      {#each repos as r (r.path)}
        <li>
          <span class="path">{repoPathLabel(r.path)}</span>
          — {r.reasons.map(repoHoldLabel).join(", ")}
          <span class="muted">({t("plan.heldRepoCount", { n: num(r.held) })})</span>
          {#if onForget && r.reasons.some((x) => x.kind === "missing")}
            <button class="small" onclick={() => onForget(r.path)}>{t("forget.button")}</button>
          {/if}
        </li>
      {/each}
    </ul>
  </Notice>
{/if}

<style>
  .held-repos {
    margin: 4px 0 0;
    padding-left: 18px;
  }
</style>
