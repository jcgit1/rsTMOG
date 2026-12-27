//! Which processes use an AMD or Intel GPU, and how much. The kernel lists
//! this per open device file, in `/proc/<pid>/fdinfo/<fd>`. NVIDIA's driver
//! does not; NVML answers for those cards.
//!
//! Another user's file list cannot be read without root, so their processes
//! are missing. `Scan::denied` says when that happened.

use crate::fs;
use crate::gpu::{GpuClient, GpuInfo, GpuKind, normalize_pci};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

/// Work done by one kind of engine. Drivers count nanoseconds, except xe,
/// which counts cycles next to a clock of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Engine {
    pub used: u64,
    /// xe's clock; `None` when `used` is in nanoseconds
    pub clock: Option<u64>,
    /// how many engines of this kind the card has
    pub count: u64,
}

/// One open device file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Client {
    pub pci: String,
    /// The same for every file handle that shares one session.
    pub id: u64,
    pub engines: BTreeMap<String, Engine>,
    /// bytes on the card
    pub vram: Option<u64>,
    /// bytes of system memory the card uses
    pub shared: Option<u64>,
}

/// `None` for a file that is not a GPU's, or that names no PCI device.
pub fn parse_fdinfo(text: &str) -> Option<Client> {
    let mut c = Client::default();
    let mut clocks: HashMap<&str, u64> = HashMap::new();
    let mut counts: HashMap<&str, u64> = HashMap::new();
    // region -> (which key it came from, bytes)
    let mut memory: HashMap<&str, (u8, u64)> = HashMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let Some(key) = key.strip_prefix("drm-") else {
            continue;
        };
        let value = value.trim();
        match key {
            "pdev" => c.pci = normalize_pci(value),
            "client-id" => c.id = value.parse().ok()?,
            _ => {}
        }
        let mut words = value.split_whitespace();
        let Some(n) = words.next().and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        let unit = words.next();
        if let Some(name) = key.strip_prefix("engine-capacity-") {
            counts.insert(name, n);
        } else if let Some(name) = key.strip_prefix("total-cycles-") {
            clocks.insert(name, n);
        } else if let Some(name) = key
            .strip_prefix("engine-")
            .or_else(|| key.strip_prefix("cycles-"))
        {
            let e = Engine {
                used: n,
                clock: None,
                count: 1,
            };
            c.engines.insert(name.to_string(), e);
        } else {
            // what is really in place, before what was asked for
            let source = [("resident-", 2), ("memory-", 1), ("total-", 0)];
            let found = source
                .iter()
                .find_map(|(p, rank)| Some((key.strip_prefix(p)?, *rank)));
            if let Some((region, rank)) = found {
                let bytes = n.saturating_mul(match unit {
                    Some("KiB") => 1 << 10,
                    Some("MiB") => 1 << 20,
                    Some("GiB") => 1 << 30,
                    _ => 1,
                });
                let slot = memory.entry(region).or_insert((rank, bytes));
                if rank > slot.0 {
                    *slot = (rank, bytes);
                }
            }
        }
    }
    if c.pci.is_empty() {
        return None;
    }
    for (name, e) in &mut c.engines {
        e.clock = clocks.get(name.as_str()).copied();
        e.count = counts.get(name.as_str()).copied().unwrap_or(1).max(1);
    }
    for (region, (_, bytes)) in memory {
        // numbered per tile on Intel: local0, vram0, system0
        let total = match region.trim_end_matches(|c: char| c.is_ascii_digit()) {
            "vram" | "local" => &mut c.vram,
            "gtt" | "system" | "memory" => &mut c.shared,
            _ => continue,
        };
        *total = Some(total.unwrap_or(0).saturating_add(bytes));
    }
    Some(c)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    Graphics,
    Compute,
    Encode,
    Decode,
    /// moves memory; not counted as load
    Copy,
}

fn engine_use(name: &str) -> Use {
    match name {
        "compute" | "ccs" => Use::Compute,
        "enc" | "enc_1" => Use::Encode,
        // Intel's video engines do both and do not say which
        "dec" | "jpeg" | "video" | "video-enhance" | "vcs" | "vecs" => Use::Decode,
        "copy" | "dma" | "bcs" | "vpe" => Use::Copy,
        _ => Use::Graphics,
    }
}

/// Percent of the engine's time used between two readings.
fn load(before: u64, now: &Engine, clock_before: Option<u64>, elapsed_ns: u64) -> f64 {
    let window = match (now.clock, clock_before) {
        (Some(c), Some(b)) => c.saturating_sub(b),
        (Some(_), None) => 0,
        (None, _) => elapsed_ns,
    };
    if window == 0 {
        return 0.0;
    }
    let used = now.used.saturating_sub(before) as f64;
    (used * 100.0 / window as f64 / now.count as f64).clamp(0.0, 100.0)
}

type Key = (u32, String, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Scan {
    /// some processes could not be looked at
    pub denied: bool,
}

/// Remembers the last reading, because load is the difference of two.
#[derive(Default)]
pub struct Scanner {
    before: HashMap<Key, BTreeMap<String, Engine>>,
    at: Option<Instant>,
}

impl Scanner {
    /// Fill in `clients` for every GPU the NVIDIA library does not cover.
    pub fn scan(&mut self, root: &Path, pids: &[u32], gpus: &mut [GpuInfo]) -> Scan {
        let mut result = Scan::default();
        let mut wanted: HashMap<String, &mut GpuInfo> = gpus
            .iter_mut()
            .filter(|g| g.driver != "nvidia")
            .filter_map(|g| Some((g.pci.clone()?, g)))
            .collect();
        if wanted.is_empty() {
            return result;
        }
        let now = Instant::now();
        let elapsed = self.at.map_or(0, |at| (now - at).as_nanos() as u64);
        let mut seen: HashMap<Key, BTreeMap<String, Engine>> = HashMap::new();
        for &pid in pids {
            let clients = match open_clients(root, pid) {
                Ok(c) => c,
                Err(e) => {
                    result.denied |= e.kind() == std::io::ErrorKind::PermissionDenied;
                    continue;
                }
            };
            let mut per_gpu: BTreeMap<String, GpuClient> = BTreeMap::new();
            for c in clients {
                let Some(g) = wanted.get(&c.pci) else {
                    continue;
                };
                let row = per_gpu.entry(c.pci.clone()).or_insert_with(|| GpuClient {
                    pid,
                    ..Default::default()
                });
                // a built-in GPU's memory is mostly system memory
                let shared = c.shared.filter(|_| g.kind == GpuKind::Integrated);
                for bytes in [c.vram, shared].into_iter().flatten() {
                    row.mem_bytes = Some(row.mem_bytes.unwrap_or(0).saturating_add(bytes));
                }
                let key = (pid, c.pci, c.id);
                add_load(row, &c.engines, self.before.get(&key), elapsed);
                seen.insert(key, c.engines);
            }
            for (pci, row) in per_gpu {
                if let Some(g) = wanted.get_mut(&pci) {
                    g.clients.push(row);
                }
            }
        }
        self.before = seen;
        self.at = Some(now);
        result
    }
}

fn add_load(
    row: &mut GpuClient,
    engines: &BTreeMap<String, Engine>,
    before: Option<&BTreeMap<String, Engine>>,
    elapsed_ns: u64,
) {
    // the busiest engine of each use stands for it
    let mut top = [None::<f64>; 4];
    for (name, e) in engines {
        let slot = match engine_use(name) {
            Use::Graphics => 0,
            Use::Compute => 1,
            Use::Encode => 2,
            Use::Decode => 3,
            Use::Copy => continue,
        };
        // an engine never used is listed as 0, or by amdgpu not at all
        if e.used > 0 {
            match slot {
                0 => row.graphics = true,
                1 => row.compute = true,
                _ => row.video = true,
            }
        }
        if let Some(before) = before {
            let old = before.get(name);
            let clock = old.and_then(|o| o.clock);
            let pct = load(old.map_or(0, |o| o.used), e, clock, elapsed_ns);
            top[slot] = Some(top[slot].unwrap_or(0.0).max(pct));
        }
    }
    let [graphics, compute, encode, decode] = top;
    let gpu = match (graphics, compute) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    for (total, more) in [
        (&mut row.gpu_percent, gpu),
        (&mut row.enc_percent, encode),
        (&mut row.dec_percent, decode),
    ] {
        if let Some(more) = more {
            *total = Some((total.unwrap_or(0.0) + more).min(100.0));
        }
    }
}

/// Every GPU session a process has open, each once.
fn open_clients(root: &Path, pid: u32) -> std::io::Result<Vec<Client>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let dir = root.join(format!("proc/{pid}/fd"));
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        if !target.starts_with("/dev/dri") {
            continue;
        }
        let info = root
            .join(format!("proc/{pid}/fdinfo"))
            .join(entry.file_name());
        let client = fs::read_to_string(&info)
            .ok()
            .and_then(|t| parse_fdinfo(&t));
        if let Some(c) = client
            && seen.insert((c.pci.clone(), c.id))
        {
            out.push(c);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMD: &str = "pos:\t0\ndrm-driver:\tamdgpu\ndrm-client-id:\t42\n\
        drm-pdev:\t0000:6B:00.0\ndrm-total-vram:\t9 MiB\ndrm-resident-vram:\t4120 KiB\n\
        drm-memory-vram:\t4120 KiB\ndrm-memory-gtt: \t2048 KiB\ndrm-resident-cpu:\t7 MiB\n\
        drm-engine-gfx:\t1000 ns\ndrm-engine-dec:\t0 ns\n";

    #[test]
    fn reads_amd_and_both_intel_formats() {
        let c = parse_fdinfo(AMD).unwrap();
        assert_eq!((c.pci.as_str(), c.id), ("0000:6b:00.0", 42));
        assert_eq!(c.vram, Some(4120 << 10));
        assert_eq!(c.shared, Some(2 << 20));
        assert_eq!(c.engines["gfx"].used, 1000);

        let i915 = "drm-driver: i915\ndrm-pdev: 0000:84:00.0\ndrm-client-id: 7\n\
            drm-engine-render: 500 ns\ndrm-engine-video: 80 ns\n\
            drm-engine-capacity-video: 2\ndrm-total-local0: 3 MiB\n\
            drm-resident-local0: 2 MiB\ndrm-resident-system0: 0\n";
        let c = parse_fdinfo(i915).unwrap();
        assert_eq!(c.engines.len(), 2, "capacity is not an engine");
        assert_eq!(c.engines["video"].count, 2);
        assert_eq!((c.vram, c.shared), (Some(2 << 20), Some(0)));

        let xe = "drm-driver: xe\ndrm-pdev: 0000:84:00.0\ndrm-client-id: 7\n\
            drm-cycles-rcs: 30\ndrm-total-cycles-rcs: 100\ndrm-resident-vram0: 1 GiB\n";
        let c = parse_fdinfo(xe).unwrap();
        let rcs = Engine {
            used: 30,
            clock: Some(100),
            count: 1,
        };
        assert_eq!(c.engines["rcs"], rcs);
        assert_eq!(c.vram, Some(1 << 30));
    }

    #[test]
    fn other_files_are_not_clients() {
        assert_eq!(parse_fdinfo("pos:\t0\nflags:\t02\n"), None);
        assert_eq!(parse_fdinfo("drm-driver: evdi\ndrm-client-id: 3\n"), None);
        assert_eq!(parse_fdinfo("drm-client-id: x\ndrm-pdev: 0:1:2\n"), None);
    }

    #[test]
    fn load_is_the_change_over_the_window() {
        let e = |used, clock, count| Engine { used, clock, count };
        assert_eq!(load(100, &e(600, None, 1), None, 1000), 50.0);
        assert_eq!(load(100, &e(600, None, 2), None, 1000), 25.0);
        // xe is measured against its own clock
        assert_eq!(load(10, &e(40, Some(300), 1), Some(200), 1), 30.0);
        // a counter that went back, or no time passed
        assert_eq!(load(700, &e(600, None, 1), None, 1000), 0.0);
        assert_eq!(load(0, &e(600, None, 1), None, 0), 0.0);
    }

    #[test]
    fn a_session_with_several_handles_counts_once() {
        let dir = std::env::temp_dir().join(format!("rstmog-drm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let handle = |pid: u32, fd: u32, target: &str, text: &str| {
            for d in ["fd", "fdinfo"] {
                std::fs::create_dir_all(dir.join(format!("proc/{pid}/{d}"))).unwrap();
            }
            let link = dir.join(format!("proc/{pid}/fd/{fd}"));
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(target, link).unwrap();
            std::fs::write(dir.join(format!("proc/{pid}/fdinfo/{fd}")), text).unwrap();
        };
        let node = "/dev/dri/renderD128";
        handle(10, 3, node, AMD);
        handle(10, 4, node, AMD);
        handle(10, 5, "/tmp/other", &AMD.replace("42", "43"));
        handle(11, 3, "/dev/null", "pos: 0\n");
        let gpu = |kind| GpuInfo {
            pci: Some("0000:6b:00.0".into()),
            driver: "amdgpu".into(),
            kind,
            ..Default::default()
        };
        let mut s = Scanner::default();
        let mut gpus = [gpu(GpuKind::Integrated)];
        s.scan(&dir, &[10, 11, 12], &mut gpus);
        let [c] = gpus[0].clients.as_slice() else {
            panic!("{:?}", gpus[0].clients);
        };
        assert_eq!((c.pid, c.mem_bytes), (10, Some((4120 << 10) + (2 << 20))));
        assert!(c.graphics && !c.video);
        assert_eq!(c.gpu_percent, None, "one reading is not a load");

        // a whole minute of work in far less than a minute
        handle(10, 3, node, &AMD.replace("1000 ns", "60000000000 ns"));
        handle(10, 4, node, &AMD.replace("1000 ns", "60000000000 ns"));
        let mut gpus = [gpu(GpuKind::Discrete)];
        s.scan(&dir, &[10], &mut gpus);
        let _ = std::fs::remove_dir_all(&dir);
        let c = &gpus[0].clients[0];
        assert_eq!((c.gpu_percent, c.dec_percent), (Some(100.0), Some(0.0)));
        assert_eq!(c.mem_bytes, Some(4120 << 10), "a card's own memory only");
    }
}
