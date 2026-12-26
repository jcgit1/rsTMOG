//! Capacity, free space and room for new files, from statvfs and sysfs.
//! No root needed.

use super::{FsKind, Volume, group_digits};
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

const ST_RDONLY: c_ulong = 1;

unsafe extern "C" {
    fn statvfs(path: *const std::ffi::c_char, buf: *mut StatVfs) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub used: u64,
    /// What an ordinary user can still write; excludes the root reserve.
    pub available: u64,
    pub files: FileRoom,
}

/// What stops new files from being created when it runs out, apart from
/// ordinary free space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileRoom {
    /// A set number of file records (ext4, xfs).
    Inodes {
        total: u64,
        free: u64,
    },
    /// btrfs has no inode count, but its file records live in metadata
    /// space. Bytes on disk, counting unallocated space as free because
    /// btrfs can still turn it into metadata.
    Metadata {
        total: u64,
        free: u64,
    },
    NoLimit,
    /// Nothing can be created whatever is left; discs and images report
    /// no free inodes.
    ReadOnly,
    Unknown,
}

/// Percent free below which running out is worth a warning.
pub const ROOM_LOW: f64 = 10.0;
pub const ROOM_CRITICAL: f64 = 5.0;

impl FileRoom {
    pub fn free_percent(&self) -> Option<f64> {
        match *self {
            FileRoom::Inodes { total, free } | FileRoom::Metadata { total, free } => {
                percent(free, total)
            }
            FileRoom::NoLimit | FileRoom::ReadOnly | FileRoom::Unknown => None,
        }
    }
}

impl Space {
    /// Same basis as `df`: the root reserve counts as neither.
    pub fn free_percent(&self) -> Option<f64> {
        percent(self.available, self.used + self.available)
    }
}

fn percent(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| part as f64 * 100.0 / whole as f64)
}

/// Space on a mounted volume; None when it is not mounted.
pub fn read(root: &Path, v: &Volume) -> Option<Space> {
    let mut s = read_mount(v.mounts.first()?)?;
    if v.kind() == FsKind::Btrfs && s.files != FileRoom::ReadOnly {
        s.files = btrfs_metadata(root, &v.kname, s.total).unwrap_or(FileRoom::Unknown);
    }
    Some(s)
}

/// `size` is the filesystem size statvfs reports.
fn btrfs_metadata(root: &Path, kname: &str, size: u64) -> Option<FileRoom> {
    let dir = fs::list_dir_sorted(root, "sys/fs/btrfs")
        .ok()?
        .into_iter()
        .find(|d| d.join("devices").join(kname).symlink_metadata().is_ok())?
        .join("allocation");
    let num = |rel: &str| fs::read_u64_under(&dir, rel).ok();
    // Small filesystems can keep data and metadata in the same chunks.
    let mixed = num("mixed/disk_total").is_some();
    let meta = if mixed { "mixed" } else { "metadata" };
    let data = if mixed { "mixed" } else { "data" };
    // Bytes on disk per byte stored: 2 for DUP and RAID1
    let copies = |kind: &str| -> Option<f64> {
        let stored = num(&format!("{kind}/total_bytes"))?;
        let on_disk = num(&format!("{kind}/disk_total"))?;
        Some(if stored == 0 {
            1.0
        } else {
            on_disk as f64 / stored as f64
        })
    };
    let allocated = num(&format!("{meta}/disk_total"))?;
    let used = num(&format!("{meta}/disk_used"))?;
    let elsewhere = num("system/disk_total")? + if mixed { 0 } else { num("data/disk_total")? };
    // statvfs divides the raw size by the number of data copies
    let raw = (size as f64 * copies(data)?) as u64;
    let unallocated = raw.saturating_sub(allocated + elsewhere);
    // btrfs keeps this back for itself, so files cannot use it
    let reserve = (num("global_rsv_size").unwrap_or(0) as f64 * copies(meta)?) as u64;
    let free = allocated.saturating_sub(used + reserve) + unallocated;
    Some(FileRoom::Metadata {
        total: used + free,
        free,
    })
}

/// Bytes an ordinary user can still write to the filesystem at `path`.
pub fn available(path: &Path) -> Option<u64> {
    read_mount(path.to_str()?).map(|s| s.available)
}

fn read_mount(mount: &str) -> Option<Space> {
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
        files: if s.flag & ST_RDONLY != 0 {
            FileRoom::ReadOnly
        } else if s.files > 0 {
            FileRoom::Inodes {
                total: s.files,
                free: s.ffree,
            }
        } else {
            FileRoom::NoLimit
        },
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
        let s = read_mount("/").unwrap();
        let out = std::process::Command::new("df")
            .args(["-B1", "--output=size,itotal", "/"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let n: Vec<&str> = text.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(n[0], s.total.to_string());
        let inodes = match s.files {
            FileRoom::Inodes { total, .. } => total,
            _ => 0,
        };
        assert_eq!(n[1].parse().unwrap_or(0), inodes);
        assert!(read_mount("/no/such/mount").is_none());
    }

    #[test]
    fn percentages_and_sizes() {
        let s = |total, used, available| Space {
            total,
            used,
            available,
            files: FileRoom::Inodes {
                total: 1000,
                free: 900,
            },
        };
        // 5% root reserve: full for users means 0% free
        assert_eq!(s(100, 95, 0).free_percent(), Some(0.0));
        assert_eq!(s(100, 0, 0).free_percent(), None);
        assert_eq!(s(1, 0, 1).files.free_percent(), Some(90.0));
        assert_eq!(FileRoom::NoLimit.free_percent(), None);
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

    /// A btrfs sysfs tree; numbers are (stored, on disk, used on disk).
    fn btrfs(name: &str, kinds: &[(&str, [u64; 3])], reserve: u64) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("rstmog-room-{}-{name}", std::process::id()));
        let fsdir = root.join("sys/fs/btrfs/uuid");
        std::fs::create_dir_all(fsdir.join("devices/sda1")).unwrap();
        for (k, n) in kinds {
            let d = fsdir.join("allocation").join(k);
            std::fs::create_dir_all(&d).unwrap();
            for (f, v) in ["total_bytes", "disk_total", "disk_used"].iter().zip(n) {
                std::fs::write(d.join(f), format!("{v}\n")).unwrap();
            }
        }
        std::fs::write(
            fsdir.join("allocation/global_rsv_size"),
            reserve.to_string(),
        )
        .unwrap();
        root
    }

    fn room(root: std::path::PathBuf, size: u64) -> Option<FileRoom> {
        let r = btrfs_metadata(&root, "sda1", size);
        assert_eq!(btrfs_metadata(&root, "sdz9", size), None);
        std::fs::remove_dir_all(root).unwrap();
        r
    }

    #[test]
    fn btrfs_room_is_metadata_plus_unallocated_less_the_reserve() {
        // DUP metadata: 100 on disk, 60 used, reserve 5 stored = 10 on disk
        let kinds = [
            ("data", [500, 500, 400]),
            ("metadata", [50, 100, 60]),
            ("system", [5, 10, 2]),
        ];
        let got = room(btrfs("dup", &kinds, 5), 1000);
        // 30 left in metadata + 390 unallocated
        let want = FileRoom::Metadata {
            total: 480,
            free: 420,
        };
        assert_eq!(got, Some(want));
        // fully allocated: only what is left inside metadata counts
        let got = room(btrfs("full", &kinds, 5), 610);
        assert_eq!(
            got,
            Some(FileRoom::Metadata {
                total: 90,
                free: 30
            })
        );
    }

    #[test]
    fn btrfs_raid1_size_is_scaled_back_up_and_mixed_chunks_work() {
        let kinds = [
            ("data", [200, 400, 100]),
            ("metadata", [50, 100, 50]),
            ("system", [0, 0, 0]),
        ];
        // statvfs says 500 for 1000 raw bytes
        let got = room(btrfs("raid1", &kinds, 0), 500);
        assert_eq!(
            got,
            Some(FileRoom::Metadata {
                total: 600,
                free: 550
            })
        );
        let kinds = [("mixed", [80, 80, 60]), ("system", [10, 10, 1])];
        let got = room(btrfs("mixed", &kinds, 0), 100);
        assert_eq!(
            got,
            Some(FileRoom::Metadata {
                total: 90,
                free: 30
            })
        );
    }
}
