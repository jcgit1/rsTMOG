//! Capacity, free space and free inodes, from statvfs. No root needed.

use super::{Volume, group_digits};
use crate::fs;
use std::ffi::{CString, c_ulong};
use std::path::Path;

/// glibc `struct statvfs` on 64-bit Linux.
#[repr(C)]
#[derive(Default)]
struct StatVfs {
    bsize: c_ulong,
    frsize: c_ulong,
    blocks: u64,
    bfree: u64,
    bavail: u64,
    files: u64,
    ffree: u64,
    favail: u64,
    fsid: c_ulong,
    flag: c_ulong,
    namemax: c_ulong,
    spare: [i32; 6],
}

unsafe extern "C" {
    fn statvfs(path: *const std::ffi::c_char, buf: *mut StatVfs) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub used: u64,
    /// What an ordinary user can still write; excludes the root reserve.
    pub available: u64,
    /// Total and free; None when the filesystem has no fixed number
    /// (btrfs, FAT).
    pub inodes: Option<(u64, u64)>,
}

impl Space {
    /// Same basis as `df`: the root reserve counts as neither.
    pub fn free_percent(&self) -> Option<f64> {
        percent(self.available, self.used + self.available)
    }

    pub fn inodes_free_percent(&self) -> Option<f64> {
        self.inodes.and_then(|(total, free)| percent(free, total))
    }
}

fn percent(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| part as f64 * 100.0 / whole as f64)
}

pub fn read(mount: &str) -> Option<Space> {
    let path = CString::new(mount).ok()?;
    let mut s = StatVfs::default();
    // SAFETY: `path` is NUL-terminated and `s` matches the C struct.
    if unsafe { statvfs(path.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let unit = s.frsize;
    Some(Space {
        total: s.blocks * unit,
        used: s.blocks.saturating_sub(s.bfree) * unit,
        available: s.bavail * unit,
        inodes: (s.files > 0).then_some((s.files, s.ffree)),
    })
}

/// Size of a whole disk, in bytes.
pub fn capacity(root: &Path, disk: &str) -> Option<u64> {
    let sectors = fs::read_u64_under(root, &format!("sys/class/block/{disk}/size")).ok()?;
    Some(sectors * 512)
}

/// `1,863.0 GiB`
pub fn gib(bytes: u64) -> String {
    let tenths = (bytes as f64 / (1u64 << 30) as f64 * 10.0).round() as u64;
    format!("{}.{} GiB", group_digits(tenths / 10), tenths % 10)
}

/// Free share of the disk's mounted filesystems together. None when
/// nothing is mounted or a filesystem spans several disks, since its
/// free space then says nothing about this one.
pub fn disk_free_percent(list: &[(Volume, Option<Space>)]) -> Option<f64> {
    let (mut free, mut whole) = (0, 0);
    for (v, s) in list {
        let Some(s) = s else { continue };
        if s.total > v.size_bytes {
            return None;
        }
        free += s.available;
        whole += s.used + s.available;
    }
    percent(free, whole)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_df() {
        let s = read("/").unwrap();
        let out = std::process::Command::new("df")
            .args(["-B1", "--output=size,itotal", "/"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let n: Vec<&str> = text.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(n[0], s.total.to_string());
        assert_eq!(n[1].parse().unwrap_or(0), s.inodes.map_or(0, |i| i.0));
        assert!(read("/no/such/mount").is_none());
    }

    #[test]
    fn percentages_and_sizes() {
        let s = |total, used, available| Space {
            total,
            used,
            available,
            inodes: Some((1000, 900)),
        };
        // 5% root reserve: full for users means 0% free
        assert_eq!(s(100, 95, 0).free_percent(), Some(0.0));
        assert_eq!(s(100, 0, 0).free_percent(), None);
        assert_eq!(s(1, 0, 1).inodes_free_percent(), Some(90.0));
        assert_eq!(gib(2_000_398_934_016), "1,863.0 GiB");
        let v = |size_bytes| Volume {
            kname: "x".into(),
            mapper: None,
            fs_type: "ext4".into(),
            mounts: vec![],
            size_bytes,
        };
        let two = [
            (v(100), Some(s(100, 50, 50))),
            (v(100), Some(s(100, 100, 0))),
            (v(100), None),
        ];
        assert_eq!(disk_free_percent(&two), Some(25.0));
        assert_eq!(disk_free_percent(&[(v(100), Some(s(200, 0, 200)))]), None);
        assert_eq!(disk_free_percent(&[(v(100), None)]), None);
    }
}
