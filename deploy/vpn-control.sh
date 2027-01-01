#!/usr/bin/env bash
#
# Connect this control plane to a worker over WireGuard, so the worker can join
# without either side exposing turaes to the internet. The worker side is
# deploy/ansible/playbooks/vpn-worker.yml. Safe to run again.
#
#   sudo bash deploy/vpn-control.sh --endpoint <worker public ip>:51820 \
#     --peer-key <worker public key> [--peer-address 10.77.0.3]
#     [--key-file F] [--join-token-file F]
#
#   --peer-address     the worker's tunnel address, one per worker
#                      (default 10.77.0.2)
#   --key-file         use this WireGuard private key instead of making one
#   --join-token-file  use this join token instead of the current or a new one
#
# Needs nginx: it exposes only artifact downloads to the worker.

set -euo pipefail

ENDPOINT="" PEER_KEY="" KEY_FILE="" TOKEN_FILE=""
ENV_FILE=/etc/turaes/turaes.env
IFACE=wg-turaes
ADDR=10.77.0.1
PEER=10.77.0.2
PEERS=/etc/wireguard/turaes-peers
fail() { echo "error: $1" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --endpoint) ENDPOINT="${2:-}"; shift 2 ;;
    --peer-key) PEER_KEY="${2:-}"; shift 2 ;;
    --peer-address) PEER="${2:-}"; shift 2 ;;
    --key-file) KEY_FILE="${2:-}"; shift 2 ;;
    --join-token-file) TOKEN_FILE="${2:-}"; shift 2 ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) fail "unknown argument: $1" ;;
  esac
done
[[ $EUID -eq 0 ]] || fail "run with sudo"
[[ $ENDPOINT == *:* && ${#PEER_KEY} -eq 44 ]] || fail "--endpoint and --peer-key are required"
[[ $PEER =~ ^10\.77\.0\.([2-9]|[1-9][0-9]|1[0-9][0-9]|2[0-4][0-9]|25[0-4])$ ]] || fail "--peer-address must be 10.77.0.2 to 10.77.0.254"
[[ -f $ENV_FILE ]] || fail "$ENV_FILE is missing"
command -v nginx >/dev/null || fail "nginx is required"

command -v wg >/dev/null || { apt-get update -qq; DEBIAN_FRONTEND=noninteractive apt-get install -y -qq wireguard-tools; }
umask 077
if [[ ! -s /etc/wireguard/turaes.key ]]; then
  if [[ -n $KEY_FILE ]]; then cat "$KEY_FILE"; else wg genkey; fi > /etc/wireguard/turaes.key
fi
if [[ ! -d $PEERS ]]; then
  mkdir "$PEERS"
  # Earlier versions kept their only worker in the main file.
  if grep -qs '^\[Peer\]' "/etc/wireguard/$IFACE.conf"; then
    old="$(sed -n 's/^AllowedIPs = \(.*\)\/32$/\1/p' "/etc/wireguard/$IFACE.conf")"
    sed -n '/^\[Peer\]/,$p' "/etc/wireguard/$IFACE.conf" > "$PEERS/${old:?cannot read the existing worker}"
  fi
fi
old_key="$(sed -n 's/^PublicKey = //p' "$PEERS/$PEER" 2>/dev/null || true)"
cat > "$PEERS/$PEER" <<CONF
[Peer]
PublicKey = $PEER_KEY
Endpoint = $ENDPOINT
AllowedIPs = $PEER/32
# Keeps the home router's mapping open, so the worker can always reach back.
PersistentKeepalive = 25
CONF
{
  printf '%s\n' '[Interface]' "Address = $ADDR/24" 'PostUp = wg set %i private-key /etc/wireguard/turaes.key'
  for peer in "$PEERS"/*; do echo; cat "$peer"; done
} > "/etc/wireguard/$IFACE.conf"
umask 022
systemctl enable "wg-quick@$IFACE"
if ip link show "$IFACE" >/dev/null 2>&1; then
  # Change only this peer, so the other workers stay connected.
  if [[ -n $old_key && $old_key != "$PEER_KEY" ]]; then wg set "$IFACE" peer "$old_key" remove; fi
  wg set "$IFACE" peer "$PEER_KEY" endpoint "$ENDPOINT" allowed-ips "$PEER/32" persistent-keepalive 25
else
  systemctl restart "wg-quick@$IFACE"
fi
echo "this side's public key: $(wg pubkey < /etc/wireguard/turaes.key)"
for _ in $(seq 20); do
  ping -c 1 -W 1 "$PEER" >/dev/null 2>&1 && up=1 && break
done
[[ ${up:-} == 1 ]] || fail "no answer through the tunnel: is UDP ${ENDPOINT##*:} open on the worker's cloud firewall, and does the worker have this side's key?"
echo "tunnel is up"

# The bind address must not depend on the tunnel being up, or nginx could fail
# to start and take the dashboard with it; access is limited instead.
allowed="$(for peer in "$PEERS"/*; do printf '    allow %s;\n' "${peer##*/}"; done)"
cat > /etc/nginx/conf.d/turaes-artifacts.conf <<CONF
server {
    listen 8788;
$allowed
    deny all;
    location /agent/artifacts/ {
        proxy_pass http://127.0.0.1:8787;
        proxy_buffering off;
        proxy_read_timeout 1800s;
    }
    location / { return 404; }
}
CONF
nginx -t
systemctl reload nginx
if command -v ufw >/dev/null && ufw status | grep -q '^Status: active'; then
  ufw allow in on "$IFACE" from "$PEER" to any port 9443,8788 proto tcp comment 'turaes worker'
fi

mkdir -p /etc/systemd/system/turaes.service.d
cat > /etc/systemd/system/turaes.service.d/vpn.conf <<CONF
[Unit]
After=wg-quick@$IFACE.service
Wants=wg-quick@$IFACE.service
CONF

token="$(sed -n 's/^TURAES_AGENT_JOIN_TOKEN=//p' "$ENV_FILE" | tail -1)"
if [[ -n $TOKEN_FILE ]]; then token="$(cat "$TOKEN_FILE")"; fi
if [[ -z $token ]]; then token="$(openssl rand -hex 32)"; fi
wanted="TURAES_GRPC_ENABLED=true
TURAES_GRPC_HOST=$ADDR
TURAES_GRPC_PORT=9443
TURAES_AGENT_JOIN_TOKEN=$token"
if [[ "$(grep -E '^TURAES_(GRPC_ENABLED|GRPC_HOST|GRPC_PORT|AGENT_JOIN_TOKEN)=' "$ENV_FILE" || true)" == "$wanted" ]]; then
  echo "ready: the worker joins within a few seconds"
  exit 0
fi
cp -p "$ENV_FILE" "$ENV_FILE.before-vpn"
sed -i -E '/^TURAES_(GRPC_ENABLED|GRPC_HOST|GRPC_PORT|AGENT_JOIN_TOKEN)=/d' "$ENV_FILE"
echo "$wanted" >> "$ENV_FILE"
systemctl daemon-reload
systemctl restart turaes
for _ in $(seq 30); do
  curl -sf http://127.0.0.1:8787/health >/dev/null && ss -tln | grep -q "$ADDR:9443" && ok=1 && break
  sleep 1
done
[[ ${ok:-} == 1 ]] || fail "turaes did not come back: journalctl -u turaes -e (previous settings: $ENV_FILE.before-vpn)"
echo "ready: the worker joins within a few seconds"
