#! /bin/sh
# VXLAN client. Replaces the gost tun client: only SERVER_IP and SERVICE_ID
# are required, everything else is derived.
#
# SERVICE_ID N maps to:
#   outer VNI 100+N, inner 10.99.N.x/24 and fd99:10N::x/64,
#   default via 10.99.N.1 / fd99:10N::1, egress ppp{N-1} on the server.
#
# The client may sit behind NAT (Docker bridge, home router, CGNAT): the
# server rewrites the outer ports of its replies, so the only thing needed
# here is a *stable* outer source port plus periodic traffic that keeps the
# NAT mapping and the server's neighbour cache warm.
#
# Idempotent: a container restart keeps this netns, so the existing device,
# the /32 outer route and the nat table are replaced instead of duplicated.
set -eu

if [ -z "${SERVER_IP:-}" ]; then
  echo "SERVER_IP is not set"
  exit 1
fi
if [ -z "${SERVICE_ID:-}" ]; then
  echo "SERVICE_ID is not set"
  exit 1
fi

case "$SERVICE_ID" in
  1|2|3|4|5|6|7) ;;
  *)
    echo "SERVICE_ID must be 1..7 (got $SERVICE_ID)"
    exit 1
    ;;
esac

VNI_BASE="${VXLAN_VNI:-100}"
PORT="${VXLAN_PORT:-30720}"
MTU="${VXLAN_MTU:-1400}"

VNI=$((VNI_BASE + SERVICE_ID))
GATEWAY_IP="10.99.${SERVICE_ID}.1"
GATEWAY_IP6="fd99:10${SERVICE_ID}::1"
LOCAL_IP="10.99.${SERVICE_ID}.$(shuf -i 2-254 -n 1)"
LOCAL_IP6="fd99:10${SERVICE_ID}::$(shuf -i 2-254 -n 1)"

if ip link show vx0 >/dev/null 2>&1; then
  # Re-run: recover the outer path from the /32 route we installed.
  OUT_DEV="$(ip route show "$SERVER_IP/32" | awk '{for (i = 1; i <= NF; i++) if ($i == "dev") { print $(i + 1); exit }}')"
  OUT_GW="$(ip route show "$SERVER_IP/32" | awk '{for (i = 1; i <= NF; i++) if ($i == "via") { print $(i + 1); exit }}')"
else
  OUT_DEV="$(ip route show default | awk '$0 !~ /vx0/ {for (i = 1; i <= NF; i++) if ($i == "dev") { print $(i + 1); exit }}')"
  OUT_GW="$(ip route show default | awk '$0 !~ /vx0/ {for (i = 1; i <= NF; i++) if ($i == "via") { print $(i + 1); exit }}')"
fi
if [ -z "$OUT_DEV" ]; then
  echo "no outer route towards $SERVER_IP"
  exit 1
fi

OUTER_IP="$(ip -4 -o addr show dev "$OUT_DEV" scope global | awk '{print $4}' | cut -d/ -f1 | head -n 1)"
if [ -z "$OUTER_IP" ]; then
  echo "no IPv4 address on $OUT_DEV"
  exit 1
fi

# Tailscale marks its own packets with SO_MARK 0x80000 and installs no policy
# rule of its own inside a container netns. Marked packets must keep using the
# tunnel for the internet (that is the whole point of ppproxy), but reach
# on-link LAN peers directly instead of going out a PPPoE line and back.
#
# table 200 therefore mirrors the LAN routes plus the vx0 default:
#   LAN prefix  -> eth0   (direct, full LAN speed)
#   everything  -> vx0    (PPPoE)
# It also keeps tailscaled out of its own tailscale0 when an exit node takes
# over the main default route.
TS_MARK="${TAILSCALE_FWMARK:-0x80000}"
TS_TABLE="${TAILSCALE_TABLE:-200}"

if ! ip link show vx0 >/dev/null 2>&1; then
  ip link add vx0 type vxlan id "$VNI" local "$OUTER_IP" remote "$SERVER_IP" \
    dev "$OUT_DEV" dstport "$PORT"
  ip addr add "$LOCAL_IP/24" dev vx0
  ip -6 addr add "$LOCAL_IP6/64" dev vx0 nodad
else
  LOCAL_IP="$(ip -4 -o addr show dev vx0 | awk '{print $4}' | cut -d/ -f1 | head -n 1)"
  LOCAL_IP6="$(ip -6 -o addr show dev vx0 scope global | awk '{print $4}' | cut -d/ -f1 | head -n 1)"
fi

ip link set vx0 mtu "$MTU" up

# VXLAN leaves the inner TCP/UDP checksum to the NIC. On a path that cannot
# finish it (veth -> bridge -> physical NIC) every TCP connection and UDP
# flow dies without a reply, while ICMP keeps working because its checksum is
# always computed in software. Compute the inner checksum in software here.
ethtool -K vx0 tx-checksum-ip-generic off >/dev/null 2>&1 ||
  ethtool -K vx0 tx off >/dev/null 2>&1 ||
  echo "WARNING: could not disable the vxlan tx checksum offload"

# Tailscale warns about this on exit nodes and subnet routers: without UDP GRO
# forwarding every forwarded datagram goes through the stack on its own, and a
# single core becomes the ceiling. See
# https://tailscale.com/s/ethtool-config-udp-gro
ethtool -K vx0 rx-udp-gro-forwarding on rx-gro-list off >/dev/null 2>&1 ||
  echo "WARNING: could not enable UDP GRO forwarding on vx0"

# The tunnel drops private destinations, so a LAN resolver is unreachable from
# inside the client. Point the container at public resolvers instead; set
# CLIENT_DNS to an empty value to keep whatever Docker configured.
CLIENT_DNS="${CLIENT_DNS-1.1.1.1,8.8.8.8}"
if [ -n "$CLIENT_DNS" ]; then
  {
    echo "# written by ppproxy client: LAN resolvers are not reachable through the tunnel"
    for server in $(printf '%s' "$CLIENT_DNS" | tr ',' ' '); do
      echo "nameserver $server"
    done
    echo "options ndots:1"
  } > /etc/resolv.conf
fi

echo "========== Client Config =========="
echo "Server IP      : $SERVER_IP"
echo "Service ID     : $SERVICE_ID"
echo "VNI            : $VNI"
echo "Outer iface    : $OUT_DEV ($OUT_GW)"
echo "Outer IP       : $OUTER_IP"
echo "Local IP       : $LOCAL_IP"
echo "Local IPv6     : $LOCAL_IP6"
echo "Gateway        : $GATEWAY_IP / $GATEWAY_IP6"
echo "MTU            : $MTU"
echo "==================================="

# The kernel picks a random outer source port per flow, so a NAT would answer
# on a port the vxlan socket never reads. Pin it to the vxlan port with tc:
# one mapping for every inner flow, and the server's reply lands on the socket.
#
# This has to be tc and not nft: source-nat makes conntrack rewrite the
# destination port of the replies back to the original random port.
if ! tc qdisc show dev "$OUT_DEV" | grep -q clsact; then
  tc qdisc add dev "$OUT_DEV" clsact
fi
tc filter del dev "$OUT_DEV" egress 2>/dev/null || true
if ! tc filter add dev "$OUT_DEV" egress protocol ip prio 1 u32 \
  match ip protocol 17 0xff match ip dport "$PORT" 0xffff \
  action pedit ex munge udp sport set "$PORT"; then
  echo "WARNING: could not pin the outer source port; clients behind NAT will fail"
fi

# A server restart changes its neighbour entry; drop the stale one.
ip neigh flush to "$SERVER_IP" 2>/dev/null || true

# Keep the encapsulated traffic itself off the tunnel.
if [ -n "$OUT_GW" ]; then
  ip route replace "$SERVER_IP/32" via "$OUT_GW" dev "$OUT_DEV"
else
  ip route replace "$SERVER_IP/32" dev "$OUT_DEV"
fi

ip route replace default via "$GATEWAY_IP" dev vx0
ip -6 route replace default via "$GATEWAY_IP6" dev vx0

# Build the tailscale bypass table from what is really on the wire now.
ip route flush table "$TS_TABLE" 2>/dev/null || true
ip -6 route flush table "$TS_TABLE" 2>/dev/null || true

# Copy the on-link prefixes of the outer interface (the LAN subnets).
for prefix in $(ip -4 route show dev "$OUT_DEV" scope link | awk '{print $1}'); do
  ip route replace "$prefix" dev "$OUT_DEV" table "$TS_TABLE"
done
# Networks that sit behind the outer gateway. A container on a Docker bridge
# only has the bridge prefix on-link; the real LAN is one hop further. Without
# these routes a tailscaled packet to a LAN peer goes out the tunnel, where the
# server drops it as a private destination, and Tailscale falls back to DERP.
LAN_CIDRS="${LAN_CIDRS-10.0.0.0/8,172.16.0.0/12,192.168.0.0/16}"
LAN_CIDRS6="${LAN_CIDRS6-}"
OUT_GW6="$(ip -6 route show default dev "$OUT_DEV" 2>/dev/null |
  awk '{for (i = 1; i <= NF; i++) if ($i == "via") print $(i + 1)}' | head -n 1)"

for prefix in $(printf '%s' "$LAN_CIDRS" | tr ',' ' '); do
  if [ -n "$OUT_GW" ]; then
    ip route replace "$prefix" via "$OUT_GW" dev "$OUT_DEV" table "$TS_TABLE"
  else
    ip route replace "$prefix" dev "$OUT_DEV" table "$TS_TABLE"
  fi
done
for prefix in $(printf '%s' "$LAN_CIDRS6" | tr ',' ' '); do
  if [ -n "$OUT_GW6" ]; then
    ip -6 route replace "$prefix" via "$OUT_GW6" dev "$OUT_DEV" table "$TS_TABLE"
  else
    ip -6 route replace "$prefix" dev "$OUT_DEV" table "$TS_TABLE"
  fi
done
if [ -n "$OUT_GW" ]; then
  ip route replace "$SERVER_IP/32" via "$OUT_GW" dev "$OUT_DEV" table "$TS_TABLE"
else
  ip route replace "$SERVER_IP/32" dev "$OUT_DEV" table "$TS_TABLE"
fi
ip route replace default via "$GATEWAY_IP" dev vx0 table "$TS_TABLE"

for prefix in $(ip -6 route show dev "$OUT_DEV" | awk '{print $1}'); do
  ip -6 route replace "$prefix" dev "$OUT_DEV" table "$TS_TABLE"
done
ip -6 route replace default via "$GATEWAY_IP6" dev vx0 table "$TS_TABLE"

ip rule del fwmark "$TS_MARK" 2>/dev/null || true
ip rule add fwmark "$TS_MARK" lookup "$TS_TABLE" pref 80
ip -6 rule del fwmark "$TS_MARK" 2>/dev/null || true
ip -6 rule add fwmark "$TS_MARK" lookup "$TS_TABLE" pref 80

# Refresh the NAT mapping and the server's inner neighbour entry. The first
# minute is fast so a server restart (empty eBPF map) heals quickly.
keepalive() {
  ping -c1 -W1 "$GATEWAY_IP" >/dev/null 2>&1 || true
  ping6 -c1 -W1 "$GATEWAY_IP6" >/dev/null 2>&1 || true
}

(
  i=0
  while :; do
    keepalive
    i=$((i + 1))
    if [ "$i" -lt 12 ]; then
      sleep 5
    else
      sleep 15
    fi
  done
) &

exec sleep infinity
