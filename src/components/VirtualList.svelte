<!-- Renders only the visible rows of a long list (fixed row height).
     `count` rows; `row(i)` renders row i, or a placeholder while `item(i)`
     is undefined (rows that are still being fetched). -->
<script lang="ts" generics="T">
  import type { Snippet } from "svelte";

  let {
    count,
    item,
    row,
    placeholder,
    rowHeight = 30,
    height = 360,
    label,
    onrange,
  }: {
    count: number;
    item: (i: number) => T | undefined;
    row: Snippet<[T, number]>;
    placeholder?: Snippet<[number]>;
    rowHeight?: number;
    height?: number;
    label: string;
    /** Called with the visible range (to fetch missing pages). */
    onrange?: (start: number, end: number) => void;
  } = $props();

  let scrollTop = $state(0);
  const overscan = 8;
  let start = $derived(Math.max(0, Math.floor(scrollTop / rowHeight) - overscan));
  let end = $derived(Math.min(count, Math.ceil((scrollTop + height) / rowHeight) + overscan));
  let indexes = $derived(Array.from({ length: Math.max(0, end - start) }, (_, k) => start + k));

  $effect(() => {
    onrange?.(start, end);
  });

  let viewport: HTMLDivElement | undefined = $state();

  /** Keeps the scroll position valid when the list shrinks. */
  $effect(() => {
    const max = Math.max(0, count * rowHeight - height);
    if (viewport && scrollTop > max) {
      viewport.scrollTop = max;
      scrollTop = max;
    }
  });
</script>

<!-- A scrollable region must be reachable by keyboard (to scroll it with the
     arrow keys), hence the tabindex on a list. -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div
  class="viewport"
  bind:this={viewport}
  style:height="{Math.min(height, Math.max(rowHeight, count * rowHeight)) + 2}px"
  onscroll={(e) => (scrollTop = (e.currentTarget as HTMLDivElement).scrollTop)}
  role="list"
  aria-label={label}
  tabindex="0"
>
  <div class="inner" style:height="{count * rowHeight}px">
    {#each indexes as i (i)}
      {@const it = item(i)}
      <div class="row" role="listitem" style:top="{i * rowHeight}px" style:height="{rowHeight}px">
        {#if it !== undefined}
          {@render row(it, i)}
        {:else if placeholder}
          {@render placeholder(i)}
        {:else}
          <span class="loading">…</span>
        {/if}
      </div>
    {/each}
  </div>
</div>

<style>
  .viewport {
    overflow: auto;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--surface);
    position: relative;
  }
  .inner {
    position: relative;
    min-width: 100%;
  }
  .row {
    position: absolute;
    left: 0;
    right: 0;
    display: flex;
    align-items: center;
    padding: 0 8px;
    gap: 8px;
    border-bottom: 1px solid var(--border);
    white-space: nowrap;
    overflow: hidden;
  }
  .loading {
    color: var(--text-3);
  }
</style>
