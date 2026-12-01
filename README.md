# Network Widget

A menu bar network monitor (Tauri 2, Rust + TypeScript). It watches the path from this computer
to the internet every second and tells you **where** a problem is: your Wi-Fi/router, your
provider, or the networks beyond it.

## What it shows

- **Menu bar:** a status dot (green / yellow / red, grey while starting) and the current ping to 1.1.1.1.
- **Panel** (left click): status, latency/loss/jitter per target with sparklines, line traffic, the
  route to 1.1.1.1 / 8.8.8.8.
- **Dashboard:**
  - latency, loss, traffic and DNS charts (live 30 min, 24 h, 7 days);
  - both routes hop by hop;
  - route history with a then/latest comparison;
  - the provider's BGP neighbours;
  - an event log.

Targets pinged every second:

| Target | Tells you |
|---|---|
| Router (default gateway) | the link from this computer, including its own Wi-Fi |
| Provider edge (first public hop) | whether the provider is reachable |
| Cloudflare 1.1.1.1, Google 8.8.8.8 | whether the internet is reachable, over two different paths |

Hovering a hop or target shows:
- the network owner (RIPEstat, or PeeringDB for exchange points);
- IODA's 24 h signals for its AS (BGP, active probing, telescope).

Click a row to pin the popup, then select or Copy its text.

## What it detects

| Condition | Rule | Notifies |
|---|---|---|
| No network connection | no interface with a gateway | yes |
| Outage | 1.1.1.1 and 8.8.8.8 both silent for 10 s; located by the farthest point still answering: router, provider, or the provider's upstream | yes |
| DNS outage | pings pass, but the router's resolver, which answered before on this network, has not answered for 20 s; says whether 1.1.1.1 still resolves | yes |
| Packet loss | ≥ 5 % to both 1.1.1.1 and 8.8.8.8 over 60 s, held 20 s; says where loss starts (router/Wi-Fi, provider, beyond) | from 15 %; below that, status and event only |
| High latency | 60 s median > max(3 × baseline, baseline + 40 ms); baseline = 10th percentile over 30 min | yes |
| Recovery | 5 s after an outage, 30 s after degradation; reports the whole episode duration | yes |
| Router link jitter | ≥ 10 % of router pings spike 20 ms above the minimum (on a Mac, usually AWDL) | note only |
| Route change | AS path to 1.1.1.1 / 8.8.8.8 changed to one not seen in the last 24 h | yes |
| Known path switch | provider alternates between paths already seen (e.g. two IXes) | event only |
| Trace stopped short | a trace that used to reach the target no longer does | event only |
| Provider lost a BGP neighbour | strength ≥ 20 notifies; ≥ 5 is logged; < 5 is a weak observation and ignored | see rule |

**Ping loss vs real loss.** Backbone routers often ignore pings to themselves. A hop's *real
loss* is capped by the loss on every hop after it, so loss that does not continue to the
destination is not flagged.

## How it measures

- **ICMP echo every second** to the four targets and to every hop of both routes, like `mtr`.
- **DNS every 5 s** to the router (port 53) and to 1.1.1.1: an A query for a random name, so the
  router's cache cannot hide a dead upstream. NOERROR or NXDOMAIN counts as an answer; SERVFAIL,
  REFUSED or no reply in 2 s as a failure. Charted as DNS response time and failures (live,
  24 h, 7 days) and stored per minute as roles `dns_router` / `dns_public`.
- **Traces:** system `traceroute` / `tracert` to both destinations every minute, and immediately
  when the status changes.
- **VPN bypass:** probes are bound to the physical interface that has a gateway. A full-tunnel
  VPN therefore does not hide the provider. Traffic is counted on the same interface.
- **Sleep/wake:** the gap after waking is not counted as an outage. Gaps the app saw itself are
  shaded on history charts as *System asleep*; gaps with an unknown cause as *No data*.
- **Traces need the physical link:** without it, a trace would go nowhere or through the VPN, so it
  is skipped.

Traffic: ~20 small ICMP packets per second (~7 kbit/s). External APIs are cached:
- RIPEstat / PeeringDB per IP for 7 days;
- IODA on hover for 5 min;
- BGP neighbours every 6 h.

## Data

SQLite at `~/Library/Application Support/dev.ku9n.netwidget/netwidget.db`:

| Data | Kept |
|---|---|
| Per-minute stats, traffic, events | 7 days |
| Routes and neighbour snapshots (written only on change) | 365 days |

## Build and run

```sh
pnpm install
pnpm tauri dev           # development
make build-arm           # Apple Silicon
make build-intel         # Intel
make build               # both
make version V=0.2.0     # package.json, tauri.conf.json, Cargo.toml, Cargo.lock
make publish-arm         # build and upload to faynoSync, see Updates
make publish-intel
make publish             # both
```

`DEBUG=1` builds a debug bundle instead (`target/<target>/debug/`); `ENV_FILE=<path>` sources
another file instead of `.env`.

Output: `src-tauri/target/<target>/release/bundle/{macos,dmg}/`. The Intel build needs
`rustup target add x86_64-apple-darwin` once.

macOS asks for **Local Network** access on first run; without it router pings are dropped.
Ad-hoc signed builds lose this permission on every rebuild. Re-enable it in System Settings →
Privacy & Security → Local Network.

### Signing and notarization

Without any variables set, the build is ad-hoc signed and runs only on the machine that built it.
To distribute it, sign with a Developer ID certificate from the login keychain and notarize.
`make build*` sources `.env` when it exists:

```sh
cp .env.example .env   # then uncomment and fill in the variables
```

`APPLE_PASSWORD` is an app-specific password (account.apple.com → Sign-In and Security), not
the Apple ID password.

- `APPLE_SIGNING_IDENTITY` alone signs with the hardened runtime and skips notarization.
  Gatekeeper rejects such a build on other Macs.
- With all four variables set, the `.app` and the `.dmg` are notarized and stapled.
- Each `--target` is notarized separately.

`security find-identity -v -p codesigning` lists the available identities. To check a build:

```sh
codesign --verify --deep --strict "<path>/Network Widget.app"
spctl -a -vv "<path>/Network Widget.app"   # "accepted, source=Notarized Developer ID"
```

## Updates

Auto-updates and anonymous usage statistics come from [faynoSync](https://faynosync.com). The
configuration is compiled in at build time from `.env` (see `.env.example`). Without
`FAYNOSYNC_URL` the app makes no requests to faynoSync and shows no update UI.

**In the app:**
- checks 30 s after start, then every 6 h. Being offline is not an error; it retries on the next check;
- downloads in the background, then the panel shows the version, the changelog and a
  **Restart and update** button. Nothing is installed without that click;
- a critical update also sends one notification per version;
- "update available" and "update installed" go to the event log;
- Settings in the dashboard: **Send anonymous usage statistics and error reports**, on by default.
  It sends a random installation ID (UUIDv4, generated once and kept in `device-id` in the app data directory) with the app version, platform, arch
  and channel, nothing the app measures. When off, checks still run without the ID; the Mac is
  then outside staged rollouts and only gets versions released to 100 %.

**How a check works.** One request: the Tauri updater asks `checkVersion?updater=tauri` on the edge
(`FAYNOSYNC_EDGE_URL`, if set), then the API, with the installation ID in `X-Device-ID`. faynoSync
answers 204 when there is nothing newer. Otherwise the app reads `rollout` and `critical` from the
response (faynoSync adds them to the Tauri format; older servers send no `critical`, which means
not critical), applies the staged rollout the same way as the faynoSync JS SDK, and downloads the
`.app.tar.gz`. Checks answered by the edge are not counted: there is no telemetry beacon. The bundle is installed only if its minisign signature matches the
public key in `tauri.conf.json` and the version it was signed for.

**With `FAYNOSYNC_TUF=true`** the bundle is downloaded as a TUF target instead, from the public
storage the update URL points at (`<storage>/tuf_metadata/<account>/<app>/`), and then checked
against the minisign signature as well. The first `1.root.json` is trusted on first use and stored
in the app data directory (`tuf/<account>/<app>/`); later roots must chain from it. A TUF
failure aborts the update: there is no fallback to a plain download.

Release builds accept only `https://` faynoSync URLs; debug builds also accept `http://` for a
local faynoSync.

**Private app in `strict` download mode.** Set `FAYNOSYNC_DOWNLOAD_TOKEN` to the channel's
download token (`fnd_…`, faynoSync → download tokens). It is compiled in and sent as
`X-Download-Token` on every check and on the bundle download, so anyone with the binary can
extract it. Do not set `FAYNOSYNC_EDGE_URL`: faynoSync does not serve private apps through the edge.

### Failure reports

With `FAYNOSYNC_REPORT_KEY` set as well (the app's `rpk_…` report key; faynoSync needs
`REPORTS_ENABLED=true` and a channel), the app sends
[failure reports](https://faynosync.com/docs/api/reports/reports-introduction) under the same
settings toggle. When the toggle is off, nothing is recorded and the queue is deleted.

| Event | When | Reason |
|---|---|---|
| `crash` | a Rust panic, including one inside a background task that the app survives | `panic.<module>.<line>` |
| `crash` | the previous run ended without a clean exit and without a panic, and the Mac has not rebooted since | `unclean_exit` |
| `startup_failure` | the database, the tray icon or a window could not be created; the ICMP socket failed and stayed unavailable for 5 minutes | `db_open_failed`, `tray_init_failed`, `window_create_failed`, `icmp_unavailable` |
| `update_failure` | the release is broken or was tampered with (signature, TUF metadata or target, missing artifact). Never connectivity | the update failure reason, e.g. `signature_verification_failed` |
| `install_failure` | installing failed, or the app runs from a mounted DMG or a translocated copy; the panel then asks to move the app to Applications instead of offering the update | `read_only_volume`, `app_translocated`, `access_denied`, `install_failed` |

There is no `rollback_failure`: the Tauri updater has no rollback.

Reports are written to `reports/queue/` in the app data directory first; the panic hook only writes
that file. The queue is sent at start, every 10 minutes and when the internet comes back. `202`, `4xx`
and `429` remove an entry, `5xx` keeps it with backoff, a network error keeps it unchanged. The
queue holds at most 50 entries for 7 days, and the same report is not sent twice within an hour.
A report's optional details (panic message, location, thread, backtrace, app and macOS version,
arch, uptime) are cleaned before sending: the home folder becomes `~`, and IP addresses, host
names, AS numbers and the ISP and IX names the app has looked up are replaced.

### Publishing

```sh
pnpm tauri signer generate -w ~/.tauri/netwidget.key   # once; keep the private key out of the repo
```

The public key goes to `plugins.updater.pubkey` in `src-tauri/tauri.conf.json`. In `.env` set
`TAURI_SIGNING_PRIVATE_KEY` (path or contents) and its password, the `FAYNOSYNC_*` variables, and
`FAYNOSYNC_TOKEN` for [faynosync-cli](https://github.com/ku9nov/faynoSync-cli). Then:

```sh
make publish-arm CHANGELOG_FILE=notes.md   # CHANGELOG_FILE is optional
```

This builds with updater artifacts, then uploads `<name>.app.tar.gz` and the `.dmg` with
`--updater tauri`, the bundle's signature, `--platform darwin` and `--arch aarch64` (Intel: `amd64`,
since faynoSync arch names are alphanumeric only). The version comes from `tauri.conf.json`, the
channel from `FAYNOSYNC_CHANNEL`. faynoSync stores the files as `<app>-<version>.<ext>`, so the
space in `Network Widget.app.tar.gz` never reaches a URL or a TUF target name.

With `FAYNOSYNC_TUF=true` the script then calls `POST /tuf/v1/artifacts/publish` and waits for the
signing task. faynoSync API tokens are upload-only, so this step needs a user JWT with edit rights
in `FAYNOSYNC_TOKEN`.

Builds without `TAURI_SIGNING_PRIVATE_KEY` produce no updater artifacts and cannot be published.
When `FAYNOSYNC_TOKEN` is set, `make build*` fails if the token is found in the built binary.

## Testing

```sh
cd src-tauri
cargo test                                   # detection, parsers, storage, update client
cargo test live_probe -- --ignored --nocapture   # 25 s against the real network
```

`scripts/simulate.sh` fakes failures by blocking or degrading outgoing ICMP only. It uses
pf + dummynet, so other traffic keeps working:

```sh
sudo ./scripts/simulate.sh upstream | provider | router | loss [0.1] | latency [150]
sudo ./scripts/simulate.sh reset
```

Debug builds also read these variables:
- `NETWIDGET_SHOW=main|panel[#anchor]` opens a window;
- `NETWIDGET_EVAL=<js>` runs JS in it after 45 s;
- `NETWIDGET_TEST_NOTIFY=1` sends a test notification;
- `NETWIDGET_TEST_PANIC=1` panics in a background task; `=main` panics on the main thread after 5 s;
- `NETWIDGET_TEST_REPORT=<event.type>` queues a test report of that type, with details that the sanitiser has to clean.

## Platforms

| Platform | Status |
|---|---|
| macOS | built and tested |
| Windows | compiles in principle, untested. Probes are not bound to an interface, so a VPN is measured, not bypassed |
| Linux | untested. Needs `traceroute` and unprivileged ICMP (`net.ipv4.ping_group_range`) |
