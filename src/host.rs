//! Usage of the machine itself: CPU, memory, disk, network and boot time.
//!
//! Everything here also works in the agent's container without privileges:
//! - `/proc/stat`, `/proc/meminfo` and `/proc/cpuinfo` aren't namespaced, so a
//!   container sees the host's.
//! - `statvfs("/")` on a container's overlay reports the file system that holds
//!   the overlay's upper layer, so the disk Docker stores its data on.
//! - Network interfaces *are* namespaced. A sysfs mount keeps showing the network
//!   namespace it was mounted in, so the host's come from read-only bind mounts
//!   of its `/sys/class/net` and `/sys/devices` (where the entries of the first
//!   link to). Without them the host's network is left out. Not `/proc/1/net/dev`:
//!   rootful Docker can fail to mount that.

use std::ffi::CString;
use std::path::Path;

use crate::model::{CpuTimes, DiskUsage, HostStats, MemUsage, NetBytes};

/// Where the host's `/sys/class/net` is mounted in the container.
const HOST_SYS_NET: &str = "/host/sys/class/net";

pub fn stats() -> HostStats {
    let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    HostStats {
        cpu: parse_cpu(&stat),
        mem: parse_mem(&mem),
        disk: disk("/"),
        net: net(),
        booted_at: parse_btime(&stat),
    }
}

/// The host's network cards, or `None` in a container without the mounts: its
/// own `/sys/class/net` only has the container's interfaces.
fn net() -> Option<NetBytes> {
    if let Some(n) = sum_cards(Path::new(HOST_SYS_NET)) {
        return Some(n);
    }
    let in_container =
        Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
    if in_container {
        return None;
    }
    sum_cards(Path::new("/sys/class/net"))
}

/// First line of `/proc/stat`: user nice system idle iowait irq softirq steal
/// (guest and guest_nice are already counted in user and nice).
fn parse_cpu(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line
        .split_ascii_whitespace()
        .skip(1)
        .take(8)
        .map_while(|f| f.parse().ok())
        .collect();
    if v.len() < 4 {
        return None;
    }
    let total: u64 = v.iter().sum();
    let idle = v[3] + v.get(4).copied().unwrap_or(0);
    Some(CpuTimes {
        busy: total - idle,
        total,
    })
}

/// When the machine started, in Unix seconds.
pub fn booted_at() -> Option<i64> {
    parse_btime(&std::fs::read_to_string("/proc/stat").ok()?)
}

fn parse_btime(stat: &str) -> Option<i64> {
    stat.lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()
}

fn parse_mem(meminfo: &str) -> Option<MemUsage> {
    let kb = |key: &str| -> Option<u64> {
        meminfo
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
            .split_ascii_whitespace()
            .next()?
            .parse()
            .ok()
    };
    let total = kb("MemTotal")?;
    let available = kb("MemAvailable")?;
    Some(MemUsage {
        used: total.saturating_sub(available) * 1024,
        total: total * 1024,
    })
}

/// Adds up the interfaces backed by a device (they have a `device` link).
/// Virtual ones would count the same traffic again: a container's packet passes
/// its veth, the bridge and then eth0, and a VLAN's passes its parent.
fn sum_cards(class_net: &Path) -> Option<NetBytes> {
    let mut sum = None;
    for entry in std::fs::read_dir(class_net).ok()?.flatten() {
        let card = entry.path();
        if std::fs::symlink_metadata(card.join("device")).is_err() {
            continue;
        }
        let read = |name: &str| -> Option<u64> {
            let path = card.join("statistics").join(name);
            std::fs::read_to_string(path).ok()?.trim().parse().ok()
        };
        if let (Some(rx), Some(tx)) = (read("rx_bytes"), read("tx_bytes")) {
            let s = sum.get_or_insert_with(NetBytes::default);
            s.rx += rx;
            s.tx += tx;
        }
    }
    sum
}

#[cfg(target_os = "linux")]
fn disk(path: &str) -> Option<DiskUsage> {
    let path = CString::new(path).ok()?;
    let mut s = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `path` is a valid C string and `s` is large enough for the result.
    if unsafe { libc::statvfs(path.as_ptr(), s.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs succeeded, so it filled `s` in (and it was zeroed).
    let s = unsafe { s.assume_init() };
    let block = s.f_frsize;
    Some(DiskUsage {
        used: s.f_blocks.saturating_sub(s.f_bfree) * block,
        available: s.f_bavail * block,
        total: s.f_blocks * block,
    })
}

#[cfg(not(target_os = "linux"))]
fn disk(_: &str) -> Option<DiskUsage> {
    None
}

pub struct Cpu {
    pub model: Option<String>,
    pub cores: Option<u32>,
}

pub fn cpu() -> Cpu {
    let info = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    Cpu {
        model: parse_cpu_model(&info),
        cores: parse_cores(&info),
    }
}

/// Distinct physical cores. x86 only: arm64 doesn't list them, and the arm64
/// chips this runs on have one thread per core.
fn parse_cores(cpuinfo: &str) -> Option<u32> {
    let mut cores = std::collections::HashSet::new();
    let mut socket = "";
    for line in cpuinfo.lines() {
        match line.split_once(':').map(|(k, v)| (k.trim(), v.trim())) {
            Some(("physical id", v)) => socket = v,
            Some(("core id", v)) => {
                cores.insert((socket, v));
            }
            _ => {}
        }
    }
    u32::try_from(cores.len()).ok().filter(|n| *n > 0)
}

/// x86 names its CPU in `model name`. arm64 only has numbers, so the cores in
/// use here are looked up, like lscpu does.
fn parse_cpu_model(cpuinfo: &str) -> Option<String> {
    let fields = |key: &'static str| {
        cpuinfo.lines().filter_map(move |l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == key).then(|| v.trim())
        })
    };
    if let Some(name) = fields("model name").find(|v| !v.is_empty()) {
        return Some(name.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    let mut names: Vec<String> = Vec::new();
    // big.LITTLE chips have more than one kind of core.
    for (implementer, part) in fields("CPU implementer").zip(fields("CPU part")) {
        let name = arm_core(implementer, part);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    (!names.is_empty()).then(|| names.join(" + "))
}

/// Names from util-linux's `sys-utils/lscpu-arm.c`.
fn arm_core(implementer: &str, part: &str) -> String {
    let hex = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0);
    let known = match (hex(implementer), hex(part)) {
        (0x41, 0xd03) => "ARM Cortex-A53",
        (0x41, 0xd04) => "ARM Cortex-A35",
        (0x41, 0xd05) => "ARM Cortex-A55",
        (0x41, 0xd07) => "ARM Cortex-A57",
        (0x41, 0xd08) => "ARM Cortex-A72",
        (0x41, 0xd09) => "ARM Cortex-A73",
        (0x41, 0xd0a) => "ARM Cortex-A75",
        (0x41, 0xd0b) => "ARM Cortex-A76",
        (0x41, 0xd0c) => "ARM Neoverse-N1",
        (0x41, 0xd40) => "ARM Neoverse-V1",
        (0x41, 0xd41) => "ARM Cortex-A78",
        (0x41, 0xd49) => "ARM Neoverse-N2",
        (0x41, 0xd4f) => "ARM Neoverse-V2",
        (0xc0, 0xac3) => "Ampere-1",
        (0xc0, 0xac4) => "Ampere-1a",
        _ => return format!("ARM {implementer}/{part}"),
    };
    known.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat() {
        let s = "cpu  100 10 50 800 40 5 5 10 99 9\ncpu0 1 1 1 1\nbtime 1797680763\n";
        let cpu = parse_cpu(s).unwrap();
        assert_eq!((cpu.busy, cpu.total), (180, 1020));
        assert_eq!(parse_btime(s), Some(1797680763));
        assert!(parse_cpu("").is_none());
    }

    #[test]
    fn meminfo() {
        let m = parse_mem("MemTotal:  1000 kB\nMemFree: 1 kB\nMemAvailable:   400 kB\n").unwrap();
        assert_eq!((m.used, m.total), (600 * 1024, 1000 * 1024));
    }

    #[test]
    fn only_network_cards_are_counted() {
        let dir = std::env::temp_dir().join(format!("driftwatch-net-{}", std::process::id()));
        let add = |name: &str, real: bool, rx: &str, tx: &str| {
            let stats = dir.join(name).join("statistics");
            std::fs::create_dir_all(&stats).unwrap();
            std::fs::write(stats.join("rx_bytes"), rx).unwrap();
            std::fs::write(stats.join("tx_bytes"), tx).unwrap();
            if real {
                std::fs::create_dir(dir.join(name).join("device")).unwrap();
            }
        };
        add("lo", false, "9\n", "9\n");
        add("eth0.2", false, "9\n", "9\n");
        add("docker0", false, "9\n", "9\n");
        assert_eq!(sum_cards(&dir), None);
        add("eth0", true, "1000\n", "200\n");
        add("wlan0", true, "30\n", "40\n");
        let sum = sum_cards(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(sum, Some(NetBytes { rx: 1030, tx: 240 }));
        assert_eq!(sum_cards(&dir), None);
    }

    #[test]
    fn cpu_models() {
        let x86 = "processor\t: 0\nmodel name\t: AMD EPYC 7551 32-Core  Processor\n";
        assert_eq!(
            parse_cpu_model(x86).unwrap(),
            "AMD EPYC 7551 32-Core Processor"
        );
        let arm = |part: &str| {
            format!(
                "processor\t: 0\nCPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x3\nCPU part\t: {part}\n"
            )
        };
        assert_eq!(parse_cpu_model(&arm("0xd0c")).unwrap(), "ARM Neoverse-N1");
        assert_eq!(
            parse_cpu_model(&(arm("0xd08") + &arm("0xd08"))).unwrap(),
            "ARM Cortex-A72"
        );
        assert_eq!(
            parse_cpu_model(&(arm("0xd05") + &arm("0xd0b"))).unwrap(),
            "ARM Cortex-A55 + ARM Cortex-A76"
        );
        assert_eq!(parse_cpu_model(&arm("0xfff")).unwrap(), "ARM 0x41/0xfff");
        assert!(parse_cpu_model("processor: 0\n").is_none());
    }

    #[test]
    fn physical_cores() {
        let cpu =
            |socket: u8, core: u8| format!("physical id\t: {socket}\ncore id\t\t: {core}\n\n");
        let info = cpu(0, 0) + &cpu(0, 1) + &cpu(0, 0) + &cpu(0, 1) + &cpu(1, 0);
        assert_eq!(parse_cores(&info), Some(3));
        assert_eq!(parse_cores("CPU part : 0xd08\n"), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn reads_this_machine() {
        let s = stats();
        assert!(s.cpu.unwrap().total > 0);
        assert!(s.mem.unwrap().total > 0);
        let d = s.disk.unwrap();
        assert!(d.total > 0 && d.used <= d.total);
        assert!(s.booted_at.unwrap() > 1_600_000_000);
    }
}
