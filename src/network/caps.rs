//! Drop the capabilities that only the tc loader needs.
//!
//! Loading `ebpf/vxlan_nat.c` needs `CAP_BPF` for the `BPF_PROG_LOAD` itself
//! and `CAP_PERFMON` because the verifier only lets `perfmon_capable()` callers
//! do packet pointer arithmetic. Once both programs are attached their file
//! descriptors keep them alive, so those two can go away for the rest of the
//! process lifetime. `CAP_NET_ADMIN` stays: it is what creates the vxlan
//! devices, keeps the FDB flood entries in sync and runs `nft`.

use anyhow::{Context, Result};

const CAP_SYS_ADMIN: u32 = 21;
const CAP_PERFMON: u32 = 38;
const CAP_BPF: u32 = 39;

/// `PR_CAPBSET_DROP` from `include/uapi/linux/prctl.h`.
const PR_CAPBSET_DROP: libc::c_int = 24;
const PR_CAP_AMBIENT: libc::c_int = 47;
const PR_CAP_AMBIENT_CLEAR_ALL: libc::c_ulong = 4;

const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// Remove `CAP_SYS_ADMIN`, `CAP_BPF` and `CAP_PERFMON` from the bounding,
/// permitted, effective and inheritable sets.
///
/// Must run before any other thread exists, because capability sets are per
/// thread. `main` calls it before building the tokio runtime for that reason.
pub fn drop_loader_capabilities() -> Result<()> {
    let loader_only = [CAP_SYS_ADMIN, CAP_BPF, CAP_PERFMON];

    // The bounding set is what an execve() as uid 0 hands back to the new
    // program, so it has to go first. This needs CAP_SETPCAP, still held here.
    for cap in loader_only {
        let result = unsafe { libc::prctl(PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) };
        if result != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("drop capability {cap} from the bounding set"));
        }
    }

    let mut header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [CapData::default(); 2];
    let read = unsafe {
        libc::syscall(
            libc::SYS_capget,
            &mut header as *mut CapHeader,
            data.as_mut_ptr(),
        )
    };
    if read != 0 {
        return Err(std::io::Error::last_os_error()).context("read the capability sets");
    }

    for cap in loader_only {
        let index = (cap / 32) as usize;
        let bit = 1u32 << (cap % 32);
        data[index].effective &= !bit;
        data[index].permitted &= !bit;
        data[index].inheritable &= !bit;
    }

    let written = unsafe {
        libc::syscall(
            libc::SYS_capset,
            &header as *const CapHeader,
            data.as_ptr(),
        )
    };
    if written != 0 {
        return Err(std::io::Error::last_os_error()).context("write the capability sets");
    }

    // Ambient caps survive a capset(); clear them so no child inherits one.
    unsafe {
        libc::prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0);
    }

    Ok(())
}
