import { For, Show, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import { formatInteger, formatMsatAsSat } from "./amounts.ts";
import { type BoxDailyStatsResponse, getBoxDailyStats } from "./api.ts";
import { describeLoadError } from "./loadError.ts";
import { STATS_WINDOWS, type StatsWindowDays, boxStatisticsHash } from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { type ChartDayInput, computeChartLayout } from "./statsChart.ts";
import { formatClockTime, formatLocalDateTime, formatUtcDate } from "./time.ts";

export interface BoxStatisticsViewProps {
  readonly onLoaded: () => void;
  readonly days: StatsWindowDays;
  readonly custodialEnabled: boolean;
}

interface SingleSeriesChartProps {
  readonly title: string;
  readonly description: string;
  readonly unitLabel: string;
  readonly entries: readonly ChartDayInput[];
  readonly width: number;
}

function SingleSeriesBarChart(props: SingleSeriesChartProps) {
  const layout = createMemo(() => computeChartLayout(props.entries, props.width, 200));

  const total = createMemo(() => {
    let sum = 0n;
    for (const e of props.entries) {
      if (Number.isInteger(e.receive) && e.receive > 0) {
        sum += BigInt(e.receive);
      }
    }
    return sum;
  });

  return (
    <section class="panel" aria-label={props.title}>
      <div class="panel-header">
        <div>
          <h3 class="panel-title">{props.title}</h3>
          <p class="panel-meta">{props.description}</p>
        </div>
        <div class="chart-totals">
          <span>
            Total: <strong>{formatInteger(total())}</strong>
          </span>
        </div>
      </div>

      <div class="chart-frame">
        <svg
          class="chart-svg"
          viewBox={`0 0 ${layout().width} ${layout().height}`}
          role="img"
          aria-label={`${props.title} over ${props.entries.length} UTC days. Exact numbers appear in the table below.`}
        >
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

          <line
            class="chart-axis-line"
            x1={layout().plotLeft}
            y1={layout().plotTop}
            x2={layout().plotLeft}
            y2={layout().baselineY}
          />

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
                      {`${bar.dateUtc} UTC${bar.isToday ? " (in progress)" : ""}: ${bar.receive} ${props.unitLabel}`}
                    </title>
                  </rect>
                </Show>
              </g>
            )}
          </For>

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
    </section>
  );
}

export function BoxStatisticsView(props: BoxStatisticsViewProps) {
  const [data, setData] = createSignal<BoxDailyStatsResponse | null>(null);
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
    const key = `box-stats:${days}`;
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const resp = await getBoxDailyStats(days, signal);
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
      const message = describeLoadError(
        err,
        "Failed to load Lightning Box daily statistics from Dunder.",
      );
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

  const registrationsSeries = createMemo<readonly ChartDayInput[]>(() => {
    const d = data();
    return d === null
      ? []
      : d.daily.map((day) => ({
          dayStartUnix: day.dayStartUnix,
          receive: day.usersRegistered,
          purchase: 0,
        }));
  });

  const paymentsCountSeries = createMemo<readonly ChartDayInput[]>(() => {
    const d = data();
    return d === null
      ? []
      : d.daily.map((day) => ({
          dayStartUnix: day.dayStartUnix,
          receive: day.paymentsCredited.count,
          purchase: 0,
        }));
  });

  const withdrawalsCountSeries = createMemo<readonly ChartDayInput[]>(() => {
    const d = data();
    return d === null
      ? []
      : d.daily.map((day) => ({
          dayStartUnix: day.dayStartUnix,
          receive: day.withdrawalsPaid.count,
          purchase: 0,
        }));
  });

  const totals = createMemo(() => {
    const d = data();
    let usersRegistered = 0n;
    let paymentsCount = 0n;
    let paymentsCreditedMsat = 0n;
    let withdrawalsCount = 0n;
    let withdrawalsAmountMsat = 0n;
    if (d !== null) {
      for (const day of d.daily) {
        usersRegistered += BigInt(day.usersRegistered);
        paymentsCount += BigInt(day.paymentsCredited.count);
        paymentsCreditedMsat += BigInt(day.paymentsCredited.creditedMsat);
        withdrawalsCount += BigInt(day.withdrawalsPaid.count);
        withdrawalsAmountMsat += BigInt(day.withdrawalsPaid.amountMsat);
      }
    }
    return {
      usersRegistered,
      paymentsCount,
      paymentsCreditedMsat,
      withdrawalsCount,
      withdrawalsAmountMsat,
    };
  });

  const tableRows = createMemo(() => {
    const d = data();
    if (d === null) {
      return [];
    }
    const lastIdx = d.daily.length - 1;
    return d.daily
      .map((day, index) => ({ day, isToday: index === lastIdx }))
      .reverse();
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
                  href={boxStatisticsHash(w)}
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
        Grouped into UTC days (midnight to midnight UTC). The last day was still in progress when
        the numbers were read.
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
              <p class="muted">Loading Lightning Box daily statistics…</p>
            </section>
          }
        >
          <div class="detail-stack">
            <SingleSeriesBarChart
              title="Registrations per day (UTC days)"
              description="Users registered on each UTC day."
              unitLabel="registered"
              entries={registrationsSeries()}
              width={chartWidth()}
            />

            <Show when={props.custodialEnabled}>
              <SingleSeriesBarChart
                title="Custodial payments credited per day (UTC days)"
                description="Count of custodial payments credited on each UTC day."
                unitLabel="payments credited"
                entries={paymentsCountSeries()}
                width={chartWidth()}
              />

              <SingleSeriesBarChart
                title="Withdrawals paid per day (UTC days)"
                description="Count of custodial withdrawals paid on each UTC day."
                unitLabel="withdrawals paid"
                entries={withdrawalsCountSeries()}
                width={chartWidth()}
              />
            </Show>

            <section class="panel" aria-labelledby="box-stats-table-heading">
              <div class="panel-header">
                <h3 id="box-stats-table-heading" class="panel-title">
                  Exact daily numbers ({props.days} UTC days)
                </h3>
              </div>

              <div class="table-wrap">
                <table class="data-table data-table-dense">
                  <thead>
                    <tr>
                      <th>UTC day</th>
                      <th class="num">Registrations</th>
                      <Show when={props.custodialEnabled}>
                        <th class="num">Payments credited</th>
                        <th class="num">Credited amount</th>
                        <th class="num">Withdrawals paid</th>
                        <th class="num">Withdrawn amount</th>
                      </Show>
                    </tr>
                  </thead>
                  <tbody>
                    <For each={tableRows()}>
                      {(row) => (
                        <tr class={{ "row-today": row.isToday }}>
                          <td>
                            <span class="mono nowrap">
                              {formatUtcDate(row.day.dayStartUnix)}
                            </span>
                            <Show when={row.isToday}>
                              {" "}
                              <span class="status-pill status-warn today-pill">In progress</span>
                            </Show>
                          </td>
                          <td class="num">{formatInteger(row.day.usersRegistered)}</td>
                          <Show when={props.custodialEnabled}>
                            <td class="num">{formatInteger(row.day.paymentsCredited.count)}</td>
                            <td class="num">
                              {formatMsatAsSat(row.day.paymentsCredited.creditedMsat)}
                            </td>
                            <td class="num">{formatInteger(row.day.withdrawalsPaid.count)}</td>
                            <td class="num">
                              {formatMsatAsSat(row.day.withdrawalsPaid.amountMsat)}
                            </td>
                          </Show>
                        </tr>
                      )}
                    </For>
                  </tbody>
                  <tfoot>
                    <tr class="row-attention">
                      <td>Total ({props.days} days)</td>
                      <td class="num">{formatInteger(totals().usersRegistered)}</td>
                      <Show when={props.custodialEnabled}>
                        <td class="num">{formatInteger(totals().paymentsCount)}</td>
                        <td class="num">{formatMsatAsSat(totals().paymentsCreditedMsat)}</td>
                        <td class="num">{formatInteger(totals().withdrawalsCount)}</td>
                        <td class="num">{formatMsatAsSat(totals().withdrawalsAmountMsat)}</td>
                      </Show>
                    </tr>
                  </tfoot>
                </table>
              </div>
            </section>
          </div>
        </Show>
      </Show>
    </div>
  );
}
