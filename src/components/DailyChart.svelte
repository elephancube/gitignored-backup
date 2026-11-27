<!-- Daily changes (spec ch.8): stacked bars of added / updated / moved-aside
     files per day and a line of the total file count. Hand-rolled SVG.
     Accessible: every day is focusable and shows its values (hover or
     focus), series differ by pattern as well as color, and the same data
     can be shown as a table. -->
<script lang="ts">
  import type * as api from "../lib/api";
  import { t, num, day, date } from "../lib/i18n/index.svelte";

  let { series }: { series: api.DayPoint[] } = $props();

  let width = $state(640);
  const height = 230;
  const pad = { top: 12, right: 52, bottom: 26, left: 44 };
  let showTable = $state(false);
  let active = $state<number | null>(null);
  const uid = Math.random().toString(36).slice(2);

  let plotW = $derived(Math.max(100, width - pad.left - pad.right));
  const plotH = height - pad.top - pad.bottom;

  let maxBar = $derived(Math.max(1, ...series.map((d) => d.added + d.updated + d.deleted)));
  let maxLine = $derived(Math.max(1, ...series.map((d) => d.total_files)));
  let minLine = $derived(series.length ? Math.min(...series.map((d) => d.total_files)) : 0);

  function niceTop(v: number) {
    if (v <= 5) return 5;
    const p = Math.pow(10, Math.floor(Math.log10(v)));
    for (const m of [1, 2, 2.5, 5, 10]) if (m * p >= v) return m * p;
    return 10 * p;
  }
  let barTop = $derived(niceTop(maxBar));
  // The line uses its own scale (right axis) with some room below.
  let lineLow = $derived(Math.max(0, Math.floor(minLine - (maxLine - minLine) * 0.2 - 1)));
  let lineTop = $derived(Math.max(lineLow + 1, Math.ceil(maxLine + (maxLine - minLine) * 0.1 + 1)));

  let step = $derived(series.length ? plotW / series.length : plotW);
  let barW = $derived(Math.max(2, Math.min(28, step * 0.7)));
  const yBar = (v: number) => pad.top + plotH - (v / barTop) * plotH;
  const yLine = (v: number) => pad.top + plotH - ((v - lineLow) / (lineTop - lineLow)) * plotH;
  const xMid = (i: number) => pad.left + step * i + step / 2;

  let linePath = $derived(
    series.map((d, i) => `${i ? "L" : "M"}${xMid(i).toFixed(1)},${yLine(d.total_files).toFixed(1)}`).join(""),
  );
  let ticks = $derived(barTop % 2 === 0 ? [0, barTop / 2, barTop] : [0, barTop]);
  let labelEvery = $derived(Math.max(1, Math.ceil(series.length / Math.max(2, Math.floor(plotW / 56)))));

  function summary(d: api.DayPoint) {
    return t("chart.dayLabel", {
      date: date(d.date + "T12:00:00"),
      added: num(d.added),
      updated: num(d.updated),
      deleted: num(d.deleted),
      total: num(d.total_files),
      runs: num(d.runs),
    });
  }

  let totals = $derived(
    series.reduce(
      (a, d) => ({ added: a.added + d.added, updated: a.updated + d.updated, deleted: a.deleted + d.deleted }),
      { added: 0, updated: 0, deleted: 0 },
    ),
  );
</script>

<div class="chart">
  <svg width="0" height="0" class="defs" aria-hidden="true">
    <defs>
      <pattern id="upd-{uid}" width="6" height="6" patternUnits="userSpaceOnUse" patternTransform="rotate(45)">
        <rect width="6" height="6" fill="var(--series-updated)" />
        <line x1="0" y1="0" x2="0" y2="6" stroke="var(--surface)" stroke-width="2" stroke-opacity="0.55" />
      </pattern>
      <pattern id="del-{uid}" width="5" height="5" patternUnits="userSpaceOnUse">
        <rect width="5" height="5" fill="var(--series-deleted)" />
        <circle cx="2.5" cy="2.5" r="1.1" fill="var(--surface)" fill-opacity="0.6" />
      </pattern>
    </defs>
  </svg>
  <div class="legend">
    <span><svg width="14" height="14" aria-hidden="true"><rect width="14" height="14" fill="var(--series-added)" /></svg>{t("chart.added")}</span>
    <span><svg width="14" height="14" aria-hidden="true"><rect width="14" height="14" fill="url(#upd-{uid})" /></svg>{t("chart.updated")}</span>
    <span><svg width="14" height="14" aria-hidden="true"><rect width="14" height="14" fill="url(#del-{uid})" /></svg>{t("chart.deleted")}</span>
    <span><svg width="18" height="14" aria-hidden="true"><line x1="0" y1="7" x2="18" y2="7" stroke="var(--series-line)" stroke-width="2" /><circle cx="9" cy="7" r="3" fill="var(--surface)" stroke="var(--series-line)" stroke-width="2" /></svg>{t("chart.total")}</span>
    <span class="spacer"></span>
    <button class="small ghost" aria-pressed={showTable} onclick={() => (showTable = !showTable)}>
      {showTable ? t("chart.showChart") : t("chart.showTable")}
    </button>
  </div>

  {#if !series.length}
    <p class="empty">{t("chart.noData")}</p>
  {:else if showTable}
    <div class="table-wrap">
      <table class="list">
        <caption class="visually-hidden">{t("chart.title")}</caption>
        <thead>
          <tr>
            <th>{t("chart.date")}</th>
            <th class="num">{t("chart.added")}</th>
            <th class="num">{t("chart.updated")}</th>
            <th class="num">{t("chart.deleted")}</th>
            <th class="num">{t("chart.runs")}</th>
            <th class="num">{t("chart.total")}</th>
          </tr>
        </thead>
        <tbody>
          {#each [...series].reverse() as d (d.date)}
            <tr>
              <td>{date(d.date + "T12:00:00")}</td>
              <td class="num">{num(d.added)}</td>
              <td class="num">{num(d.updated)}</td>
              <td class="num">{num(d.deleted)}</td>
              <td class="num">{num(d.runs)}</td>
              <td class="num">{num(d.total_files)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else}
    <div class="plot" bind:clientWidth={width}>
      <svg
        {width}
        {height}
        role="group"
        aria-label={t("chart.summary", {
          days: num(series.length),
          added: num(totals.added),
          updated: num(totals.updated),
          deleted: num(totals.deleted),
        })}
      >

        {#each ticks as v (v)}
          <line class="grid" x1={pad.left} x2={pad.left + plotW} y1={yBar(v)} y2={yBar(v)} />
          <text class="axis" x={pad.left - 6} y={yBar(v) + 4} text-anchor="end">{num(v)}</text>
        {/each}
        <text class="axis" x={pad.left + plotW + 6} y={yLine(lineTop) + 10}>{num(lineTop)}</text>
        <text class="axis" x={pad.left + plotW + 6} y={yLine(lineLow)}>{num(lineLow)}</text>

        {#each series as d, i (d.date)}
          {@const x = xMid(i) - barW / 2}
          {@const a = yBar(d.added)}
          {@const u = yBar(d.added + d.updated)}
          {@const del = yBar(d.added + d.updated + d.deleted)}
          <g
            class="day"
            class:active={active === i}
            role="button"
            tabindex="0"
            aria-label={summary(d)}
            onmouseenter={() => (active = i)}
            onmouseleave={() => (active = null)}
            onfocus={() => (active = i)}
            onblur={() => (active = null)}
          >
            <rect class="hit" x={pad.left + step * i} y={pad.top} width={step} height={plotH} />
            {#if d.added}<rect x={x} y={a} width={barW} height={yBar(0) - a} fill="var(--series-added)" />{/if}
            {#if d.updated}<rect x={x} y={u} width={barW} height={a - u} fill="url(#upd-{uid})" />{/if}
            {#if d.deleted}<rect x={x} y={del} width={barW} height={u - del} fill="url(#del-{uid})" />{/if}
          </g>
          {#if i % labelEvery === 0}
            <text class="axis" x={xMid(i)} y={height - 8} text-anchor="middle">{day(d.date)}</text>
          {/if}
        {/each}

        <path d={linePath} fill="none" stroke="var(--series-line)" stroke-width="2" pointer-events="none" />
        {#each series as d, i (d.date)}
          {#if series.length <= 31 || active === i}
            <circle
              cx={xMid(i)}
              cy={yLine(d.total_files)}
              r={active === i ? 4.5 : 3}
              fill="var(--surface)"
              stroke="var(--series-line)"
              stroke-width="2"
              pointer-events="none"
            />
          {/if}
        {/each}
      </svg>
      {#if active !== null && series[active]}
        {@const d = series[active]}
        <div
          class="tip"
          style:left="{Math.min(Math.max(xMid(active) - 90, 0), Math.max(0, width - 190))}px"
          aria-hidden="true"
        >
          <strong>{date(d.date + "T12:00:00")}</strong>
          <span>{t("chart.added")}: {num(d.added)}</span>
          <span>{t("chart.updated")}: {num(d.updated)}</span>
          <span>{t("chart.deleted")}: {num(d.deleted)}</span>
          <span>{t("chart.total")}: {num(d.total_files)}</span>
          <span class="muted">{t("chart.runs")}: {num(d.runs)}</span>
        </div>
      {/if}
    </div>
  {/if}
</div>

<style>
  .chart {
    position: relative;
  }
  .defs {
    position: absolute;
  }
  .legend {
    display: flex;
    gap: 14px;
    align-items: center;
    flex-wrap: wrap;
    font-size: 0.9em;
    color: var(--text-2);
    margin-bottom: 6px;
  }
  .legend span {
    display: inline-flex;
    align-items: center;
    gap: 5px;
  }
  .legend svg rect {
    stroke: var(--border-strong);
  }
  .plot {
    position: relative;
    width: 100%;
  }
  svg {
    display: block;
    overflow: visible;
  }
  .grid {
    stroke: var(--grid);
  }
  .axis {
    fill: var(--text-2);
    font-size: 11px;
  }
  .hit {
    fill: transparent;
  }
  .day:focus {
    outline: none;
  }
  .day.active .hit,
  .day:focus-visible .hit {
    fill: var(--accent-soft);
    fill-opacity: 0.6;
  }
  .day:focus-visible .hit {
    stroke: var(--focus);
    stroke-width: 2;
  }
  .tip {
    position: absolute;
    top: 0;
    width: 180px;
    display: grid;
    gap: 1px;
    padding: 8px 10px;
    background: var(--surface);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-sm);
    box-shadow: var(--shadow);
    font-size: 0.88em;
    pointer-events: none;
  }
  .table-wrap {
    max-height: 260px;
    overflow: auto;
  }
</style>
