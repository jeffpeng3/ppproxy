use log::debug;
use tokio::process::Command;

/// Keep the container's own IPv6 traffic on eth0.
///
/// The LAN router is only learned from a router advertisement, so the ppp
/// links receive an RA default route as well. Pin a low-metric default on
/// eth0 and drop the RA defaults from the ppp links so they never take over
/// the main table. Forwarded client traffic is unaffected: it is selected by
/// the `iif vx*` policy rules and the per-session tables.
pub async fn pin_eth0_ipv6_default() {
    loop {
        if let Some(gateway) = eth0_ra_gateway().await {
            let _ = Command::new("ip")
                .args([
                    "-6",
                    "route",
                    "replace",
                    "default",
                    "via",
                    &gateway,
                    "dev",
                    "eth0",
                    "metric",
                    "100",
                ])
                .output()
                .await;
        }

        for i in 0..8u16 {
            let ppp = format!("ppp{i}");
            let _ = Command::new("ip")
                .args(["-6", "route", "del", "default", "dev", &ppp, "proto", "ra"])
                .output()
                .await;
        }

        debug!("eth0 ipv6 default pinned");
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

async fn eth0_ra_gateway() -> Option<String> {
    let output = Command::new("ip")
        .args(["-6", "route", "show", "default", "dev", "eth0", "proto", "ra"])
        .output()
        .await
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next()?;
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let pos = tokens.iter().position(|token| *token == "via")?;
    tokens.get(pos + 1).map(|gateway| gateway.to_string())
}
