import { listen } from "@tauri-apps/api/event";
import type uPlot from "uplot";
import {
  api,
  bits,
  clock,
  DNS_LABEL,
  DNS_ROLES,
  DnsRole,
  esc,
  hasSelectionIn,
  LEVEL_LABEL,
  lossClass,
  ms,
  NetEvent,
  pct,
  Role,
  ROLE_LABEL,
  ROLES,
  Snapshot,
} from "./api";
import { Band, legend, makeChart, SeriesDef, setBands } from "./chart";
import { neighboursCard, routeHistoryCard } from "./history";
import { bindAsnTooltips, bindHopTooltips, resetHopIndex, routeTable, targetTip } from "./routes";
import { settingsCard } from "./update";

const LIVE_POINTS = 1800;
const LOSS_WINDOW = 10;
const COLOR: Record<Role, string> = { gateway: "--series-1", isp: "--series-2", cloudflare: "--series-3", google: "--series-4" };
const DNS_COLOR: Record<DnsRole, string> = { dns_router: "--series-1", dns_public: "--series-3" };
// One DNS probe per 5 s: 360 points span the same 30 min as the ping charts, 6 points are 30 s.
const DNS_LIVE_POINTS = 360;
const DNS_LOSS_WINDOW = 6;

type Range = 0 | 24 | 168;

export async function dashboard(root: HTMLElement) {
  root.innerHTML = `
    <div class="dash">
      <header class="dash-head">
        <div class="status"></div>
        <div class="vpn" hidden></div>
        <div class="spacer"></div>
        <div class="seg" role="tablist">
          <button data-range="0" class="on">Live 30 min</button>
          <button data-range="24">24 h</button>
          <button data-range="168">7 days</button>
        </div>
        <button class="btn" id="trace">Re-trace</button>
      </header>
      <div class="note link-note" hidden></div>
      <section class="tiles"></section>
      <section class="card">
        <div class="card-head"><h2>Latency</h2>${legend(
          ROLES.map((r) => ({ label: ROLE_LABEL[r], color: COLOR[r], fmt: ms })),
          ROLES,
        )}<span class="muted">hover a target for what it tells you</span></div>
        <div id="lat"></div>
      </section>
      <div class="two">
        <section class="card">
          <div class="card-head"><h2 id="loss-title">Packet loss</h2>${legend(lossDefs())}</div>
          <div id="loss"></div>
        </section>
        <section class="card">
          <div class="card-head"><h2>Traffic on the line</h2>${legend(trafficDefs())}</div>
          <div id="traffic"></div>
        </section>
      </div>
      <div class="two">
        <section class="card">
          <div class="card-head"><h2>DNS response time</h2>${legend(dnsDefs(ms))}</div>
          <div id="dns"></div>
        </section>
        <section class="card">
          <div class="card-head"><h2 id="dns-fail-title">DNS failures</h2>${legend(dnsDefs(pct))}</div>
          <div id="dnsfail"></div>
        </section>
      </div>
      <div class="two">
        <section class="card"><div class="card-head"><h2>Route to 1.1.1.1</h2></div><div class="route-body" data-dest="cloudflare"></div></section>
        <section class="card"><div class="card-head"><h2>Route to 8.8.8.8</h2></div><div class="route-body" data-dest="google"></div></section>
      </div>
      <section class="card" id="history"></section>
      <section class="card" id="neighbours"></section>
      <section class="card">
        <div class="card-head"><h2>Events</h2><span class="muted">status, route and update changes, kept 7 days</span></div>
        <ul class="events"></ul>
      </section>
      <section class="card" id="settings" hidden></section>
    </div>`;
  const $ = <T extends HTMLElement>(s: string) => root.querySelector<T>(s)!;
  let range: Range = 0;
  let eventsRev = -1;
  let last: Snapshot | null = null;
  const history = routeHistoryCard($("#history"));
  const neighbours = neighboursCard($("#neighbours"));
  settingsCard($("#settings"));

  const timeFmt = (ts: number) => clock(ts, range !== 0);
  const latDefs: SeriesDef[] = ROLES.map((r) => ({ label: ROLE_LABEL[r], color: COLOR[r], fmt: ms }));
  const lat = makeChart($("#lat"), latDefs, { height: 240, yFmt: (v) => `${v} ms`, timeFmt });
  const loss = makeChart($("#loss"), lossDefs(), { height: 160, yFmt: (v) => `${v}%`, yMax: 10, timeFmt, stepped: true });
  const traffic = makeChart($("#traffic"), trafficDefs(), { height: 160, yFmt: (v) => bits(v).replace("bit/s", ""), timeFmt });
  const dnsLat = makeChart($("#dns"), dnsDefs(ms), { height: 160, yFmt: (v) => `${v} ms`, timeFmt });
  const dnsFail = makeChart($("#dnsfail"), dnsDefs(pct), { height: 160, yFmt: (v) => `${v}%`, yMax: 10, timeFmt, stepped: true });
  const charts = [lat, loss, traffic, dnsLat, dnsFail];

  // Live buffers, x in seconds
  const xs: number[] = [];
  const rtt: Record<Role, (number | null)[]> = { gateway: [], isp: [], cloudflare: [], google: [] };
  const tr: { x: number[]; rx: number[]; tx: number[] } = { x: [], rx: [], tx: [] };
  const dx: number[] = [];
  const drtt: Record<DnsRole, (number | null)[]> = { dns_router: [], dns_public: [] };

  async function loadLive() {
    const l = await api.live();
    const byTs = new Map<number, Partial<Record<Role, number | null>>>();
    for (const t of l.targets) for (const s of t.data) (byTs.get(s.ts) ?? byTs.set(s.ts, {}).get(s.ts)!)[t.role] = s.rtt;
    xs.length = 0;
    ROLES.forEach((r) => (rtt[r].length = 0));
    for (const ts of [...byTs.keys()].sort((a, b) => a - b)) {
      const v = byTs.get(ts)!;
      pushLive(ts / 1000, (r) => v[r] ?? null);
    }
    tr.x = [];
    tr.rx = [];
    tr.tx = [];
    for (const t of l.traffic) pushTraffic(t[0] / 1000, t[1], t[2]);
    const dByTs = new Map<number, Partial<Record<DnsRole, number | null>>>();
    for (const d of l.dns) for (const s of d.data) (dByTs.get(s.ts) ?? dByTs.set(s.ts, {}).get(s.ts)!)[d.role] = s.rtt;
    dx.length = 0;
    DNS_ROLES.forEach((r) => (drtt[r].length = 0));
    for (const ts of [...dByTs.keys()].sort((a, b) => a - b)) {
      const v = dByTs.get(ts)!;
      pushDns(ts / 1000, (r) => v[r] ?? null);
    }
    drawLive();
  }

  function pushDns(x: number, val: (r: DnsRole) => number | null) {
    if (dx.length && x - dx[dx.length - 1] > 15) {
      dx.push(dx[dx.length - 1] + 5);
      DNS_ROLES.forEach((r) => drtt[r].push(null));
    }
    dx.push(x);
    DNS_ROLES.forEach((r) => drtt[r].push(val(r)));
    if (dx.length > DNS_LIVE_POINTS) {
      dx.shift();
      DNS_ROLES.forEach((r) => drtt[r].shift());
    }
  }

  // After a pause the next sample is seconds or hours later; a null point breaks the line there.
  function pushLive(x: number, val: (r: Role) => number | null) {
    if (xs.length && x - xs[xs.length - 1] > 5) {
      xs.push(xs[xs.length - 1] + 1);
      ROLES.forEach((r) => rtt[r].push(null));
    }
    xs.push(x);
    ROLES.forEach((r) => rtt[r].push(val(r)));
  }

  function pushTraffic(x: number, rx: number, txv: number) {
    if (tr.x.length && x - tr.x[tr.x.length - 1] > 5) {
      tr.x.push(tr.x[tr.x.length - 1] + 1);
      tr.rx.push(null as unknown as number);
      tr.tx.push(null as unknown as number);
    }
    tr.x.push(x);
    tr.rx.push(rx);
    tr.tx.push(txv);
  }

  function rollingLoss(v: (number | null)[], win = LOSS_WINDOW): (number | null)[] {
    return v.map((_, i) => {
      if (i < win - 1) return null;
      let lost = 0;
      for (let k = i - win + 1; k <= i; k++) if (v[k] == null) lost++;
      return (100 * lost) / win;
    });
  }

  function drawLive() {
    lat.setData([xs, ...ROLES.map((r) => rtt[r])] as uPlot.AlignedData);
    loss.setData([xs, rollingLoss(rtt.cloudflare), rollingLoss(rtt.google)] as uPlot.AlignedData);
    traffic.setData([tr.x, tr.rx, tr.tx] as uPlot.AlignedData);
    dnsLat.setData([dx, ...DNS_ROLES.map((r) => drtt[r])] as uPlot.AlignedData);
    dnsFail.setData([dx, ...DNS_ROLES.map((r) => rollingLoss(drtt[r], DNS_LOSS_WINDOW))] as uPlot.AlignedData);
  }

  // A minute missing from the store (app not running) becomes a null point, so lines break there.
  function withGaps(ts: number[]): number[] {
    const out: number[] = [];
    for (const t of ts) {
      if (out.length && t - out[out.length - 1] > 120) out.push(out[out.length - 1] + 60);
      out.push(t);
    }
    return out;
  }

  async function loadHistory(hours: number) {
    const h = await api.history(hours);
    const idx = new Map<number, number>();
    const measured = [...new Set(h.minutes.map((m) => m.ts / 1000))].sort((a, b) => a - b);
    const hx = withGaps(measured);
    hx.forEach((t, i) => idx.set(t * 1000, i));
    const all = [...ROLES, ...DNS_ROLES];
    type AnyRole = (typeof all)[number];
    const avg: Record<AnyRole, (number | null)[]> = Object.fromEntries(all.map((r) => [r, hx.map(() => null)])) as never;
    const lossBy: Record<AnyRole, (number | null)[]> = Object.fromEntries(all.map((r) => [r, hx.map(() => null)])) as never;
    for (const m of h.minutes) {
      // A role this build does not know (written by a newer one) must not break the charts.
      if (!(m.role in avg)) continue;
      const i = idx.get(m.ts)!;
      avg[m.role][i] = m.avg;
      lossBy[m.role][i] = m.loss;
    }
    lat.setData([hx, ...ROLES.map((r) => avg[r])] as uPlot.AlignedData);
    loss.setData([hx, lossBy.cloudflare, lossBy.google] as uPlot.AlignedData);
    dnsLat.setData([hx, ...DNS_ROLES.map((r) => avg[r])] as uPlot.AlignedData);
    dnsFail.setData([hx, ...DNS_ROLES.map((r) => lossBy[r])] as uPlot.AlignedData);
    const tx = withGaps(h.traffic.map((t) => t[0] / 1000));
    const byTs = new Map(h.traffic.map((t) => [t[0] / 1000, t]));
    traffic.setData([
      tx,
      tx.map((x) => (byTs.has(x) ? (byTs.get(x)![1] * 8) / 60 : null)),
      tx.map((x) => (byTs.has(x) ? (byTs.get(x)![2] * 8) / 60 : null)),
    ] as uPlot.AlignedData);
    const max = Date.now() / 1000;
    const min = max - hours * 3600;
    const bands = gapBands(measured, h.pauses, min, max);
    for (const c of charts) {
      c.setScale("x", { min, max });
      setBands(c, bands);
    }
  }

  // Pauses the app saw itself are "System asleep"; any other stretch without minutes has an
  // unknown cause (app closed, or before monitoring started) and is just "No data".
  function gapBands(pts: number[], pauses: [number, number][], min: number, max: number): Band[] {
    const asleep: Band[] = pauses.map(([a, b]) => ({ from: a / 1000, to: b / 1000, label: "System asleep" }));
    const holes: [number, number][] = [];
    let prev = min;
    for (const t of pts) {
      if (t - prev > 120) holes.push([prev === min ? min : prev + 60, t]);
      prev = t;
    }
    if (max - prev > 120) holes.push([pts.length ? prev + 60 : min, max]);
    const covered = (a: number, b: number) =>
      asleep.reduce((s, p) => s + Math.max(0, Math.min(b, p.to) - Math.max(a, p.from)), 0) > (b - a) / 2;
    return [...asleep, ...holes.filter(([a, b]) => !covered(a, b)).map(([a, b]) => ({ from: a, to: b, label: "No data" }))];
  }

  function push(s: Snapshot) {
    const x = s.ts / 1000;
    if (xs.length && xs[xs.length - 1] >= x) return;
    pushLive(x, (r) => s.targets.find((t) => t.role === r)?.last ?? null);
    if (s.traffic) pushTraffic(x, s.traffic[0], s.traffic[1]);
    if (xs.length > LIVE_POINTS) {
      xs.shift();
      ROLES.forEach((r) => rtt[r].shift());
    }
    if (tr.x.length > LIVE_POINTS) {
      tr.x.shift();
      tr.rx.shift();
      tr.tx.shift();
    }
    const dts = Math.max(0, ...s.dns.map((d) => d.last?.ts ?? 0)) / 1000;
    if (dts && (!dx.length || dts > dx[dx.length - 1])) {
      pushDns(dts, (r) => {
        const last = s.dns.find((d) => d.role === r)?.last;
        return last && last.ts / 1000 === dts ? last.rtt : null;
      });
    }
  }

  async function loadEvents() {
    const ev = await api.events(200);
    $(".events").innerHTML = ev.length
      ? ev.map(eventRow).join("")
      : `<li class="muted">Nothing yet. Outages, degradation and route changes will show up here.</li>`;
  }

  function render(s: Snapshot) {
    last = s;
    const note = $(".link-note");
    note.hidden = !s.link_note;
    note.textContent = s.link_note ?? "";
    const st = $(".status");
    st.className = `status lvl-${s.level}`;
    st.innerHTML = `<span class="badge"><i class="dot"></i>${LEVEL_LABEL[s.level]}</span>
      <span class="status-text">${esc(s.text)}</span><span class="since muted">since ${clock(s.since)}</span>`;
    const vpn = $(".vpn");
    vpn.hidden = !s.vpn;
    if (s.vpn) vpn.textContent = `VPN on ${s.vpn} · measuring ${s.iface} directly`;

    const cf = s.targets.find((t) => t.role === "cloudflare");
    const gg = s.targets.find((t) => t.role === "google");
    const worstLoss = Math.max(cf?.stats.loss ?? 0, gg?.stats.loss ?? 0);
    $(".tiles").innerHTML = [
      tile("Latency to Cloudflare", ms(cf?.last), s.baseline != null ? `usual ${ms(s.baseline)}` : "learning baseline…"),
      tile("Packet loss, 60 s", pct(worstLoss), "worst of 1.1.1.1 and 8.8.8.8", lossClass(worstLoss)),
      tile("Jitter", ms(cf?.stats.jitter), "to Cloudflare, 60 s"),
      tile("Down / Up", `${bits(s.traffic?.[0])}`, `up ${bits(s.traffic?.[1])} on ${s.iface ?? "—"}`),
    ].join("");

    const bodies = [...root.querySelectorAll<HTMLElement>(".route-body")];
    if (!bodies.some(hasSelectionIn)) {
      resetHopIndex();
      for (const el of bodies) {
        const r = s.routes.find((x) => x.dest === el.dataset.dest);
        el.innerHTML = r ? routeTable(r, false) : `<div class="muted pad">Tracing…</div>`;
      }
    }

    push(s);
    if (range === 0) drawLive();
    if (s.events_rev !== eventsRev) {
      eventsRev = s.events_rev;
      loadEvents();
      history.refresh();
      neighbours.refresh();
    }
  }

  root.querySelectorAll<HTMLButtonElement>(".seg button").forEach((b) =>
    b.addEventListener("click", async () => {
      range = Number(b.dataset.range) as Range;
      root.querySelectorAll(".seg button").forEach((x) => x.classList.toggle("on", x === b));
      $("#loss-title").textContent = range === 0 ? "Packet loss, rolling 10 s" : "Packet loss per minute";
      $("#dns-fail-title").textContent = range === 0 ? "DNS failures, rolling 30 s" : "DNS failures per minute";
      if (range === 0) {
        for (const c of charts) setBands(c, []);
        drawLive();
      } else await loadHistory(range);
    }),
  );
  $("#trace").addEventListener("click", () => api.traceNow());
  root.querySelectorAll<HTMLElement>(".route-body").forEach(bindHopTooltips);
  bindAsnTooltips($("#lat").parentElement!, (role) => {
    const t = last?.targets.find((x) => x.role === role);
    return t && targetTip(t, last!.link_note);
  });
  setInterval(() => range !== 0 && loadHistory(range), 60_000);

  $("#loss-title").textContent = "Packet loss, rolling 10 s";
  $("#dns-fail-title").textContent = "DNS failures, rolling 30 s";
  await loadLive();
  await loadEvents();
  await listen<Snapshot>("snapshot", (e) => render(e.payload));
}

function lossDefs(): SeriesDef[] {
  return [
    { label: "Cloudflare", color: "--series-3", fmt: pct },
    { label: "Google", color: "--series-4", fmt: pct },
  ];
}

function dnsDefs(fmt: (v: number | null) => string): SeriesDef[] {
  return DNS_ROLES.map((r) => ({ label: DNS_LABEL[r], color: DNS_COLOR[r], fmt }));
}

function trafficDefs(): SeriesDef[] {
  return [
    { label: "Down", color: "--series-1", fmt: bits },
    { label: "Up", color: "--series-2", fmt: bits },
  ];
}

function tile(label: string, value: string, sub: string, cls = ""): string {
  return `<div class="tile"><div class="tile-label">${label}</div><div class="tile-value ${cls}">${value}</div><div class="tile-sub muted">${esc(sub)}</div></div>`;
}

const EV_LABEL: Record<NetEvent["level"], string> = { info: "Info", warn: "Warning", crit: "Outage" };

function eventRow(e: NetEvent): string {
  return `<li class="ev ev-${e.level}"><span class="ev-time mono">${clock(e.ts, true)}</span>
    <span class="badge"><i class="dot"></i>${EV_LABEL[e.level]}</span><span>${esc(e.message)}</span></li>`;
}
