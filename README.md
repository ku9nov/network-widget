# Network Widget

A menu bar network monitor (Tauri 2, Rust + TypeScript). It watches the path from this computer
to the internet every second and tells you **where** a problem is: your Wi-Fi/router, your
provider, or the networks beyond it.

## What it shows

- **Menu bar:** a status dot (green / yellow / red, grey while starting) and the current ping to 1.1.1.1.
- **Panel** (left click): status, latency/loss/jitter per target with sparklines, line traffic, the
  route to 1.1.1.1 / 8.8.8.8.
- **Dashboard:**
  - latency, loss and traffic charts (live 30 min, 24 h, 7 days);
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
```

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

## Testing

```sh
cd src-tauri
cargo test                                   # detection, parsers, storage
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
- `NETWIDGET_TEST_NOTIFY=1` sends a test notification.

## Platforms

| Platform | Status |
|---|---|
| macOS | built and tested |
| Windows | compiles in principle, untested. Probes are not bound to an interface, so a VPN is measured, not bypassed |
| Linux | untested. Needs `traceroute` and unprivileged ICMP (`net.ipv4.ping_group_range`) |
