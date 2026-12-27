//! Which disks are running out of room for new files. No root needed.

use super::{
    Volume,
    space::{self, FileRoom},
    volumes,
};
use crate::{diskstats, fs};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct DiskRoom {
    /// Kernel name, which can move to another disk at the next boot.
    pub name: String,
    /// Hardware identity, which stays with the disk.
    pub id: String,
    pub model: Option<String>,
    /// Mounted, writable filesystems that can run out.
    pub rooms: Vec<(Volume, FileRoom)>,
}

impl DiskRoom {
    pub fn title(&self) -> String {
        match &self.model {
            Some(m) => format!("{} ({m})", self.name),
            None => self.name.clone(),
        }
    }
}

/// The identity sysfs publishes for a disk; its kernel name when it has none.
pub fn disk_id(root: &Path, disk: &str) -> String {
    [
        "wwid",
        "device/wwid",
        "serial",
        "device/serial",
        "device/cid",
    ]
    .iter()
    .filter_map(|f| fs::read_under(root, &format!("sys/class/block/{disk}/{f}")).ok())
    // SATA identities are padded with runs of spaces
    .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
    .find(|s| !s.is_empty())
    .unwrap_or_else(|| format!("name:{disk}"))
}

pub fn scan(root: &Path) -> Vec<DiskRoom> {
    collect(root, |v| space::read(root, v).map(|s| s.files))
}

fn collect(root: &Path, read: impl Fn(&Volume) -> Option<FileRoom>) -> Vec<DiskRoom> {
    let mut disks: Vec<DiskRoom> = fs::list_dir_sorted(root, "sys/class/block")
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p.file_name()?.to_str())
        .filter(|n| {
            // md arrays are reached through their member disks
            diskstats::is_physical_candidate(n)
                && !["md", "sr", "fd"].iter().any(|p| n.starts_with(p))
                && !diskstats::is_partition(root, n)
                && fs::read_u64_under(root, &format!("sys/class/block/{n}/size")).unwrap_or(0) > 0
        })
        .map(|n| DiskRoom {
            name: n.to_string(),
            id: disk_id(root, n),
            model: diskstats::read_identity(root, n).model,
            rooms: Vec::new(),
        })
        .collect();
    // A RAID or multi-disk btrfs filesystem is on several disks. Report it
    // once, on the same disk every boot, so silencing that disk sticks.
    disks.sort_by(|a, b| a.id.cmp(&b.id));
    let mut seen: Vec<String> = Vec::new();
    for d in &mut disks {
        for v in volumes::list(root, &d.name) {
            let Some(mount) = v.mounts.first().filter(|m| !seen.contains(m)) else {
                continue;
            };
            seen.push(mount.clone());
            if let Some(room) = read(&v).filter(|r| r.free_percent().is_some()) {
                d.rooms.push((v, room));
            }
        }
    }
    disks.sort_by(|a, b| a.name.cmp(&b.name));
    disks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn disks_are_known_by_hardware_id_and_a_shared_filesystem_counts_once() {
        let root = std::env::temp_dir().join(format!("rstmog-watch-{}", std::process::id()));
        let b = "sys/class/block";
        for (disk, num, id) in [("sda", "8:0", "naa.2"), ("sdb", "8:16", "naa.1")] {
            file(&root, &format!("{b}/{disk}/size"), "2048\n");
            file(&root, &format!("{b}/{disk}/dev"), num);
            file(
                &root,
                &format!("{b}/{disk}/device/wwid"),
                &format!("{id}   X \n"),
            );
            std::fs::create_dir_all(root.join(format!("sys/fs/btrfs/u/devices/{disk}"))).unwrap();
        }
        file(&root, &format!("{b}/sdc/size"), "0\n");
        file(&root, &format!("{b}/md0/size"), "2048\n");
        file(&root, &format!("{b}/loop0/size"), "2048\n");
        file(
            &root,
            "proc/self/mountinfo",
            "30 1 0:30 / /data rw - btrfs /dev/sda rw\n",
        );
        file(&root, "dev/sda", "");
        let room = FileRoom::Metadata {
            total: 100,
            free: 5,
        };
        let got = collect(&root, |_| Some(room));
        let names: Vec<_> = got
            .iter()
            .map(|d| (d.name.as_str(), d.id.as_str(), d.rooms.len()))
            .collect();
        // sdb has the lowest identity, so it carries the filesystem
        assert_eq!(names, [("sda", "naa.2 X", 0), ("sdb", "naa.1 X", 1)]);
        let none = collect(&root, |_| Some(FileRoom::ReadOnly));
        assert!(none.iter().all(|d| d.rooms.is_empty()));
        assert_eq!(disk_id(&root, "sdc"), "name:sdc");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn title_uses_the_model_when_sysfs_has_one() {
        let named = DiskRoom {
            name: "sda".into(),
            id: "naa.1".into(),
            model: Some("Example Disk".into()),
            rooms: Vec::new(),
        };
        assert_eq!(named.title(), "sda (Example Disk)");
        let bare = DiskRoom {
            model: None,
            ..named
        };
        assert_eq!(bare.title(), "sda");
    }
}
