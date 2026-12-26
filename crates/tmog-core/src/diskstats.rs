//! `/proc/diskstats` + `/sys/class/block`: per-device counters, identity,
//! and physical-disk filtering.

use crate::fs;
use std::path::Path;

/// One diskstats line. Counters are cumulative; bytes fields are sectors
/// × 512 (the kernel's fixed unit, regardless of physical sector size).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskCounters {
    pub name: String,
    pub reads: u64,
    pub read_bytes: u64,
    pub writes: u64,
    pub write_bytes: u64,
    /// ms spent doing I/O (field 10, "busy time") — util% = delta/elapsed_ms
    pub busy_ms: u64,
}

/// Parse one `/proc/diskstats` line. Old kernels have 14 fields, modern
/// 18+; we take the first 10 and tolerate the rest. Field indices follow
/// the kernel docs (0-based): f[3]=reads completed, f[5]=sectors read,
/// f[7]=writes completed, f[9]=sectors written, f[12]=ms doing I/O.
/// Sectors are always 512 bytes regardless of physical sector size.
pub fn parse_diskstats_line(line: &str) -> Option<DiskCounters> {
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() < 14 {
        return None;
    }
    let n = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    Some(DiskCounters {
        name: f[2].to_string(),
        reads: n(3),
        read_bytes: n(5).saturating_mul(512),
        writes: n(7),
        write_bytes: n(9).saturating_mul(512),
        busy_ms: n(12),
    })
}

/// Devices that are not physical disks and should not get a graph:
/// loop/ram/zram/zd (zvols)/dm mappings are excluded by the GUI layer.
pub fn is_physical_candidate(name: &str) -> bool {
    !name.starts_with("loop")
        && !name.starts_with("ram")
        && !name.starts_with("zram")
        && !name.starts_with("zd")
        && !name.starts_with("dm-")
}

/// Heuristic partition test on the name: sdXN (letter + digits), nvmeXnYpZ,
/// mmcblkXpY, vdaN. Used when sysfs `partition` link is unavailable.
pub fn looks_like_partition(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("mmcblk") {
        // mmcblk0p2; bare mmcblk0 is the disk
        return rest.contains('p');
    }
    if let Some(rest) = name.strip_prefix("nvme") {
        // nvme0n1p1 → 'p' followed by digits, with a non-empty head;
        // nvme0n1 has no 'p' → false
        match rest.rfind('p') {
            Some(pidx) => {
                let tail = &rest[pidx + 1..];
                pidx > 0 && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit())
            }
            None => false,
        }
    } else if let Some(rest) = name
        .strip_prefix("sd")
        .or(name.strip_prefix("vd"))
        .or(name.strip_prefix("hd"))
    {
        // sda1 / vda2: at least one non-digit letter then all digits.
        // "da1" for sda1: split at first digit, head letters, tail digits.
        match rest.find(|c: char| c.is_ascii_digit()) {
            Some(i) if i > 0 => rest[i..].bytes().all(|b| b.is_ascii_digit()),
            _ => false,
        }
    } else {
        false
    }
}

/// sysfs identity for one block device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskIdentity {
    pub model: Option<String>,
    /// 0 = SSD/NVMe, 1 = rotational
    pub rotational: Option<u64>,
    /// a partition; model and type above are its disk's
    pub partition: bool,
}

/// Model and SSD/HDD type. sysfs publishes both on the whole disk only, so
/// a partition reports its parent's.
pub fn read_identity(sysfs_root: &Path, name: &str) -> DiskIdentity {
    let disk = whole_disk(sysfs_root, name);
    let rel = |f: &str| format!("sys/class/block/{disk}/{f}");
    // nvme devices keep model under device/model; SATA under device/model too
    let model = fs::read_under(sysfs_root, &rel("device/model"))
        .or_else(|_| fs::read_under(sysfs_root, &rel("device/../device/model")))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    DiskIdentity {
        model,
        rotational: fs::read_u64_under(sysfs_root, &rel("queue/rotational")).ok(),
        partition: is_partition(sysfs_root, name),
    }
}

/// Whole disk that owns `name`. A partition (`nvme1n1p2`, `sda1`) maps to
/// its disk; a disk name is returned unchanged. Rates are sampled on the
/// disk, not the partition.
pub fn physical_disk_name(name: &str) -> String {
    if !looks_like_partition(name) {
        return name.to_string();
    }
    if (name.starts_with("nvme") || name.starts_with("mmcblk"))
        && let Some(idx) = name.rfind('p')
    {
        let tail = &name[idx + 1..];
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            return name[..idx].to_string();
        }
    }
    let bare = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if bare.is_empty() {
        name.to_string()
    } else {
        bare.to_string()
    }
}

/// Whole disk that owns `name`, from sysfs: a partition's directory sits
/// inside its disk's. Falls back to the name when sysfs has no such node.
fn whole_disk(root: &Path, name: &str) -> String {
    if !block_node_exists(root, name) {
        return physical_disk_name(name);
    }
    if !is_partition(root, name) {
        return name.to_string();
    }
    std::fs::canonicalize(root.join("sys/class/block").join(name))
        .ok()
        .and_then(|p| Some(p.parent()?.file_name()?.to_str()?.to_string()))
        .filter(|parent| block_node_exists(root, parent))
        .unwrap_or_else(|| physical_disk_name(name))
}

fn block_node_exists(root: &Path, name: &str) -> bool {
    root.join("sys/class/block").join(name).exists()
}

/// Source device of the `/` mount in `/proc/mounts` text. The last entry
/// wins, since a later mount covers an earlier one. Roots that are not a
/// `/dev` node (overlay, tmpfs, zfs) yield None.
fn root_mount_source(mounts: &str) -> Option<&str> {
    mounts
        .lines()
        .rev()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let dev = parts.next()?;
            (parts.next()? == "/").then_some(dev)
        })
        .filter(|dev| dev.starts_with("/dev/"))
}

/// Kernel name for a `/dev/NAME` or `/dev/mapper/NAME` path.
pub(crate) fn named_block_node(root: &Path, dev: &str) -> Option<String> {
    let name = dev.rsplit('/').next().filter(|n| !n.is_empty())?;
    if dev.strip_prefix("/dev/") == Some(name) && block_node_exists(root, name) {
        return Some(name.to_string());
    }
    if dev.starts_with("/dev/mapper/") {
        for node in fs::list_dir_sorted(root, "sys/class/block").unwrap_or_default() {
            let matches = std::fs::read_to_string(node.join("dm/name"))
                .is_ok_and(|dm_name| dm_name.trim() == name);
            if matches {
                return Some(node.file_name()?.to_str()?.to_string());
            }
        }
    }
    None
}

/// Kernel name (`dm-0`, `nvme1n1p2`) for a `/dev/...` path. diskstats and
/// sysfs only know kernel names; `/dev/mapper/luks-...` and
/// `/dev/mapper/vg-root` are udev names for a `dm-N` node.
fn kernel_block_name(root: &Path, dev: &str) -> Option<String> {
    if let Some(name) = named_block_node(root, dev) {
        return Some(name);
    }
    // /dev/root, /dev/vg/lv, ...: ask the kernel which device number is
    // mounted. btrfs reports an anonymous 0:N here, which has no node.
    let mountinfo = fs::read_under(root, "proc/self/mountinfo").ok()?;
    let dev_num = mountinfo.lines().rev().find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (*f.get(4)? == "/").then(|| f[2].to_string())
    })?;
    fs::read_under(root, &format!("sys/dev/block/{dev_num}/uevent"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("DEVNAME=").map(str::to_string))
}

/// Whole disks underneath `name`: through device-mapper layers (LUKS, LVM)
/// via `slaves/`, then from partition to disk. Other stacked devices such
/// as `md0` keep their own counters and are left as they are.
fn backing_disks(root: &Path, name: &str, depth: u8, out: &mut Vec<String>) {
    let slaves = if name.starts_with("dm-") && depth > 0 {
        fs::list_dir_sorted(root, &format!("sys/class/block/{name}/slaves")).unwrap_or_default()
    } else {
        Vec::new()
    };
    if slaves.is_empty() {
        let disk = whole_disk(root, name);
        if !out.contains(&disk) {
            out.push(disk);
        }
        return;
    }
    for s in slaves.iter().filter_map(|p| p.file_name()?.to_str()) {
        backing_disks(root, s, depth - 1, out);
    }
}

/// Diskstats name whose rates stand for `/`: the disk under it, or the
/// mapped device itself when it spans several disks (LVM over two drives).
/// None when `/` is not on a block device.
pub fn root_disk(root: &Path) -> Option<String> {
    let mounts = fs::read_under(root, "proc/mounts").ok()?;
    let dev = root_mount_source(&mounts)?;
    let Some(name) = kernel_block_name(root, dev) else {
        // No sysfs to ask: a plain /dev/sda1 still names its disk.
        let name = dev.strip_prefix("/dev/")?;
        return (!name.contains('/') && is_physical_candidate(name))
            .then(|| physical_disk_name(name));
    };
    let mut disks = Vec::new();
    backing_disks(root, &name, 8, &mut disks);
    match disks.as_slice() {
        [one] => Some(one.clone()),
        _ => Some(name),
    }
}

/// True when the device has a `partition` attribute (it IS a partition).
pub fn is_partition(sysfs_root: &Path, name: &str) -> bool {
    fs::read_u64_under(sysfs_root, &format!("sys/class/block/{name}/partition")).unwrap_or(0) != 0
}

/// Read and parse all diskstats lines under `root`.
pub fn collect(root: &Path) -> Result<Vec<DiskCounters>, String> {
    let text =
        fs::read_under(root, "proc/diskstats").map_err(|e| format!("read diskstats: {e}"))?;
    Ok(text.lines().filter_map(parse_diskstats_line).collect())
}

/// util% between samples: busy_ms delta over wall-clock elapsed ms,
/// clamped 0..100 (a device can appear >100% momentarily with queued I/O).
pub fn util_percent(prev_busy_ms: u64, now_busy_ms: u64, elapsed_ms: u64) -> Option<f64> {
    if elapsed_ms == 0 {
        return None;
    }
    let d = now_busy_ms.saturating_sub(prev_busy_ms);
    Some((d as f64 * 100.0 / elapsed_ms as f64).clamp(0.0, 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NVME: &str = "259 0 nvme1n1 330806 40672 29025589 189005 299859 96179 10788918 492436 0 178017 684999 684 0 10468704 1629 2745 1929";
    const OLD_FMT: &str = "8 0 sda 5494 24 202288 10941 0 0 0 0 0 7194 10941";

    #[test]
    fn root_mount_maps_to_the_physical_disk() {
        assert_eq!(physical_disk_name("nvme1n1p2"), "nvme1n1");
        assert_eq!(physical_disk_name("nvme0n1"), "nvme0n1");
        assert_eq!(physical_disk_name("sda1"), "sda");
        assert_eq!(physical_disk_name("mmcblk0p2"), "mmcblk0");
    }

    #[test]
    fn root_mount_source_is_the_last_root_entry() {
        let mounts = "\
/dev/nvme1n1p1 /boot ext4 rw 0 0
rootfs / rootfs rw 0 0
/dev/nvme1n1p2 / btrfs rw,relatime 0 0
";
        assert_eq!(root_mount_source(mounts), Some("/dev/nvme1n1p2"));
        assert_eq!(root_mount_source("overlay / overlay rw 0 0"), None);
        assert_eq!(root_mount_source("/dev/sda1 /home ext4 rw 0 0"), None);
    }

    /// Throwaway `/proc` + `/sys` tree with the kernel's symlink layout.
    struct Tree(std::path::PathBuf);

    impl Tree {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("rstmog-disk-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("sys/class/block")).unwrap();
            Tree(dir)
        }
        fn write(&self, rel: &str, body: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        fn node(&self, name: &str, device_dir: &str) {
            let dir = format!("sys/devices/{device_dir}");
            std::fs::create_dir_all(self.0.join(&dir)).unwrap();
            std::os::unix::fs::symlink(
                self.0.join(&dir),
                self.0.join("sys/class/block").join(name),
            )
            .unwrap();
        }
        fn disk(&self, name: &str, model: &str, rotational: &str, partitions: u32) {
            self.node(name, &format!("pci/{name}"));
            self.write(&format!("sys/devices/pci/{name}/device/model"), model);
            self.write(
                &format!("sys/devices/pci/{name}/queue/rotational"),
                rotational,
            );
            let sep = if name.ends_with(|c: char| c.is_ascii_digit()) {
                "p"
            } else {
                ""
            };
            for i in 1..=partitions {
                let part = format!("{name}{sep}{i}");
                self.node(&part, &format!("pci/{name}/{part}"));
                self.write(
                    &format!("sys/devices/pci/{name}/{part}/partition"),
                    &format!("{i}\n"),
                );
            }
        }
        fn dm(&self, name: &str, dm_name: &str, slaves: &[&str]) {
            self.node(name, &format!("virtual/block/{name}"));
            self.write(
                &format!("sys/devices/virtual/block/{name}/dm/name"),
                &format!("{dm_name}\n"),
            );
            for s in slaves {
                self.write(&format!("sys/devices/virtual/block/{name}/slaves/{s}"), "");
            }
        }
        fn root_disk(&self, mounts: &str) -> Option<String> {
            self.write("proc/mounts", mounts);
            root_disk(&self.0)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Layout from a Debian 13 report: LUKS root and LUKS home on two
    /// partitions of the second NVMe drive. The Summary page looked up the
    /// `luks-...` name, which diskstats never lists, and printed dashes.
    #[test]
    fn luks_root_maps_to_the_disk_underneath() {
        let t = Tree::new("luks");
        t.disk("nvme0n1", "KINGSTON SNV3S500G\n", "0\n", 3);
        t.disk("nvme1n1", "SPCC M.2 PCIe SSD       \n", "0\n", 4);
        t.dm("dm-0", "luks-root", &["nvme1n1p3"]);
        t.dm("dm-1", "luks-home", &["nvme1n1p4"]);
        let mounts = "\
/dev/mapper/luks-root / ext4 rw,lazytime,noatime 0 0
/dev/nvme1n1p2 /boot ext4 rw,lazytime,noatime 0 0
/dev/mapper/luks-home /home ext4 rw,lazytime,noatime 0 0
";
        assert_eq!(t.root_disk(mounts).as_deref(), Some("nvme1n1"));
        // unencrypted roots keep working
        assert_eq!(
            t.root_disk("/dev/nvme0n1p3 / ext4 rw 0 0\n").as_deref(),
            Some("nvme0n1")
        );
        assert_eq!(t.root_disk("overlay / overlay rw 0 0\n"), None);
        // a mapper name nothing in sysfs claims is not a disk we can show
        assert_eq!(t.root_disk("/dev/mapper/gone / ext4 rw 0 0\n"), None);
    }

    #[test]
    fn stacked_and_spanning_roots() {
        let t = Tree::new("stacked");
        t.disk("sda", "Disk A\n", "1\n", 2);
        t.disk("sdb", "Disk B\n", "1\n", 1);
        // LVM on LUKS on sda2
        t.dm("dm-0", "crypt", &["sda2"]);
        t.dm("dm-1", "vg-root", &["dm-0"]);
        // one volume over both drives has no single disk under it
        t.dm("dm-2", "vg-span", &["sda1", "sdb1"]);
        // two partitions of the same drive do
        t.dm("dm-3", "vg-same", &["sda1", "sda2"]);
        let root = |name: &str| t.root_disk(&format!("/dev/mapper/{name} / ext4 rw 0 0\n"));
        assert_eq!(root("vg-root").as_deref(), Some("sda"));
        assert_eq!(root("vg-span").as_deref(), Some("dm-2"));
        assert_eq!(root("vg-same").as_deref(), Some("sda"));

        // software RAID keeps its own counters
        t.node("md0", "virtual/block/md0");
        t.write("sys/devices/virtual/block/md0/slaves/sda1", "");
        assert_eq!(
            t.root_disk("/dev/md0 / ext4 rw 0 0\n").as_deref(),
            Some("md0")
        );

        // /dev/root is not a node; the mounted device number is
        t.write(
            "proc/self/mountinfo",
            "37 2 8:17 / / rw,noatime - ext4 /dev/root rw\n",
        );
        t.write("sys/dev/block/8:17/uevent", "MAJOR=8\nDEVNAME=sdb1\n");
        assert_eq!(
            t.root_disk("/dev/root / ext4 rw 0 0\n").as_deref(),
            Some("sdb")
        );
    }

    #[test]
    fn partitions_take_model_and_type_from_their_disk() {
        let t = Tree::new("identity");
        t.disk("nvme1n1", "SPCC M.2 PCIe SSD       \n", "0\n", 4);
        // xvda1 is a partition the name heuristic does not know
        t.disk("xvda", "Xen disk\n", "1\n", 1);
        for name in ["nvme1n1", "nvme1n1p1", "nvme1n1p4"] {
            let id = read_identity(&t.0, name);
            assert_eq!(id.model.as_deref(), Some("SPCC M.2 PCIe SSD"), "{name}");
            assert_eq!(id.rotational, Some(0), "{name}");
        }
        let id = read_identity(&t.0, "xvda1");
        assert_eq!(id.model.as_deref(), Some("Xen disk"));
        assert_eq!(id.rotational, Some(1));
    }

    #[test]
    fn parses_modern_and_old_lines() {
        let d = parse_diskstats_line(NVME).unwrap();
        assert_eq!(d.name, "nvme1n1");
        assert_eq!(d.reads, 330806);
        assert_eq!(d.read_bytes, 29025589 * 512);
        assert_eq!(d.writes, 299859);
        assert_eq!(d.write_bytes, 10788918 * 512);
        assert_eq!(d.busy_ms, 178017);
        let o = parse_diskstats_line(OLD_FMT).unwrap();
        assert_eq!(o.name, "sda");
        assert_eq!(o.busy_ms, 7194);
    }

    #[test]
    fn rejects_junk() {
        assert!(parse_diskstats_line("").is_none());
        assert!(parse_diskstats_line("8 0 sda 1 2 3").is_none());
    }

    #[test]
    fn physical_filtering() {
        assert!(is_physical_candidate("nvme0n1"));
        assert!(is_physical_candidate("sda"));
        assert!(!is_physical_candidate("loop0"));
        assert!(!is_physical_candidate("zram0"));
        assert!(!is_physical_candidate("zd0"));
        assert!(!is_physical_candidate("dm-0"));
    }

    #[test]
    fn partition_name_heuristic() {
        assert!(looks_like_partition("sda1"));
        assert!(looks_like_partition("sdb12"));
        assert!(looks_like_partition("nvme0n1p1"));
        assert!(looks_like_partition("vda2"));
        assert!(looks_like_partition("mmcblk0p2"));
        assert!(!looks_like_partition("sda"));
        assert!(!looks_like_partition("nvme0n1"));
        assert!(!looks_like_partition("nvme1n1")); // no pXX
        assert!(!looks_like_partition("zram0"));
    }

    #[test]
    fn util_math() {
        assert_eq!(util_percent(100, 250, 1000), Some(15.0));
        assert_eq!(util_percent(100, 100, 1000), Some(0.0));
        assert_eq!(util_percent(0, 2000, 1000), Some(100.0)); // clamped
        assert_eq!(util_percent(0, 10, 0), None);
    }

    #[test]
    fn identity_and_partition_from_fixture() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let id = read_identity(&root, "nvme0n1");
        assert_eq!(id.model.as_deref(), Some("Test SSD 9900"));
        assert_eq!(id.rotational, Some(0));
        assert!(!is_partition(&root, "nvme0n1"));
        assert!(is_partition(&root, "nvme0n1p1"));
        // unknown device → all None
        let u = read_identity(&root, "nonexistent");
        assert_eq!(
            u,
            DiskIdentity {
                model: None,
                rotational: None,
                partition: false,
            }
        );
    }
}
