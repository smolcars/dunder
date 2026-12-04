/**
 * Pure SVG geometry and integer-axis scaling for daily statistics stacked bar charts.
 *
 * Design rules:
 * - Zero baseline, honest proportional bar heights, integer y-axis ticks only.
 * - Stacked bars (`receive` at the baseline, `purchase` stacked above) so even 90 days at
 *   390 px keep non-overlapping bars without sideways scrolling.
 * - Today's bar (the final day in the window) is flagged `isToday: true` so the view can
 *   mark it visually and in text as not yet complete.
 */

import { formatUtcDate, formatUtcShortDate } from "./time.ts";

export interface ChartDayInput {
  readonly dayStartUnix: number;
  readonly receive: number;
  readonly purchase: number;
}

export interface ChartYTick {
  readonly value: number;
  readonly y: number;
}

export interface ChartXTick {
  readonly index: number;
  readonly x: number;
  readonly label: string;
  readonly fullDateUtc: string;
}

export interface ChartBar {
  readonly index: number;
  readonly dayStartUnix: number;
  readonly dateUtc: string;
  readonly receive: number;
  readonly purchase: number;
  readonly total: number;
  readonly isToday: boolean;
  readonly x: number;
  readonly width: number;
  readonly slotX: number;
  readonly slotWidth: number;
  readonly receiveY: number;
  readonly receiveHeight: number;
  readonly purchaseY: number;
  readonly purchaseHeight: number;
}

export interface ChartLayout {
  readonly width: number;
  readonly height: number;
  readonly plotLeft: number;
  readonly plotTop: number;
  readonly plotWidth: number;
  readonly plotHeight: number;
  readonly baselineY: number;
  readonly yMax: number;
  readonly yTicks: readonly ChartYTick[];
  readonly xTicks: readonly ChartXTick[];
  readonly bars: readonly ChartBar[];
}

export interface ChartScale {
  readonly yMax: number;
  readonly tickValues: readonly number[];
}

/**
 * Computes an integer y-axis ceiling and evenly spaced integer ticks starting at 0.
 * Never produces fractional ticks.
 */
export function computeIntegerYScale(maxValue: number): ChartScale {
  const safeMax = Number.isFinite(maxValue) && maxValue > 0 ? Math.ceil(maxValue) : 0;
  if (safeMax === 0) {
    return { yMax: 1, tickValues: [0, 1] };
  }
  if (safeMax <= 4) {
    const ticks: number[] = [];
    for (let v = 0; v <= safeMax; v += 1) {
      ticks.push(v);
    }
    return { yMax: safeMax, tickValues: ticks };
  }

  const targetIntervals = 4;
  const rawStep = safeMax / targetIntervals;
  const magnitude = 10 ** Math.floor(Math.log10(Math.max(1, rawStep)));
  let step = magnitude;
  for (const mult of [1, 2, 5, 10]) {
    const candidate = mult * magnitude;
    if (candidate >= rawStep) {
      step = candidate;
      break;
    }
  }
  step = Math.max(1, Math.round(step));
  const yMax = Math.ceil(safeMax / step) * step;
  const tickValues: number[] = [];
  for (let v = 0; v <= yMax; v += step) {
    tickValues.push(v);
  }
  return { yMax, tickValues };
}

/**
 * Computes the complete layout for a stacked daily bar chart inside `width x height`.
 */
export function computeChartLayout(
  entries: readonly ChartDayInput[],
  width: number,
  height: number,
): ChartLayout {
  const safeWidth = Math.max(200, Math.round(width));
  const safeHeight = Math.max(140, Math.round(height));

  let maxTotal = 0;
  for (const e of entries) {
    const r = Number.isFinite(e.receive) && e.receive > 0 ? e.receive : 0;
    const p = Number.isFinite(e.purchase) && e.purchase > 0 ? e.purchase : 0;
    if (r + p > maxTotal) {
      maxTotal = r + p;
    }
  }

  const { yMax, tickValues } = computeIntegerYScale(maxTotal);
  const maxTickDigits = yMax.toString(10).length;
  const plotLeft = Math.max(36, 16 + maxTickDigits * 7);
  const plotRight = 12;
  const plotTop = 12;
  const plotBottom = 28;
  const plotWidth = Math.max(40, safeWidth - plotLeft - plotRight);
  const plotHeight = Math.max(40, safeHeight - plotTop - plotBottom);
  const baselineY = plotTop + plotHeight;

  const yTicks: ChartYTick[] = tickValues.map((value) => ({
    value,
    y: baselineY - (value / yMax) * plotHeight,
  }));

  const count = entries.length;
  if (count === 0) {
    return {
      width: safeWidth,
      height: safeHeight,
      plotLeft,
      plotTop,
      plotWidth,
      plotHeight,
      baselineY,
      yMax,
      yTicks,
      xTicks: [],
      bars: [],
    };
  }

  const slotWidth = plotWidth / count;
  const gap =
    slotWidth >= 10
      ? Math.min(6, slotWidth * 0.25)
      : slotWidth >= 3
        ? Math.min(1.5, slotWidth * 0.2)
        : slotWidth >= 1.5
          ? 0.4
          : 0;
  const barWidth = Math.max(slotWidth - gap, Math.min(1, slotWidth));

  const bars: ChartBar[] = entries.map((entry, index) => {
    const receive = Number.isFinite(entry.receive) && entry.receive > 0 ? entry.receive : 0;
    const purchase = Number.isFinite(entry.purchase) && entry.purchase > 0 ? entry.purchase : 0;
    const total = receive + purchase;
    const slotX = plotLeft + index * slotWidth;
    const x = slotX + (slotWidth - barWidth) / 2;

    const totalHeight = Math.min(plotHeight, (total / yMax) * plotHeight);
    const receiveHeight =
      total > 0 ? Math.min(totalHeight, (receive / yMax) * plotHeight) : 0;
    const purchaseHeight = Math.max(0, totalHeight - receiveHeight);

    const receiveY = baselineY - receiveHeight;
    const purchaseY = receiveY - purchaseHeight;

    return {
      index,
      dayStartUnix: entry.dayStartUnix,
      dateUtc: formatUtcDate(entry.dayStartUnix),
      receive,
      purchase,
      total,
      isToday: index === count - 1,
      x,
      width: barWidth,
      slotX,
      slotWidth,
      receiveY,
      receiveHeight,
      purchaseY,
      purchaseHeight,
    };
  });

  // Choose evenly spaced x-axis labels that never crowd each other, always including
  // the first and last (today) days when there are at least 2 days.
  const minLabelSpacingPx = 64;
  const maxLabels = Math.max(2, Math.floor(plotWidth / minLabelSpacingPx) + 1);
  const tickIndices: number[] = [];
  if (count === 1) {
    tickIndices.push(0);
  } else if (count <= maxLabels) {
    for (let i = 0; i < count; i += 1) {
      tickIndices.push(i);
    }
  } else {
    const step = Math.ceil((count - 1) / (maxLabels - 1));
    for (let i = 0; i < count - 1; i += step) {
      // Avoid crowding the final right-anchored label: drop penultimate tick unless there
      // is ample horizontal clearance.
      const distToEndPx = (count - 1 - i) * slotWidth;
      if (i > 0 && distToEndPx < minLabelSpacingPx * 1.25) {
        break;
      }
      tickIndices.push(i);
    }
    tickIndices.push(count - 1);
  }

  const xTicks: ChartXTick[] = tickIndices.map((idx) => {
    const bar = bars[idx]!;
    return {
      index: idx,
      x: bar.x + bar.width / 2,
      label: formatUtcShortDate(bar.dayStartUnix),
      fullDateUtc: bar.dateUtc,
    };
  });

  return {
    width: safeWidth,
    height: safeHeight,
    plotLeft,
    plotTop,
    plotWidth,
    plotHeight,
    baselineY,
    yMax,
    yTicks,
    xTicks,
    bars,
  };
}
