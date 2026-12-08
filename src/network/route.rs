use log::{debug, warn};
use tokio::process::Command;

/// Keep the container's own traffic on eth0.
///
/// Two things fight for the main table:
///
/// * pppd replaces the system default route when a session comes up and puts
///   whatever it saved back when the link drops, so with several sessions the
///   main default flaps between ppp links. DNS and the Discord bot must not
///   ride a link that is about to be recycled; they belong on the macvlan
///   interface.
/// * The LAN router is only learned from a router advertisement, so the ppp
///   links receive an RA default route as well.
///
/// Forwarded client traffic is unaffected: it is selected by the `iif vx*`
/// policy rules and the per-session tables 101..107.
pub async fn pin_eth0_defaults() {
    let mut ipv4_gateway: Option<String> = None;

    loop {
        if let Some(gateway) = eth0_ra_gateway().await {
            let _ = ip(&[
                "-6", "route", "replace", "default", "via", &gateway, "dev", "eth0", "metric",
                "100",
            ])
            .await;
        }

        // Docker installs this route; cache it so a ppp session that grabbed
        // the default before this loop first ran cannot hide it forever.
        if let Some(gateway) = eth0_ipv4_gateway().await {
            ipv4_gateway = Some(gateway);
        }
        if let Some(gateway) = ipv4_gateway.clone() {
            let _ = ip(&[
                "route", "replace", "default", "via", &gateway, "dev", "eth0",
            ])
            .await;
        }

        // Only the RA defaults are removed. An IPv4 default installed by pppd
        // is handled by the replace above plus nodefaultroute in the pppd
        // arguments, so a dev that merely happens to be called pppN (a Docker
        // network in the simulation, for instance) keeps its route.
        for i in 0..8u16 {
            let ppp = format!("ppp{i}");
            let _ = ip(&["-6", "route", "del", "default", "dev", &ppp, "proto", "ra"]).await;
        }

        debug!("eth0 defaults pinned");
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

async fn ip(args: &[&str]) -> Option<String> {
    match Command::new("ip").args(args).output().await {
        Ok(output) => {
            if output.status.success() {
                Some(String::from_utf8_lossy(&output.stdout).into_owned())
            } else {
                None
            }
        }
        Err(error) => {
            warn!("ip {} failed: {error}", args.join(" "));
            None
        }
    }
}

async fn eth0_ra_gateway() -> Option<String> {
    let stdout = ip(&[
        "-6", "route", "show", "default", "dev", "eth0", "proto", "ra",
    ])
    .await?;
    let line = stdout.lines().next()?;
    gateway_after_via(line)
}

async fn eth0_ipv4_gateway() -> Option<String> {
    let stdout = ip(&["-4", "route", "show", "default", "dev", "eth0"]).await?;
    let line = stdout.lines().next()?;
    gateway_after_via(line)
}

fn gateway_after_via(line: &str) -> Option<String> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let pos = tokens.iter().position(|token| *token == "via")?;
    tokens.get(pos + 1).map(|gateway| (*gateway).to_string())
}
