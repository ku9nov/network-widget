import uPlot from "uplot";
import "uplot/dist/uPlot.min.css";
import { cssVar } from "./api";

const bandsOf = new WeakMap<uPlot, Band[]>();

export interface SeriesDef {
  label: string;
  color: string;
  fmt: (v: number | null) => string;
}

function tooltipPlugin(defs: SeriesDef[], timeFmt: (ts: number) => string): uPlot.Plugin {
  let tip: HTMLDivElement;
  return {
    hooks: {
      init: (u) => {
        tip = document.createElement("div");
        tip.className = "chart-tip";
        tip.hidden = true;
        u.over.appendChild(tip);
        u.over.addEventListener("mouseleave", () => (tip.hidden = true));
      },
      setCursor: (u) => {
        const i = u.cursor.idx;
        if (i == null || u.cursor.left == null || u.cursor.left < 0) {
          tip.hidden = true;
          return;
        }
        const at = u.posToVal(u.cursor.left, "x");
        const band = bandsOf.get(u)?.find((b) => at >= b.from && at <= b.to);
        if (band) {
          const end = timeFmt(band.to * 1000);
          const sameDay = new Date(band.from * 1000).toDateString() === new Date(band.to * 1000).toDateString();
          const endShort = sameDay ? end.slice(end.lastIndexOf(" ") + 1) : end;
          tip.innerHTML = `<div class="tip-time">${timeFmt(band.from * 1000)} – ${endShort}</div><div>${band.label}</div>`;
          tip.hidden = false;
          tip.style.left = `${Math.min(u.cursor.left + 14, u.over.clientWidth - tip.offsetWidth)}px`;
          tip.style.top = `${Math.max(0, (u.cursor.top ?? 0) - 20)}px`;
          return;
        }
        const rows = defs
          .map((d, k) => {
            const v = u.data[k + 1][i] as number | null;
            return `<div class="tip-row"><i style="background:${cssVar(d.color)}"></i><span>${d.label}</span><b>${d.fmt(v)}</b></div>`;
          })
          .join("");
        tip.innerHTML = `<div class="tip-time">${timeFmt((u.data[0][i] as number) * 1000)}</div>${rows}`;
        tip.hidden = false;
        const w = u.over.clientWidth;
        const left = u.cursor.left + 14;
        tip.style.left = `${left + tip.offsetWidth > w ? u.cursor.left - tip.offsetWidth - 14 : left}px`;
        tip.style.top = `${Math.max(0, (u.cursor.top ?? 0) - 20)}px`;
      },
    },
  };
}

export interface Band {
  from: number;
  to: number;
  label: string;
}

export function setBands(u: uPlot, bands: Band[]) {
  bandsOf.set(u, bands);
  u.redraw(false);
}

// Shaded spans with no measurements, labelled with why (when known).
function bandsPlugin(): uPlot.Plugin {
  const spans = (u: uPlot) =>
    (bandsOf.get(u) ?? [])
      .map((b) => ({
        b,
        x0: Math.max(u.bbox.left, u.valToPos(b.from, "x", true)),
        x1: Math.min(u.bbox.left + u.bbox.width, u.valToPos(b.to, "x", true)),
      }))
      .filter((s) => s.x1 - s.x0 >= 1);
  return {
    hooks: {
      drawClear: (u) => {
        const ctx = u.ctx;
        ctx.save();
        ctx.fillStyle = cssVar("--band");
        for (const s of spans(u)) ctx.fillRect(s.x0, u.bbox.top, s.x1 - s.x0, u.bbox.height);
        ctx.restore();
      },
      draw: (u) => {
        const ctx = u.ctx;
        const px = uPlot.pxRatio;
        ctx.save();
        ctx.font = `${11 * px}px system-ui, -apple-system, sans-serif`;
        ctx.fillStyle = cssVar("--text-muted");
        ctx.textAlign = "center";
        ctx.textBaseline = "top";
        for (const s of spans(u)) {
          if (ctx.measureText(s.b.label).width + 8 * px < s.x1 - s.x0) ctx.fillText(s.b.label, (s.x0 + s.x1) / 2, u.bbox.top + 4 * px);
        }
        ctx.restore();
      },
    },
  };
}

export interface ChartOpts {
  height: number;
  yFmt: (v: number) => string;
  yMin?: number;
  yMax?: number;
  timeFmt: (ts: number) => string;
  stepped?: boolean;
}

export function makeChart(el: HTMLElement, defs: SeriesDef[], o: ChartOpts): uPlot {
  const axis = () => ({
    stroke: cssVar("--text-muted"),
    grid: { stroke: cssVar("--grid"), width: 1 },
    ticks: { stroke: cssVar("--grid"), width: 1 },
    font: "11px system-ui, -apple-system, sans-serif",
  });
  const opts: uPlot.Options = {
    width: el.clientWidth || 300,
    height: o.height,
    legend: { show: false },
    cursor: { y: false, points: { size: 8, width: 2 } },
    scales: {
      x: { time: true },
      y: { range: (_u, min, max) => [o.yMin ?? Math.min(0, min), Math.max(o.yMax ?? 0, max * 1.1 || 1)] },
    },
    axes: [
      { ...axis(), space: 80, size: 44, values: (_u, splits, _ax, _space, incr) => timeTicks(splits, incr) },
      { ...axis(), size: 56, values: (_u, vals) => vals.map((v) => o.yFmt(v)) },
    ],
    series: [
      {},
      ...defs.map((d) => ({
        label: d.label,
        stroke: cssVar(d.color),
        width: 2,
        spanGaps: false,
        points: { show: false },
        paths: o.stepped ? uPlot.paths.stepped!({ align: 1 }) : undefined,
      })),
    ],
    plugins: [bandsPlugin(), tooltipPlugin(defs, o.timeFmt)],
  };
  const u = new uPlot(opts, [[], ...defs.map(() => [])], el);
  new ResizeObserver(() => u.setSize({ width: el.clientWidth, height: o.height })).observe(el);
  return u;
}

const DAY_S = 86400;

// Short tick labels: the date only when the step is a day or more, otherwise the time,
// with the date as a second line where the day changes.
function timeTicks(splits: number[], incr: number): string[] {
  let prevDay = "";
  return splits.map((s) => {
    const d = new Date(s * 1000);
    const day = d.toLocaleDateString([], { day: "numeric", month: "short" });
    if (incr >= DAY_S) return day;
    const time = d.toLocaleTimeString([], {
      hour: "2-digit",
      minute: "2-digit",
      second: incr < 60 ? "2-digit" : undefined,
      hourCycle: "h23",
    });
    const showDay = incr >= 600 && day !== prevDay;
    prevDay = day;
    return showDay ? `${time}\n${day}` : time;
  });
}

export function legend(defs: SeriesDef[], tipKeys?: string[]): string {
  return `<div class="legend">${defs
    .map((d, i) => `<span${tipKeys ? ` data-tip="${tipKeys[i]}"` : ""}><i style="background:var(${d.color})"></i>${d.label}</span>`)
    .join("")}</div>`;
}

export function sparkline(values: (number | null)[], w: number, h: number, color: string): string {
  const pts = values.map((v, i) => [i, v] as const).filter((p): p is readonly [number, number] => p[1] != null);
  if (pts.length < 2) return `<svg width="${w}" height="${h}"></svg>`;
  const max = Math.max(...pts.map((p) => p[1]));
  const min = Math.min(0, ...pts.map((p) => p[1]));
  const sx = (i: number) => (i / Math.max(1, values.length - 1)) * (w - 2) + 1;
  const sy = (v: number) => h - 1 - ((v - min) / (max - min || 1)) * (h - 2);
  let d = "";
  let pen = false;
  values.forEach((v, i) => {
    if (v == null) {
      pen = false;
      return;
    }
    d += `${pen ? "L" : "M"}${sx(i).toFixed(1)},${sy(v).toFixed(1)}`;
    pen = true;
  });
  return `<svg width="${w}" height="${h}" viewBox="0 0 ${w} ${h}"><path d="${d}" fill="none" stroke="var(${color})" stroke-width="1.5" stroke-linejoin="round" stroke-linecap="round"/></svg>`;
}
