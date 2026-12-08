# VXLAN 資料面（取代 gost tun），支援 NAT 後的用戶端

## 對應表

| 用戶端 | server 裝置 | VNI | 內層 IPv4 | 內層 IPv6 | table | 出口 |
|---|---|---|---|---|---|---|
| `SERVICE_ID=1` | `vx1` | 101 | `10.99.1.0/24` | `fd99:101::/64` | 101 | `ppp0` |
| `SERVICE_ID=2` | `vx2` | 102 | `10.99.2.0/24` | `fd99:102::/64` | 102 | `ppp1` |
| … | … | … | … | … | … | … |
| `SERVICE_ID=7` | `vx7` | 107 | `10.99.7.0/24` | `fd99:107::/64` | 107 | `ppp6` |

- server 只看「封包從哪個 `vxN` 進來」：`ip rule iif vxN table 10N`，不需要知道用戶端是誰。
- 用戶端只需要 `SERVER_IP` 與 `SERVICE_ID`；內層主機位址每次啟動隨機。
- `vxN` 的 MAC 固定為 `02:00:00:00:00:0N`，server 容器重建後用戶端不必重新解析 gateway。
- 同一個 `SERVICE_ID` 可以同時掛多個用戶端：內層 MAC 不同，各自獨立。

## FDB 與 flood entry

`vxN` 沒有加入 multicast group，所以 kernel 遇到廣播/多播/未知單播時，只會複製給
FDB 裡 MAC 為 `00:00:00:00:00:00` 的 remote（flood entry）。kernel 會從 ingress 學
`內層 MAC -> 外層端點`，但**不會**把它加進 flood 清單，這一小段必須由 daemon 補。

daemon 啟動時先 dump 一次 `bridge fdb show` 補齊，然後訂閱
`bridge monitor fdb`，之後任何 FDB 變動只對該裝置做一次 dump + diff：

| 事件 | 動作 |
|---|---|
| 新的 remote 被學到 | 立刻 append `00:00:00:00:00:00 dst <remote>` |
| remote 的最後一筆 MAC 消失 | 刪掉該 flood entry |
| monitor 行程結束 | warn 一行，1 秒後重新 dump 種回並重新訂閱 |
| 出現無法解析的輸出 | 視為 netlink 緩衝區溢出，全部重新 dump |

平常完全沒有輪詢，閒置時成本是零。`VXLAN_AGEING`（預設 86400）決定「學到的
unicast entry 多久過期」，flood entry 的移除也就跟著那個時間走。


## 封包長什麼樣

```text
outer Ethernet / IPv4         src = 用戶端 NAT 後位址, dst = SERVER_IP
UDP                            sport = 30720（被固定）, dport = 30720
VXLAN (8)                     VNI = 100 + SERVICE_ID
inner Ethernet                src = 該用戶端 vx0 MAC, dst = server vxN MAC 或廣播
inner IPv4 / IPv6
```

## server 自己的流量與 PPPoE 啟動順序

container 自己的對外流量（DNS、Discord bot）走 macvlan 的 eth0，不走 PPPoE：

- pppd 帶 `nodefaultroute`，不會動 main table 的 default。每條 session 的 default 只寫進
  table `101..107`，那是給 `iif vx*` 的轉發用的。
- `pin_eth0_defaults` 每 30 秒把 main default 釘回 eth0 的 gateway，並且只刪除 ppp 上的
  IPv6 RA default（`proto ra`）。IPv4 由 `replace` 加 `nodefaultroute` 處理，不會誤刪
  剛好叫 `pppN` 的其他介面。

啟動是一條一條來：上一條拿到 IP 之後隔 1 秒才啟動下一條，避免 7 個 PADI 同時打到 BRAS
被退。單一條最多等 20 秒，等不到就 warn 並照樣啟動下一條，不會卡住整個開機。

## 內層 checksum 要在軟體算完

vxlan 會把內層 TCP/UDP 的 checksum 留給網卡（`CHECKSUM_PARTIAL`）。當路徑是
veth -> docker bridge -> 實體網卡，而那一跳沒有能力把「內層」checksum 補完時，結果是：

| 協定 | 現象 |
|---|---|
| ICMP | 正常（checksum 一律在軟體算） |
| TCP / UDP | 封包出得去，回程永遠不來；ping 會通，curl / DNS 全掛 |

client 的 `vx0` 與 server 的 `vx1..vxN` 建立後都會執行
`ethtool -K vxN tx-checksum-ip-generic off`，讓核心在封裝前就把內層 checksum 算好。
這不會關掉 TSO/GSO。

如果同一台機器還要當 Tailscale exit node，`vx0` 會再多一行：

```sh
ethtool -K vx0 rx-udp-gro-forwarding on rx-gro-list off
```

沒有這個，tailscaled 會印 `UDP GRO forwarding is suboptimally configured`，轉發的每個
datagram 都各自走一次 stack，單核很快就滿。這是 Tailscale 官方對 exit node / subnet
router 的建議設定。

用戶端容器另外會把 `/etc/resolv.conf` 改寫成公眾 DNS（預設 `1.1.1.1,8.8.8.8`）：
tunnel 會擋私有目的地位址，所以 LAN 的 DNS 從容器裡是到不了的。`CLIENT_DNS=`
（空字串）可以保持 Docker 原本的設定。

## 兩個地方要改寫外層 UDP 埠

kernel 的 VXLAN 只會用「裝置設定的 dstport」送包，來源埠是每條 flow 亂數。
在 NAT 後面這會雙向壞掉，所以要各補一刀：

| 位置 | 問題 | 解法 | 需要的能力 |
|---|---|---|---|
| client | 來源埠亂數，回程被 NAT 送到沒人聽的埠 | `tc` `pedit` 把來源埠固定成 30720 | `NET_ADMIN` |
| server | 目的埠固定 30720（NAT 的對外埠不是它）、來源埠亂數 | tc eBPF `rewrite` 依學到的對外埠改寫 | `NET_ADMIN` + `BPF` + `PERFMON` |

server 端的 eBPF（`ebpf/vxlan_nat.c`，用 aya 載入）：

- `learn`（tc ingress，eth0）：學 `內層來源 MAC -> 外層 IP:埠`，以及 `外層來源 IP -> 外層埠`。
- `rewrite`（tc egress，eth0）：unicast 用內層目的 MAC 查表；廣播/多播用外層目的 IP 查表，
  把 `dport` 改成學到的埠、`sport` 改成 30720。
- checksum 不動：外層 skb 是 `CHECKSUM_PARTIAL`，stack 送出去時會把（已改過的）標頭一起算進去。

client 端刻意不用 `nft` SNAT：source-nat 會讓 conntrack 把回程的目的埠反轉回原本的亂數埠，
封包還是進不了 vxlan socket。`tc` 在 conntrack 之後才跑，沒有這個問題。

## 用戶端網路需求

**Docker 預設 bridge（NAT）就可以**，不需要 macvlan、不需要 publish 任何埠、
不需要碰 host 的 sysctl 或路由。CGNAT 後面的家用網路也可以。

- 唯一的條件是外層有 IPv4（VXLAN 走 IPv4 outer）。
- client 容器需要 `NET_ADMIN`（建 vxlan、裝 tc filter）。
- 同一個 Docker host 上多個 client 沒問題：各自的 NAT 映射由內層 MAC 區分。

## Tailscale（或任何自帶 fwmark 的程式）

tailscaled 會把自己送出的封包標上 `SO_MARK 0x80000`，平常它會在 root netns 自己裝
policy rule 來避開自己的 tunnel；放進容器的 netns 後就沒有那條規則了。

`client/init.sh` 因此建了 table 200 與 `fwmark 0x80000` 規則：

| table 200 內容 | 走哪 |
|---|---|
| 外層網卡的 on-link 前綴（v4/v6） | `eth0` |
| `LAN_CIDRS` / `LAN_CIDRS6`（真正的 LAN，經由 `OUT_GW`） | `eth0`，LAN 線速 |
| `SERVER_IP/32` | `eth0` |
| `default` | `vx0` → ppproxy → PPPoE |

所以：

| 流量 | 走哪 |
|---|---|
| tailscaled → 同一個 LAN 的 peer | `eth0` 直連 |
| tailscaled → 網際網路 / DERP / 控制面 | `vx0` → PPPoE |
| app 的一般流量 | `vx0` → ppproxy |

`LAN_CIDRS` 是必要的：client 容器在 Docker bridge 上，on-link 只有 bridge 網段，
真正的 LAN 在 gateway 再過去一跳。如果沒有這幾條，tailscaled 送到 LAN peer 的封包會走
`vx0`，被 server 的「vx* → 私有網段」規則丟掉，Tailscale 就退到 DERP，速度只剩 100 Mbps
左右。

這同時解掉「exit node 搶走 main 的 default 後，tailscaled 自己繞圈」的問題：
標記過的封包一律先查 table 200，不會進 `tailscale0`。

Tailscale 跑在 host 上而不是容器內時不需要任何設定（ppproxy 不碰 host 路由）。
`TAILSCALE_FWMARK`、`TAILSCALE_TABLE` 可覆寫。

「自動建立 direct 連線」仍然是 Tailscale 自己的判斷（DERP 探測後升級直連）；
這裡的規則只保證它選了 LAN 路徑時不會繞去 PPPoE，不會強迫它一定要直連。

## 用戶端 compose 範例

```yaml
services:
  ppproxy:
    image: ghcr.io/jeffpeng3/ppproxy-client:latest
    init: true
    cap_add:
      - NET_ADMIN          # 建 vx0、裝 tc pedit
    environment:
      SERVER_IP: 10.1.4.232
      SERVICE_ID: "3"      # 1..N，對應 server 的 ppp{N-1}
      # VXLAN_PORT: "30720"   # server 改過才要寫
      # VXLAN_MTU: "1400"
      # CLIENT_DNS: "1.1.1.1,8.8.8.8"
      # LAN_CIDRS: "10.1.4.0/24"     # 預設 10/8,172.16/12,192.168/16
      # LAN_CIDRS6: "2001:b011:..."  # 有 IPv6 的 Tailscale peer 才需要
    sysctls:
      - net.ipv4.ip_forward=1
      - net.ipv6.conf.all.forwarding=1
    restart: unless-stopped

  tailscale:
    image: tailscale/tailscale:latest
    network_mode: "service:ppproxy"
    cap_add:
      - NET_ADMIN
    devices:
      - /dev/net/tun
    environment:
      TS_AUTHKEY: ${TS_AUTHKEY}
      TS_STATE_DIR: /var/lib/tailscale
      TS_USERSPACE: "false"     # 一定要有 tailscale0，不能用 userspace 模式
      TS_HOSTNAME: my-client
    volumes:
      - ts-state:/var/lib/tailscale
    depends_on:
      ppproxy:
        condition: service_started
        restart: true

  app:
    image: ...
    network_mode: "service:ppproxy"
    depends_on:
      ppproxy:
        condition: service_started
        restart: true

volumes:
  ts-state:
```

不要 `network_mode: host`、不要 `ports`、不要 macvlan：預設 bridge 的 NAT 就是支援的情境。

### DNS 不用在 app 設定

`network_mode: "service:ppproxy"` 的容器會**共用 ppproxy 的 `/etc/resolv.conf`**，所以
`init.sh` 寫入的公眾 DNS 直接生效。反過來說也不能在這種 service 上寫 `dns:`：

```text
conflicting options: dns and the network mode
```

### Tailscale

- `TS_USERSPACE: "false"` + `/dev/net/tun` 才會建 `tailscale0`，LAN 直連才有意義。
- `init.sh` 已經裝好 `fwmark 0x80000 → table 200`（pref 80），優先於 tailscaled 自己裝的
  5210+ 規則。table 200 的內容是「eth0 的 on-link 前綴走 eth0、其餘走 vx0」。
- 所以同一個 LAN 的 peer 走線速，網際網路與 DERP 走 PPPoE。
- 不要同時開 exit node：那會變成 app → tailscale0 → tailscaled → vx0 → PPPoE，
  繞一圈只會更慢。

### 其他注意

- app 用 `network_mode: service:ppproxy` 共用 netns，不需要任何路由設定；
  `depends_on.restart: true` 讓 ppproxy 重建時 app 跟著重建。
- 要對外開 port 的話寫在 `ppproxy` 這個 service 上，app 會共用同一個 netns。
- 容器自己的 default route 會換成 `vx0`，`ip route get 8.8.8.8` 應該看到 `dev vx0`。

keepalive：client 前一分鐘每 5 秒、之後每 15 秒 ping 內層 gateway 的 v4 與 v6，
用來刷新 NAT 映射與 server 的 neighbour。server 重啟後約 5–15 秒自行恢復。

## server 環境變數

| 變數 | 預設 | 說明 |
|---|---|---|
| `VXLAN_VNI` | `100` | VNI 基底，`SERVICE_ID=N` 用 `100+N` |
| `VXLAN_PORT` | `30720` | 外層 UDP 埠，server 與所有 client 必須相同 |
| `VXLAN_MTU` | `1400` | 內層 MTU（PPP 1492 − 50，留 42 給 PPPoE 與餘裕） |
| `VXLAN_AGEING` | `86400` | FDB 老化秒數；`0` 會被 iproute2 忽略並落回 300 |
| `VXLAN_EBPF_OBJ` | `/app/vxlan_nat.o` | eBPF 物件路徑（除錯用） |

`GATEWAY` 已不需要。`PPPOE_*`、`IP_ROTATION_*`、`DISCORD_*`、`HEALTH_CHECK_*` 不變。

## server 需要的能力

```yaml
cap_add:
  - NET_ADMIN    # vxlan 裝置、FDB、ip rule、nft
  - BPF          # BPF_PROG_LOAD
  - PERFMON      # verifier 只讓 perfmon_capable() 做封包指標算術
```

`SYS_ADMIN` 不需要。只給 `BPF` 會在 `BPF_PROG_LOAD` 拿到 EACCES，verifier log 停在
`pointer arithmetic with it prohibited for !root`：那個 `!root` 判斷是
`perfmon_capable()`，也就是 `CAP_PERFMON` 或 `CAP_SYS_ADMIN`，所以補 `PERFMON` 就夠。

兩個程式 attach 完之後，`src/network/caps.rs` 在建立 tokio runtime **之前**把
`CAP_BPF`、`CAP_PERFMON`（以及 `SYS_ADMIN`，若有）從 bounding / permitted / effective /
inheritable 全部移除。capability 是 per-thread，先開 runtime 再 drop 只會 drop 到主執行緒，
其他 worker 還留著，所以順序不能反。

之後的行程只剩 `NET_ADMIN` 等 Docker 預設能力，載入新的 eBPF 程式會失敗；
已 attach 的兩個程式靠 fd 活著，照常運作。

若 eBPF 載入失敗，daemon 只會 warn，VXLAN 對「不在 NAT 後」的用戶端仍然可用。

## gost 保留的部分

server 端 gost 仍在，只刪掉 `tun` service：

- `8080` → eth0（server 自己）
- `8081..8087` → `ppp0..ppp6`（SOCKS5 / HTTP）
- `8881..8888`（tun）已移除
- `GOST_LOG_LEVEL`、`PROXY_VERBOSE` 照舊

VXLAN 與 SOCKS 共用同一組 ppp 出口。

## 本機驗證（`/home/jeff/ppproxy-sim2`，7 條假 WAN）

| 項目 | 結果 |
|---|---|
| 7 × `SERVICE_ID` 各自 IPv4 / IPv6 | 全通 |
| 跨出口（N → M） | v4 / v6 全部 blocked |
| 私有網段（10/8、172.16/12、192.168/16） | blocked |
| MSS clamp | 用戶端 SYN 進 ppp0 時 `mss 1360`；用戶端自己更小的 MSS（例如 exit node 的 1240）不會被放大 |
| 單流吞吐 | v4 17–18 Gbps、v6 17 Gbps |
| 用戶端在 Docker bridge（NAT + MASQUERADE）後面 | v4 / v6 全通 |
| 同一 NAT 後兩個用戶端（不同 `SERVICE_ID`） | 全通，各自走對 ppp |
| 同一 NAT 後兩個用戶端（同 `SERVICE_ID`） | 全通，server FDB 兩組 MAC |
| server 重建 | 非 NAT 5 秒、NAT 5 秒恢復 |
| 新 remote 加入 flood 清單 | 首包後 ~0.5 秒內（含容器啟動），事件驅動 |
| `bridge monitor fdb` 被殺 | warn 一行、1 秒後重訂閱並重新 dump |
| `nft -f` 重跑 | maxseg 1 條、masquerade 2 條（ip/ip6） |
| client 重跑 `init.sh` | tc filter 1 條、位址不重複 |
| eBPF attach 後 drop 能力 | `CapBnd`/`CapEff` 已無 `BPF`、`PERFMON`、`SYS_ADMIN`，NAT 用戶端照常通 |
| `ip rule` 重啟後 | v4 7 條、v6 7 條 |
| Tailscale bypass | 標記流量：LAN 前綴走 eth0、其余走 vx0（v4 / v6 都驗過） |
| client 重跑 `init.sh` | 規則不重複 |

## 上線

1. 等 CI 產生新的 server 與 client image（server 會編 `ebpf/`，需要 `clang`）。
2. server：`docker compose pull && docker compose up -d`。
3. 檢查：
   ```sh
   docker logs <server> | grep ebpf          # learn / rewrite attached ... (tcx 或 netlink)
   docker exec <server> ip -br link | grep vx
   docker exec <server> ip rule show | grep iif
   docker exec <server> grep CapBnd /proc/$(pidof ppproxy)/status   # 不該有 BPF/PERFMON
   ```
   kernel >= 6.6 時 aya 用 tcx attach，`tc filter show dev eth0 ingress` 會是空的，這是正常的；
   只有 kernel < 6.6 才看得到 `tc filter` 條目，log 會標 `netlink`。
4. 用戶端：`pull && up -d --force-recreate`，確認 log 有 `Outer iface` 與 `WAN` 不出現。
5. 驗證：不同 `SERVICE_ID` 的容器看到不同對外 IP；`curl --socks5-hostname <server>:808N` 仍可用。

## 回滾

新舊版不相容：舊用戶端打 `888N`（gost tun），新 server 沒有；新用戶端打 UDP/30720，
舊 server 沒有 VXLAN。所以 server 與所有用戶端要一起換。

回滾就是兩邊都回到舊 image digest，用戶端網路設定改回原本的即可。

## 已知限制

- 外層只支援 IPv4（server 對內只有一個 IPv4；client 的 pedit 只比對 `protocol ip`）。
- server kernel 需 >= 5.8 才有 `CAP_BPF` / `CAP_PERFMON`；更舊的 kernel 只能用 `cap_add: [SYS_ADMIN]`，
  但這樣就沒有 attach 後 drop 的保護。
- client 端需要 kernel 支援 `act_pedit`（一般發行版都有，缺少時 log 會警告）。
- 同一個外層 IP 後面有多個用戶端時，server 主動發出的廣播/NDP 只會送到「最後學到的埠」；
  回程 unicast 不受影響，而且 client 的 keepalive 會持續刷新 neighbour，所以會自行恢復。
- 同一個內層 MAC 在不同用戶端不會撞（kernel 隨機產生），但如果用戶端手動指定固定 MAC，
  server 的 `mac -> port` 對應會互蓋。
- 沒有認證：知道 `SERVER_IP` 與 `SERVICE_ID` 就能用該出口，跟原本的 gost 一樣。
