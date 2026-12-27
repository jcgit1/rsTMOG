//! Every text parser has to survive input that is cut short, scrambled or
//! absurdly large. A panic in one would stop the sampler thread and leave
//! the window showing old numbers.
#![cfg(target_os = "linux")]

use std::path::Path;
use tmog_core::*;

/// Repeatable pseudo-random numbers (xorshift).
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

fn damage(good: &[u8], r: &mut Rng) -> Vec<u8> {
    let mut b = good.to_vec();
    for _ in 0..1 + r.below(6) {
        let at = r.below(b.len() + 1);
        match r.below(6) {
            0 => b.truncate(at),
            1 if at < b.len() => b[at] = r.below(256) as u8,
            2 => {
                let odd: &[&[u8]] = &[
                    b"-1",
                    b"NaN",
                    b"inf",
                    b"99999999999999999999999",
                    b"18446744073709551615",
                    b")",
                    b"(",
                    b":",
                    b"\0",
                    b"\n",
                    b" ",
                    "\u{fffd}é".as_bytes(),
                    b"-9223372036854775808",
                ];
                let w = odd[r.below(odd.len())];
                b.splice(at..at, w.iter().copied());
            }
            3 if at < b.len() => {
                b.remove(at);
            }
            4 => {
                let end = (at + r.below(40)).min(b.len());
                let copy = b[at..end].to_vec();
                b.extend(copy);
            }
            _ => {
                // drop a stretch, such as a file changing during the read
                let end = (at + r.below(40)).min(b.len());
                b.drain(at..end);
            }
        }
    }
    b
}

fn try_all(text: &str) {
    for line in text.lines() {
        let _ = cpu::parse_cpu_line(line);
        let _ = diskstats::parse_diskstats_line(line);
        let _ = netdev::parse_netdev_line(line);
        let name = line.split_whitespace().nth(2).unwrap_or(line);
        let _ = diskstats::looks_like_partition(name);
        let _ = diskstats::physical_disk_name(name);
    }
    let _ = cpuinfo::parse_cpuinfo(text);
    let _ = loadavg::parse_loadavg(text);
    let _ = loadavg::parse_uptime(text).map(|u| sysinfo::format_uptime(u as _));
    let _ = meminfo::parse(text);
    let _ = pressure::parse_vmstat(text);
    let _ = pressure::parse_pressure(text);
    let _ = zfs::parse_arcstats(text).map(|a| zfs::reclaimable(&a));
    let _ = gpu::parse_pci_ids(text);
    let _ = drm_clients::parse_fdinfo(text);
    let _ = process::parse_passwd(text);
    let _ = process::parse_cmdline(text.as_bytes());
    let _ = process::parse_last_cpu(text);
    let _ = process::parse_stat_rss_pages(text);
    let _ = process::parse_rss_pages(text);
    if let Ok(mut p) = process::parse_stat(text) {
        process::apply_status(&mut p, text);
        let _ = (p.display_name().len(), p.display_command(200));
    }
}

#[test]
fn parsers_survive_damaged_input() {
    let live = [
        "/proc/stat",
        "/proc/diskstats",
        "/proc/net/dev",
        "/proc/loadavg",
        "/proc/uptime",
        "/proc/meminfo",
        "/proc/vmstat",
        "/proc/pressure/memory",
        "/proc/self/stat",
        "/proc/self/status",
        "/etc/passwd",
    ];
    let mut good: Vec<Vec<u8>> = live
        .iter()
        .filter_map(|p| std::fs::read(Path::new(p)).ok())
        .map(|mut b| {
            b.truncate(1500);
            b
        })
        .collect();
    // and some that no machine is needed for
    good.push(
        b"8 1 sda1 10 0 2048 0 10 0 4096 0 0 0 0\n259 2 nvme0n1p2 1 0 1 0 1 0 1 0 0 0 0".to_vec(),
    );
    good.push(b"7 (tmux: (x) y) S 1 7 7 0 -1 4194304 1 0 1 0 5 5 0 0 20 0 3 0 55 99 12 0 0 0 0 0 0 0 0 0 0 0 0 0 17 3 0 0".to_vec());
    good.push(b"13 1 0x01 123 33456 1 2\nname type data\nsize 4 8589934592\nc_min 4 1\nc_max 4 2\narc_meta_used 4 3".to_vec());
    good.push(b"10de  NVIDIA Corporation\n\t2520  GA106M\n\t\t1043 1a2b  Sub\n1002  AMD".to_vec());
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..40_000 {
        let bytes = damage(&good[round % good.len()], &mut r);
        let text = String::from_utf8_lossy(&bytes);
        let survived = std::panic::catch_unwind(|| try_all(&text)).is_ok();
        assert!(survived, "round {round} panicked on {text:?}");
    }
}
