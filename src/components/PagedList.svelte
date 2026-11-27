<!-- A long backend list fetched page by page as it is scrolled
     (preview_page / confirmation_page / read_log). -->
<script lang="ts" generics="T">
  import type { Snippet } from "svelte";
  import VirtualList from "./VirtualList.svelte";
  import { describeError } from "../lib/labels";

  let {
    total,
    first = [],
    fetch,
    row,
    label,
    rowHeight = 30,
    height = 320,
    pageSize = 200,
    empty,
  }: {
    total: number;
    first?: T[];
    fetch: (offset: number, limit: number) => Promise<T[]>;
    row: Snippet<[T, number]>;
    label: string;
    rowHeight?: number;
    height?: number;
    pageSize?: number;
    empty?: Snippet;
  } = $props();

  // Rows by index; a page is requested once.
  let rows = $state<Record<number, T>>({});
  let requested = new Set<number>();
  let error = $state("");

  $effect.pre(() => {
    const init: Record<number, T> = {};
    first.forEach((r, i) => (init[i] = r));
    rows = init;
    requested = new Set();
    if (first.length) {
      for (let p = 0; p * pageSize < first.length; p++) requested.add(p);
    }
  });

  function onrange(start: number, end: number) {
    for (let p = Math.floor(start / pageSize); p * pageSize < Math.min(end, total); p++) {
      if (requested.has(p)) continue;
      requested.add(p);
      const offset = p * pageSize;
      fetch(offset, pageSize)
        .then((page) => {
          const next = { ...rows };
          page.forEach((r, i) => (next[offset + i] = r));
          rows = next;
        })
        .catch((e) => {
          requested.delete(p);
          error = describeError(e);
        });
    }
  }
</script>

{#if total === 0}
  {#if empty}{@render empty()}{/if}
{:else}
  <VirtualList count={total} item={(i) => rows[i]} {row} {label} {rowHeight} {height} {onrange} />
  {#if error}<p class="error-text" role="alert">{error}</p>{/if}
{/if}

<style>
  .error-text {
    color: var(--danger);
  }
</style>
