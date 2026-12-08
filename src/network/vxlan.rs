use anyhow::{Context, Result, anyhow};
use log::{debug, info, warn};

use std::collections::BTreeSet;
use std::env;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

/// One VXLAN device per PPPoE session.
///
/// `vx{i}` (VNI `VXLAN_VNI + i`) belongs to `SERVICE_ID = i`, inner subnet
/// `10.99.{i}.0/24` / `fd99:10{i}::/64`, and egress `ppp{i-1}` via table
/// `100 + i`.  Traffic is selected by `iif`, so the server never needs to
/// know which client is talking to it.
const DEV_PREFIX: &str = "vx";

/// FDB entry MAC that makes the kernel replicate broadcast/multicast/unknown
/// unicast to the listed remotes.
const FLOOD_MAC: &str = "00:00:00:00:00:00";

fn env_u32(key: &str, default: u32) -> u32 {
    env::var(key)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

async fn link_exists(name: &str) -> bool {
    Command::new("ip")
        .args(["link", "show", name])
        .output()
        .await
        .map(|output| output.status.success())
        .unwrap_or(false)
}

async fn link_mac(name: &str) -> Option<String> {
    let output = Command::new("ip")
        .args(["-o", "link", "show", name])
        .output()
        .await
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let tokens: Vec<&str> = stdout.split_whitespace().collect();
    let pos = tokens.iter().position(|token| *token == "link/ether")?;
    tokens.get(pos + 1).map(|mac| mac.to_string())
}

async fn eth0_ipv4() -> Result<String> {
    let output = Command::new("ip")
        .args(["-4", "-o", "addr", "show", "dev", "eth0"])
        .output()
        .await
        .context("failed to run ip addr show eth0")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let addr = stdout
        .split_whitespace()
        .skip_while(|token| *token != "inet")
        .nth(1)
        .and_then(|value| value.split('/').next())
        .ok_or_else(|| anyhow!("no IPv4 address on eth0"))?;

    Ok(addr.to_string())
}

async fn ip(args: &[&str]) -> Result<()> {
    let output = Command::new("ip")
        .args(args)
        .output()
        .await
        .with_context(|| format!("failed to run ip {}", args.join(" ")))?;

    if !output.status.success() {
        return Err(anyhow!(
            "ip {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}

/// Add a policy rule that sends everything arriving on `dev` to `table`.
///
/// `ip rule add` fails with EEXIST when the container keeps its network
/// namespace across a restart, which is the normal case; that is not an
/// error.  Any other failure is logged instead of aborting the whole setup,
/// so one bad session cannot keep the PPPoE links from coming up.
async fn add_iif_rule(dev: &str, table: u32, ipv6: bool) {
    let table = table.to_string();
    let prio = table.clone();
    let family = if ipv6 { "ipv6" } else { "ipv4" };
    let mut args: Vec<&str> = Vec::new();
    if ipv6 {
        args.push("-6");
    }
    args.extend(["rule", "add", "iif", dev, "table", &table, "prio", &prio]);

    match Command::new("ip").args(&args).output().await {
        Ok(output) if output.status.success() => {
            info!("vxlan: policy rule iif {dev} -> table {table} ({family})");
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("File exists") {
                debug!("vxlan: rule iif {dev} table {table} ({family}) already present");
            } else {
                warn!("vxlan: rule iif {dev} table {table} ({family}): {}", stderr.trim());
            }
        }
        Err(error) => warn!("vxlan: rule iif {dev} table {table} ({family}) failed: {error}"),
    }
}

/// Read the FDB of a device, split into unicast remotes and flood remotes.
///
/// A learned entry looks like `<mac> dst <outer-ip> self`, a flood entry is
/// the all-zero MAC.
async fn fdb_snapshot(dev: &str) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
    let output = Command::new("bridge")
        .args(["fdb", "show", "dev", dev])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let mut unicast = BTreeSet::new();
    let mut flood = BTreeSet::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut tokens = line.split_whitespace();
        let Some(mac) = tokens.next() else { continue };
        let mut dst = None;
        while let Some(token) = tokens.next() {
            if token == "dst" {
                dst = tokens.next();
                break;
            }
        }
        let Some(dst) = dst else { continue };
        if mac == FLOOD_MAC {
            flood.insert(dst.to_string());
        } else {
            unicast.insert(dst.to_string());
        }
    }
    Some((unicast, flood))
}

/// Mirror every learned remote into a flood entry.
///
/// The client side has a single `remote`, so a device that needs to resolve
/// an *inner* address (ARP/NDP for a reply) would otherwise emit a broadcast
/// no one receives: without a multicast group Linux drops that frame and the
/// reply is blackholed until the neighbour is relearned. Adding
/// `00:00:00:00:00:00 dst <remote>` makes the kernel replicate broadcasts and
/// multicasts to every remote it has already learned, so the client answers
/// the ARP/NDP and traffic recovers by itself, even after a server restart.
async fn sync_flood(dev: &str) {
    let Some((unicast, flood)) = fdb_snapshot(dev).await else {
        return;
    };

    for dst in unicast.difference(&flood) {
        let _ = Command::new("bridge")
            .args([
                "fdb",
                "append",
                "00:00:00:00:00:00",
                "dev",
                dev,
                "dst",
                dst,
            ])
            .output()
            .await;
        debug!("vxlan: {dev} flood -> {dst}");
    }

    for dst in flood.difference(&unicast) {
        let _ = Command::new("bridge")
            .args(["fdb", "del", "00:00:00:00:00:00", "dev", dev, "dst", dst])
            .output()
            .await;
        debug!("vxlan: {dev} flood <- {dst} (remote gone)");
    }
}

/// Keep the flood entries in sync with what the clients teach us.
///
/// The kernel learns `inner MAC -> outer endpoint` from ingress and never adds
/// those remotes to the flood list, so the mirroring has to happen in user
/// space. Doing that on a timer means a new remote misses broadcast/multicast
/// for up to one interval; subscribing to the FDB changes instead makes it
/// immediate and costs nothing while idle.
fn spawn_flood_monitor(sessions: u16) {
    tokio::spawn(async move {
        loop {
            // A netlink monitor only reports changes made after it subscribes,
            // so seed from a dump. The same dump runs again if it dies.
            seed_flood(sessions).await;
            match follow_fdb(sessions).await {
                Ok(()) => warn!("vxlan: fdb monitor ended, resyncing"),
                Err(error) => warn!("vxlan: fdb monitor failed: {error}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
}

async fn seed_flood(sessions: u16) {
    for index in 1..=sessions {
        sync_flood(&format!("{DEV_PREFIX}{index}")).await;
    }
}

/// `bridge monitor fdb` prints the same lines as `bridge fdb show`, with
/// `Deleted ` in front of removals.
async fn follow_fdb(sessions: u16) -> Result<()> {
    let mut child = Command::new("bridge")
        .args(["monitor", "fdb"])
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .spawn()
        .context("start bridge monitor fdb")?;
    let stdout = child.stdout.take().context("bridge monitor stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match parse_fdb_line(&line) {
            // Our own flood entry; reacting to it would only echo.
            Some((_, mac, _, _)) if mac == FLOOD_MAC => {}
            Some((dev, _, _, _)) if is_session_dev(&dev, sessions) => {
                // One dump plus diff per change: a handful of events per client
                // lifetime, and it cannot drift the way incremental bookkeeping
                // can.
                sync_flood(&dev).await;
            }
            Some(_) => {}
            None => {
                // iproute2 prints something unparseable when the netlink
                // receive buffer overflowed; rebuild from the real state.
                warn!("vxlan: unexpected fdb monitor output: {line}");
                seed_flood(sessions).await;
            }
        }
    }
    Ok(())
}

fn parse_fdb_line(line: &str) -> Option<(String, String, Option<String>, bool)> {
    let mut tokens = line.split_whitespace();
    let first = tokens.next()?;
    let (deleted, mac) = if first == "Deleted" {
        (true, tokens.next()?)
    } else {
        (false, first)
    };

    let mut dev = None;
    let mut dst = None;
    while let Some(token) = tokens.next() {
        match token {
            "dev" => dev = tokens.next(),
            "dst" => dst = tokens.next(),
            _ => {}
        }
    }

    // A local/self entry (`00:00:00:00:00:00 dev vx1 self permanent`) has no
    // remote, so `dst` is optional. Treating it as garbage triggered a full
    // resync every time the kernel touched the device's own FDB entry.
    Some((
        dev?.to_string(),
        mac.to_string(),
        dst.map(str::to_string),
        deleted,
    ))
}

fn is_session_dev(name: &str, sessions: u16) -> bool {
    name.strip_prefix(DEV_PREFIX)
        .and_then(|index| index.parse::<u16>().ok())
        .is_some_and(|index| index >= 1 && index <= sessions)
}

/// Outer UDP port shared by the vxlan devices, the client and the tc programs.
pub fn port() -> u32 {
    env_u32("VXLAN_PORT", 30720)
}

/// Create `vx1..vx{sessions}` and wire them to the per-session routing tables.
///
/// Idempotent: an existing link is reused, addresses are replaced, and
/// duplicate rules are ignored.
pub async fn init(sessions: u16) -> Result<()> {
    let vni_base = env_u32("VXLAN_VNI", 100);
    let port = env_u32("VXLAN_PORT", 30720);
    let mtu = env_u32("VXLAN_MTU", 1400);
    let ageing = env_u32("VXLAN_AGEING", 86400);
    let lan_ip = eth0_ipv4().await?;
    let port_str = port.to_string();
    let ageing = ageing.to_string();
    let mtu = mtu.to_string();

    for index in 1..=sessions {
        let dev = format!("{DEV_PREFIX}{index}");
        let vni = (vni_base + u32::from(index)).to_string();

        if !link_exists(&dev).await {
            ip(&[
                "link", "add", &dev, "type", "vxlan", "id", &vni, "local", &lan_ip, "dev",
                "eth0", "dstport", &port_str, "ageing", &ageing,
            ])
            .await
            .with_context(|| format!("create vxlan device {dev}"))?;
            info!("vxlan: created {dev} vni={vni} local={lan_ip} port={port_str} ageing={ageing}s");
        }

        // Deterministic inner MAC: clients keep `fd99:10{i}::1 -> MAC` in their
        // neighbour cache, so a recreated server container does not blackhole
        // return traffic until the cache expires.
        let mac = format!("02:00:00:00:00:{index:02x}");
        if link_mac(&dev).await.as_deref() != Some(mac.as_str()) {
            ip(&["link", "set", &dev, "address", &mac]).await?;
        }

        let addr4 = format!("10.99.{index}.1/24");
        let addr6 = format!("fd99:10{index}::1/64");
        ip(&["addr", "replace", &addr4, "dev", &dev]).await?;
        ip(&["-6", "addr", "replace", &addr6, "dev", &dev, "nodad"]).await?;
        ip(&["link", "set", &dev, "mtu", &mtu, "up"]).await?;

        // VXLAN leaves the inner TCP/UDP checksum to the NIC. When the egress
        // path cannot finish it, forwarded TCP and UDP arrive with a broken
        // checksum and vanish, while ICMP still works. Compute it in software.
        if let Err(error) = Command::new("ethtool")
            .args(["-K", &dev, "tx-checksum-ip-generic", "off"])
            .output()
            .await
        {
            debug!("vxlan: could not disable the tx checksum offload on {dev}: {error}");
        }

        let table = 100 + u32::from(index);
        add_iif_rule(&dev, table, false).await;
        add_iif_rule(&dev, table, true).await;
    }

    spawn_flood_monitor(sessions);

    info!(
        "vxlan: {sessions} device(s) up (vni {vni_base}+1..{}, mtu {mtu}), egress ppp0..ppp{}",
        vni_base + u32::from(sessions),
        sessions.saturating_sub(1)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_learned_remote() {
        let (dev, mac, dst, deleted) =
            parse_fdb_line("aa:bb:cc:dd:ee:ff dev vx3 dst 10.1.4.30 self").unwrap();
        assert_eq!(dev, "vx3");
        assert_eq!(mac, "aa:bb:cc:dd:ee:ff");
        assert_eq!(dst.as_deref(), Some("10.1.4.30"));
        assert!(!deleted);
    }

    #[test]
    fn parses_a_deletion() {
        let (dev, _, dst, deleted) = parse_fdb_line(
            "Deleted 00:00:00:00:00:00 dev vx7 dst 10.1.4.30 self permanent",
        )
        .unwrap();
        assert_eq!(dev, "vx7");
        assert_eq!(dst.as_deref(), Some("10.1.4.30"));
        assert!(deleted);
    }

    #[test]
    fn local_entry_without_dst_is_still_a_line() {
        let (dev, mac, dst, deleted) =
            parse_fdb_line("00:00:00:00:00:00 dev vx1 self permanent").unwrap();
        assert_eq!(dev, "vx1");
        assert_eq!(mac, FLOOD_MAC);
        assert!(dst.is_none());
        assert!(!deleted);
    }

    #[test]
    fn recognises_session_devices() {
        assert!(is_session_dev("vx1", 7));
        assert!(is_session_dev("vx7", 7));
        assert!(!is_session_dev("vx8", 7));
        assert!(!is_session_dev("ppp0", 7));
        assert!(!is_session_dev("eth0", 7));
    }
}
