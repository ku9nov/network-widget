import { listen } from "@tauri-apps/api/event";
import { api, bits, clock, esc, hasSelectionIn, LEVEL_LABEL, lossClass, ms, pct, Role, Snapshot } from "./api";
import { sparkline } from "./chart";
import { bindAsnTooltips, bindHopTooltips, resetHopIndex, routeTable, targetTip } from "./routes";
import { updateBox } from "./update";

const SPARK = 120;
const COLOR: Record<Role, string> = { gateway: "--series-1", isp: "--series-2", cloudflare: "--series-3", google: "--series-4" };

export async function panel(root: HTMLElement) {
  root.innerHTML = `
    <div class="panel">
      <header class="status"></header>
      <div class="vpn" hidden></div>
      <div class="note link-note" hidden></div>
      <section class="hero"></section>
      <section class="targets"></section>
      <section class="traffic"></section>
      <section class="update" hidden></section>
      <section class="route-box">
        <div class="tabs">
          <button data-dest="cloudflare" class="on">to 1.1.1.1</button>
          <button data-dest="google">to 8.8.8.8</button>
        </div>
        <div class="route-body"></div>
      </section>
      <footer>
        <button class="btn" id="trace">Re-trace</button>
        <button class="btn primary" id="dash">Open dashboard</button>
      </footer>
    </div>`;
  const $ = <T extends HTMLElement>(s: string) => root.querySelector<T>(s)!;
  const spark = new Map<Role, (number | null)[]>();
  let dest = "cloudflare";
  let last: Snapshot | null = null;

  const live = await api.live();
  for (const t of live.targets) spark.set(t.role, t.data.slice(-SPARK).map((s) => s.rtt));

  root.querySelectorAll<HTMLButtonElement>(".tabs button").forEach((b) =>
    b.addEventListener("click", () => {
      dest = b.dataset.dest!;
      root.querySelectorAll(".tabs button").forEach((x) => x.classList.toggle("on", x === b));
      if (last) renderRoute(last);
    }),
  );
  $("#dash").addEventListener("click", () => api.openDashboard());
  $("#trace").addEventListener("click", () => api.traceNow());
  bindHopTooltips($(".route-body"));
  updateBox($(".update"));
  bindAsnTooltips($(".targets"), (role) => {
    const t = last?.targets.find((x) => x.role === role);
    return t && targetTip(t, last!.link_note);
  });

  function renderRoute(s: Snapshot) {
    const r = s.routes.find((x) => x.dest === dest);
    if (hasSelectionIn($(".route-body"))) return;
    resetHopIndex();
    $(".route-body").innerHTML = r ? routeTable(r, true) : `<div class="muted pad">Tracing…</div>`;
  }

  function render(s: Snapshot) {
    last = s;
    for (const t of s.targets) {
      const arr = spark.get(t.role) ?? [];
      arr.push(t.last);
      if (arr.length > SPARK) arr.shift();
      spark.set(t.role, arr);
    }
    $(".status").className = `status lvl-${s.level}`;
    $(".status").innerHTML = `
      <span class="badge"><i class="dot"></i>${LEVEL_LABEL[s.level]}</span>
      <span class="status-text">${esc(s.text)}</span>
      <span class="since muted">since ${clock(s.since)}</span>`;
    const vpn = $(".vpn");
    vpn.hidden = !s.vpn;
    if (s.vpn) vpn.textContent = `VPN active on ${s.vpn}. Measuring ${s.iface} directly, bypassing the tunnel.`;
    const note = $(".link-note");
    note.hidden = !s.link_note;
    note.textContent = s.link_note ?? "";

    const cf = s.targets.find((t) => t.role === "cloudflare");
    $(".hero").innerHTML = `
      <div class="hero-num">${cf?.last != null ? Math.round(cf.last) : "—"}<span>ms</span></div>
      <div class="hero-sub">to Cloudflare · loss ${pct(cf?.stats.loss)} · jitter ${ms(cf?.stats.jitter)}${
        s.baseline != null ? ` · usual ${ms(s.baseline)}` : ""
      }</div>`;

    $(".targets").innerHTML = s.targets
      .map(
        (t) => `<div class="trow" data-tip="${t.role}">
          <i class="key" style="background:var(${COLOR[t.role]})"></i>
          <div class="tl">${t.label}<span class="sub mono">${t.ip}</span></div>
          ${sparkline(spark.get(t.role) ?? [], 96, 24, COLOR[t.role])}
          <div class="num">${ms(t.last)}</div>
          <div class="num ${lossClass(t.stats.loss)}">${pct(t.stats.loss)}</div>
        </div>`,
      )
      .join("");

    const [rx, tx] = s.traffic ?? [null, null];
    $(".traffic").innerHTML = `
      <div><span class="muted">Down</span> <b>${bits(rx)}</b></div>
      <div><span class="muted">Up</span> <b>${bits(tx)}</b></div>
      <div class="muted">${s.iface ?? ""}</div>`;
    renderRoute(s);
  }

  await listen<Snapshot>("snapshot", (e) => render(e.payload));
}
