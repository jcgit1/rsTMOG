//! GPU metrics. NVIDIA cards come from NVML (dlopen'd at runtime — no
//! build-time driver dependency). Integrated and other discrete GPUs come
//! from DRM sysfs (`gpu_busy_percent`, VRAM, hwmon), which is how amdgpu
//! and i915/xe publish the same readings. A missing driver or a missing
//! file is `None`, never a panic.

use crate::fs;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Where the GPU sits. Ryzen iGPUs hang off `0000:00:08.1` and Intel ones
/// off `0000:00:02.0`; a card behind any other bridge is discrete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuKind {
    Integrated,
    Discrete,
    #[default]
    Other,
}

/// One process using the device. Readings the driver does not give, or
/// that need a second look at the counters, are `None`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GpuClient {
    pub pid: u32,
    pub graphics: bool,
    pub compute: bool,
    pub video: bool,
    pub mem_bytes: Option<u64>,
    /// 0..=100
    pub gpu_percent: Option<f64>,
    pub enc_percent: Option<f64>,
    pub dec_percent: Option<f64>,
}

impl GpuClient {
    /// One use by name, several by initials: `graphics`, `G+C`.
    pub fn kind_label(&self) -> String {
        let uses: Vec<&str> = [
            (self.graphics, "graphics"),
            (self.compute, "compute"),
            (self.video, "video"),
        ]
        .iter()
        .filter_map(|(on, name)| on.then_some(*name))
        .collect();
        match uses.as_slice() {
            [] => "-".into(),
            [one] => (*one).into(),
            many => {
                let initials: Vec<_> = many.iter().map(|n| n[..1].to_uppercase()).collect();
                initials.join("+")
            }
        }
    }
}

/// Snapshot of one GPU, NVIDIA or otherwise. Absent readings stay `None`
/// (a laptop fan sensor, an iGPU with no encoder counter).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GpuInfo {
    /// Stable key for history (`0000:01:00.0`, or `nvml:0` when PCI is absent).
    pub id: String,
    pub index: u32,
    pub name: String,
    pub vendor: String,
    pub kind: GpuKind,
    pub driver: String,
    pub pci: Option<String>,
    /// 0..=100 GPU utilization %
    pub busy_percent: Option<f64>,
    /// 0..=100 memory-controller utilization (NVML).
    pub mem_busy_percent: Option<f64>,
    /// MiB
    pub mem_used_mib: Option<u64>,
    pub mem_total_mib: Option<u64>,
    /// GTT / system aperture, MiB (amdgpu).
    pub gtt_used_mib: Option<u64>,
    pub gtt_total_mib: Option<u64>,
    /// MHz
    pub graphics_clock_mhz: Option<u32>,
    pub graphics_clock_max_mhz: Option<u32>,
    pub memory_clock_mhz: Option<u32>,
    /// watts
    pub power_draw_w: Option<f64>,
    pub power_limit_w: Option<f64>,
    pub temp_c: Option<f64>,
    /// 0..=100
    pub fan_percent: Option<f64>,
    pub encoder_percent: Option<f64>,
    pub decoder_percent: Option<f64>,
    /// volts, core rail (vddgfx)
    pub voltage_v: Option<f64>,
    /// "Gen4 x16" or "x16 @ 16.0 GT/s"
    pub pcie: Option<String>,
    /// PCIe traffic, KiB/s (NVML).
    pub pcie_tx_kib_s: Option<u32>,
    pub pcie_rx_kib_s: Option<u32>,
    /// NVML performance state, "P0".."P15".
    pub pstate: Option<String>,
    /// amdgpu `power_dpm_force_performance_level` ("auto", "high", …).
    pub power_profile: Option<String>,
    pub clients: Vec<GpuClient>,
}

impl GpuInfo {
    /// All memory a client's `mem_bytes` can come out of. A built-in GPU
    /// also uses system memory.
    pub fn client_memory_total(&self) -> Option<u64> {
        let shared = match self.kind {
            GpuKind::Integrated => self.gtt_total_mib.unwrap_or(0),
            _ => 0,
        };
        let mib = self.mem_total_mib?.checked_add(shared)?;
        mib.checked_mul(1024 * 1024).filter(|b| *b > 0)
    }
}

/// How far back a process's load is looked up. The driver takes a reading
/// about once a second.
const LOAD_WINDOW_US: u64 = 2_000_000;

/// Opaque NVML handle holder. `new()` returns None when libnvidia-ml
/// cannot be loaded or NVML init fails (no driver, headless CI, etc.).
pub struct Nvml {
    inner: nvml_wrapper::Nvml,
}

impl Nvml {
    /// Try to init NVML; None = no GPU support, callers show dashes.
    pub fn new() -> Option<Nvml> {
        let inner = nvml_wrapper::Nvml::init().ok()?;
        // sanity: count devices; treat error as unsupported
        inner.device_count().ok()?;
        Some(Nvml { inner })
    }

    pub fn device_count(&self) -> u32 {
        self.inner.device_count().unwrap_or(0)
    }

    /// Read one GPU snapshot; per-field failures become None (some
    /// fields are unsupported on some GPUs/drivers).
    pub fn sample(&self, index: u32) -> Option<GpuInfo> {
        use nvml_wrapper::enum_wrappers::device::{Clock, PcieUtilCounter, TemperatureSensor};
        let d = self.inner.device_by_index(index).ok()?;
        let name = d.name().unwrap_or_default();
        let util = d.utilization_rates().ok();
        let busy = util.as_ref().map(|u| u.gpu as f64);
        let mem_busy = util.as_ref().map(|u| u.memory as f64);
        let meminfo = d.memory_info().ok();
        let mem = meminfo.as_ref().map(|i| i.used / (1024 * 1024));
        let total = meminfo.as_ref().map(|i| i.total / (1024 * 1024));
        let gclk = d.clock_info(Clock::Graphics).ok();
        let mclk = d.clock_info(Clock::Memory).ok();
        let draw = d.power_usage().ok().map(|mw| mw as f64 / 1000.0);
        // the limit the driver is actually enforcing (milliwatts)
        let limit = d.enforced_power_limit().ok().map(|mw| mw as f64 / 1000.0);
        let temp = d.temperature(TemperatureSensor::Gpu).ok().map(|t| t as f64);
        let pci_info = d.pci_info().ok();
        let pci = pci_info.as_ref().map(|p| normalize_pci(&p.bus_id));
        let id = pci.clone().unwrap_or_else(|| format!("nvml:{index}"));
        let fan = d.fan_speed(0).ok().map(|p| p as f64);
        let encoder = d.encoder_utilization().ok().map(|u| u.utilization as f64);
        let decoder = d.decoder_utilization().ok().map(|u| u.utilization as f64);
        let link_gen = d.current_pcie_link_gen().ok();
        let width = d.current_pcie_link_width().ok();
        let pcie = match (link_gen, width) {
            (Some(g), Some(w)) => Some(format!("Gen{g} x{w}")),
            (Some(g), None) => Some(format!("Gen{g}")),
            (None, Some(w)) => Some(format!("x{w}")),
            (None, None) => None,
        };
        let pcie_tx = d.pcie_throughput(PcieUtilCounter::Send).ok();
        let pcie_rx = d.pcie_throughput(PcieUtilCounter::Receive).ok();
        let pstate = d.performance_state().ok().map(pstate_label);
        let mut clients = Vec::new();
        if let Ok(list) = d.running_graphics_processes() {
            add_clients(&mut clients, list, |c| c.graphics = true);
        }
        if let Ok(list) = d.running_compute_processes() {
            add_clients(&mut clients, list, |c| c.compute = true);
        }

        Some(GpuInfo {
            id,
            index,
            name,
            vendor: "NVIDIA".into(),
            kind: GpuKind::Discrete,
            driver: "nvidia".into(),
            pci,
            busy_percent: busy,
            mem_busy_percent: mem_busy,
            mem_used_mib: mem,
            mem_total_mib: total,
            graphics_clock_mhz: gclk,
            memory_clock_mhz: mclk,
            power_draw_w: draw,
            power_limit_w: limit,
            temp_c: temp,
            fan_percent: fan,
            encoder_percent: encoder,
            decoder_percent: decoder,
            pcie,
            pcie_tx_kib_s: pcie_tx,
            pcie_rx_kib_s: pcie_rx,
            pstate,
            clients,
            ..GpuInfo::default()
        })
    }

    /// Fill in each client's load. The driver lists only the processes that
    /// did some work since the given time, so the others are at 0.
    pub fn add_client_load(&self, gpus: &mut [GpuInfo]) {
        use nvml_wrapper::error::NvmlError;
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64)
            .saturating_sub(LOAD_WINDOW_US);
        for g in gpus.iter_mut().filter(|g| g.driver == "nvidia") {
            let Ok(d) = self.inner.device_by_index(g.index) else {
                continue;
            };
            let samples = match d.process_utilization_stats(since) {
                Ok(s) => s,
                Err(NvmlError::NotFound) => Vec::new(),
                Err(_) => continue,
            };
            for c in &mut g.clients {
                let newest = samples
                    .iter()
                    .filter(|s| s.pid == c.pid && s.timestamp >= since)
                    .max_by_key(|s| s.timestamp);
                // the driver can return a value that was never set
                let pct = |v: Option<u32>| match v.unwrap_or(0) {
                    v @ 0..=100 => Some(f64::from(v)),
                    _ => None,
                };
                c.gpu_percent = pct(newest.map(|s| s.sm_util));
                c.enc_percent = pct(newest.map(|s| s.enc_util));
                c.dec_percent = pct(newest.map(|s| s.dec_util));
            }
        }
    }

    /// All GPUs.
    pub fn sample_all(&self) -> Vec<GpuInfo> {
        (0..self.device_count())
            .filter_map(|i| self.sample(i))
            .collect()
    }
}

/// A process that does both graphics and compute is in both lists.
fn add_clients(
    out: &mut Vec<GpuClient>,
    list: Vec<nvml_wrapper::struct_wrappers::device::ProcessInfo>,
    mark: impl Fn(&mut GpuClient),
) {
    use nvml_wrapper::enums::device::UsedGpuMemory;
    for p in list {
        let i = out.iter().position(|c| c.pid == p.pid).unwrap_or_else(|| {
            out.push(GpuClient {
                pid: p.pid,
                ..Default::default()
            });
            out.len() - 1
        });
        if let UsedGpuMemory::Used(b) = p.used_gpu_memory {
            out[i].mem_bytes = Some(b);
        }
        mark(&mut out[i]);
    }
}

fn pstate_label(p: nvml_wrapper::enum_wrappers::device::PerformanceState) -> String {
    use nvml_wrapper::enum_wrappers::device::PerformanceState::*;
    match p {
        Zero => "P0",
        One => "P1",
        Two => "P2",
        Three => "P3",
        Four => "P4",
        Five => "P5",
        Six => "P6",
        Seven => "P7",
        Eight => "P8",
        Nine => "P9",
        Ten => "P10",
        Eleven => "P11",
        Twelve => "P12",
        Thirteen => "P13",
        Fourteen => "P14",
        Fifteen => "P15",
        Unknown => "unknown",
    }
    .into()
}

/// NVML devices first (richer), then every other DRM card NVML did not
/// already cover. Discrete cards sort ahead of the integrated one.
pub fn collect(
    root: &Path,
    nvml: Option<&Nvml>,
    pci_names: &HashMap<(u16, u16), String>,
) -> Vec<GpuInfo> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(n) = nvml {
        for g in n.sample_all() {
            if let Some(pci) = &g.pci {
                seen.insert(pci.clone());
            }
            out.push(g);
        }
    }
    let nvml_has_nvidia = !seen.is_empty();
    out.extend(collect_drm(root, pci_names, &seen, nvml_has_nvidia));
    out.sort_by(|a, b| {
        kind_rank(a.kind)
            .cmp(&kind_rank(b.kind))
            .then(a.pci.cmp(&b.pci))
            .then(a.index.cmp(&b.index))
    });
    out
}

/// The card the summary graphs follow: the discrete GPU when there is one.
pub fn primary(gpus: &[GpuInfo]) -> Option<&GpuInfo> {
    gpus.iter()
        .find(|g| g.kind == GpuKind::Discrete)
        .or_else(|| gpus.first())
}

fn kind_rank(k: GpuKind) -> u8 {
    match k {
        GpuKind::Discrete => 0,
        GpuKind::Integrated => 1,
        GpuKind::Other => 2,
    }
}

/// `00000000:01:00.0` and `0000:01:00.0` both become `0000:01:00.0`.
pub fn normalize_pci(raw: &str) -> String {
    let raw = raw.trim().to_ascii_lowercase();
    let mut parts = raw.split(':');
    let Some(dom) = parts.next() else {
        return raw;
    };
    let Some(bus) = parts.next() else {
        return raw;
    };
    let Some(devfn) = parts.next() else {
        return raw;
    };
    if parts.next().is_some() {
        return raw;
    }
    let dom = u32::from_str_radix(dom, 16).unwrap_or(0);
    format!("{dom:04x}:{bus}:{devfn}")
}

pub fn classify_gpu(driver: &str, device_path: &str) -> GpuKind {
    let path = device_path.replace('\\', "/");
    // Intel's built-in GPU always sits at 00:02.0 on the root bus. Arc cards
    // use the same i915/xe drivers but hang off a PCIe bridge, so the driver
    // name alone does not say integrated. Match the device itself, not a
    // parent: on some Xeon boards 00:02.0 is a root port with a card below it.
    if path.trim_end_matches('/').ends_with("/0000:00:02.0") {
        return GpuKind::Integrated;
    }
    if driver == "i915" || driver == "xe" {
        return GpuKind::Discrete;
    }
    // AMD APU graphics is always behind the 00:08.1 bridge.
    if driver == "amdgpu" && path.contains("/0000:00:08.1/") {
        return GpuKind::Integrated;
    }
    if matches!(driver, "nvidia" | "nouveau" | "amdgpu") {
        return GpuKind::Discrete;
    }
    GpuKind::Other
}

/// Parse pci.ids. Vendor lines are four hex digits; device lines are one
/// leading tab. Class lines (`C 03`) are not vendors.
pub fn parse_pci_ids(text: &str) -> HashMap<(u16, u16), String> {
    let mut out = HashMap::new();
    let mut vendor: Option<u16> = None;
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('\t') {
            if rest.starts_with('\t') {
                continue;
            }
            let Some(v) = vendor else { continue };
            let mut parts = rest.splitn(2, char::is_whitespace);
            let Some(dev) = parts.next().and_then(hex4) else {
                continue;
            };
            let name = parts.next().unwrap_or("").trim();
            if !name.is_empty() {
                out.insert((v, dev), name.to_string());
            }
        } else {
            vendor = line.split_whitespace().next().and_then(hex4);
        }
    }
    out
}

pub fn load_pci_names() -> HashMap<(u16, u16), String> {
    for path in ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            return parse_pci_ids(&text);
        }
    }
    HashMap::new()
}

fn hex4(s: &str) -> Option<u16> {
    if s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        u16::from_str_radix(s, 16).ok()
    } else {
        None
    }
}

fn vendor_name(id: u16) -> &'static str {
    match id {
        0x10de => "NVIDIA",
        0x1002 => "AMD",
        0x8086 => "Intel",
        _ => "GPU",
    }
}

fn is_drm_card(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// DRM cards NVML did not already report. `skip_nvidia` drops the nvidia
/// DRM node when NVML already produced a device (sysfs has no busy/VRAM
/// for that driver, so the node would be a second, empty card).
pub fn collect_drm(
    root: &Path,
    pci_names: &HashMap<(u16, u16), String>,
    nvml_pci: &HashSet<String>,
    skip_nvidia: bool,
) -> Vec<GpuInfo> {
    let mut out = Vec::new();
    let cards = fs::list_dir_sorted(root, "sys/class/drm").unwrap_or_default();
    for card in cards {
        let Some(fname) = card.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_drm_card(fname) {
            continue;
        }
        let Some(index) = fname[4..].parse::<u32>().ok() else {
            continue;
        };
        let rel = match card.strip_prefix(root) {
            Ok(p) => p.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        let uevent = fs::read_under(root, &format!("{rel}/device/uevent")).unwrap_or_default();
        let fields = uevent_map(&uevent);
        let driver = fields.get("DRIVER").cloned().unwrap_or_default();
        if skip_nvidia && (driver == "nvidia" || driver == "nouveau") {
            continue;
        }
        let pci = fields.get("PCI_SLOT_NAME").map(|s| normalize_pci(s));
        if let Some(pci) = &pci
            && nvml_pci.contains(pci)
        {
            continue;
        }
        let (vendor_id, device_id) = fields.get("PCI_ID").and_then(|s| parse_pci_id(s)).unzip();
        let dev_path = root.join(&rel).join("device");
        let canon = std::fs::canonicalize(&dev_path).unwrap_or(dev_path);
        let kind = classify_gpu(driver.as_str(), &canon.to_string_lossy());
        let name = match (vendor_id, device_id) {
            (Some(v), Some(d)) => pci_names
                .get(&(v, d))
                .cloned()
                .unwrap_or_else(|| format!("{} {v:04x}:{d:04x}", vendor_name(v))),
            _ => driver.clone(),
        };
        let vendor = vendor_id.map(vendor_name).unwrap_or("").to_string();
        let dev = format!("{rel}/device");
        let busy = read_f64(root, &format!("{dev}/gpu_busy_percent"));
        let mem_used = read_mib(root, &format!("{dev}/mem_info_vram_used"));
        let mem_total = read_mib(root, &format!("{dev}/mem_info_vram_total"));
        let gtt_used = read_mib(root, &format!("{dev}/mem_info_gtt_used"));
        let gtt_total = read_mib(root, &format!("{dev}/mem_info_gtt_total"));
        let hw = read_hwmon(root, &dev);
        let (sclk_star, sclk_max) =
            dpm_clocks(&fs::read_under(root, &format!("{dev}/pp_dpm_sclk")).unwrap_or_default());
        let (mclk_star, _) =
            dpm_clocks(&fs::read_under(root, &format!("{dev}/pp_dpm_mclk")).unwrap_or_default());
        let mut graphics = hw.sclk_mhz.or(sclk_star);
        let mut graphics_max = sclk_max;
        // i915/xe publish MHz directly, not the amdgpu hwmon Hz counter.
        if graphics.is_none() {
            graphics = read_u32(root, &format!("{dev}/gt_cur_freq_mhz"));
        }
        if graphics_max.is_none() {
            graphics_max = read_u32(root, &format!("{dev}/gt_boost_freq_mhz"))
                .or_else(|| read_u32(root, &format!("{dev}/gt_max_freq_mhz")));
        }
        let temp = hw.temp_c;
        let useful = pci.is_some() || busy.is_some() || mem_total.is_some() || temp.is_some();
        if !useful || name.is_empty() {
            continue;
        }
        let speed = fs::read_under(root, &format!("{dev}/current_link_speed")).ok();
        let width = fs::read_under(root, &format!("{dev}/current_link_width")).ok();
        let profile = fs::read_under(root, &format!("{dev}/power_dpm_force_performance_level"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let id = pci.clone().unwrap_or_else(|| format!("{driver}:{index}"));
        out.push(GpuInfo {
            id,
            index,
            name,
            vendor,
            kind,
            driver,
            pci,
            busy_percent: busy,
            mem_used_mib: mem_used,
            mem_total_mib: mem_total,
            gtt_used_mib: gtt_used,
            gtt_total_mib: gtt_total,
            graphics_clock_mhz: graphics,
            graphics_clock_max_mhz: graphics_max,
            memory_clock_mhz: hw.mclk_mhz.or(mclk_star),
            power_draw_w: hw.power_w,
            temp_c: temp,
            voltage_v: hw.voltage_v,
            pcie: pcie_link(speed.as_deref(), width.as_deref()),
            power_profile: profile,
            ..GpuInfo::default()
        });
    }
    out
}

fn parse_pci_id(s: &str) -> Option<(u16, u16)> {
    let (v, d) = s.trim().split_once(':')?;
    Some((hex4(v)?, hex4(d)?))
}

fn uevent_map(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once('=')?;
            Some((k.to_string(), v.trim().to_string()))
        })
        .collect()
}

fn read_f64(root: &Path, rel: &str) -> Option<f64> {
    fs::read_under(root, rel)
        .ok()
        .and_then(|t| t.trim().parse::<f64>().ok())
}

fn read_u32(root: &Path, rel: &str) -> Option<u32> {
    fs::read_u64_under(root, rel).ok().map(|v| v as u32)
}

fn read_mib(root: &Path, rel: &str) -> Option<u64> {
    fs::read_u64_under(root, rel)
        .ok()
        .map(|b| b / (1024 * 1024))
}

struct HwmonSnap {
    temp_c: Option<f64>,
    power_w: Option<f64>,
    sclk_mhz: Option<u32>,
    mclk_mhz: Option<u32>,
    voltage_v: Option<f64>,
}

fn read_hwmon(root: &Path, dev_rel: &str) -> HwmonSnap {
    let mut temps: Vec<(String, f64)> = Vec::new();
    let mut power_w = None;
    let mut power_avg_w: Option<f64> = None;
    let mut sclk_mhz = None;
    let mut mclk_mhz = None;
    let mut vddgfx = None;
    let mut vdd_other = None;
    let chips = fs::list_dir_sorted(root, &format!("{dev_rel}/hwmon")).unwrap_or_default();
    for chip in chips {
        let rel = match chip.strip_prefix(root) {
            Ok(p) => p.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        let entries = fs::list_dir_sorted(root, &rel).unwrap_or_default();
        for path in entries {
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // Many amdgpu dGPUs publish power only as power1_average, not
            // power1_input; take it when no _input reading exists.
            if let Some(stem) = fname.strip_suffix("_average") {
                if stem.starts_with("power")
                    && let Ok(raw) = fs::read_under(root, &format!("{rel}/{fname}"))
                    && let Ok(value) = raw.trim().parse::<f64>()
                {
                    power_avg_w.get_or_insert(value / 1_000_000.0);
                }
                continue;
            }
            if !fname.ends_with("_input") {
                continue;
            }
            let stem = &fname[..fname.len() - "_input".len()];
            let Ok(raw) = fs::read_under(root, &format!("{rel}/{fname}")) else {
                continue;
            };
            let Ok(value) = raw.trim().parse::<f64>() else {
                continue;
            };
            let label = fs::read_under(root, &format!("{rel}/{stem}_label"))
                .ok()
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let label_l = label.to_ascii_lowercase();
            if stem.starts_with("temp") {
                temps.push((label_l, value / 1000.0));
            } else if stem.starts_with("power") {
                // hwmon power is microwatts.
                power_w = Some(value / 1_000_000.0);
            } else if stem.starts_with("freq") {
                let mhz = (value / 1_000_000.0).round() as u32;
                if label_l.contains("mclk") || label_l.contains("mem") {
                    mclk_mhz = Some(mhz);
                } else {
                    sclk_mhz = Some(mhz);
                }
            } else if stem.starts_with("in") {
                let volts = value / 1000.0;
                if label_l.contains("vddgfx") || label_l.contains("vddgc") {
                    vddgfx = Some(volts);
                } else if vdd_other.is_none() {
                    vdd_other = Some(volts);
                }
            }
        }
    }
    HwmonSnap {
        temp_c: pick_temp(&temps),
        power_w: power_w.or(power_avg_w),
        sclk_mhz,
        mclk_mhz,
        voltage_v: vddgfx.or(vdd_other),
    }
}

fn pick_temp(temps: &[(String, f64)]) -> Option<f64> {
    for want in ["junction", "edge", "gpu"] {
        if let Some((_, v)) = temps.iter().find(|(l, _)| l == want) {
            return Some(*v);
        }
    }
    temps.first().map(|(_, v)| *v)
}

/// `(current starred MHz, highest level MHz)` from an amdgpu `pp_dpm_*` file.
pub fn dpm_clocks(text: &str) -> (Option<u32>, Option<u32>) {
    let mut current = None;
    let mut max = None;
    for line in text.lines() {
        let Some(mhz) = line.split_whitespace().find_map(|tok| {
            let tok = tok.trim_end_matches('*');
            let num = tok
                .strip_suffix("Mhz")
                .or_else(|| tok.strip_suffix("MHz"))?;
            num.parse::<u32>().ok()
        }) else {
            continue;
        };
        max = Some(max.map_or(mhz, |m: u32| m.max(mhz)));
        if line.contains('*') {
            current = Some(mhz);
        }
    }
    (current, max)
}

fn pcie_link(speed: Option<&str>, width: Option<&str>) -> Option<String> {
    let speed = speed.map(|s| s.trim().trim_end_matches(" PCIe").trim().to_string());
    let width = width
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match (speed.as_deref(), width.as_deref()) {
        (Some(s), Some(w)) if !s.is_empty() => Some(format!("x{w} @ {s}")),
        (Some(s), None) if !s.is_empty() => Some(s.to_string()),
        (None, Some(w)) => Some(format!("x{w}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvml_init_never_panics() {
        // Whatever this CI/dev box has (or doesn't), Nvml::new() must not
        // panic; with the RTX driver present it should find >=1 GPU.
        let nvml = Nvml::new();
        if let Some(n) = &nvml {
            let gpus = n.sample_all();
            assert!(!gpus.is_empty());
            let g = &gpus[0];
            assert!(!g.name.is_empty());
            if let Some(b) = g.busy_percent {
                assert!((0.0..=100.0).contains(&b));
            }
            if let (Some(u), Some(t)) = (g.mem_used_mib, g.mem_total_mib) {
                assert!(u <= t);
            }
        }
        let names = load_pci_names();
        let gpus = collect(Path::new("/"), nvml.as_ref(), &names);
        let amdgpu = std::fs::read_dir("/sys/class/drm")
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .any(|e| e.path().join("device/gpu_busy_percent").exists());
        if amdgpu && nvml.is_some() {
            assert!(
                gpus.iter().any(|g| g.kind == GpuKind::Integrated),
                "built-in GPU missing: {gpus:?}"
            );
            assert!(
                gpus.iter().any(|g| g.kind == GpuKind::Discrete),
                "discrete GPU missing: {gpus:?}"
            );
            let igpu = gpus.iter().find(|g| g.kind == GpuKind::Integrated).unwrap();
            assert!(igpu.mem_total_mib.unwrap_or(0) > 0, "{igpu:?}");
            assert!(igpu.busy_percent.is_some(), "{igpu:?}");
            assert!(igpu.temp_c.is_some(), "{igpu:?}");
        }
    }

    #[test]
    fn client_kinds_and_memory_total() {
        let mut c = GpuClient::default();
        assert_eq!(c.kind_label(), "-");
        c.compute = true;
        assert_eq!(c.kind_label(), "compute");
        c.graphics = true;
        assert_eq!(c.kind_label(), "G+C");
        let mut g = GpuInfo {
            mem_total_mib: Some(2),
            gtt_total_mib: Some(6),
            kind: GpuKind::Discrete,
            ..Default::default()
        };
        assert_eq!(g.client_memory_total(), Some(2 << 20));
        g.kind = GpuKind::Integrated;
        assert_eq!(g.client_memory_total(), Some(8 << 20));
    }

    #[test]
    fn pci_ids_and_classify() {
        let text = "\
1002  Advanced Micro Devices, Inc. [AMD/ATI]
\t13c0  Granite Ridge [Radeon 610M]
\t\t1462 14a5  ignored subsystem
C 03  Display controller
\t00  VGA compatible controller
10de  NVIDIA Corporation
\t2c18  GB203M [GeForce RTX 5090 Mobile]
";
        let names = parse_pci_ids(text);
        assert_eq!(
            names.get(&(0x1002, 0x13c0)).map(String::as_str),
            Some("Granite Ridge [Radeon 610M]")
        );
        assert_eq!(
            names.get(&(0x10de, 0x2c18)).map(String::as_str),
            Some("GB203M [GeForce RTX 5090 Mobile]")
        );
        assert!(names.keys().all(|(_, d)| *d != 0x0003));
        assert_eq!(normalize_pci("00000000:01:00.0"), "0000:01:00.0");
        assert_eq!(normalize_pci("0000:6B:00.0"), "0000:6b:00.0");
        assert_eq!(
            classify_gpu(
                "amdgpu",
                "/sys/devices/pci0000:00/0000:00:08.1/0000:6b:00.0"
            ),
            GpuKind::Integrated
        );
        assert_eq!(
            classify_gpu(
                "nvidia",
                "/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0"
            ),
            GpuKind::Discrete
        );
        assert_eq!(
            classify_gpu("i915", "/sys/devices/pci0000:00/0000:00:02.0"),
            GpuKind::Integrated
        );
        // Intel Arc (A380 etc.) behind a bridge is discrete, on either driver,
        // even when the bridge above it is 00:02.0.
        assert_eq!(
            classify_gpu("xe", "/sys/devices/pci0000:00/0000:00:02.0/0000:01:00.0"),
            GpuKind::Discrete
        );
        assert_eq!(
            classify_gpu(
                "i915",
                "/sys/devices/pci0000:80/0000:80:03.0/0000:83:00.0/0000:84:00.0"
            ),
            GpuKind::Discrete
        );
        assert_eq!(
            classify_gpu("xe", "/sys/devices/pci0000:00/0000:00:01.0/0000:03:00.0"),
            GpuKind::Discrete
        );
        let (cur, max) = dpm_clocks("0: 600Mhz *\n1: 700Mhz \n2: 2200Mhz \n");
        assert_eq!(cur, Some(600));
        assert_eq!(max, Some(2200));
    }

    #[test]
    fn drm_fixture_reads_integrated_and_skips_virtual() {
        let dir = std::env::temp_dir().join(format!("rstmog-gpu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pci = dir.join("sys/devices/pci0000:00/0000:00:08.1/0000:6b:00.0");
        let card = pci.join("drm/card1");
        std::fs::create_dir_all(&card).unwrap();
        std::fs::create_dir_all(dir.join("sys/class/drm")).unwrap();
        std::os::unix::fs::symlink("../..", card.join("device")).unwrap();
        std::os::unix::fs::symlink(
            "../../devices/pci0000:00/0000:00:08.1/0000:6b:00.0/drm/card1",
            dir.join("sys/class/drm/card1"),
        )
        .unwrap();
        let write = |rel: &str, body: &str| {
            let path = pci.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, body).unwrap();
        };
        write(
            "uevent",
            "DRIVER=amdgpu\nPCI_ID=1002:13C0\nPCI_SLOT_NAME=0000:6b:00.0\n",
        );
        write("gpu_busy_percent", "7\n");
        write("mem_info_vram_used", "1073741824\n");
        write("mem_info_vram_total", "2147483648\n");
        write("mem_info_gtt_used", "1048576\n");
        write("mem_info_gtt_total", "2097152\n");
        write("pp_dpm_sclk", "0: 600Mhz *\n1: 2200Mhz \n");
        write("pp_dpm_mclk", "0: 1000Mhz \n1: 2800Mhz *\n");
        write("current_link_speed", "16.0 GT/s PCIe\n");
        write("current_link_width", "16\n");
        write("power_dpm_force_performance_level", "auto\n");
        write("hwmon/hwmon0/temp1_input", "63000\n");
        write("hwmon/hwmon0/temp1_label", "edge\n");
        write("hwmon/hwmon0/power1_input", "91000\n");
        write("hwmon/hwmon0/power1_label", "PPT\n");
        write("hwmon/hwmon0/freq1_input", "1400000000\n");
        write("hwmon/hwmon0/freq1_label", "sclk\n");
        write("hwmon/hwmon0/in0_input", "1275\n");
        write("hwmon/hwmon0/in0_label", "vddgfx\n");
        // virtual display: no PCI id, no counters — must not appear
        let evdi = dir.join("sys/class/drm/card2/device");
        std::fs::create_dir_all(&evdi).unwrap();
        std::fs::write(evdi.join("uevent"), "DRIVER=evdi\n").unwrap();

        let mut names = HashMap::new();
        names.insert((0x1002, 0x13c0), "Granite Ridge [Radeon 610M]".into());
        let gpus = collect_drm(&dir, &names, &HashSet::new(), false);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(gpus.len(), 1, "{gpus:?}");
        let g = &gpus[0];
        assert_eq!(g.name, "Granite Ridge [Radeon 610M]");
        assert_eq!(g.kind, GpuKind::Integrated);
        assert_eq!(g.pci.as_deref(), Some("0000:6b:00.0"));
        assert_eq!(g.busy_percent, Some(7.0));
        assert_eq!(g.mem_used_mib, Some(1024));
        assert_eq!(g.mem_total_mib, Some(2048));
        assert_eq!(g.gtt_used_mib, Some(1));
        assert_eq!(g.gtt_total_mib, Some(2));
        assert_eq!(g.graphics_clock_mhz, Some(1400));
        assert_eq!(g.graphics_clock_max_mhz, Some(2200));
        assert_eq!(g.memory_clock_mhz, Some(2800));
        assert_eq!(g.temp_c, Some(63.0));
        assert!((g.power_draw_w.unwrap() - 0.091).abs() < 1e-6);
        assert!((g.voltage_v.unwrap() - 1.275).abs() < 1e-6);
        assert_eq!(g.pcie.as_deref(), Some("x16 @ 16.0 GT/s"));
        assert_eq!(g.power_profile.as_deref(), Some("auto"));
    }

    #[test]
    fn drm_fixture_discrete_amd_power_from_average() {
        let dir = std::env::temp_dir().join(format!("rstmog-gpu-avg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pci = dir.join("sys/devices/pci0000:00/0000:00:01.1/0000:03:00.0");
        let card = pci.join("drm/card0");
        std::fs::create_dir_all(&card).unwrap();
        std::fs::create_dir_all(dir.join("sys/class/drm")).unwrap();
        std::os::unix::fs::symlink("../..", card.join("device")).unwrap();
        std::os::unix::fs::symlink(
            "../../devices/pci0000:00/0000:00:01.1/0000:03:00.0/drm/card0",
            dir.join("sys/class/drm/card0"),
        )
        .unwrap();
        let write = |rel: &str, body: &str| {
            let path = pci.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        write(
            "uevent",
            "DRIVER=amdgpu\nPCI_ID=1002:744C\nPCI_SLOT_NAME=0000:03:00.0\n",
        );
        write("gpu_busy_percent", "12\n");
        write("hwmon/hwmon3/power1_average", "45000000\n");
        write("hwmon/hwmon3/temp1_input", "50000\n");

        let gpus = collect_drm(&dir, &HashMap::new(), &HashSet::new(), false);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(gpus.len(), 1, "{gpus:?}");
        let g = &gpus[0];
        assert_eq!(g.kind, GpuKind::Discrete);
        assert_eq!(g.name, "AMD 1002:744c");
        assert!((g.power_draw_w.unwrap() - 45.0).abs() < 1e-6, "{g:?}");
    }
}
