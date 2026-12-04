#!/usr/bin/env bash
# End-to-end acceptance checks. Run as root on the host:
#   tests/integration.sh [cells.yaml] [cell-name]
# Expects the nginx-node image to be imported. Uses a host-side ipvlan shim to reach the cell.
set -uo pipefail
cd "$(dirname "$0")/../bench" || exit 2
CFG=${1:-cells.yaml}
C=${2:-web1}
PASS=0 FAIL=0
ok()   { echo "PASS  $*"; PASS=$((PASS + 1)); }
bad()  { echo "FAIL  $*"; FAIL=$((FAIL + 1)); }
check() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else bad "$d"; fi; }
fails() { local d=$1; shift; if "$@" >/dev/null 2>&1; then bad "$d"; else ok "$d"; fi; }

[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 2; }
PARENT=$(awk '/parent:/{print $2; exit}' "$CFG")
V4=$(awk -F'[ ,/]+' '/ipv4:/{for(i=1;i<=NF;i++) if($i=="address:") {print $(i+1); exit}}' "$CFG")
V6=$(awk -F'"' '/ipv6:/{split($2,a,"/"); print a[1]; exit}' "$CFG")

# Host-side shim addresses (must be free on the LAN). Override with SHIM_V4 / SHIM_V6.
SHIM_V4=${SHIM_V4:-${V4%.*}.211}
SHIM_V6=${SHIM_V6:-${V6%::*}::fffe}
shim_up() {
  ip link add cellshim link "$PARENT" type ipvlan mode l2 2>/dev/null || true
  [ -n "$V4" ] && ip addr replace "$SHIM_V4/32" dev cellshim
  [ -n "$V6" ] && ip addr replace "$SHIM_V6/128" dev cellshim nodad
  ip link set cellshim up
  [ -n "$V4" ] && ip route replace "$V4/32" dev cellshim
  [ -n "$V6" ] && ip -6 route replace "$V6/128" dev cellshim
  return 0
}
shim_down() { ip link del cellshim 2>/dev/null || true; }

cell down "$C" >/dev/null 2>&1 || true
IMG=$(ls -d /var/lib/cell/images/nginx-node@* 2>/dev/null | head -1)
[ -n "$IMG" ] || { echo "nginx-node image not imported" >&2; exit 2; }

echo "== 1. image content"
fails "image has no host secrets (ssh, sudoers, sssd, security)" test -e "$IMG/rootfs/etc/ssh" -o -e "$IMG/rootfs/etc/sudoers" -o -e "$IMG/rootfs/etc/sssd" -o -e "$IMG/rootfs/etc/security"
fails "image shadow has no password hash" grep -q '\$[0-9a-z]*\$' "$IMG/rootfs/etc/shadow"
check "image contains nginx" test -x "$IMG/rootfs/usr/sbin/nginx"
fails "image does not contain host glibc" test -e "$IMG/rootfs/usr/lib64/libc.so.6"

echo "== 2. major version check"
T=$(mktemp -d)
jq '.base.major=8 | .base.version_id="8.10" | .layer.file="none"' "$IMG/manifest.json" > "$T/manifest.json"
: > "$T/none"; jq --arg s "$(sha256sum "$T/none" | cut -d' ' -f1)" '.layer.sha256=$s' "$T/manifest.json" > "$T/m" && mv "$T/m" "$T/manifest.json"
fails "import rejects a major-8 image" cell image import "$T"
rm -rf "$T"

echo "== 3. up + HTTP over IPv4/IPv6"
check "cell up $C" cell up -f "$CFG" "$C"
sleep 1
shim_up
check "GET /index.html over IPv4 = 200" curl -sf -m3 "http://$V4/index.html"
check "GET /node over IPv4 = 200" curl -sf -m3 "http://$V4/node"
if [ -n "$V6" ]; then
  check "GET /node over IPv6 = 200" curl -sf -m3 "http://[$V6]/node"
fi

echo "== 4. firewall"
cell exec "$C" -- sh -c 'nohup python3 -m http.server 8080 >/dev/null 2>&1 &' >/dev/null 2>&1; sleep 1
fails "port 8080 (not in allow) unreachable" curl -sf -m2 "http://$V4:8080/"
check "port 8080 reachable from inside" cell exec "$C" -- curl -sf -m2 http://127.0.0.1:8080/

echo "== 5. outbound"
check "outbound IPv4 HTTPS" cell exec "$C" -- curl -4 -sf -m8 -o /dev/null https://example.com
if cell exec "$C" -- ip -6 route show default | grep -q via; then
  check "outbound IPv6 HTTPS" cell exec "$C" -- curl -6 -sf -m8 -o /dev/null https://example.com
else
  echo "SKIP  outbound IPv6 (no IPv6 gateway configured)"
fi

echo "== 6. in-cell root is confined"
check "id = uid 0" sh -c "cell exec $C -- id -u | grep -qx 0"
fails "denied: ip link add" cell exec "$C" -- ip link add x type dummy
fails "denied: nft flush ruleset" cell exec "$C" -- nft flush ruleset
fails "denied: mount tmpfs" cell exec "$C" -- mount -t tmpfs x /tmp
fails "denied: sethostname" cell exec "$C" -- hostname other
fails "denied: write /usr" cell exec "$C" -- touch /usr/x
fails "/sys is absent" cell exec "$C" -- test -e /sys
fails "/etc/shadow has no hash" sh -c "cell exec $C -- cat /etc/shadow | grep -q '\\\$[0-9a-z]*\\\$'"

echo "== 7. host view of cell processes"
PID=$(jq .pid "/var/lib/cell/cells/$C/state.json")
NGX_UID=$(awk -F: '$1=="nginx"{print $3}' "$IMG/rootfs/etc/passwd")
check "init runs as host uid 1000000" sh -c "ps -o uid= -p $PID | grep -qx ' *1000000'"
check "nginx workers run as host uid $((1000000 + NGX_UID))" sh -c "ps -eo uid,cmd | grep 'nginx: worker' | grep -v grep | grep -q '^ *$((1000000 + NGX_UID)) '"

echo "== 8. restart"
M=$(pgrep -P "$PID" -f "nginx: master")
t0=$(date +%s%N); kill -9 "$M"; N=""
for _ in $(seq 100); do N=$(pgrep -P "$PID" -f "nginx: master"); [ -n "$N" ] && [ "$N" != "$M" ] && break; N=""; sleep 0.01; done
ms=$(( ($(date +%s%N) - t0) / 1000000 ))
if [ -n "$N" ] && [ "$ms" -lt 1000 ]; then ok "nginx restarted in ${ms}ms"; else bad "nginx not restarted within 1s"; fi

echo "== 9. down leaves nothing"
check "cell down $C" cell down "$C"
fails "no mounts left under /run/cell/$C" grep -q "/run/cell/$C" /proc/self/mountinfo
fails "no cgroup left" test -e "/sys/fs/cgroup/cell/$C"
fails "no state left" test -e "/var/lib/cell/cells/$C/state.json"
shim_down

echo "== $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
