//! Fragmentation check: how many separate pieces files are stored in,
//! asked of the kernel (FIEMAP) for every file the user can open. Works on
//! any filesystem that supports FIEMAP, needs no root, reads no file data.

use super::{Level, Report, Volume, count, group_digits, human_bytes};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const FS_IOC_FIEMAP: u64 = 0xC020_660B;
const O_NONBLOCK: i32 = 0o4000;
const O_NOFOLLOW: i32 = if cfg!(any(target_arch = "aarch64", target_arch = "arm")) {
    0o100000
} else {
    0o400000
};
const EOPNOTSUPP: i32 = 95;
const ENOTTY: i32 = 25;

const EXTENT_LAST: u32 = 0x1;
const EXTENT_UNKNOWN: u32 = 0x2;
const EXTENT_ENCODED: u32 = 0x8;
const EXTENT_INLINE: u32 = 0x200;

/// Extents fetched per call.
const BATCH: usize = 256;

unsafe extern "C" {
    fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Extent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
    extents: [Extent; BATCH],
}

/// Counts runs of extents that do not follow each other on disk.
#[derive(Default)]
struct Pieces {
    n: u64,
    prev: Option<Extent>,
}

impl Pieces {
    fn add(&mut self, e: &Extent) {
        // not on disk yet, or stored inside the metadata
        if e.flags & (EXTENT_UNKNOWN | EXTENT_INLINE) != 0 {
            return;
        }
        let follows = self.prev.is_some_and(|p| {
            let end = p.physical + p.length;
            if p.flags & EXTENT_ENCODED != 0 {
                // Compressed: `length` is the unpacked size, so the next
                // extent starts somewhere before that end.
                e.physical > p.physical && e.physical <= end
            } else {
                e.physical == end
            }
        });
        if !follows {
            self.n += 1;
        }
        self.prev = Some(*e);
    }
}

fn pieces(f: &File) -> Result<u64, i32> {
    let mut map = Box::new(Fiemap {
        start: 0,
        length: u64::MAX,
        flags: 0,
        mapped: 0,
        count: BATCH as u32,
        reserved: 0,
        extents: [Extent::default(); BATCH],
    });
    let mut p = Pieces::default();
    loop {
        map.mapped = 0;
        map.length = u64::MAX - map.start;
        // SAFETY: `map` is a live, correctly laid out struct fiemap with
        // room for `count` extents, and the fd is open.
        let rc = unsafe { ioctl(f.as_raw_fd(), FS_IOC_FIEMAP as _, &mut *map as *mut Fiemap) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        let got = &map.extents[..(map.mapped as usize).min(BATCH)];
        got.iter().for_each(|e| p.add(e));
        match got.last() {
            Some(e) if e.flags & EXTENT_LAST == 0 && e.length > 0 => {
                map.start = e.logical + e.length;
            }
            _ => return Ok(p.n),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worst {
    pub path: PathBuf,
    pub pieces: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Files with data on disk.
    pub files: u64,
    pub pieces: u64,
    /// Files in two or more pieces.
    pub split: u64,
    /// Files whose pieces average under 1 MiB, small enough to slow a
    /// spinning disk down.
    pub scattered: u64,
    pub skipped: u64,
    /// Most pieces first.
    pub worst: Vec<Worst>,
}

const KEEP_WORST: usize = 20;

impl Stats {
    fn add(&mut self, path: &Path, size: u64, pieces: u64) {
        if pieces == 0 {
            return;
        }
        self.files += 1;
        self.pieces += pieces;
        if pieces < 2 {
            return;
        }
        self.split += 1;
        if size / pieces < 1 << 20 {
            self.scattered += 1;
        }
        if self.worst.len() < KEEP_WORST || self.worst.last().is_some_and(|w| pieces > w.pieces) {
            let at = self.worst.partition_point(|w| w.pieces >= pieces);
            self.worst.insert(
                at,
                Worst {
                    path: path.to_path_buf(),
                    pieces,
                    size,
                },
            );
            self.worst.truncate(KEEP_WORST);
        }
    }

    pub fn scattered_percent(&self) -> f64 {
        self.scattered as f64 * 100.0 / self.files.max(1) as f64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FragError {
    Cancelled,
    /// The filesystem does not say where files are stored.
    Unsupported,
    NotMounted,
}

/// Walk every mount of `v`. `on` gets the running totals.
pub fn check(
    v: &Volume,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Stats),
) -> Result<Stats, FragError> {
    if !v.mounted() {
        return Err(FragError::NotMounted);
    }
    let mut st = Stats::default();
    // Bind mounts show the same files again. Each filesystem (or btrfs
    // subvolume) has its own st_dev; `mounts` is sorted shortest first.
    let mut devs = HashSet::new();
    for m in &v.mounts {
        let Ok(meta) = std::fs::metadata(m) else {
            st.skipped += 1;
            continue;
        };
        if devs.insert(meta.dev()) {
            walk(Path::new(m), meta.dev(), &mut st, cancel, on)?;
        }
    }
    Ok(st)
}

fn walk(
    top: &Path,
    dev: u64,
    st: &mut Stats,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Stats),
) -> Result<(), FragError> {
    let mut dirs = vec![top.to_path_buf()];
    let mut linked = HashSet::new();
    let mut last = std::time::Instant::now();
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            st.skipped += 1;
            continue;
        };
        for e in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                return Err(FragError::Cancelled);
            }
            if last.elapsed().as_millis() > 200 {
                last = std::time::Instant::now();
                on(st);
            }
            // DirEntry::metadata does not follow symlinks
            let Ok(meta) = e.metadata() else { continue };
            // other mounts and btrfs snapshots have their own st_dev
            if meta.dev() != dev {
                continue;
            }
            if meta.is_dir() {
                dirs.push(e.path());
                continue;
            }
            if !meta.is_file() || meta.len() == 0 || meta.nlink() > 1 && !linked.insert(meta.ino())
            {
                continue;
            }
            let path = e.path();
            let Ok(f) = OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK | O_NOFOLLOW)
                .open(&path)
            else {
                st.skipped += 1;
                continue;
            };
            match pieces(&f) {
                Ok(n) => st.add(&path, meta.len(), n),
                Err(EOPNOTSUPP | ENOTTY) => return Err(FragError::Unsupported),
                Err(_) => st.skipped += 1,
            }
        }
    }
    Ok(())
}

pub fn interpret(v: &Volume, st: &Stats, rotational: Option<u64>) -> Report {
    if st.files == 0 {
        let mut r = Report::new(Level::Unknown, "No files could be checked.");
        if st.skipped > 0 {
            r.points.push((
                Level::Unknown,
                "Your account cannot open the files on this filesystem.".into(),
            ));
        }
        return r;
    }
    let pct = st.scattered_percent();
    let (amount, high) = match pct {
        p if p < 5.0 => ("low", false),
        p if p < 20.0 => ("moderate", false),
        _ => ("high", true),
    };
    let spinning = rotational == Some(1);
    let mut r = Report::new(
        if high && spinning {
            Level::Note
        } else {
            Level::Good
        },
        format!("Fragmentation is {amount}: {pct:.1}% of files are in many small pieces."),
    );
    r.points.push((
        Level::Good,
        format!(
            "{} checked, {} stored in more than one piece, {:.2} pieces per file on average.",
            count(st.files, "file", "files"),
            group_digits(st.split),
            st.pieces as f64 / st.files as f64
        ),
    ));
    if st.skipped > 0 {
        r.points.push((
            Level::Unknown,
            format!(
                "{} skipped because your account cannot open them.",
                count(st.skipped, "file or folder was", "files or folders were")
            ),
        ));
    }
    match rotational {
        Some(0) => r.advice.push(
            "This is an SSD. It reads scattered pieces about as fast as whole files, so defragmenting gains almost nothing and wears the drive."
                .into(),
        ),
        _ if !high => r.advice.push("Nothing to do.".into()),
        _ => {
            let at = v.mounts.first().map_or("", String::as_str);
            let how = match v.fs_type.as_str() {
                "ext4" => Some(format!("sudo e4defrag {at}")),
                "xfs" => Some(format!("sudo xfs_fsr {at}")),
                "btrfs" => Some(format!("sudo btrfs filesystem defragment -r {at}")),
                _ => None,
            };
            if let Some(h) = how {
                r.advice.push(format!("To defragment: {h}"));
            }
            if v.fs_type == "btrfs" {
                r.advice.push(
                    "On btrfs this separates files from their snapshots, which can use much more space."
                        .into(),
                );
            }
        }
    }
    r.raw = st
        .worst
        .iter()
        .map(|w| {
            format!(
                "{:>9} pieces  {:>10}  {}",
                group_digits(w.pieces),
                human_bytes(w.size),
                w.path.display()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext(physical: u64, length: u64, flags: u32) -> Extent {
        Extent {
            physical,
            length,
            flags,
            ..Default::default()
        }
    }

    fn count_of(list: &[Extent]) -> u64 {
        let mut p = Pieces::default();
        list.iter().for_each(|e| p.add(e));
        p.n
    }

    #[test]
    fn kernel_struct_layout() {
        assert_eq!(size_of::<Extent>(), 56);
        assert_eq!(std::mem::offset_of!(Fiemap, extents), 32);
        assert_eq!(std::mem::offset_of!(Extent, flags), 40);
    }

    #[test]
    fn adjacent_extents_are_one_piece() {
        assert_eq!(count_of(&[ext(100, 50, 0), ext(150, 10, 0)]), 1);
        assert_eq!(count_of(&[ext(100, 50, 0), ext(400, 10, 0)]), 2);
        assert_eq!(count_of(&[ext(0, 10, EXTENT_INLINE)]), 0);
    }

    #[test]
    fn compressed_extents_packed_together_are_one_piece() {
        // 128 KiB of file data in 40 KiB on disk, back to back
        let c = |p| ext(p, 128 << 10, EXTENT_ENCODED);
        assert_eq!(count_of(&[c(1 << 20), c((1 << 20) + 40960)]), 1);
        assert_eq!(count_of(&[c(1 << 20), c(9 << 20)]), 2);
        assert_eq!(count_of(&[c(9 << 20), c(1 << 20)]), 2);
    }

    #[test]
    fn totals_and_worst_list() {
        let mut s = Stats::default();
        s.add(Path::new("/one"), 10 << 20, 1);
        s.add(Path::new("/big"), 100 << 20, 10); // 10 MiB pieces: fine
        s.add(Path::new("/tiny"), 64 << 10, 16); // 4 KiB pieces
        s.add(Path::new("/inline"), 10, 0);
        assert_eq!((s.files, s.split, s.scattered), (3, 2, 1));
        assert_eq!(s.worst[0].path, Path::new("/tiny"));
        for i in 0..50 {
            s.add(Path::new("/x"), 1, 100 + i);
        }
        assert_eq!(s.worst.len(), KEEP_WORST);
        assert_eq!(s.worst[0].pieces, 149);
        assert!(s.worst.is_sorted_by(|a, b| a.pieces >= b.pieces));
    }

    #[test]
    fn an_ssd_is_never_told_to_defragment() {
        let v = Volume {
            kname: "sda1".into(),
            mapper: None,
            fs_type: "ext4".into(),
            mounts: vec!["/".into()],
            size_bytes: 0,
        };
        let s = Stats {
            files: 10,
            split: 9,
            scattered: 9,
            pieces: 900,
            ..Default::default()
        };
        let ssd = interpret(&v, &s, Some(0));
        assert_eq!(ssd.level, Level::Good);
        assert!(!ssd.advice.iter().any(|a| a.contains("e4defrag")));
        let hdd = interpret(&v, &s, Some(1));
        assert_eq!(hdd.level, Level::Note);
        assert!(hdd.advice.iter().any(|a| a.contains("sudo e4defrag /")));
    }
}
