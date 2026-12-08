//! Repair `/etc/resolv.conf` when Docker's embedded resolver is not reachable.
//!
//! On a macvlan network Docker still writes `nameserver 127.0.0.11` into the
//! container (with the configured external servers as its upstreams), but the
//! embedded resolver is not reachable from a macvlan sandbox: every lookup
//! hangs and every HTTP client reports `failed to lookup address information:
//! Try again`. Routing and 1.1.1.1 itself are fine in that state, so the fix is
//! to point the resolver straight at the upstreams.
//!
//! Only files that point at the 127.0.0.11 stub are rewritten, so a container
//! on a normal bridge network keeps Docker's resolver (and compose service
//! names along with it).

use anyhow::{Context, Result};
use log::info;
use std::fs;

const DEFAULT_SERVERS: &str = "1.1.1.1,8.8.8.8";

/// Replace the Docker stub with the real nameservers, if it is in use.
pub fn ensure_usable_resolver() -> Result<()> {
    let current = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    if !uses_docker_stub(&current) {
        return Ok(());
    }

    let servers: Vec<String> = std::env::var("DNS_SERVERS")
        .unwrap_or_else(|_| DEFAULT_SERVERS.to_string())
        .split(',')
        .map(str::trim)
        .filter(|server| !server.is_empty())
        .map(str::to_string)
        .collect();
    if servers.is_empty() {
        return Ok(());
    }

    let mut contents = String::from(
        "# rewritten by ppproxy: the 127.0.0.11 resolver does not work on macvlan\n",
    );
    for server in &servers {
        contents.push_str(&format!("nameserver {server}\n"));
    }
    contents.push_str("options ndots:1\n");

    fs::write("/etc/resolv.conf", contents).context("rewrite /etc/resolv.conf")?;
    info!(
        "dns: replaced the unreachable 127.0.0.11 stub with {}",
        servers.join(", ")
    );
    Ok(())
}

fn uses_docker_stub(contents: &str) -> bool {
    contents
        .lines()
        .map(str::trim)
        .any(|line| line == "nameserver 127.0.0.11")
}
