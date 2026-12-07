//! tc eBPF glue for VXLAN clients that sit behind NAT.
//!
//! The kernel VXLAN driver decides the outer destination port from the device
//! (`dstport`) and picks a random outer source port.  A NAT only accepts the
//! (`server:<port> -> host:ext_port`) tuple it created, so both directions need
//! fixing.  `ebpf/vxlan_nat.c` does that in `learn` (ingress) and `rewrite`
//! (egress); this module loads it with aya and attaches it to the outer link.

use anyhow::{Context, Result, anyhow};
use aya::EbpfLoader;
use aya::maps::Array;
use aya::programs::LinkOrder;
use aya::programs::SchedClassifier;
use aya::programs::tc::{NlOptions, TcAttach, TcAttachType, qdisc_add_clsact};
use aya::util::KernelVersion;
use log::{debug, info};
use std::ffi::CString;

const DEFAULT_OBJECT: &str = "/app/vxlan_nat.o";

/// tcx exists since 6.6; below that tc filters go through netlink.
fn tcx_supported() -> bool {
    KernelVersion::current()
        .map(|version| version >= KernelVersion::new(6, 6, 0))
        .unwrap_or(false)
}

/// Load and attach both tc programs, and seed the vxlan port they match on.
///
/// Failure is not fatal: without it the tunnel still works for clients that
/// are not behind NAT.
pub fn init(interface: &str, port: u32) -> Result<()> {
    let object = std::env::var("VXLAN_EBPF_OBJ").unwrap_or_else(|_| DEFAULT_OBJECT.to_string());
    let mut ebpf = EbpfLoader::new()
        .verifier_log_level(aya::VerifierLogLevel::DEBUG)
        .load_file(&object)
        .with_context(|| format!("failed to load eBPF object {object}"))?;

    {
        let map = ebpf
            .map_mut("vx_cfg")
            .ok_or_else(|| anyhow!("vx_cfg map missing from {object}"))?;
        let mut cfg: Array<_, u32> = Array::try_from(map)?;
        cfg.set(0, &port, 0)?;
    }

    let name = CString::new(interface)?;

    // Kernels before 6.6 attach through netlink and need a clsact qdisc; newer
    // ones use tcx, where this call is harmless at worst.
    match qdisc_add_clsact(name.as_c_str()) {
        Ok(()) => debug!("ebpf: clsact ready on {interface}"),
        Err(error) => debug!("ebpf: clsact on {interface} not needed: {error}"),
    }

    let programs = [
        ("learn", TcAttachType::Ingress),
        ("rewrite", TcAttachType::Egress),
    ];
    for (program, attach) in programs {
        let prog: &mut SchedClassifier = ebpf
            .program_mut(program)
            .ok_or_else(|| anyhow!("eBPF program {program} missing from {object}"))?
            .try_into()?;
        prog.load()
            .with_context(|| format!("eBPF verifier rejected {program}"))?;
        // Select the backend explicitly instead of letting aya guess, so the
        // log line tells the operator whether `tc filter show` is meaningful:
        // tcx links do not show up as tc filters.
        let link = if tcx_supported() {
            prog.attach(
                name.as_c_str(),
                TcAttach::Tcx {
                    attach_type: attach,
                    order: LinkOrder::default(),
                },
            )?;
            "tcx"
        } else {
            prog.attach(
                name.as_c_str(),
                TcAttach::Netlink {
                    parent: attach.into(),
                    options: NlOptions::default(),
                },
            )?;
            "netlink"
        };
        info!("ebpf: {program} attached to {interface} ({attach:?}, {link})");
    }

    // aya detaches the links when `Ebpf` drops; keep them for the process life.
    std::mem::forget(ebpf);
    Ok(())
}
