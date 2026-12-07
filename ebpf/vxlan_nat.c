/*
 * Server-side VXLAN fix for clients behind NAT.
 *
 * The kernel picks the outer UDP *destination* port from the vxlan device
 * (`dstport`) and the *source* port from a random hash.  Behind a NAT that is
 * fatal: the client host only forwards `server:<port> -> host:ext_port` back to
 * the client, so a reply leaving with a random source port and the fixed
 * destination port is dropped twice over.
 *
 * Two tc programs close that gap without touching the payload:
 *
 *   learn   (tc ingress, outer eth0)
 *     remembers `inner source MAC -> outer source IP:port`, and
 *     `outer source IP -> outer source port` for broadcast/multicast.
 *
 *   rewrite (tc egress, outer eth0)
 *     sets the destination port back to the port the client used, and the
 *     source port back to the vxlan port the client expects.
 *
 * Only outer IPv4 is handled; the server uplink is a single IPv4 address.
 *
 * Maps are BTF-defined, so the loader (aya) creates them from the .BTF
 * section.  No libbpf headers are required to build this file.
 */

typedef unsigned char __u8;
typedef unsigned short __u16;
typedef unsigned int __u32;
typedef unsigned long long __u64;

#define SEC(name) __attribute__((section(name), used))
#define __uint(name, val) int (*name)[val]
#define __type(name, val) typeof(val) *name
#define __always_inline inline __attribute__((always_inline))

#define bswap16(x) __builtin_bswap16(x)

#define TC_ACT_OK 0

#define BPF_MAP_TYPE_ARRAY 2
#define BPF_MAP_TYPE_LRU_HASH 9
#define BPF_ANY 0

#define BPF_FUNC_map_lookup_elem 1
#define BPF_FUNC_map_update_elem 2

static void *(*bpf_map_lookup_elem)(void *map, const void *key) =
    (void *)BPF_FUNC_map_lookup_elem;
static long (*bpf_map_update_elem)(void *map, const void *key,
                                   const void *value, __u64 flags) =
    (void *)BPF_FUNC_map_update_elem;

#define ETH_P_IP 0x0800
#define IPPROTO_UDP 17
#define VXLAN_PORT_DEFAULT 30720

/* Minimal layout; only data/data_end are used, but the offsets have to match
 * the kernel's struct __sk_buff or the verifier rejects the context access. */
struct __sk_buff {
    __u32 len;
    __u32 pkt_type;
    __u32 mark;
    __u32 queue_mapping;
    __u32 protocol;
    __u32 vlan_present;
    __u32 vlan_tci;
    __u32 vlan_proto;
    __u32 priority;
    __u32 ingress_ifindex;
    __u32 ifindex;
    __u32 tc_index;
    __u32 cb[5];
    __u32 hash;
    __u32 tc_classid;
    __u32 data;     /* offset 76 */
    __u32 data_end; /* offset 80 */
};

struct ethhdr {
    __u8 h_dest[6];
    __u8 h_source[6];
    __u16 h_proto;
} __attribute__((packed));

struct mac_key {
    __u8 mac[6];
    __u16 pad;
};

struct endpoint {
    __u32 ip;   /* outer source address, network order */
    __u16 port; /* outer source port, host order */
    __u16 pad;
};

/* Outer UDP port the vxlan devices listen on; written by the loader. */
struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, __u32);
} vx_cfg SEC(".maps");

/* inner source MAC -> outer IP:port of that client */
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, struct mac_key);
    __type(value, struct endpoint);
} mac_to_nat SEC(".maps");

/* outer source IP -> outer source port, used for broadcast/multicast */
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, __u32);
    __type(value, __u16);
} ip_to_port SEC(".maps");

static __always_inline __u16 vxlan_port(void)
{
    __u32 zero = 0;
    __u32 *cfg = bpf_map_lookup_elem(&vx_cfg, &zero);
    if (!cfg)
        return VXLAN_PORT_DEFAULT;
    return (__u16)(*cfg & 0xffff);
}

/*
 * Peel outer ethernet/IPv4/UDP and fill in *sport plus the inner Ethernet
 * frame.  Returns 0 for anything that is not an outer VXLAN datagram.
 *
 * The outer destination port is the one the device listens on; the source
 * port is random and is fixed up on egress.
 */
static __always_inline int parse_vxlan(struct __sk_buff *skb, __u16 *sport,
                                       __u32 *saddr, __u32 *daddr, __u8 **udp_out,
                                       __u8 **inner)
{
    void *data = (void *)(long)skb->data;
    void *data_end = (void *)(long)skb->data_end;

    struct ethhdr *eth = data;
    if ((void *)(eth + 1) > data_end)
        return 0;
    if (eth->h_proto != bswap16(ETH_P_IP))
        return 0;

    __u8 *ip = (__u8 *)(eth + 1);
    if (ip + 20 > (__u8 *)data_end)
        return 0;
    if ((ip[0] >> 4) != 4)
        return 0;

    __u32 ihl = (__u32)(ip[0] & 0x0f) << 2;
    if (ihl < 20 || ihl > 60)
        return 0;
    if (ip[9] != IPPROTO_UDP)
        return 0;

    __u8 *udp = ip + ihl;
    if (udp + 8 > (__u8 *)data_end)
        return 0;
    if (bswap16(*(__u16 *)(udp + 2)) != vxlan_port())
        return 0;

    __u8 *vx = udp + 8;
    if (vx + 8 > (__u8 *)data_end)
        return 0;
    if ((vx[0] & 0x08) == 0) /* VXLAN flag I: VNI valid */
        return 0;

    __u8 *frame = vx + 8;
    if (frame + 14 > (__u8 *)data_end)
        return 0;

    *sport = bswap16(*(__u16 *)udp);
    __builtin_memcpy(saddr, ip + 12, 4);
    __builtin_memcpy(daddr, ip + 16, 4);
    *udp_out = udp;
    *inner = frame;
    return 1;
}

SEC("classifier")
int learn(struct __sk_buff *skb)
{
    __u16 sport = 0;
    __u32 saddr = 0;
    __u32 daddr = 0;
    __u8 *udp = 0;
    __u8 *inner = 0;
    if (!parse_vxlan(skb, &sport, &saddr, &daddr, &udp, &inner))
        return TC_ACT_OK;
    (void)daddr;
    (void)udp;

    struct endpoint ep = {};
    ep.ip = saddr; /* outer source address */
    ep.port = sport;

    struct mac_key key = {};
    __builtin_memcpy(key.mac, inner + 6, 6); /* inner source MAC */
    bpf_map_update_elem(&mac_to_nat, &key, &ep, BPF_ANY);
    bpf_map_update_elem(&ip_to_port, &ep.ip, &ep.port, BPF_ANY);

    return TC_ACT_OK;
}

SEC("classifier")
int rewrite(struct __sk_buff *skb)
{
    __u16 sport = 0;
    __u32 saddr = 0;
    __u32 daddr = 0;
    __u8 *udp = 0;
    __u8 *inner = 0;
    if (!parse_vxlan(skb, &sport, &saddr, &daddr, &udp, &inner))
        return TC_ACT_OK;
    (void)saddr;

    __u16 target = 0;
    if (inner[0] & 0x01) {
        /* Broadcast or multicast: the kernel replicates per learned remote,
         * so the outer destination address identifies the client. */
        __u16 *port = bpf_map_lookup_elem(&ip_to_port, &daddr);
        if (port)
            target = *port;
    } else {
        struct mac_key key = {};
        __builtin_memcpy(key.mac, inner, 6); /* inner destination MAC */
        struct endpoint *ep = bpf_map_lookup_elem(&mac_to_nat, &key);
        if (ep)
            target = ep->port;
    }

    if (!target)
        return TC_ACT_OK;

    /* The client host's conntrack only accepts replies from the vxlan port. */
    *(__u16 *)(udp + 2) = bswap16(target);
    *(__u16 *)udp = bswap16(vxlan_port());
    /* Leave the checksum alone: the outer skb is CHECKSUM_PARTIAL and the
     * stack folds the payload (including these ports) in at transmit. */

    return TC_ACT_OK;
}

char _license[] SEC("license") = "GPL";
