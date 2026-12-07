use anyhow::{Context, Result, anyhow};
use log::{debug, info, warn};

use crate::network::ebpf;
use std::collections::BTreeSet;
use std::env;
use tokio::process::Command;

/// One VXLAN device per PPPoE session.
///
/// `vx{i}` (VNI `VXLAN_VNI + i`) belongs to `SERVICE_ID = i`, inner subnet
/// `10.99.{i}.0/24` / `fd99:10{i}::/64`, and egress `ppp{i-1}` via table
/// `100 + i`.  Traffic is selected by `iif`, so the server never needs to
/// know which client is talking to it.
const DEV_PREFIX: &str = "vx";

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
    let mut args: Vec<&str> = Vec::new();
    if ipv6 {
        args.push("-6");
    }
    args.extend(["rule", "add", "iif", dev, "table", &table, "prio", &prio]);

    match Command::new("ip").args(&args).output().await {
        Ok(output) if output.status.success() => {
            info!("vxlan: policy rule iif {dev} -> table {table}");
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("File exists") {
                debug!("vxlan: rule iif {dev} table {table} already present");
            } else {
                warn!("vxlan: rule iif {dev} table {table}: {}", stderr.trim());
            }
        }
        Err(error) => warn!("vxlan: rule iif {dev} table {table} failed: {error}"),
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
        if mac == "00:00:00:00:00:00" {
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
fn spawn_flood_sync(sessions: u16) {
    tokio::spawn(async move {
        loop {
            for index in 1..=sessions {
                sync_flood(&format!("{DEV_PREFIX}{index}")).await;
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    });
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

        let table = 100 + u32::from(index);
        add_iif_rule(&dev, table, false).await;
        add_iif_rule(&dev, table, true).await;
    }

    spawn_flood_sync(sessions);

    // NAT'd clients need the outer udp ports fixed up; see ebpf/vxlan_nat.c.
    if let Err(error) = ebpf::init("eth0", port) {
        warn!("ebpf: vxlan nat fix unavailable: {error:?}");
    }

    info!(
        "vxlan: {sessions} device(s) up (vni {vni_base}+1..{}, mtu {mtu}), egress ppp0..ppp{}",
        vni_base + u32::from(sessions),
        sessions.saturating_sub(1)
    );
    Ok(())
}
