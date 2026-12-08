use log::{error, info, warn};
use std::sync::Arc;
use tokio::process::Command;
use tokio::sync::mpsc;

mod bot;
mod core;
mod network;
mod pppoe;
mod proxy;

use crate::core::config::AppConfig;
use crate::core::logger;
use crate::network::caps;
use crate::network::ebpf;
use crate::network::route::pin_eth0_defaults;
use crate::network::vxlan;
use crate::pppoe::manager::PPPoEManager;
use crate::proxy::server::ProxyServer;
use anyhow::{Context, Result};

fn main() -> Result<()> {
    // Load config first to get dry_run flag
    let config = AppConfig::load()?;

    logger::init();

    // Docker points resolv.conf at 127.0.0.11, which never answers inside a
    // macvlan sandbox. Fix it before anything tries to resolve a name.
    if let Err(e) = crate::core::dns::ensure_usable_resolver() {
        warn!("could not repair /etc/resolv.conf: {e:?}");
    }

    // The tc programs need CAP_BPF and CAP_PERFMON to load, and the verifier
    // only allows this kind of packet pointer arithmetic to perfmon-capable
    // callers. Attach them while those capabilities are held, then shed them.
    //
    // This runs before the async runtime exists on purpose: capability sets
    // are per thread, so dropping them on the main thread alone would leave
    // every tokio worker still holding them.
    if let Err(e) = ebpf::init("eth0", vxlan::port()) {
        warn!("ebpf: vxlan nat fix unavailable: {e:?}");
    }
    if let Err(e) = caps::drop_loader_capabilities() {
        warn!("could not drop the eBPF loader capabilities: {e:?}");
    }

    let runtime = tokio::runtime::Runtime::new().context("start the async runtime")?;
    runtime.block_on(run(config))
}

async fn run(config: AppConfig) -> Result<()> {
    setup_nft().await?;

    if let Err(e) = vxlan::init(config.session_count).await {
        error!("vxlan setup failed: {e:?}");
    }

    tokio::spawn(pin_eth0_defaults());

    let (event_tx, event_rx) = mpsc::channel(100);

    let pppoe_manager = PPPoEManager::new(config.ip_rotation.clone());
    pppoe_manager.set_event_receiver(event_rx).await;
    PPPoEManager::start_stats_task(Arc::clone(&pppoe_manager)).await;

    // The event loop has to be draining events before the clients start:
    // startup brings one session up at a time and waits for its address.
    let pppoe_manager_clone = Arc::clone(&pppoe_manager);
    tokio::spawn(async move {
        pppoe_manager_clone.run_event_loop().await;
    });

    pppoe_manager
        .start_clients(
            config.username.clone(),
            config.password.clone(),
            config.session_count,
            event_tx,
        )
        .await;

    let pppoe_manager_clone = Arc::clone(&pppoe_manager);
    tokio::spawn(async move {
        pppoe_manager_clone.serve().await;
    });

    let pppoe_manager_clone = Arc::clone(&pppoe_manager);
    let discord_token = config.discord_token.clone();
    let discord_guild_id = config.discord_guild_id;
    tokio::spawn(async move {
        if let Err(e) = bot::start_bot(discord_token, discord_guild_id, pppoe_manager_clone).await {
            error!("Discord bot error: {:?}", e);
        }
    });

    let proxy = ProxyServer::new(config.session_count, config.logger_level.clone());
    ProxyServer::start(Arc::clone(&proxy)).await;

    info!("Service started. Press Ctrl+C to stop.");

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Shutting down...");
                break;
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(5)) => {
                // Optional: Log stats periodically if needed, or rely on events
            }
        }
    }

    info!("Stopping services...");
    pppoe_manager.stop_all().await;
    ProxyServer::stop(proxy).await;
    info!("Goodbye!");

    Ok(())
}

async fn setup_nft() -> Result<()> {
    Command::new("nft")
        .arg("-f")
        .arg("/etc/nftables.conf")
        .status()
        .await
        .context("Failed to execute nft command")?;
    Ok(())
}
