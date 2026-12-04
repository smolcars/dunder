import { For, Show, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import { formatInteger } from "./amounts.ts";
import { type DailyStatsResponse, getDailyStats } from "./api.ts";
import { describeLoadError } from "./loadError.ts";
import { STATS_WINDOWS, type StatsWindowDays, statisticsHash } from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { type ChartDayInput, computeChartLayout } from "./statsChart.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";

export interface StatisticsViewProps {
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  readonly days: StatsWindowDays;
}

interface DailyBarChartProps {
  readonly title: string;
  readonly description: string;
  readonly patternId: string;
  readonly entries: readonly ChartDayInput[];
  readonly width: number;
}

function DailyBarChart(props: DailyBarChartProps) {
  const layout = createMemo(() => computeChartLayout(props.entries, props.width, 220));

  const totals = createMemo(() => {
    let receive = 0;
    let purchase = 0;
    for (const e of props.entries) {
      receive += e.receive;
      purchase += e.purchase;
    }
    return { receive, purchase, total: receive + purchase };
  });

  const tableRows = createMemo(() => [...layout().bars].reverse());

  return (
    <section class="panel" aria-label={props.title}>
      <div class="panel-header">
        <div>
          <h3 class="panel-title">{props.title}</h3>
          <p class="panel-meta">{props.description}</p>
        </div>
        <div class="chart-totals">
          <span>
            Receive: <strong>{formatInteger(totals().receive)}</strong>
          </span>
          <span>
            Purchase: <strong>{formatInteger(totals().purchase)}</strong>
          </span>
          <span>
            Total: <strong>{formatInteger(totals().total)}</strong>
          </span>
        </div>
      </div>

      <div class="chart-legend" aria-label="Chart legend">
        <span class="legend-item">
          <svg class="legend-swatch" viewBox="0 0 14 14" aria-hidden="true">
            <rect class="bar-receive" x="1" y="1" width="12" height="12" />
          </svg>
          <span>Receive (bottom segment, solid)</span>
        </span>
        <span class="legend-item">
          <svg class="legend-swatch" viewBox="0 0 14 14" aria-hidden="true">
            <defs>
              <pattern
                id={`${props.patternId}-legend`}
                width="6"
                height="6"
                patternUnits="userSpaceOnUse"
                patternTransform="rotate(45)"
              >
                <rect class="bar-purchase-bg" width="6" height="6" />
                <line class="bar-purchase-stripe" x1="0" y1="0" x2="0" y2="6" stroke-width="2" />
              </pattern>
            </defs>
            <rect
              class="bar-purchase"
              x="1"
              y="1"
              width="12"
              height="12"
              fill={`url(#${props.patternId}-legend)`}
            />
          </svg>
          <span>Purchase (top segment, hatched)</span>
        </span>
        <span class="legend-item">
          <svg class="legend-swatch" viewBox="0 0 14 14" aria-hidden="true">
            <rect class="chart-today-band" x="1" y="1" width="12" height="12" />
          </svg>
          <span>UTC day in progress when the numbers were read</span>
        </span>
      </div>

      <div class="chart-frame">
        <svg
          class="chart-svg"
          viewBox={`0 0 ${layout().width} ${layout().height}`}
          role="img"
          aria-label={`${props.title} over ${props.entries.length} UTC days. Exact counts appear in the table below.`}
        >
          <defs>
            <pattern
              id={props.patternId}
              width="6"
              height="6"
              patternUnits="userSpaceOnUse"
              patternTransform="rotate(45)"
            >
              <rect class="bar-purchase-bg" width="6" height="6" />
              <line class="bar-purchase-stripe" x1="0" y1="0" x2="0" y2="6" stroke-width="2" />
            </pattern>
          </defs>

          {/* Horizontal gridlines and integer y-axis labels */}
          <For each={layout().yTicks}>
            {(tick) => (
              <g>
                <line
                  class={tick.value === 0 ? "chart-axis-line" : "chart-grid-line"}
                  x1={layout().plotLeft}
                  y1={tick.y}
                  x2={layout().plotLeft + layout().plotWidth}
                  y2={tick.y}
                />
                <text
                  class="chart-axis-text"
                  x={layout().plotLeft - 6}
                  y={tick.y + 4}
                  text-anchor="end"
                >
                  {formatInteger(tick.value)}
                </text>
              </g>
            )}
          </For>

          {/* Left axis line */}
          <line
            class="chart-axis-line"
            x1={layout().plotLeft}
            y1={layout().plotTop}
            x2={layout().plotLeft}
            y2={layout().baselineY}
          />

          {/* Stacked bars */}
          <For each={layout().bars}>
            {(bar) => (
              <g>
                <Show when={bar.isToday}>
                  <rect
                    class="chart-today-band"
                    x={bar.slotX}
                    y={layout().plotTop}
                    width={bar.slotWidth}
                    height={layout().plotHeight}
                  />
                </Show>
                <Show when={bar.receiveHeight > 0}>
                  <rect
                    class="bar-receive"
                    x={bar.x}
                    y={bar.receiveY}
                    width={bar.width}
                    height={bar.receiveHeight}
                  >
                    <title>
                      {`${bar.dateUtc} UTC${bar.isToday ? " (in progress)" : ""}: ${bar.receive} receive, ${bar.purchase} purchase (${bar.total} total)`}
                    </title>
                  </rect>
                </Show>
                <Show when={bar.purchaseHeight > 0}>
                  <rect
                    class="bar-purchase"
                    x={bar.x}
                    y={bar.purchaseY}
                    width={bar.width}
                    height={bar.purchaseHeight}
                    fill={`url(#${props.patternId})`}
                  >
                    <title>
                      {`${bar.dateUtc} UTC${bar.isToday ? " (in progress)" : ""}: ${bar.receive} receive, ${bar.purchase} purchase (${bar.total} total)`}
                    </title>
                  </rect>
                </Show>
              </g>
            )}
          </For>

          {/* UTC day x-axis labels */}
          <For each={layout().xTicks}>
            {(tick) => (
              <text
                class="chart-axis-text"
                x={tick.x}
                y={layout().baselineY + 16}
                text-anchor={
                  tick.index === 0
                    ? "start"
                    : tick.index === layout().bars.length - 1
                      ? "end"
                      : "middle"
                }
              >
                {tick.label}
              </text>
            )}
          </For>
        </svg>
      </div>

      {/* Exact numbers table underneath the chart */}
      <div class="table-wrap chart-table-wrap">
        <table class="data-table data-table-dense">
          <thead>
            <tr>
              <th>UTC day</th>
              <th class="num">Receive</th>
              <th class="num">Purchase</th>
              <th class="num">Total</th>
            </tr>
          </thead>
          <tbody>
            <For each={tableRows()}>
              {(bar) => (
                <tr class={{ "row-today": bar.isToday }}>
                  <td>
                    <span class="mono nowrap">{bar.dateUtc}</span>
                    <Show when={bar.isToday}>
                      {" "}
                      <span class="status-pill status-warn today-pill">In progress</span>
                    </Show>
                  </td>
                  <td class="num">{formatInteger(bar.receive)}</td>
                  <td class="num">{formatInteger(bar.purchase)}</td>
                  <td class="num">{formatInteger(bar.total)}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </div>
    </section>
  );
}

export function StatisticsView(props: StatisticsViewProps) {
  const [data, setData] = createSignal<DailyStatsResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);
  const [chartWidth, setChartWidth] = createSignal(640);

  let containerEl: HTMLDivElement | null = null;
  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => {
    const updateWidth = (): void => {
      if (containerEl !== null) {
        // Subtract panel padding (32px) so SVG matches its inner content box cleanly.
        const measured = Math.floor(containerEl.clientWidth - 36);
        setChartWidth(Math.max(280, Math.min(960, measured)));
      }
    };
    updateWidth();

    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined" && containerEl !== null) {
      ro = new ResizeObserver(updateWidth);
      ro.observe(containerEl);
    } else {
      window.addEventListener("resize", updateWidth);
    }

    return () => {
      guard.dispose();
      if (ro !== null) {
        ro.disconnect();
      } else {
        window.removeEventListener("resize", updateWidth);
      }
    };
  });

  const runLoad = async (days: StatsWindowDays): Promise<void> => {
    const key = `stats:${days}`;
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getDailyStats(days, signal);
      if (!guard.isCurrent(stamp)) {
        return;
      }
      lastLoadedKey = key;
      props.onLoaded();
      setData(resp);
      setError(null);
      setLoadedAt(formatClockTime(new Date(resp.generatedAt * 1000)));
      setLoading(false);
    } catch (err) {
      if (!guard.isCurrent(stamp)) {
        return;
      }
      const message = describeLoadError(err, "Failed to load daily statistics from Dunder.");
      if (message !== null) {
        lastLoadedKey = null;
        setData(null);
        setLoadedAt(null);
        setError(message);
      }
      setLoading(false);
    }
  };

  createEffect(
    () => ({ days: props.days, tick: reloadTick() }),
    (params) => {
      void runLoad(params.days);
    },
  );

  const createdEntries = createMemo<readonly ChartDayInput[]>(() => {
    const d = data();
    if (d === null) {
      return [];
    }
    return d.daily.map((day) => ({
      dayStartUnix: day.dayStartUnix,
      receive: day.requestsCreated.receive,
      purchase: day.requestsCreated.purchase,
    }));
  });

  const openedEntries = createMemo<readonly ChartDayInput[]>(() => {
    const d = data();
    if (d === null) {
      return [];
    }
    return d.daily.map((day) => ({
      dayStartUnix: day.dayStartUnix,
      receive: day.channelsOpened.receive,
      purchase: day.channelsOpened.purchase,
    }));
  });

  return (
    <div
      class="detail-stack"
      ref={(el) => {
        containerEl = el;
      }}
    >
      <div class="toolbar">
        <div>
          <h2 class="page-title">Daily statistics</h2>
          <Show when={loadedAt()}>
            {(time) => <span class="panel-meta">As of {time()}</span>}
          </Show>
        </div>
        <div class="refresh-controls">
          <div class="window-picker" role="group" aria-label="Statistics window">
            <For each={STATS_WINDOWS}>
              {(w) => (
                <a
                  href={statisticsHash(w)}
                  class={["btn", "btn-sm", { "btn-primary": props.days === w }]}
                  aria-current={props.days === w ? "true" : undefined}
                >
                  {w} days
                </a>
              )}
            </For>
          </div>
          <button
            type="button"
            class="btn btn-sm"
            disabled={loading()}
            onClick={() => setReloadTick((n) => n + 1)}
          >
            {loading() ? "Loading…" : "Refresh"}
          </button>
        </div>
      </div>

      <p class="panel-meta">
        Counts only, grouped into UTC days (midnight to midnight UTC). The last day was still in
        progress when the numbers were read.
        <Show when={data()}>
          {(d) => (
            <span>
              {" "}
              Data generated at {formatLocalDateTime(d().generatedAt)} (cached up to 60 seconds).
            </span>
          )}
        </Show>
      </p>

      <Show when={error()}>
        {(msg) => (
          <section class="panel" role="alert">
            <div class="alert alert-danger">
              <span class="badge">Load failed</span>
              <span class="alert-body">{msg()}</span>
            </div>
            <div class="panel-actions">
              <button
                type="button"
                class="btn btn-primary btn-sm"
                onClick={() => setReloadTick((n) => n + 1)}
              >
                Try again
              </button>
            </div>
          </section>
        )}
      </Show>

      <Show when={error() === null}>
        <Show
          when={data()}
          fallback={
            <section class="panel">
              <p class="muted">Loading daily statistics…</p>
            </section>
          }
        >
          <div class="detail-stack">
            <DailyBarChart
              title="Requests created per day (UTC days)"
              description="All channel requests whose created timestamp falls on each UTC day, in any state."
              patternId="chart-pattern-created"
              entries={createdEntries()}
              width={chartWidth()}
            />
            <DailyBarChart
              title="Channels opened per day (UTC days)"
              description="Requests whose opened timestamp falls on each UTC day."
              patternId="chart-pattern-opened"
              entries={openedEntries()}
              width={chartWidth()}
            />
          </div>
        </Show>
      </Show>
    </div>
  );
}
