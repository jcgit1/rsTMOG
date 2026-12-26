//! Filesystems that live on one physical disk: its partitions, and
//! whatever is stacked on them (LUKS, LVM, md), from sysfs, the udev
//! database and mountinfo. No root needed.

use crate::{diskstats, fs};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsKind {
    /// ext2, ext3, ext4
    Ext,
    Btrfs,
    Xfs,
    Fat,
    /// Anything the block-level tools here do not read.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Kernel name: `nvme0n1p2`, `dm-0`.
    pub kname: String,
    /// Mapper name of a dm device: `luks-root`, `vg-home`.
    pub mapper: Option<String>,
    /// `ext4`, `btrfs`, `crypto_LUKS`, ...; empty when unknown.
    pub fs_type: String,
    pub mounts: Vec<String>,
    pub size_bytes: u64,
}

impl Volume {
    pub fn dev_path(&self) -> String {
        // sysfs writes '/' in a device name as '!'
        format!("/dev/{}", self.kname.replace('!', "/"))
    }

    pub fn kind(&self) -> FsKind {
        match self.fs_type.as_str() {
            "ext2" | "ext3" | "ext4" => FsKind::Ext,
            "btrfs" => FsKind::Btrfs,
            "xfs" => FsKind::Xfs,
            "vfat" | "msdos" => FsKind::Fat,
            _ => FsKind::Other,
        }
    }

    pub fn mounted(&self) -> bool {
        !self.mounts.is_empty()
    }

    /// `nvme0n1p2 (luks-root)  ext4  /`
    pub fn label(&self) -> String {
        let mut s = self.kname.clone();
        if let Some(m) = &self.mapper {
            s.push_str(&format!(" ({m})"));
        }
        s.push_str("  ");
        s.push_str(if self.fs_type.is_empty() {
            "unknown"
        } else {
            &self.fs_type
        });
        s.push_str("  ");
        match self.mounts.as_slice() {
            [] => s.push_str("not mounted"),
            [one] => s.push_str(one),
            [first, rest @ ..] => s.push_str(&format!("{first} +{}", rest.len())),
        }
        s
    }
}

struct Mount {
    kname: String,
    target: String,
    fs_type: String,
}

/// mountinfo writes space, tab, newline and backslash as `\ooo`.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = b
            .get(i + 1..i + 4)
            .filter(|d| b[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)))
            .map(|d| d.iter().fold(0u32, |a, c| a * 8 + u32::from(c - b'0')));
        match octal.and_then(|v| u8::try_from(v).ok()) {
            Some(v) => {
                out.push(v);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mounts(root: &Path) -> Vec<Mount> {
    let text = fs::read_under(root, "proc/self/mountinfo").unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let l: Vec<&str> = left.split_whitespace().collect();
            let mut r = right.split_whitespace();
            let fs_type = r.next()?.to_string();
            let source = unescape(r.next()?);
            // btrfs reports an anonymous 0:N, so fall back to the source
            let by_number = std::fs::canonicalize(root.join("sys/dev/block").join(l.get(2)?))
                .ok()
                .and_then(|p| Some(p.file_name()?.to_str()?.to_string()));
            let kname = by_number.or_else(|| {
                if !source.starts_with("/dev/") {
                    return None;
                }
                diskstats::named_block_node(root, &source).or_else(|| {
                    // /dev/vg/lv is a link to /dev/dm-N
                    let real = std::fs::canonicalize(root.join(&source[1..])).ok()?;
                    Some(real.file_name()?.to_str()?.to_string())
                })
            })?;
            Some(Mount {
                kname,
                target: unescape(l.get(4)?),
                fs_type,
            })
        })
        .collect()
}

/// Filesystem type udev recorded when the device appeared.
pub(super) fn udev_fs_type(root: &Path, kname: &str) -> Option<String> {
    let num = fs::read_under(root, &format!("sys/class/block/{kname}/dev")).ok()?;
    fs::read_under(root, &format!("run/udev/data/b{}", num.trim()))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("E:ID_FS_TYPE=").map(str::to_string))
}

/// Devices in the same mounted btrfs filesystem as `kname`, itself included.
fn btrfs_members(root: &Path, kname: &str) -> Vec<String> {
    for dir in fs::list_dir_sorted(root, "sys/fs/btrfs").unwrap_or_default() {
        let names: Vec<String> = std::fs::read_dir(dir.join("devices"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        if names.iter().any(|n| n == kname) {
            return names;
        }
    }
    vec![kname.to_string()]
}

fn child_names(root: &Path, rel: &str) -> Vec<String> {
    fs::list_dir_sorted(root, rel)
        .unwrap_or_default()
        .iter()
        .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
        .collect()
}

fn walk(root: &Path, kname: &str, mounts: &[Mount], depth: u8, out: &mut Vec<Volume>) {
    if depth == 0 || out.iter().any(|v| v.kname == kname) {
        return;
    }
    let base = format!("sys/class/block/{kname}");
    let mut parts: Vec<String> = child_names(root, &base)
        .into_iter()
        .filter(|n| diskstats::is_partition(root, n))
        .collect();
    parts.sort_by_key(|n| {
        fs::read_u64_under(root, &format!("sys/class/block/{n}/partition")).unwrap_or(0)
    });
    let holders = child_names(root, &format!("{base}/holders"));
    if !parts.is_empty() || !holders.is_empty() {
        for n in parts.iter().chain(&holders) {
            walk(root, n, mounts, depth - 1, out);
        }
        return;
    }
    let members = btrfs_members(root, kname);
    let mine: Vec<&Mount> = mounts
        .iter()
        .filter(|m| members.contains(&m.kname))
        .collect();
    let fs_type = mine
        .first()
        .map(|m| m.fs_type.clone())
        .or_else(|| udev_fs_type(root, kname))
        .unwrap_or_default();
    if fs_type.is_empty() || fs_type == "swap" {
        return;
    }
    let mut targets: Vec<String> = mine.iter().map(|m| m.target.clone()).collect();
    // "/" and other short paths first; bind mounts repeat a target
    targets.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
    targets.dedup();
    out.push(Volume {
        kname: kname.to_string(),
        mapper: fs::read_under(root, &format!("{base}/dm/name"))
            .ok()
            .map(|s| s.trim().to_string()),
        fs_type,
        mounts: targets,
        size_bytes: fs::read_u64_under(root, &format!("{base}/size")).unwrap_or(0) * 512,
    });
}

/// Filesystems on `disk`, in partition order.
pub fn list(root: &Path, disk: &str) -> Vec<Volume> {
    let mut out = Vec::new();
    walk(root, disk, &mounts(root), 8, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Throwaway root with the few files `list` reads.
    struct Tree(PathBuf);
    impl Tree {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "rstmog-vol-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Tree(p)
        }
        fn file(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        fn block(&self, name: &str, num: &str, fs_type: Option<&str>) {
            self.file(&format!("sys/class/block/{name}/dev"), &format!("{num}\n"));
            self.file(&format!("sys/class/block/{name}/size"), "2048\n");
            if let Some(t) = fs_type {
                self.file(
                    &format!("run/udev/data/b{num}"),
                    &format!("E:ID_FS_TYPE={t}\n"),
                );
            }
        }
        fn part(&self, disk: &str, name: &str, index: u32) {
            self.file(
                &format!("sys/class/block/{name}/partition"),
                &index.to_string(),
            );
            std::fs::create_dir_all(self.0.join(format!("sys/class/block/{disk}/{name}"))).unwrap();
        }
    }
    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn luks_root_and_unmounted_partitions_are_listed_swap_is_not() {
        let t = Tree::new();
        t.block("sda", "8:0", None);
        for (n, i, f) in [
            ("sda1", 1, "vfat"),
            ("sda2", 2, "crypto_LUKS"),
            ("sda3", 3, "swap"),
            ("sda10", 10, "xfs"),
        ] {
            t.block(n, &format!("8:{i}"), Some(f));
            t.part("sda", n, i);
        }
        t.block("dm-0", "254:0", Some("ext4"));
        t.file("sys/class/block/dm-0/dm/name", "luks-root\n");
        std::fs::create_dir_all(t.0.join("sys/class/block/sda2/holders/dm-0")).unwrap();
        t.file(
            "proc/self/mountinfo",
            "30 1 254:0 / / rw - ext4 /dev/mapper/luks-root rw\n\
             31 30 8:1 / /boot/my\\040efi rw shared:2 - vfat /dev/sda1 rw\n",
        );
        let v = list(&t.0, "sda");
        let labels: Vec<String> = v.iter().map(Volume::label).collect();
        assert_eq!(
            labels,
            [
                "sda1  vfat  /boot/my efi",
                "dm-0 (luks-root)  ext4  /",
                "sda10  xfs  not mounted"
            ]
        );
        assert_eq!(v[1].kind(), FsKind::Ext);
        assert_eq!(v[1].dev_path(), "/dev/dm-0");
        assert_eq!(v[1].size_bytes, 1 << 20);
    }

    #[test]
    fn btrfs_mounts_come_from_the_source_and_cover_every_member() {
        let t = Tree::new();
        for (d, p, n) in [("sda", "sda1", 1), ("sdb", "sdb1", 17)] {
            t.block(d, &format!("8:{}", n - 1), None);
            t.block(p, &format!("8:{n}"), Some("btrfs"));
            t.part(d, p, 1);
            t.file(&format!("sys/fs/btrfs/uuid/devices/{p}"), "");
        }
        t.file(
            "proc/self/mountinfo",
            "42 1 0:35 /@home /home rw - btrfs /dev/sda1 rw\n\
             43 1 0:35 /@ / rw - btrfs /dev/sda1 rw\n",
        );
        // sdb1 is in use even though no mount names it
        for d in ["sda", "sdb"] {
            assert_eq!(list(&t.0, d)[0].mounts, ["/", "/home"], "{d}");
        }
    }

    #[test]
    fn unescape_only_touches_octal_escapes() {
        assert_eq!(unescape("/a\\040b\\134c"), "/a b\\c");
        assert_eq!(unescape("/a\\9b\\"), "/a\\9b\\");
    }
}
