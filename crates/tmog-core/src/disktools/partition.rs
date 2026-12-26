//! What one partition holds, for the Disks page. No root needed.

use super::{
    space::{self, FileRoom, Space},
    volumes,
};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct Partition {
    /// Empty when unknown. The mounted filesystem's type when it sits
    /// inside LUKS or LVM.
    pub fs_type: String,
    /// Main mount point of each filesystem on the partition; more than one
    /// with LVM.
    pub mounts: Vec<String>,
    /// Further places the same filesystems are mounted.
    pub also_mounted: Vec<String>,
    pub size: u64,
    /// All mounted filesystems together.
    pub space: Option<Space>,
    /// A filesystem here is larger than the partition: it spans devices.
    pub shared: bool,
}

impl Partition {
    pub fn read(root: &Path, kname: &str) -> Partition {
        Self::collect(root, kname, |v| space::read(root, v))
    }

    fn collect(
        root: &Path,
        kname: &str,
        read: impl Fn(&volumes::Volume) -> Option<Space>,
    ) -> Partition {
        let volumes = volumes::list(root, kname);
        let mut p = Partition {
            fs_type: volumes
                .iter()
                .find(|v| v.mounted())
                .or(volumes.first())
                .map(|v| v.fs_type.clone())
                .or_else(|| volumes::udev_fs_type(root, kname))
                .unwrap_or_default(),
            mounts: Vec::new(),
            also_mounted: Vec::new(),
            size: space::capacity(root, kname).unwrap_or(0),
            space: None,
            shared: false,
        };
        for v in &volumes {
            let Some((main, rest)) = v.mounts.split_first() else {
                continue;
            };
            p.mounts.push(main.clone());
            p.also_mounted.extend_from_slice(rest);
            let Some(s) = read(v) else { continue };
            p.shared |= s.total > p.size;
            let sum = p.space.get_or_insert(Space {
                total: 0,
                used: 0,
                available: 0,
                files: FileRoom::Unknown,
            });
            sum.total += s.total;
            sum.used += s.used;
            sum.available += s.available;
        }
        p
    }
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
    fn lvm_adds_up_and_swap_and_unmounted_are_told_apart() {
        let root = std::env::temp_dir().join(format!("rstmog-part-{}", std::process::id()));
        let b = "sys/class/block";
        for (n, num, fs) in [
            ("sda1", "8:1", "LVM2_member"),
            ("sda2", "8:2", "swap"),
            ("sda3", "8:3", "ext4"),
            ("dm-0", "254:0", "ext4"),
            ("dm-1", "254:1", "xfs"),
        ] {
            file(&root, &format!("{b}/{n}/dev"), num);
            file(&root, &format!("{b}/{n}/size"), "2000");
            file(
                &root,
                &format!("run/udev/data/b{num}"),
                &format!("E:ID_FS_TYPE={fs}\n"),
            );
        }
        for dm in ["dm-0", "dm-1"] {
            std::fs::create_dir_all(root.join(format!("{b}/sda1/holders/{dm}"))).unwrap();
        }
        file(
            &root,
            "proc/self/mountinfo",
            "30 1 254:0 / / rw - ext4 /dev/dm-0 rw\n\
             31 30 254:1 / /home rw - xfs /dev/dm-1 rw\n\
             32 30 254:1 /a /srv/a rw - xfs /dev/dm-1 rw\n",
        );
        let read = |_: &volumes::Volume| {
            Some(Space {
                total: 400_000,
                used: 100_000,
                available: 300_000,
                files: FileRoom::NoLimit,
            })
        };
        let p = Partition::collect(&root, "sda1", read);
        assert_eq!(p.mounts, ["/", "/home"]);
        assert_eq!(p.also_mounted, ["/srv/a"]);
        assert_eq!((p.space.unwrap().total, p.shared), (800_000, false));
        let p = Partition::collect(&root, "sda2", read);
        assert_eq!(
            (p.fs_type.as_str(), p.space, p.size),
            ("swap", None, 1_024_000)
        );
        let p = Partition::collect(&root, "sda3", read);
        assert_eq!(
            (p.fs_type.as_str(), p.mounts.len(), p.space),
            ("ext4", 0, None)
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
