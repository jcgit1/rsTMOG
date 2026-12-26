//! Runs the disk tools' real scripts against filesystem images (no root).
//! Each case is skipped when its mkfs or checker is not installed.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use tmog_core::disktools::blocks::{self, BlockKind, BlockMap};
use tmog_core::disktools::run::{As, Script, Section, run};
use tmog_core::disktools::{Level, Volume, badblocks, scan};

struct Image {
    dir: PathBuf,
    path: PathBuf,
    vol: Volume,
}

impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn has(tool: &str) -> bool {
    ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
        .iter()
        .any(|d| Path::new(d).join(tool).exists())
}

fn image(name: &str, fs: &str, mib: u64, tools: &[&str], args: &[&str]) -> Option<Image> {
    if let Some(t) = tools.iter().find(|t| !has(t)) {
        eprintln!("skipped {name}: no {t}");
        return None;
    }
    let dir = std::env::temp_dir().join(format!("rstmog-img-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("fs.img");
    std::fs::File::create(&path)
        .unwrap()
        .set_len(mib << 20)
        .unwrap();
    let ok = Command::new(tools[0])
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .args(args)
        .arg(&path)
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "{} failed", tools[0]);
    let vol = Volume {
        kname: "image".into(),
        mapper: None,
        fs_type: fs.into(),
        mounts: vec![],
        size_bytes: mib << 20,
    };
    Some(Image { dir, path, vol })
}

impl Image {
    /// Run a script and prove it left the image as it was.
    fn run(&self, s: Script) -> Vec<Section> {
        let before = std::fs::read(&self.path).unwrap();
        let p = self.path.to_str().unwrap();
        let out = run(s, &[p, p], As::User, &AtomicBool::new(false), &mut |_| {
            false
        })
        .unwrap();
        assert!(
            before == std::fs::read(&self.path).unwrap(),
            "{} changed the filesystem",
            s.title
        );
        out
    }

    fn map(&self) -> BlockMap {
        let k = self.vol.kind();
        let m = blocks::parse(&k, &self.run(blocks::script(&k).unwrap())).unwrap();
        assert_eq!(m.regions.iter().map(|r| r.len).sum::<u64>(), m.total);
        m
    }

    fn scan(&self) -> Level {
        let r = scan::interpret(&self.vol, &self.run(scan::script(&self.vol).unwrap()));
        eprintln!("{}: {}", self.vol.fs_type, r.headline);
        r.level
    }

    fn scribble(&self, at: u64, len: usize) {
        use std::os::unix::fs::FileExt;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&self.path)
            .unwrap()
            .write_all_at(&vec![0xA5; len], at)
            .unwrap();
    }
}

fn blocks_of(m: &BlockMap, k: BlockKind) -> u64 {
    m.totals()
        .iter()
        .find(|t| t.kind == k)
        .map_or(0, |t| t.blocks)
}

#[test]
fn ext4() {
    let tools = ["mkfs.ext4", "e2fsck", "dumpe2fs", "debugfs", "badblocks"];
    let Some(img) = image("ext4", "ext4", 400, &tools, &["-q", "-F", "-b", "1024"]) else {
        return;
    };
    let m = img.map();
    assert_eq!((m.block_size, m.total), (1024, 400 << 10));
    assert_eq!(blocks_of(&m, BlockKind::Superblock), 1);
    // sparse_super: copies in groups 1, 3, 5, 7, 9, 25, 27 and 49
    assert_eq!(blocks_of(&m, BlockKind::BackupSuperblock), 8);
    assert_eq!(blocks_of(&m, BlockKind::BlockBitmap), 50);
    assert_eq!(blocks_of(&m, BlockKind::InodeBitmap), 50);
    assert_eq!(blocks_of(&m, BlockKind::Journal), 8192);
    // the free total must be the superblock's own number
    let head = img.run(blocks::script(&img.vol.kind()).unwrap());
    let free = head[0]
        .lines
        .iter()
        .find_map(|l| l.strip_prefix("Free blocks:"))
        .unwrap();
    assert_eq!(
        blocks_of(&m, BlockKind::Free),
        free.trim().parse::<u64>().unwrap()
    );

    assert_eq!(img.scan(), Level::Good);
    let (r, bad) = badblocks::interpret_read(&img.run(badblocks::READ_TEST));
    assert_eq!((r.level, bad.len()), (Level::Good, 0), "{}", r.raw);

    let table = m
        .regions
        .iter()
        .find(|r| r.kind == BlockKind::BlockBitmap)
        .unwrap();
    img.scribble(table.start * 1024, 4096);
    assert_eq!(img.scan(), Level::Bad);
}

#[test]
fn ext4_bad_block_list() {
    let tools = ["mkfs.ext4", "e2fsck", "dumpe2fs", "debugfs"];
    let list = std::env::temp_dir().join(format!("rstmog-badlist-{}", std::process::id()));
    std::fs::write(&list, "20000\n20001\n").unwrap();
    let args = ["-q", "-F", "-b", "4096", "-l", list.to_str().unwrap()];
    let img = image("ext4bad", "ext4", 200, &tools, &args);
    let _ = std::fs::remove_file(&list);
    let Some(img) = img else { return };
    let m = img.map();
    assert_eq!(blocks_of(&m, BlockKind::Bad), 2);
    assert_eq!(m.lookup(20001).unwrap().kind, BlockKind::Bad);
}

#[test]
fn btrfs() {
    let Some(img) = image("btrfs", "btrfs", 300, &["mkfs.btrfs", "btrfs"], &["-q"]) else {
        return;
    };
    let m = img.map();
    assert_eq!(m.total * m.block_size, 300 << 20);
    assert_eq!(blocks_of(&m, BlockKind::Superblock), 1);
    assert_eq!(blocks_of(&m, BlockKind::BackupSuperblock), 1);
    assert!(blocks_of(&m, BlockKind::BtrfsMetadata) > 0);
    assert!(blocks_of(&m, BlockKind::Unallocated) > 0);
    assert_eq!(img.scan(), Level::Good);
    // Metadata is kept twice (DUP). Damage the copies one at a time: the
    // 64 MiB superblock copy sits inside the first, so find both starts
    // from the chunk tree rather than from the merged regions.
    let sections = img.run(blocks::script(&img.vol.kind()).unwrap());
    let copies: Vec<u64> = sections[1]
        .lines
        .iter()
        .skip_while(|l| !l.contains("type METADATA"))
        .filter(|l| l.trim().starts_with("stripe "))
        .take(2)
        .map(|l| l.rsplit(' ').next().unwrap().parse().unwrap())
        .collect();
    img.scribble(copies[0], 1 << 20);
    assert_eq!(img.scan(), Level::Note, "the second copy still works");
    img.scribble(copies[1], 1 << 20);
    assert!(!matches!(img.scan(), Level::Good | Level::Note));
}

#[test]
fn xfs() {
    let tools = ["mkfs.xfs", "xfs_db", "xfs_repair"];
    let Some(img) = image("xfs", "xfs", 320, &tools, &["-q"]) else {
        return;
    };
    let m = img.map();
    let copies = blocks_of(&m, BlockKind::BackupSuperblock);
    assert_eq!(copies, 3, "one per further allocation group");
    assert!(blocks_of(&m, BlockKind::Journal) > 0);
    assert!(blocks_of(&m, BlockKind::Free) > m.total / 2);
    assert_eq!(img.scan(), Level::Good);
    // the second group's free-space header
    let ag1 = m
        .regions
        .iter()
        .find(|r| r.kind == BlockKind::BackupSuperblock)
        .unwrap();
    img.scribble(ag1.start * m.block_size + 512, 512);
    assert_eq!(img.scan(), Level::Bad);
}

#[test]
fn fat() {
    for (name, bits) in [("fat16", "16"), ("fat32", "32")] {
        let tools = ["mkfs.vfat", "fsck.fat"];
        let Some(img) = image(name, "vfat", 64, &tools, &["-F", bits]) else {
            return;
        };
        let m = img.map();
        assert_eq!(m.total * m.block_size, 64 << 20);
        assert!(blocks_of(&m, BlockKind::FatTable) > 0);
        assert_eq!(blocks_of(&m, BlockKind::RootDir) > 0, bits == "16");
        assert_eq!(img.scan(), Level::Good, "{name}");
    }
}
