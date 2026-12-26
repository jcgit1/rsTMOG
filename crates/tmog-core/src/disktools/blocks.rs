//! What each block of a filesystem is used for: superblocks, group
//! descriptors, bitmaps, inode tables, journal, data and free space.

use super::run::{Script, Section, find};
use super::{FsKind, count, field, group_digits, human_bytes};

/// Ordered by precedence: where two claims overlap, the later one wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlockKind {
    Free,
    Unallocated,
    FatData,
    Data,
    BtrfsData,
    BtrfsMetadata,
    BtrfsSystem,
    Journal,
    InodeTable,
    InodeBitmap,
    BlockBitmap,
    ReservedGdt,
    GroupDescriptors,
    AgHeader,
    RootDir,
    FatTable,
    Boot,
    BackupSuperblock,
    Superblock,
    Bad,
}

pub const KINDS: usize = BlockKind::Bad as usize + 1;

impl BlockKind {
    pub fn label(self) -> &'static str {
        use BlockKind::*;
        match self {
            Free => "Free",
            Unallocated => "Unallocated",
            FatData => "Data area",
            Data => "Data",
            BtrfsData => "Data chunks",
            BtrfsMetadata => "Metadata chunks",
            BtrfsSystem => "System chunks",
            Journal => "Journal",
            InodeTable => "Inode tables",
            InodeBitmap => "Inode bitmaps",
            BlockBitmap => "Block bitmaps",
            ReservedGdt => "Reserved GDT",
            GroupDescriptors => "Group descriptors (GDT)",
            AgHeader => "Allocation group headers",
            RootDir => "Root directory",
            FatTable => "File allocation tables",
            Boot => "Boot / reserved",
            BackupSuperblock => "Backup superblocks",
            Superblock => "Superblock",
            Bad => "Marked bad",
        }
    }

    pub fn explain(self) -> &'static str {
        use BlockKind::*;
        match self {
            Free => "Not in use. New files are written here.",
            Unallocated => {
                "Not yet handed to data or metadata; btrfs claims it in large chunks as needed."
            }
            FatData => "Where files and folders are stored, used and free clusters together.",
            Data => "File contents and directories, plus the small index blocks that locate them.",
            BtrfsData => "Space set aside for file contents. Part of it can still be free.",
            BtrfsMetadata => "Space set aside for file names, folders, checksums and small files.",
            BtrfsSystem => "Maps btrfs's own addresses to places on the disk.",
            Journal => "Log of changes in progress, replayed after a crash or power loss.",
            InodeTable => "One record per file: owner, permissions, times, and where its data is.",
            InodeBitmap => "Marks which inode records are taken.",
            BlockBitmap => "Marks which blocks are taken.",
            ReservedGdt => "Room for more group descriptors, so the filesystem can be grown later.",
            GroupDescriptors => {
                "Group descriptor table: where each block group keeps its bitmaps and inode table."
            }
            AgHeader => "Free-space and inode bookkeeping for one allocation group.",
            RootDir => "The top-level folder, which has a fixed place on FAT12 and FAT16.",
            FatTable => "Chains that say which clusters make up each file. Kept in duplicate.",
            Boot => "Boot code and the filesystem's basic parameters.",
            BackupSuperblock => {
                "Spare copies of the superblock, for repair if the first one is damaged."
            }
            Superblock => {
                "The filesystem's main record: size, features and state. Read first at mount."
            }
            Bad => "Found unreadable and set aside, so no file will be placed here.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub start: u64,
    pub len: u64,
    pub kind: BlockKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockMap {
    pub block_size: u64,
    pub total: u64,
    /// Sorted, gapless, covering `0..total`.
    pub regions: Vec<Region>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindTotal {
    pub kind: BlockKind,
    pub blocks: u64,
    pub areas: u64,
    pub first: u64,
}

impl BlockMap {
    /// Lay `claims` over `0..total`; unclaimed blocks become `filler`.
    fn build(block_size: u64, total: u64, claims: &[Region], filler: BlockKind) -> BlockMap {
        // Sweep over range edges, keeping how many ranges of each kind
        // are open; the highest open kind owns the span.
        let mut edges: Vec<(u64, BlockKind, bool)> = Vec::with_capacity(claims.len() * 2);
        for r in claims {
            let end = r.start.saturating_add(r.len).min(total);
            if r.start < end {
                edges.push((r.start, r.kind, true));
                edges.push((end, r.kind, false));
            }
        }
        edges.sort_unstable_by_key(|e| e.0);
        let mut open = [0u32; KINDS];
        let mut regions: Vec<Region> = Vec::new();
        let mut emit = |start: u64, end: u64, open: &[u32; KINDS]| {
            if start >= end {
                return;
            }
            let kind = claims_top(open).unwrap_or(filler);
            match regions.last_mut() {
                Some(last) if last.kind == kind => last.len += end - start,
                _ => regions.push(Region {
                    start,
                    len: end - start,
                    kind,
                }),
            }
        };
        let mut at = 0;
        for (pos, kind, opens) in edges {
            emit(at, pos, &open);
            at = pos;
            if opens {
                open[kind as usize] += 1;
            } else {
                open[kind as usize] -= 1;
            }
        }
        emit(at, total, &open);
        BlockMap {
            block_size,
            total,
            regions,
            notes: Vec::new(),
        }
    }

    pub fn lookup(&self, block: u64) -> Option<Region> {
        let i = self.regions.partition_point(|r| r.start <= block);
        self.regions
            .get(i.checked_sub(1)?)
            .copied()
            .filter(|r| block < r.start + r.len)
    }

    /// Totals per kind present, most special first.
    pub fn totals(&self) -> Vec<KindTotal> {
        let mut t: Vec<Option<KindTotal>> = vec![None; KINDS];
        for r in &self.regions {
            let e = t[r.kind as usize].get_or_insert(KindTotal {
                kind: r.kind,
                blocks: 0,
                areas: 0,
                first: r.start,
            });
            e.blocks += r.len;
            e.areas += 1;
        }
        t.into_iter().rev().flatten().collect()
    }

    /// Blocks of each kind in each of `n` equal slices of the disk.
    pub fn cells(&self, n: usize) -> Vec<[u64; KINDS]> {
        let mut out = vec![[0u64; KINDS]; n];
        if self.total == 0 {
            return out;
        }
        let edge = |i: usize| cell_start(self.total, n, i);
        let mut i = 0;
        for r in &self.regions {
            let (mut at, end) = (r.start, r.start + r.len);
            while at < end {
                while i + 1 < n && edge(i + 1) <= at {
                    i += 1;
                }
                let stop = if i + 1 < n { end.min(edge(i + 1)) } else { end };
                out[i][r.kind as usize] += stop - at;
                at = stop;
            }
        }
        out
    }

    /// Longest free run, in blocks.
    pub fn largest_free(&self) -> Option<Region> {
        self.regions
            .iter()
            .filter(|r| matches!(r.kind, BlockKind::Free | BlockKind::Unallocated))
            .max_by_key(|r| r.len)
            .copied()
    }
}

/// First block of slice `i` of `n`.
pub fn cell_start(total: u64, n: usize, i: usize) -> u64 {
    (u128::from(total) * i as u128 / n.max(1) as u128) as u64
}

const ALL: [BlockKind; KINDS] = {
    use BlockKind::*;
    [
        Free,
        Unallocated,
        FatData,
        Data,
        BtrfsData,
        BtrfsMetadata,
        BtrfsSystem,
        Journal,
        InodeTable,
        InodeBitmap,
        BlockBitmap,
        ReservedGdt,
        GroupDescriptors,
        AgHeader,
        RootDir,
        FatTable,
        Boot,
        BackupSuperblock,
        Superblock,
        Bad,
    ]
};

pub fn kind_at(index: usize) -> BlockKind {
    ALL[index]
}

fn claims_top(open: &[u32; KINDS]) -> Option<BlockKind> {
    open.iter().rposition(|&n| n > 0).map(|i| ALL[i])
}

/// The kind that stands for a slice in the map: whatever fills most of it.
pub fn dominant(cell: &[u64; KINDS]) -> BlockKind {
    let i = (0..KINDS).max_by_key(|&i| cell[i]).unwrap_or(0);
    ALL[i]
}

pub fn script(kind: &FsKind) -> Option<Script> {
    let body = match kind {
        FsKind::Ext => {
            "run groups dumpe2fs \"$1\"\n\
             run journal debugfs -R 'stat <8>' \"$1\"\n\
             run bad dumpe2fs -b \"$1\"\n"
        }
        FsKind::Btrfs => {
            "run super btrfs inspect-internal dump-super \"$1\"\n\
             run chunks btrfs inspect-internal dump-tree -t chunk \"$1\"\n"
        }
        FsKind::Xfs => {
            "run super xfs_db -r -c 'sb 0' -c p \"$1\"\n\
             run free xfs_db -r -c 'freesp -d' \"$1\"\n"
        }
        FsKind::Fat => "run layout fsck.fat -nv \"$1\"\n",
        FsKind::Other => return None,
    };
    Some(Script {
        title: "read block types (read-only)",
        body,
    })
}

/// Commands the script runs, for the "what will this do" line.
pub fn commands(kind: &FsKind) -> &'static str {
    match kind {
        FsKind::Ext => "dumpe2fs, debugfs (read-only)",
        FsKind::Btrfs => "btrfs inspect-internal dump-super, dump-tree -t chunk",
        FsKind::Xfs => "xfs_db -r",
        FsKind::Fat => "fsck.fat -n",
        FsKind::Other => "",
    }
}

pub fn parse(kind: &FsKind, s: &[Section]) -> Result<BlockMap, String> {
    if let Some(tool) = s.iter().find_map(|s| s.missing.as_deref()) {
        return Err(super::scan::missing_tool(tool));
    }
    let get = |name: &str| find(s, name).map_or(&[][..], |s| &s.lines);
    let map = match kind {
        FsKind::Ext => ext(get("groups"), get("journal"), get("bad")),
        FsKind::Btrfs => btrfs(get("super"), get("chunks")),
        FsKind::Xfs => xfs(get("super"), get("free")),
        FsKind::Fat => fat(get("layout")),
        FsKind::Other => None,
    };
    map.filter(|m| m.total > 0).ok_or_else(|| {
        let said = s
            .iter()
            .filter(|s| s.code != Some(0))
            .flat_map(|s| &s.lines)
            .rfind(|l| !l.trim().is_empty());
        match said {
            Some(l) => format!("The filesystem could not be read: {}", l.trim()),
            None => "The tool's output was not in a form rsTMOG understands.".into(),
        }
    })
}

/// `123` or `123-456` at the start of `s`, as (start, length).
fn range(s: &str) -> Option<(u64, u64)> {
    let s = s.trim_start();
    let end = s
        .find(|c: char| !c.is_ascii_digit() && c != '-')
        .unwrap_or(s.len());
    let (a, b) = s[..end].split_once('-').unwrap_or((&s[..end], &s[..end]));
    let (a, b): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
    Some((a, b.checked_sub(a)?.checked_add(1)?))
}

fn ext(groups: &[String], journal: &[String], bad: &[String]) -> Option<BlockMap> {
    let first_group = groups.iter().position(|l| l.starts_with("Group 0:"))?;
    let (head, body) = groups.split_at(first_group);
    let num = |k: &str| field(head, k).and_then(|v| v.parse::<u64>().ok());
    let block_size = num("Block size")?;
    let total = num("Block count")?;
    let mut claims = Vec::new();
    let mut claim = |(start, len): (u64, u64), kind| claims.push(Region { start, len, kind });
    if num("First block").unwrap_or(0) > 0 {
        claim((0, 1), BlockKind::Boot);
    }
    for line in body.iter().map(|l| l.trim()) {
        if let Some(list) = line.strip_prefix("Free blocks:") {
            for r in list.split(',').filter_map(range) {
                claim(r, BlockKind::Free);
            }
            continue;
        }
        for part in line.split(", ") {
            let Some((label, at)) = part.split_once(" at ") else {
                continue;
            };
            let kind = match label {
                "Primary superblock" => BlockKind::Superblock,
                "Backup superblock" => BlockKind::BackupSuperblock,
                "Group descriptors" | "Group descriptor" => BlockKind::GroupDescriptors,
                "Reserved GDT blocks" => BlockKind::ReservedGdt,
                "Block bitmap" => BlockKind::BlockBitmap,
                "Inode bitmap" => BlockKind::InodeBitmap,
                "Inode table" => BlockKind::InodeTable,
                _ => continue,
            };
            if let Some(r) = range(at) {
                claim(r, kind);
            }
        }
    }
    // "(0-8191):147457-155648, (IND):36": what follows each "):"
    let has_journal = field(head, "Filesystem features").is_some_and(|f| f.contains("has_journal"));
    let mut journal_blocks = 0;
    if has_journal {
        let extents = journal
            .iter()
            .skip_while(|l| !l.starts_with("EXTENTS:") && !l.starts_with("BLOCKS:"));
        for line in extents {
            for r in line.split("):").skip(1).filter_map(range) {
                journal_blocks += r.1;
                claim(r, BlockKind::Journal);
            }
        }
    }
    let mut marked = 0;
    for b in bad.iter().filter_map(|l| l.trim().parse::<u64>().ok()) {
        marked += 1;
        claim((b, 1), BlockKind::Bad);
    }
    let mut map = BlockMap::build(block_size, total, &claims, BlockKind::Data);
    if !has_journal {
        map.notes.push("This filesystem has no journal.".into());
    } else if journal_blocks == 0 {
        map.notes.push(
            "The journal's place on this disk could not be read, so its blocks count as data."
                .into(),
        );
    }
    map.notes.push(if marked == 0 {
        "No blocks are marked bad in this filesystem.".into()
    } else {
        format!(
            "{} marked bad in this filesystem.",
            count(marked, "block is", "blocks are")
        )
    });
    Some(map)
}

fn btrfs(sb: &[String], chunks: &[String]) -> Option<BlockMap> {
    let value = |k: &str| {
        sb.iter().find_map(|l| {
            let mut w = l.split_whitespace();
            (w.next()? == k).then(|| w.next()?.parse::<u64>().ok())?
        })
    };
    let bs = value("sectorsize").filter(|&n| n > 0)?;
    let size = value("dev_item.total_bytes")?;
    let me = value("dev_item.devid")?;
    let mut claims = Vec::new();
    // Three fixed copies; those past the end of the device do not exist.
    for (i, at) in [64u64 << 10, 64 << 20, 256 << 30].into_iter().enumerate() {
        claims.push(Region {
            start: at / bs,
            len: 1,
            kind: if i == 0 {
                BlockKind::Superblock
            } else {
                BlockKind::BackupSuperblock
            },
        });
    }
    let mut seen = false;
    let mut chunk: Option<(u64, BlockKind, u64)> = None; // length, kind, share
    for line in chunks {
        let w: Vec<&str> = line.split_whitespace().collect();
        let after = |k: &str| {
            w.iter()
                .position(|x| *x == k)
                .and_then(|i| w.get(i + 1))
                .copied()
        };
        if w.first() == Some(&"length") {
            chunk = None;
            let (Some(len), Some(ty)) =
                (after("length").and_then(|v| v.parse().ok()), after("type"))
            else {
                continue;
            };
            let kind = if ty.contains("SYSTEM") {
                BlockKind::BtrfsSystem
            } else if ty.contains("METADATA") {
                BlockKind::BtrfsMetadata
            } else {
                BlockKind::BtrfsData
            };
            chunk = Some((len, kind, stripe_flavor(ty)));
        } else if w.first() == Some(&"num_stripes")
            && let (Some(c), Some(n)) = (&mut chunk, after("num_stripes"))
        {
            // From here on the length is what one device holds.
            let n: u64 = n.parse().unwrap_or(1).max(1);
            let data_stripes = match c.2 {
                STRIPED => n,
                RAID10 => (n / 2).max(1),
                RAID5 => n.saturating_sub(1).max(1),
                RAID6 => n.saturating_sub(2).max(1),
                _ => 1,
            };
            c.0 /= data_stripes;
        } else if w.first() == Some(&"stripe")
            && let Some((len, kind, _)) = chunk
        {
            seen = true;
            let dev = after("devid").and_then(|v| v.parse::<u64>().ok());
            let at = after("offset").and_then(|v| v.parse::<u64>().ok());
            if let (Some(dev), Some(at)) = (dev, at)
                && dev == me
            {
                claims.push(Region {
                    start: at / bs,
                    len: len / bs,
                    kind,
                });
            }
        }
    }
    if !seen {
        return None;
    }
    let mut map = BlockMap::build(bs, size / bs, &claims, BlockKind::Unallocated);
    map.notes.push(
        "btrfs has no fixed inode tables, group descriptors or journal; it keeps those in its metadata chunks."
            .into(),
    );
    Some(map)
}

const STRIPED: u64 = 1;
const RAID10: u64 = 2;
const RAID5: u64 = 3;
const RAID6: u64 = 4;

/// How a chunk's length is divided over its stripes. Mirrored profiles
/// (single, DUP, RAID1*) store all of it on each.
fn stripe_flavor(ty: &str) -> u64 {
    if ty.contains("RAID10") {
        RAID10
    } else if ty.contains("RAID0") {
        STRIPED
    } else if ty.contains("RAID5") {
        RAID5
    } else if ty.contains("RAID6") {
        RAID6
    } else {
        0
    }
}

fn xfs(sb: &[String], free: &[String]) -> Option<BlockMap> {
    let v = |k: &str| {
        sb.iter().find_map(|l| {
            let (key, val) = l.split_once(" = ")?;
            (key.trim() == k).then(|| val.trim().parse::<u64>().ok())?
        })
    };
    let bs = v("blocksize").filter(|&n| n > 0)?;
    let total = v("dblocks")?;
    let ag_blocks = v("agblocks").filter(|&n| n > 0)?;
    let ag_count = v("agcount")?;
    // superblock copy, AGF, AGI and AGFL: one sector each
    let header = (v("sectsize")? * 4).div_ceil(bs);
    let mut claims = Vec::new();
    for ag in 0..ag_count.min(total / ag_blocks + 1) {
        let start = ag * ag_blocks;
        claims.push(Region {
            start,
            len: header,
            kind: BlockKind::AgHeader,
        });
        claims.push(Region {
            start,
            len: 1,
            kind: if ag == 0 {
                BlockKind::Superblock
            } else {
                BlockKind::BackupSuperblock
            },
        });
    }
    let log_start = v("logstart").unwrap_or(0);
    let mut notes = Vec::new();
    if log_start > 0 {
        // fsblock numbers carry the group in their high bits
        let shift = v("agblklog").filter(|&n| n < 64)?;
        let start = (log_start >> shift) * ag_blocks + (log_start & ((1 << shift) - 1));
        claims.push(Region {
            start,
            len: v("logblocks")?,
            kind: BlockKind::Journal,
        });
    } else {
        notes.push("The journal is on another device.".to_string());
    }
    let mut free_rows = 0;
    for l in free {
        let n: Vec<u64> = l.split_whitespace().map_while(|w| w.parse().ok()).collect();
        // Only the per-extent rows have three numbers and nothing else;
        // the histogram that follows them has a percentage column.
        if let [ag, block, len] = n[..]
            && l.split_whitespace().count() == 3
        {
            free_rows += 1;
            claims.push(Region {
                start: ag * ag_blocks + block,
                len,
                kind: BlockKind::Free,
            });
        }
    }
    if free_rows == 0 {
        return None;
    }
    if let (Some(n), Some(size)) = (v("icount"), v("inodesize")) {
        notes.push(format!(
            "xfs creates inodes among the data as they are needed: {} so far, {}.",
            group_digits(n),
            human_bytes(n * size)
        ));
    }
    if header == 1 {
        notes.push("Each superblock copy shares its block with that group's headers.".into());
    }
    let mut map = BlockMap::build(bs, total, &claims, BlockKind::Data);
    map.notes = notes;
    Some(map)
}

fn fat(lines: &[String]) -> Option<BlockMap> {
    let lead = |suffix: &str| {
        lines.iter().find_map(|l| {
            let (n, rest) = l.trim().split_once(' ')?;
            rest.starts_with(suffix).then(|| n.parse::<u64>().ok())?
        })
    };
    let at_byte = |prefix: &str| {
        lines.iter().find_map(|l| {
            let rest = l.trim().strip_prefix(prefix)?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
    };
    let bs = lead("bytes per logical sector").filter(|&n| n > 0)?;
    let total = lead("sectors total")?;
    let fat_start = at_byte("First FAT starts at byte")? / bs;
    let fat_len = lead("FATs")? * lead("bytes per FAT")? / bs;
    let mut claims = vec![
        Region {
            start: 0,
            len: fat_start,
            kind: BlockKind::Boot,
        },
        Region {
            start: fat_start,
            len: fat_len,
            kind: BlockKind::FatTable,
        },
    ];
    let data = at_byte("Data area starts at byte")? / bs;
    if let Some(root) = at_byte("Root directory starts at byte") {
        claims.push(Region {
            start: root / bs,
            len: data.saturating_sub(root / bs),
            kind: BlockKind::RootDir,
        });
    }
    let mut map = BlockMap::build(bs, total, &claims, BlockKind::FatData);
    // "/dev/sda1: 12 files, 100/32695 clusters"
    let usage = lines.iter().rev().find_map(|l| {
        let (used, all) = l
            .strip_suffix(" clusters")?
            .rsplit(' ')
            .next()?
            .split_once('/')?;
        Some((used.parse::<u64>().ok()?, all.parse::<u64>().ok()?))
    });
    if let Some((used, all)) = usage {
        map.notes.push(format!(
            "{} of {} clusters in the data area are in use.",
            group_digits(used),
            group_digits(all)
        ));
    }
    map.notes.push("FAT has no journal.".into());
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(str::to_string).collect()
    }

    fn kinds(m: &BlockMap) -> Vec<(BlockKind, u64)> {
        m.totals().iter().map(|t| (t.kind, t.blocks)).collect()
    }

    #[test]
    fn kind_table_matches_the_enum() {
        for (i, k) in ALL.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
    }

    #[test]
    fn overlaps_go_to_the_more_special_kind_and_nothing_is_lost() {
        let r = |start, len, kind| Region { start, len, kind };
        let m = BlockMap::build(
            4096,
            100,
            &[
                r(0, 50, BlockKind::Free),
                r(10, 5, BlockKind::Journal),
                r(12, 1, BlockKind::Bad),
                r(90, 500, BlockKind::Free),
            ],
            BlockKind::Data,
        );
        assert_eq!(m.regions.iter().map(|r| r.len).sum::<u64>(), 100);
        assert_eq!(m.lookup(12).unwrap().kind, BlockKind::Bad);
        assert_eq!(m.lookup(13).unwrap(), r(13, 2, BlockKind::Journal));
        assert_eq!(m.lookup(60).unwrap().kind, BlockKind::Data);
        assert_eq!(m.lookup(100), None);
        for n in [1, 7, 100, 250] {
            let c = m.cells(n);
            assert_eq!(c.iter().flatten().sum::<u64>(), 100, "{n} cells");
        }
        assert_eq!(dominant(&m.cells(1)[0]), BlockKind::Free);
    }

    const EXT: &str = "\
Filesystem features:      has_journal ext_attr extent
Block count:              1000
Free blocks:              600
First block:              1
Block size:               1024


Group 0: (Blocks 1-999) csum 0xd909 [ITABLE_ZEROED]
  Primary superblock at 1, Group descriptors at 2-5
  Reserved GDT blocks at 6-25
  Block bitmap at 26 (+25), csum 0xd463c09d
  Inode bitmap at 27 (bg #0 + 26), csum 0xf3386d8e
  Inode table at 28-127 (+27)
  600 free blocks, 2033 free inodes, 2 directories
  Free blocks: 300-898, 999
  Free inodes: 16-2048";

    #[test]
    fn ext_groups_journal_and_bad_list() {
        let journal = "Inode: 8   Type: regular\nEXTENTS:\n(0-9):200-209, (10-14[u]):220-224\n";
        let m = ext(&lines(EXT), &lines(journal), &lines("dumpe2fs 1.47\n950\n")).unwrap();
        use BlockKind::*;
        assert_eq!(
            kinds(&m),
            [
                (Bad, 1),
                (Superblock, 1),
                (Boot, 1),
                (GroupDescriptors, 4),
                (ReservedGdt, 20),
                (BlockBitmap, 1),
                (InodeBitmap, 1),
                (InodeTable, 100),
                (Journal, 15),
                (Data, 256),
                (Free, 600),
            ]
        );
        assert_eq!(m.largest_free().unwrap().len, 599);
        assert!(m.notes[0].contains("1 block is marked bad"));
    }

    #[test]
    fn btrfs_counts_only_this_device_and_splits_striped_chunks() {
        let sb = "total_bytes\t\t999\nsectorsize\t\t4096\ndev_item.total_bytes\t104857600\ndev_item.devid\t\t2\n";
        let tree = "\
item 1 key (FIRST_CHUNK_TREE CHUNK_ITEM 1) itemoff 1 itemsize 1
\tlength 8388608 owner 2 stripe_len 65536 type DATA|RAID0
\tio_align 65536 io_width 65536 sector_size 4096
\tnum_stripes 2 sub_stripes 1
\t\tstripe 0 devid 1 offset 1048576
\t\tdev_uuid x
\t\tstripe 1 devid 2 offset 1048576
item 2 key (FIRST_CHUNK_TREE CHUNK_ITEM 2) itemoff 1 itemsize 1
\tlength 4194304 owner 2 stripe_len 65536 type METADATA|RAID1
\tnum_stripes 2 sub_stripes 1
\t\tstripe 0 devid 2 offset 8388608
\t\tstripe 1 devid 1 offset 8388608
";
        let m = btrfs(&lines(sb), &lines(tree)).unwrap();
        use BlockKind::*;
        assert_eq!(
            kinds(&m),
            [
                (Superblock, 1),
                (BackupSuperblock, 1),
                (BtrfsMetadata, 1024),
                (BtrfsData, 1024),
                (Unallocated, 25600 - 2050),
            ]
        );
    }

    #[test]
    fn xfs_places_the_log_by_group() {
        let sb = "blocksize = 4096\ndblocks = 81920\nlogstart = 65543\nagblocks = 20480\nagcount = 4\nlogblocks = 16384\nsectsize = 512\ninodesize = 512\nicount = 128\nagblklog = 15\n";
        let free = "    agno    agbno      len\n       0        7       13\n       3       13    20467\n   from      to extents  blocks    pct\n      1       1       1       1   0.00\n";
        let m = xfs(&lines(sb), &lines(free)).unwrap();
        let log = m
            .regions
            .iter()
            .find(|r| r.kind == BlockKind::Journal)
            .unwrap();
        assert_eq!((log.start, log.len), (2 * 20480 + 7, 16384));
        assert!(kinds(&m).contains(&(BlockKind::BackupSuperblock, 3)));
        assert!(kinds(&m).contains(&(BlockKind::Free, 13 + 20467)));
    }

    #[test]
    fn unreadable_output_is_an_error_with_the_tools_words() {
        let s = [Section {
            name: "groups".into(),
            code: Some(1),
            missing: None,
            lines: lines("dumpe2fs: Bad magic number in super-block"),
        }];
        let e = parse(&FsKind::Ext, &s).unwrap_err();
        assert!(e.contains("Bad magic number"), "{e}");
    }
}
