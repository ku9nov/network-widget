import { listen } from "@tauri-apps/api/event";
import { api, UpdateView } from "./api";

// Server-provided text (version, changelog) only ever goes through textContent.
export async function updateBox(el: HTMLElement) {
  el.innerHTML = `
    <div class="update-head"><b class="update-title"></b><span class="update-crit" hidden>Critical</span></div>
    <div class="update-log"></div>
    <div class="bar"><i></i></div>
    <div class="update-foot">
      <span class="muted update-state"></span>
      <button class="btn primary" id="update-restart" hidden>Restart and update</button>
    </div>`;
  const $ = <T extends HTMLElement>(s: string) => el.querySelector<T>(s)!;
  const button = $<HTMLButtonElement>("#update-restart");
  button.addEventListener("click", async () => {
    button.disabled = true;
    $(".update-state").textContent = "Installing…";
    try {
      await api.installUpdate();
    } catch (e) {
      $(".update-state").textContent = `Install failed: ${String(e)}`;
      button.disabled = false;
    }
  });

  function render(u: UpdateView | null) {
    el.hidden = !u;
    if (!u) return;
    $(".update-title").textContent = `Update available: ${u.version}`;
    $(".update-crit").hidden = !u.critical;
    $(".update-log").textContent = u.changelog;
    $(".update-log").hidden = !u.changelog;
    const pct = u.ready ? 100 : u.total ? Math.min(100, (100 * u.received) / u.total) : 0;
    $<HTMLElement>(".bar i").style.width = `${pct}%`;
    $(".bar").hidden = !!u.error || u.blocked;
    button.hidden = !u.ready || !!u.error || u.blocked;
    $(".update-state").textContent = u.blocked
      ? "Move Network Widget to Applications to enable updates"
      : u.error
      ? `Update failed: ${u.error}. Nothing was installed.`
      : u.ready
        ? "Downloaded and verified."
        : `Downloading… ${Math.round(pct)}%`;
  }

  render(await api.update());
  await listen<UpdateView>("update", (e) => render(e.payload));
}

export async function settingsCard(el: HTMLElement) {
  const s = await api.settings();
  el.hidden = !s.updates;
  if (!s.updates) return;
  el.innerHTML = `
    <div class="card-head"><h2>Settings</h2></div>
    <label class="toggle">
      <input type="checkbox" id="telemetry" />
      <span>Send anonymous usage statistics and error reports
        <span class="muted hint">A random ID for this installation, the app version, platform and update channel.
        ${s.reports ? "Crash and update failure reports add a stack trace with your home folder, addresses and host names removed." : ""}
        Nothing this app measures about your network is ever sent. When off, update checks still run, but this
        Mac is left out of staged rollouts and only gets updates released to everyone.</span>
        <span class="muted hint" id="pending-reports" hidden></span>
      </span>
    </label>`;
  const box = el.querySelector<HTMLInputElement>("#telemetry")!;
  const pending = el.querySelector<HTMLElement>("#pending-reports")!;
  const showPending = (n: number) => {
    pending.hidden = n === 0;
    pending.textContent = `${n} ${n === 1 ? "report" : "reports"} pending`;
  };
  box.checked = s.telemetry;
  showPending(s.pending_reports);
  box.addEventListener("change", async () => {
    await api.setTelemetry(box.checked);
    showPending((await api.settings()).pending_reports);
  });
  if (!s.reports) return;
  // Queued and sent reports are logged as events, so a new events revision is when the count can change.
  let rev = -1;
  await listen<{ events_rev: number }>("snapshot", async (e) => {
    if (e.payload.events_rev === rev) return;
    rev = e.payload.events_rev;
    showPending((await api.settings()).pending_reports);
  });
}
