#!/bin/sh
# Fakes network failures for netwidget by blocking or degrading outgoing ICMP only,
# so browser/ssh traffic keeps working. macOS pf + dummynet; run with sudo.
set -eu

ANCHOR=com.apple/netwidget-sim # stock /etc/pf.conf evaluates com.apple/* anchors
TOKEN_FILE=/tmp/netwidget-sim.token
IF=${IF:-en0}
ISP=${ISP:-185.59.156.1}
NET="1.1.1.1 8.8.8.8"
GW=$(route -n get -ifscope "$IF" default 2>/dev/null | awk '/gateway:/{print $2}')

usage() {
  cat <<EOF
usage: sudo $0 <scenario>
  upstream        1.1.1.1 and 8.8.8.8 stop answering     -> "provider is up, its upstream is down"
  provider        ...and the provider edge ($ISP)         -> "provider is not responding"
  router          ...and the router ($GW)                 -> "router is not responding"
  loss [0.1]      drop a share of pings from the provider -> "Packet loss N%, starts at the provider"
  latency [150]   add ms to pings to 1.1.1.1/8.8.8.8      -> "High latency" (app must run >2 min first)
  reset           remove everything
  status          show active rules
EOF
  exit 1
}

load() {
  [ -s "$TOKEN_FILE" ] || pfctl -E 2>&1 | awk '/Token/{print $NF}' >"$TOKEN_FILE"
  printf '%s\n' "$1" | pfctl -q -a "$ANCHOR" -f -
  pfctl -q -a "$ANCHOR" -s rules
}

block() { load "block drop out quick on $IF proto icmp from any to { $* }"; }

[ "$(id -u)" -eq 0 ] || { echo "run with sudo" >&2; exit 1; }

case "${1:-}" in
  upstream) block $NET ;;
  provider) block $NET $ISP ;;
  router) block $NET $ISP "$GW" ;;
  loss)
    dnctl pipe 1 config plr "${2:-0.1}"
    load "dummynet out quick on $IF proto icmp from any to { $NET $ISP } pipe 1"
    ;;
  latency)
    dnctl pipe 1 config delay "${2:-150}"
    load "dummynet out quick on $IF proto icmp from any to { $NET } pipe 1"
    ;;
  reset)
    pfctl -q -a "$ANCHOR" -F all 2>/dev/null || true
    dnctl -q flush 2>/dev/null || true
    if [ -s "$TOKEN_FILE" ]; then pfctl -q -X "$(cat "$TOKEN_FILE")" || true; fi
    rm -f "$TOKEN_FILE"
    echo "reset"
    ;;
  status)
    pfctl -q -a "$ANCHOR" -s rules
    dnctl list 2>/dev/null || true
    ;;
  *) usage ;;
esac
