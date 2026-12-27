//! Linux `Collector` impl: a thin adapter over the original /proc + /sys
//! collectors. All logic lives in the platform modules (cpu, meminfo,
//! process, …); this only sequences a pass and fills `RawCounters`, so
//! `Sampler` can consume either platform through one trait object.

use std::path::PathBuf;

use crate::platform::{Collector, RawCounters};

pub struct LinuxCollector {
    root: PathBuf,
}

impl LinuxCollector {
    pub fn new() -> Self {
        Self {
            root: PathBuf::from("/"),
        }
    }
}

impl Default for LinuxCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for LinuxCollector {
    fn name(&self) -> &'static str {
        "linux"
    }

    fn sample(&mut self, _now_us: u64) -> RawCounters {
        let root = self.root.as_path();
        let cpu: Vec<(String, crate::cpu::CpuJiffies)> = crate::fs::read_under(root, "proc/stat")
            .ok()
            .map(|text| {
                text.lines()
                    .filter_map(crate::cpu::parse_cpu_line)
                    .map(|j| (j.name.clone(), j))
                    .collect()
            })
            .unwrap_or_default();

        RawCounters {
            cpu,
            mem: crate::meminfo::collect(root).ok(),
            arc: crate::zfs::collect(root),
            load: crate::loadavg::collect_loadavg(root).ok(),
            uptime_s: crate::loadavg::collect_uptime(root).ok(),
            procs: crate::process::list_pids(root)
                .into_iter()
                .filter_map(|pid| crate::process::collect_stat_only(root, pid, 4096).ok())
                .collect(),
            disks: crate::diskstats::collect(root).unwrap_or_default(),
            nets: crate::netdev::collect(root).unwrap_or_default(),
            temps: crate::hwmon::collect(root),
            psi_memory: crate::pressure::collect_pressure(root, "memory")
                .ok()
                .flatten(),
            psi_io: crate::pressure::collect_pressure(root, "io").ok().flatten(),
            sysinfo: crate::sysinfo::collect(root),
            cpu_info: crate::cpuinfo::collect(root).ok(),
        }
    }

    fn set_root(&mut self, root: PathBuf) {
        self.root = root;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Collector;
    use std::path::Path;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!("rstmog-linux-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write(
            &root,
            "proc/stat",
            "cpu  10 0 5 80 5 0 0 0\ncpu0 10 0 5 80 5 0 0 0\nintr 1\n",
        );
        write(
            &root,
            "proc/meminfo",
            "MemTotal: 1000 kB\nMemFree: 200 kB\nMemAvailable: 400 kB\n",
        );
        write(&root, "proc/loadavg", "0.50 0.40 0.30 1/100 9\n");
        write(&root, "proc/uptime", "3600.50 7000.00\n");
        write(&root, "proc/sys/kernel/hostname", "testbox\n");
        write(&root, "proc/sys/kernel/ostype", "Linux\n");
        write(&root, "proc/sys/kernel/osrelease", "6.9.0-test\n");
        write(&root, "etc/os-release", "PRETTY_NAME=\"TestOS 1.2.3\"\n");
        write(
            &root,
            "proc/diskstats",
            "8 0 sda 5494 24 202288 10941 0 0 0 0 0 7194 10941\n",
        );
        write(
            &root,
            "proc/net/dev",
            "Inter-|   Receive                                                |  Transmit\n\
             face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
                lo: 100 1 0 0 0 0 0 0 200 2 0 0 0 0 0 0\n",
        );
        write(
            &root,
            "proc/4321/stat",
            "4321 (my app) S 1 4321 4321 0 -1 4194304 900 0 0 0 11 9 0 0 20 0 3 0 55555 0 100 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        );
        write(
            &root,
            "proc/cpuinfo",
            "processor\t: 0\nmodel name\t: Test CPU\n",
        );
        write(&root, "sys/class/hwmon/hwmon0/name", "k10temp\n");
        write(&root, "sys/class/hwmon/hwmon0/temp1_input", "45000\n");
        write(&root, "sys/class/hwmon/hwmon0/temp1_label", "Tctl\n");
        write(
            &root,
            "proc/spl/kstat/zfs/arcstats",
            "name type data\nsize 4 1073741824\nc_min 4 134217728\nc_max 4 8589934592\n",
        );
        write(
            &root,
            "proc/pressure/memory",
            "some avg10=1.00 avg60=0.50 avg300=0.10 total=1000\nfull avg10=0.20 avg60=0.10 avg300=0.01 total=200\n",
        );
        root
    }

    #[test]
    fn a_fixture_tree_fills_every_raw_slot() {
        let root = fixture();
        let mut c = LinuxCollector::new();
        assert_eq!(c.name(), "linux");
        c.set_root(root.clone());
        let raw = c.sample(0);
        assert_eq!(raw.cpu[0].0, "cpu");
        assert_eq!(raw.cpu[1].0, "cpu0");
        assert_eq!(raw.mem.unwrap().mem_total, 1000);
        assert_eq!(raw.arc.unwrap().size, 1_073_741_824);
        assert!((raw.load.unwrap().one - 0.50).abs() < 1e-9);
        assert!((raw.uptime_s.unwrap() - 3600.50).abs() < 1e-9);
        assert_eq!(raw.procs.len(), 1);
        assert_eq!(raw.procs[0].pid, 4321);
        assert_eq!(raw.disks[0].name, "sda");
        assert_eq!(raw.nets[0].name, "lo");
        assert_eq!(raw.temps[0].label, "Tctl");
        assert!(raw.psi_memory.is_some());
        assert!(raw.psi_io.is_none());
        assert_eq!(raw.sysinfo.hostname, "testbox");
        assert_eq!(raw.cpu_info.unwrap().model, "Test CPU");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_tree_yields_empty_slots_not_a_panic() {
        let mut c = LinuxCollector::new();
        c.set_root(PathBuf::from("/no/such/rstmog-root"));
        let raw = c.sample(0);
        assert!(raw.cpu.is_empty());
        assert!(raw.mem.is_none());
        assert!(raw.arc.is_none());
        assert!(raw.load.is_none());
        assert!(raw.uptime_s.is_none());
        assert!(raw.procs.is_empty());
        assert!(raw.disks.is_empty());
        assert!(raw.nets.is_empty());
        assert!(raw.temps.is_empty());
        assert!(raw.psi_memory.is_none());
        assert_eq!(raw.sysinfo.hostname, "unknown");
        assert!(raw.cpu_info.is_none());
    }
}
