//! Disk Tools window: filesystem scan, fragmentation, block types and bad
//! blocks for one disk. Checks run on a worker thread, one at a time, and
//! only ever read. The engine is `tmog_core::disktools`.

use crate::sampler::Snapshot;
use eframe::egui;
use egui::{Color32, RichText};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tmog_core::disktools::blocks::{self, BlockKind, BlockMap, KINDS};
use tmog_core::disktools::run::{self, As, Event, RunError};
use tmog_core::disktools::{
    FsKind, Level, Report, Volume, badblocks, frag, group_digits, human_bytes, scan,
    space::{self, FileRoom, ROOM_CRITICAL, ROOM_LOW},
    volumes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Scan,
    Fragmentation,
    Blocks,
    Bad,
}

/// One kind of job. `Health` and `Read` share the Bad blocks tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Scan,
    Fragmentation,
    Blocks,
    Health,
    Read,
}

enum Done {
    Report(Report),
    Map(BlockMap),
    Read(Report, Vec<u64>),
}

#[derive(Default)]
struct Status {
    /// False while the password prompt is up.
    started: bool,
    percent: Option<f32>,
    note: String,
}

struct Job {
    check: Check,
    cancel: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    rx: crossbeam_channel::Receiver<Result<Done, RunError>>,
    began: Instant,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Slices of the disk drawn as squares.
const COLS: usize = 96;
const ROWS: usize = 10;

struct MapView {
    map: BlockMap,
    totals: Vec<blocks::KindTotal>,
    cells: Vec<[u64; KINDS]>,
}

impl MapView {
    fn new(map: BlockMap) -> Self {
        let n = (COLS * ROWS).min(map.total as usize).max(1);
        MapView {
            totals: map.totals(),
            cells: map.cells(n),
            map,
        }
    }
}

/// What the checks found on the selected filesystem.
#[derive(Default)]
struct Results {
    scan: Option<Report>,
    frag: Option<Report>,
    map: Option<MapView>,
    health: Option<Report>,
    read: Option<(Report, Vec<u64>)>,
    /// The last check that did not finish, and why.
    error: Option<(Check, String)>,
}

pub struct DiskTools {
    open: bool,
    disk: String,
    model: String,
    rotational: Option<u64>,
    volumes: Vec<Volume>,
    selected: usize,
    tab: Tab,
    job: Option<Job>,
    results: Results,
    lookup: String,
    /// Contents of the open info popup, and when they were read.
    info: Option<(Info, Instant)>,
}

/// What the info popup shows for one disk.
struct Info {
    disk: String,
    capacity: Option<u64>,
    volumes: Vec<(Volume, Option<space::Space>)>,
}

impl Info {
    fn read(disk: &str) -> Info {
        Info {
            disk: disk.to_string(),
            capacity: space::capacity(Path::new("/"), disk),
            volumes: volumes::list(Path::new("/"), disk)
                .into_iter()
                .map(|v| {
                    let s = space::read(Path::new("/"), &v);
                    (v, s)
                })
                .collect(),
        }
    }
}

impl Default for DiskTools {
    fn default() -> Self {
        DiskTools {
            open: false,
            disk: String::new(),
            model: String::new(),
            rotational: None,
            volumes: Vec::new(),
            selected: 0,
            tab: Tab::Scan,
            job: None,
            results: Results::default(),
            lookup: String::new(),
            info: None,
        }
    }
}

impl DiskTools {
    /// The button on a disk's line of the Disks page.
    pub fn button(&mut self, ui: &mut egui::Ui, s: &Snapshot, disk: &str) {
        let running = self.job.is_some();
        let mine = self.disk == disk;
        let text = if running && mine {
            "Tools (running)"
        } else {
            "Tools"
        };
        let hint = "Filesystem scan, fragmentation, block types and bad blocks";
        let r = ui
            .add_enabled(!running || mine, egui::Button::new(text).small())
            .on_hover_text(hint)
            .on_disabled_hover_text(format!("A check is running on {}", self.disk));
        if r.clicked() {
            self.open_for(s, disk);
        }
    }

    /// The circled "i": capacity, free space and room for new files.
    pub fn info_button(&mut self, ui: &mut egui::Ui, disk: &str) {
        let r = info_icon(ui).on_hover_text("Capacity, free space and free inodes or metadata");
        egui::Popup::from_toggle_button_response(&r)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                let fresh = self.info.as_ref().is_some_and(|(i, at)| {
                    i.disk == disk && at.elapsed() < std::time::Duration::from_secs(5)
                });
                if !fresh {
                    self.info = Some((Info::read(disk), Instant::now()));
                }
                if let Some((i, _)) = &self.info {
                    info_ui(ui, i);
                }
            });
    }

    pub fn open_for(&mut self, s: &Snapshot, disk: &str) {
        self.open = true;
        if self.job.is_some() {
            return;
        }
        let list = volumes::list(Path::new("/"), disk);
        // reopening the same disk keeps what was found
        if self.disk == disk && self.volumes == list {
            return;
        }
        let id = s.disk_ids.get(disk);
        self.disk = disk.to_string();
        self.model = id.and_then(|i| i.model.clone()).unwrap_or_default();
        self.rotational = id.and_then(|i| i.rotational);
        // start on the filesystem people mean: / if it is here
        self.selected = list
            .iter()
            .position(|v| v.mounts.iter().any(|m| m == "/"))
            .or_else(|| list.iter().position(Volume::mounted))
            .unwrap_or(0);
        self.volumes = list;
        self.results = Results::default();
        self.lookup.clear();
    }

    pub fn window(&mut self, ctx: &egui::Context) {
        self.poll();
        if self.job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        if !self.open {
            return;
        }
        let mut open = true;
        let title = if self.model.is_empty() {
            format!("Disk tools: {}", self.disk)
        } else {
            format!("Disk tools: {} ({})", self.disk, self.model)
        };
        egui::Window::new(title)
            .open(&mut open)
            .id(egui::Id::new("rstmog-disk-tools"))
            .collapsible(false)
            .default_size([800.0, 540.0])
            .min_width(560.0)
            .default_pos([170.0, 60.0])
            .show(ctx, |ui| self.contents(ui));
        self.open = open;
    }

    fn contents(&mut self, ui: &mut egui::Ui) {
        if self.volumes.is_empty() {
            ui.label("No filesystem was found on this disk.");
            ui.label("Its drive health can still be checked:");
        }
        let running = self.job.is_some();
        let mut pick = self.selected;
        ui.horizontal(|ui| {
            if self.volumes.is_empty() {
                return;
            }
            ui.label("Filesystem");
            ui.add_enabled_ui(!running, |ui| {
                egui::ComboBox::from_id_salt("disk_tools_volume")
                    .width(380.0)
                    .selected_text(self.volumes[self.selected].label())
                    .show_ui(ui, |ui| {
                        for (i, v) in self.volumes.iter().enumerate() {
                            ui.selectable_value(&mut pick, i, v.label());
                        }
                    });
            });
            ui.weak(human_bytes(self.volumes[self.selected].size_bytes));
        });
        if pick != self.selected {
            self.selected = pick;
            self.results = Results::default();
            self.lookup.clear();
        }
        ui.horizontal(|ui| {
            for (label, tab) in [
                ("Filesystem scan", Tab::Scan),
                ("Fragmentation", Tab::Fragmentation),
                ("Block types", Tab::Blocks),
                ("Bad blocks", Tab::Bad),
            ] {
                ui.selectable_value(&mut self.tab, tab, label);
            }
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| match self.tab {
                Tab::Scan => self.scan_tab(ui),
                Tab::Fragmentation => self.frag_tab(ui),
                Tab::Blocks => self.blocks_tab(ui),
                Tab::Bad => self.bad_tab(ui),
            });
    }

    fn volume(&self) -> Option<&Volume> {
        self.volumes.get(self.selected)
    }

    fn scan_tab(&mut self, ui: &mut egui::Ui) {
        ui.label("Checks the filesystem's structure for errors. It only reads; nothing is repaired or changed.");
        let Some(v) = self.volume().cloned() else {
            return;
        };
        if scan::script(&v).is_none() {
            unsupported(ui, &v);
            return;
        }
        if v.kind() == FsKind::Btrfs && v.mounted() {
            ui.label("On btrfs this reads all data in use and compares it with its checksums, so a large disk can take a while.");
        } else if v.mounted() {
            ui.label(
                "This filesystem is in use, so the result can include changes made during the scan.",
            );
        }
        password_line(ui, &scan::command(&v));
        self.run_row(ui, Check::Scan, "Scan");
        if let Some(r) = &self.results.scan {
            report_ui(ui, r, "Tool output");
        }
    }

    fn frag_tab(&mut self, ui: &mut egui::Ui) {
        ui.label("Counts how many separate pieces each file is stored in. No password is needed; files your account cannot open are skipped.");
        let Some(v) = self.volume().cloned() else {
            return;
        };
        if !v.mounted() {
            ui.add_space(6.0);
            ui.label("Mount this filesystem to check its files.");
            return;
        }
        ui.add_space(4.0);
        self.run_row(ui, Check::Fragmentation, "Check fragmentation");
        if let Some(r) = &self.results.frag {
            report_ui(ui, r, "Most fragmented files");
        }
    }

    fn blocks_tab(&mut self, ui: &mut egui::Ui) {
        ui.label("Shows what each part of the filesystem is used for: superblocks, descriptors, bitmaps, journal, data and free space.");
        let Some(v) = self.volume().cloned() else {
            return;
        };
        if blocks::script(&v.kind()).is_none() {
            unsupported(ui, &v);
            return;
        }
        password_line(ui, blocks::commands(&v.kind()));
        self.run_row(ui, Check::Blocks, "Read block types");
        let bad = self
            .results
            .read
            .as_ref()
            .map_or(&[][..], |(_, b)| b.as_slice());
        if let Some(view) = &self.results.map {
            map_ui(ui, view, &mut self.lookup, bad);
        }
    }

    fn bad_tab(&mut self, ui: &mut egui::Ui) {
        ui.label("A bad (or dead) block is a spot on the disk that can no longer be read or written reliably.");
        ui.label("Drives keep spare blocks and swap them in for dead ones on their own. A few replaced blocks are normal with age. Blocks that cannot be read, or a count that keeps growing, mean the drive is failing.");
        password_line(ui, &format!("smartctl -a /dev/{}", self.disk));
        self.run_row(ui, Check::Health, "Check for bad blocks");
        if let Some(r) = &self.results.health {
            report_ui(ui, r, "Drive report");
        }
        let Some(v) = self.volume().cloned() else {
            return;
        };
        ui.add_space(10.0);
        ui.separator();
        ui.label(RichText::new("Read every block").strong());
        ui.label(format!(
            "Reads all {} of {} to find spots the drive has not noticed yet. It never writes. Expect minutes on an SSD and hours on a large hard disk.",
            human_bytes(v.size_bytes),
            v.kname
        ));
        self.run_row(ui, Check::Read, "Read every block");
        if let Some((r, bad)) = &self.results.read {
            report_ui(ui, r, "Tool output");
            if !bad.is_empty() {
                bad_list(ui, bad, self.results.map.as_ref().map(|m| &m.map));
            }
        }
    }

    /// Run button, or progress and Cancel while this check runs.
    fn run_row(&mut self, ui: &mut egui::Ui, check: Check, label: &str) {
        ui.add_space(4.0);
        match &self.job {
            Some(j) if j.check == check => {
                let (started, percent, note) = {
                    let s = j.status.lock().unwrap_or_else(|e| e.into_inner());
                    (s.started, s.percent, s.note.clone())
                };
                let stopping = j.cancel.load(Ordering::Relaxed);
                ui.horizontal(|ui| {
                    ui.spinner();
                    let secs = j.began.elapsed().as_secs();
                    ui.label(if stopping {
                        "Stopping...".to_string()
                    } else if !started {
                        "Waiting for the administrator password...".to_string()
                    } else {
                        format!("Running, {}:{:02}  {note}", secs / 60, secs % 60)
                    });
                    if ui
                        .add_enabled(!stopping, egui::Button::new("Cancel"))
                        .clicked()
                    {
                        j.cancel.store(true, Ordering::Relaxed);
                    }
                });
                if let Some(p) = percent.filter(|_| started) {
                    ui.add(
                        egui::ProgressBar::new((p / 100.0).clamp(0.0, 1.0))
                            .desired_width(420.0)
                            .text(format!("{p:.1}%")),
                    );
                }
            }
            other => {
                let busy = other.is_some();
                if ui
                    .add_enabled(!busy, egui::Button::new(label))
                    .on_disabled_hover_text("Another check is running")
                    .clicked()
                {
                    self.start(check, ui.ctx().clone());
                }
            }
        }
        if let Some((c, why)) = &self.results.error
            && *c == check
        {
            ui.colored_label(level_color(ui, Level::Note), why);
        }
        ui.add_space(4.0);
    }

    fn start(&mut self, check: Check, ctx: egui::Context) {
        let disk_dev = format!("/dev/{}", self.disk.replace('!', "/"));
        // Drive health also works on a disk without a filesystem.
        let v = self.volume().cloned().unwrap_or(Volume {
            kname: self.disk.clone(),
            mapper: None,
            fs_type: String::new(),
            mounts: Vec::new(),
            size_bytes: 0,
        });
        let r = &mut self.results;
        r.error = None;
        match check {
            Check::Scan => r.scan = None,
            Check::Fragmentation => r.frag = None,
            Check::Blocks => r.map = None,
            Check::Health => r.health = None,
            Check::Read => r.read = None,
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(Status::default()));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (c, st, rotational) = (cancel.clone(), status.clone(), self.rotational);
        let spawned = std::thread::Builder::new()
            .name("rstmog-diskcheck".into())
            .spawn(move || {
                let r = perform(check, &v, &disk_dev, rotational, &c, &st);
                let _ = tx.send(r);
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => {
                self.job = Some(Job {
                    check,
                    cancel,
                    status,
                    rx,
                    began: Instant::now(),
                })
            }
            Err(e) => {
                self.results.error = Some((check, format!("Could not start the check: {e}")));
            }
        }
    }

    /// Take a finished job's result.
    fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        let res = match job.rx.try_recv() {
            Ok(r) => r,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                Err(RunError::Failed("The check stopped unexpectedly.".into()))
            }
        };
        let check = job.check;
        self.job = None;
        self.finish(check, res);
    }

    fn finish(&mut self, check: Check, res: Result<Done, RunError>) {
        let r = &mut self.results;
        match (check, res) {
            (Check::Scan, Ok(Done::Report(x))) => r.scan = Some(x),
            (Check::Fragmentation, Ok(Done::Report(x))) => r.frag = Some(x),
            (Check::Health, Ok(Done::Report(x))) => r.health = Some(x),
            (Check::Blocks, Ok(Done::Map(m))) => r.map = Some(MapView::new(m)),
            (Check::Read, Ok(Done::Read(x, bad))) => r.read = Some((x, bad)),
            (_, Ok(_)) => {}
            (_, Err(e)) => {
                r.error = Some((
                    check,
                    match e {
                        RunError::Cancelled => "Cancelled.".into(),
                        RunError::Denied => {
                            "Not run: the administrator password was not given.".into()
                        }
                        RunError::Failed(why) => why,
                    },
                ))
            }
        }
    }
}

/// The work itself, on the worker thread.
fn perform(
    check: Check,
    v: &Volume,
    disk_dev: &str,
    rotational: Option<u64>,
    cancel: &AtomicBool,
    status: &Mutex<Status>,
) -> Result<Done, RunError> {
    let set = |f: &dyn Fn(&mut Status)| f(&mut status.lock().unwrap_or_else(|e| e.into_inner()));
    let dev = v.dev_path();
    let unsupported = || RunError::Failed("This filesystem type is not supported.".into());
    if check == Check::Fragmentation {
        set(&|s| s.started = true);
        let r = frag::check(v, cancel, &mut |st| {
            set(&|s| s.note = format!("{} files", group_digits(st.files)))
        });
        return match r {
            Ok(st) => Ok(Done::Report(frag::interpret(v, &st, rotational))),
            Err(frag::FragError::Cancelled) => Err(RunError::Cancelled),
            Err(frag::FragError::NotMounted) => {
                Err(RunError::Failed("This filesystem is not mounted.".into()))
            }
            Err(frag::FragError::Unsupported) => Err(RunError::Failed(format!(
                "{} does not report where its files are stored, so this cannot be checked.",
                v.fs_type
            ))),
        };
    }
    let mount = v.mounts.first().map_or("", String::as_str);
    let (script, second) = match check {
        Check::Scan => (scan::script(v).ok_or_else(unsupported)?, mount),
        Check::Blocks => (blocks::script(&v.kind()).ok_or_else(unsupported)?, mount),
        Check::Health => (badblocks::health_script(&v.kind()), disk_dev),
        Check::Read | Check::Fragmentation => (badblocks::READ_TEST, mount),
    };
    let sections = run::run(script, &[&dev, second], As::Root, cancel, &mut |e| {
        let percent = match e {
            Event::Started => {
                set(&|s| s.started = true);
                return true;
            }
            Event::Progress(p) => Some(p),
            Event::Line(l) => match check {
                Check::Scan => scan::e2fsck_progress(l),
                Check::Read => badblocks::read_progress(l),
                _ => None,
            },
        };
        if percent.is_some() {
            set(&|s| s.percent = percent);
        }
        percent.is_some()
    })?;
    Ok(match check {
        Check::Scan => Done::Report(scan::interpret(v, &sections)),
        Check::Blocks => Done::Map(blocks::parse(&v.kind(), &sections).map_err(RunError::Failed)?),
        Check::Health => Done::Report(badblocks::interpret_health(
            &sections,
            badblocks::kernel_counters(Path::new("/"), v),
        )),
        Check::Read | Check::Fragmentation => {
            let (r, bad) = badblocks::interpret_read(&sections);
            Done::Read(r, bad)
        }
    })
}

fn unsupported(ui: &mut egui::Ui, v: &Volume) {
    ui.add_space(6.0);
    let why = match v.fs_type.as_str() {
        "crypto_LUKS" => {
            "This partition is encrypted and locked. Unlock it to check the filesystem inside."
                .to_string()
        }
        "zfs_member" => {
            "This disk belongs to a ZFS pool. ZFS checks itself: sudo zpool scrub POOL starts a check, and zpool status -v shows the result."
                .to_string()
        }
        t => format!("{t} is not supported here. ext2/3/4, btrfs, xfs and FAT are."),
    };
    ui.label(why);
}

fn password_line(ui: &mut egui::Ui, command: &str) {
    ui.add_space(4.0);
    ui.weak(format!(
        "Asks for the administrator password, then runs: {command}"
    ));
}

fn level_color(ui: &egui::Ui, l: Level) -> Color32 {
    let dark = ui.visuals().dark_mode;
    match (l, dark) {
        (Level::Good, true) => Color32::from_rgb(120, 220, 140),
        (Level::Good, false) => Color32::from_rgb(20, 120, 50),
        (Level::Note, true) => Color32::from_rgb(235, 180, 80),
        (Level::Note, false) => Color32::from_rgb(150, 90, 0),
        (Level::Bad, true) => Color32::from_rgb(240, 110, 110),
        (Level::Bad, false) => Color32::from_rgb(180, 30, 30),
        (Level::Unknown, _) => ui.visuals().weak_text_color(),
    }
}

/// Word in front of a finding, so its level does not rest on color.
fn level_word(l: Level) -> &'static str {
    match l {
        Level::Good => "OK",
        Level::Unknown => "?",
        Level::Note => "Note",
        Level::Bad => "Bad",
    }
}

fn report_ui(ui: &mut egui::Ui, r: &Report, raw_title: &str) {
    ui.add_space(4.0);
    ui.label(
        RichText::new(&r.headline)
            .size(16.0)
            .strong()
            .color(level_color(ui, r.level)),
    );
    ui.add_space(2.0);
    for (l, text) in &r.points {
        ui.horizontal_top(|ui| {
            ui.add_sized(
                [34.0, 14.0],
                egui::Label::new(RichText::new(level_word(*l)).color(level_color(ui, *l))),
            );
            ui.add(egui::Label::new(text).wrap());
        });
    }
    if !r.advice.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new("What to do").strong());
        for a in &r.advice {
            ui.add(egui::Label::new(a).wrap().selectable(true));
        }
    }
    if !r.raw.is_empty() {
        egui::CollapsingHeader::new(raw_title)
            .id_salt(raw_title)
            .show(ui, |ui| raw_ui(ui, &r.raw));
    }
}

/// Tool output can be long: lay out only the lines in view.
fn raw_ui(ui: &mut egui::Ui, raw: &str) {
    let lines: Vec<&str> = raw.lines().collect();
    let h = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::both()
        .id_salt("raw")
        .max_height(220.0)
        .auto_shrink([false, true])
        .show_rows(ui, h, lines.len(), |ui, rows| {
            for l in &lines[rows] {
                ui.add(egui::Label::new(RichText::new(*l).monospace()).extend());
            }
        });
}

fn kind_color(k: BlockKind) -> Color32 {
    use BlockKind::*;
    match k {
        Free | Unallocated => Color32::from_rgb(72, 78, 90),
        Data | FatData | BtrfsData => Color32::from_rgb(70, 130, 200),
        BtrfsMetadata | InodeTable => Color32::from_rgb(60, 175, 160),
        Journal => Color32::from_rgb(235, 170, 60),
        InodeBitmap => Color32::from_rgb(150, 205, 90),
        BlockBitmap => Color32::from_rgb(95, 160, 60),
        ReservedGdt => Color32::from_rgb(150, 115, 195),
        GroupDescriptors | AgHeader | FatTable => Color32::from_rgb(190, 100, 215),
        RootDir | BtrfsSystem => Color32::from_rgb(225, 130, 175),
        Boot => Color32::from_rgb(160, 130, 100),
        BackupSuperblock => Color32::from_rgb(240, 215, 110),
        Superblock => Color32::from_rgb(250, 245, 225),
        Bad => Color32::from_rgb(235, 60, 60),
    }
}

/// One table row: four fixed columns, then one that takes the rest.
fn kind_row(ui: &mut egui::Ui, widths: [f32; 4], mut cell: impl FnMut(&mut egui::Ui, usize)) {
    ui.horizontal_top(|ui| {
        for (i, w) in widths.into_iter().enumerate() {
            ui.allocate_ui_with_layout(
                egui::vec2(w, 16.0),
                egui::Layout::left_to_right(egui::Align::Min),
                |ui| {
                    ui.set_min_width(w);
                    cell(ui, i);
                },
            );
        }
        cell(ui, widths.len());
    });
}

/// A small circled "i" that acts as a button.
fn info_icon(ui: &mut egui::Ui) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::click());
    r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Disk info"));
    let color = ui.style().interact(&r).fg_stroke.color;
    let c = rect.center();
    let p = ui.painter();
    p.circle_stroke(c, 7.0, egui::Stroke::new(1.2_f32, color));
    p.circle_filled(c - egui::vec2(0.0, 3.2), 1.0, color);
    p.line_segment(
        [c - egui::vec2(0.0, 0.8), c + egui::vec2(0.0, 3.8)],
        egui::Stroke::new(1.5_f32, color),
    );
    r
}

pub(super) fn room_color(ui: &egui::Ui, percent: Option<f64>) -> Color32 {
    match percent {
        Some(p) if p < ROOM_CRITICAL => level_color(ui, Level::Bad),
        Some(p) if p < ROOM_LOW => level_color(ui, Level::Note),
        _ => ui.visuals().text_color(),
    }
}

/// Whole percent, rounded down so it never overstates what is left; one
/// decimal when it is low.
fn room_percent(p: f64) -> String {
    if p < ROOM_LOW {
        format!("{:.1}%", (p * 10.0).floor() / 10.0)
    } else {
        format!("{}%", p.floor())
    }
}

fn file_room_ui(ui: &mut egui::Ui, f: &FileRoom, fs_type: &str) {
    let p = f.free_percent();
    let (text, hint) = match (f, p) {
        (FileRoom::Inodes { total, free }, Some(p)) => (
            format!("{} inodes free", room_percent(p)),
            format!(
                "{} of {} left. Every file and folder uses one. When they run out, no new files can be created, even with space left.",
                group_digits(*free),
                group_digits(*total)
            ),
        ),
        (FileRoom::Metadata { free, .. }, Some(p)) => (
            format!("{} metadata space free", room_percent(p)),
            format!(
                "btrfs has no set number of inodes. It keeps file records in metadata space, with {} left to use. When that runs out, no new files can be created, even with space left.",
                space::gib(*free)
            ),
        ),
        (FileRoom::NoLimit, _) => (
            "No inode limit".into(),
            format!("{fs_type} has no set number of inodes to run out of."),
        ),
        (FileRoom::ReadOnly, _) => (
            "Read-only".into(),
            "Mounted read-only, so no files can be created on it.".into(),
        ),
        _ => ("-".into(), "This could not be read.".into()),
    };
    ui.colored_label(room_color(ui, p), text)
        .on_hover_text(hint);
}

/// `4.2% inodes free (4,200 of 100,000)`
pub(super) fn room_left(f: &FileRoom) -> String {
    let p = f.free_percent().map_or("-".to_string(), room_percent);
    match f {
        FileRoom::Inodes { total, free } => format!(
            "{p} inodes free ({} of {})",
            group_digits(*free),
            group_digits(*total)
        ),
        FileRoom::Metadata { free, .. } => format!(
            "{p} metadata space free ({}). btrfs keeps its inodes there.",
            space::gib(*free)
        ),
        _ => p,
    }
}

fn file_room_warning(v: &Volume, f: &FileRoom) -> Option<String> {
    let p = f.free_percent().filter(|&p| p < ROOM_LOW)?;
    let at = v.mounts.first().map_or("", String::as_str);
    let what = match f {
        FileRoom::Metadata { .. } => "metadata space",
        _ => "inodes",
    };
    let advice = file_room_advice(v, f)?;
    Some(format!(
        "{at}: {} of {what} left. {advice}",
        room_percent(p)
    ))
}

/// What running low means and what to do; None when there is enough.
pub(super) fn file_room_advice(v: &Volume, f: &FileRoom) -> Option<String> {
    let p = f.free_percent().filter(|&p| p < ROOM_LOW)?;
    let when = if p < ROOM_CRITICAL {
        "New files may fail at any time"
    } else {
        "New files will soon fail"
    };
    let fix = match f {
        FileRoom::Metadata { .. } => format!(
            "Delete files or old snapshots, or reclaim nearly empty chunks: sudo btrfs balance start -dusage=10 {}",
            v.mounts.first().map_or("", String::as_str)
        ),
        _ => "Delete files you do not need; many small files use the most.".to_string(),
    };
    Some(format!("{when}, even if there is free space.\n{fix}"))
}

fn info_ui(ui: &mut egui::Ui, i: &Info) {
    // A popup takes its width from its text
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
    let pct = |p: Option<f64>| p.map_or("-".to_string(), |p| format!("{p:.1}%"));
    ui.horizontal(|ui| {
        ui.label(RichText::new(&i.disk).strong());
        ui.label(match i.capacity {
            Some(c) => format!("{} total", space::gib(c)),
            None => "size unknown".into(),
        });
        if let Some(p) = space::disk_free_percent(&i.volumes) {
            let some_unmounted = i.volumes.iter().any(|(_, s)| s.is_none());
            ui.label(format!(
                "{} free{}",
                pct(Some(p)),
                if some_unmounted {
                    " on mounted filesystems"
                } else {
                    ""
                }
            ));
        }
    });
    if i.volumes.is_empty() {
        ui.weak("No filesystem was found on this disk.");
        return;
    }
    ui.separator();
    egui::Grid::new("disk_info")
        .num_columns(4)
        .spacing([18.0, 4.0])
        .show(ui, |ui| {
            for h in ["Filesystem", "Size", "Free", "Room for new files"] {
                ui.label(RichText::new(h).strong());
            }
            ui.end_row();
            for (v, s) in &i.volumes {
                ui.label(v.label());
                match s {
                    Some(s) => {
                        ui.label(space::gib(s.total));
                        ui.label(format!(
                            "{} ({})",
                            pct(s.free_percent()),
                            space::gib(s.available)
                        ));
                        file_room_ui(ui, &s.files, &v.fs_type);
                    }
                    None => {
                        ui.label(space::gib(v.size_bytes));
                        ui.label("-");
                        ui.label("-");
                    }
                }
                ui.end_row();
            }
        });
    for (v, s) in &i.volumes {
        if let Some(text) = s.as_ref().and_then(|s| file_room_warning(v, &s.files)) {
            ui.add_space(4.0);
            ui.colored_label(
                room_color(ui, s.as_ref().and_then(|s| s.files.free_percent())),
                text,
            );
        }
    }
}

fn swatch(ui: &mut egui::Ui, k: BlockKind) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
    ui.painter().rect(
        rect,
        2.0,
        kind_color(k),
        egui::Stroke::new(1.0_f32, Color32::from_gray(110)),
        egui::StrokeKind::Inside,
    );
}

fn map_ui(ui: &mut egui::Ui, view: &MapView, lookup: &mut String, bad: &[u64]) {
    let map = &view.map;
    let n = view.cells.len();
    let per_cell = map.total.div_ceil(n as u64);
    ui.label(format!(
        "{} blocks of {}. Each square is about {}, colored by what fills most of it. Click one to look it up.",
        group_digits(map.total),
        human_bytes(map.block_size),
        human_bytes(per_cell * map.block_size)
    ));
    let side = (ui.available_width() / COLS as f32)
        .floor()
        .clamp(4.0, 12.0);
    let rows = n.div_ceil(COLS);
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(side * COLS as f32, side * rows as f32),
        egui::Sense::click(),
    );
    let painter = ui.painter_at(rect);
    for (i, c) in view.cells.iter().enumerate() {
        let min = rect.min + egui::vec2((i % COLS) as f32 * side, (i / COLS) as f32 * side);
        // one bad block matters more than whatever surrounds it
        let k = if c[BlockKind::Bad as usize] > 0 {
            BlockKind::Bad
        } else {
            blocks::dominant(c)
        };
        painter.rect_filled(
            egui::Rect::from_min_size(min, egui::vec2(side - 1.0, side - 1.0)),
            0.0,
            kind_color(k),
        );
    }
    let hovered = resp.hover_pos().and_then(|p| {
        let d = p - rect.min;
        let i = (d.y / side) as usize * COLS + (d.x / side) as usize;
        (i < n).then_some(i)
    });
    if let Some(i) = hovered {
        let start = blocks::cell_start(map.total, n, i);
        let end = blocks::cell_start(map.total, n, i + 1);
        if resp.clicked() {
            *lookup = start.to_string();
        }
        let c = view.cells[i];
        resp.on_hover_ui_at_pointer(|ui| {
            ui.label(format!(
                "Blocks {} to {}",
                group_digits(start),
                group_digits(end.saturating_sub(1))
            ));
            for k in (0..KINDS).rev().filter(|&k| c[k] > 0) {
                ui.horizontal(|ui| {
                    swatch(ui, blocks::kind_at(k));
                    ui.label(format!(
                        "{}: {}",
                        blocks::kind_at(k).label(),
                        group_digits(c[k])
                    ));
                });
            }
        });
    }
    ui.add_space(6.0);
    lookup_ui(ui, map, lookup, bad);
    ui.add_space(6.0);
    // Fixed columns: a Grid sizes its rows before the last column wraps.
    const WIDTHS: [f32; 4] = [176.0, 90.0, 78.0, 58.0];
    kind_row(ui, WIDTHS, |ui, i| {
        let head = ["Type", "Blocks", "Size", "Share", "What it is"][i];
        ui.label(RichText::new(head).strong());
    });
    for t in &view.totals {
        kind_row(ui, WIDTHS, |ui, i| match i {
            0 => {
                swatch(ui, t.kind);
                let hint = format!(
                    "{} area(s); the first starts at block {}. Click to look it up.",
                    group_digits(t.areas),
                    group_digits(t.first)
                );
                if ui.link(t.kind.label()).on_hover_text(hint).clicked() {
                    *lookup = t.first.to_string();
                }
            }
            1 => {
                ui.label(group_digits(t.blocks));
            }
            2 => {
                ui.label(human_bytes(t.blocks * map.block_size));
            }
            3 => {
                let pct = t.blocks as f64 * 100.0 / map.total as f64;
                ui.label(if pct < 0.01 {
                    "<0.01%".to_string()
                } else {
                    format!("{pct:.2}%")
                });
            }
            _ => {
                ui.add(egui::Label::new(t.kind.explain()).wrap());
            }
        });
    }
    ui.add_space(4.0);
    if let Some(f) = map.largest_free() {
        ui.weak(format!(
            "Largest free stretch: {}, starting at block {}.",
            human_bytes(f.len * map.block_size),
            group_digits(f.start)
        ));
    }
    for n in &map.notes {
        ui.weak(n);
    }
}

fn lookup_ui(ui: &mut egui::Ui, map: &BlockMap, lookup: &mut String, bad: &[u64]) {
    ui.horizontal(|ui| {
        ui.label("What is in block");
        ui.add(
            egui::TextEdit::singleline(lookup)
                .hint_text("number")
                .desired_width(120.0),
        );
        let digits: String = lookup.chars().filter(|c| !matches!(c, ',' | ' ')).collect();
        if digits.is_empty() {
            return;
        }
        let Some(r) = digits.parse().ok().and_then(|b| map.lookup(b)) else {
            ui.label(format!(
                "Enter a number from 0 to {}.",
                group_digits(map.total.saturating_sub(1))
            ));
            return;
        };
        swatch(ui, r.kind);
        ui.label(RichText::new(r.kind.label()).strong());
        ui.label(format!(
            "blocks {} to {}, {} into the filesystem",
            group_digits(r.start),
            group_digits(r.start + r.len - 1),
            human_bytes(r.start * map.block_size)
        ));
        if let Ok(b) = digits.parse::<u64>()
            && bad
                .iter()
                .any(|&x| x * badblocks::READ_BLOCK / map.block_size == b)
        {
            ui.colored_label(level_color(ui, Level::Bad), "could not be read");
        }
    });
}

/// Unreadable blocks from the read test, with what they hold when the
/// block map has been read.
fn bad_list(ui: &mut egui::Ui, bad: &[u64], map: Option<&BlockMap>) {
    ui.label(RichText::new("Unreadable blocks").strong());
    if map.is_none() {
        ui.weak("Read the Block types tab to see what these blocks hold.");
    }
    for &b in bad.iter().take(50) {
        let at = b * badblocks::READ_BLOCK;
        let mut line = format!("{} into the filesystem", human_bytes(at));
        if let Some(m) = map
            && let Some(r) = m.lookup(at / m.block_size)
        {
            line = format!(
                "block {}, {line}: {}",
                group_digits(at / m.block_size),
                r.kind.label()
            );
        }
        ui.label(line);
    }
    if bad.len() > 50 {
        ui.weak(format!("... and {} more", bad.len() - 50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmog_core::disktools::run::Section;

    fn volume(fs: &str) -> Volume {
        Volume {
            kname: "sda2".into(),
            mapper: None,
            fs_type: fs.into(),
            mounts: vec!["/".into()],
            size_bytes: 400 << 20,
        }
    }

    fn tools(tab: Tab) -> DiskTools {
        DiskTools {
            open: true,
            disk: "sda".into(),
            model: "Example Disk".into(),
            rotational: Some(1),
            volumes: vec![volume("ext4"), volume("zfs_member")],
            tab,
            ..Default::default()
        }
    }

    fn map() -> BlockMap {
        let text = "\
Filesystem features:      has_journal extent
Block count:              102400
First block:              0
Block size:               4096


Group 0: (Blocks 0-32767) csum 0xd909 [ITABLE_ZEROED]
  Primary superblock at 0, Group descriptors at 1-1
  Reserved GDT blocks at 2-50
  Block bitmap at 51 (+51), csum 0xd463c09d
  Inode bitmap at 67 (+67), csum 0xf3386d8e
  Inode table at 83-6482 (+83)
  Free blocks: 9000-32767
Group 1: (Blocks 32768-65535) csum 0xf732 [INODE_UNINIT, ITABLE_ZEROED]
  Backup superblock at 32768, Group descriptors at 32769-32769
  Free blocks: 50000-65535, 65536-102399";
        let sec = |name: &str, t: &str| Section {
            name: name.into(),
            code: Some(0),
            missing: None,
            lines: t.lines().map(str::to_string).collect(),
        };
        blocks::parse(
            &FsKind::Ext,
            &[
                sec("groups", text),
                sec("journal", "EXTENTS:\n(0-4095):40000-44095"),
                sec("bad", "35000"),
            ],
        )
        .unwrap()
    }

    /// Draw the window twice (the first pass only measures) and return
    /// its text.
    fn draw(t: &mut DiskTools) -> String {
        let ctx = egui::Context::default();
        let mut out = String::new();
        for _ in 0..2 {
            out.clear();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1100.0, 1400.0),
                )),
                ..Default::default()
            };
            let full = ctx.run(raw, |ctx| t.window(ctx));
            fn walk(s: &egui::Shape, out: &mut String) {
                match s {
                    egui::Shape::Text(t) => {
                        out.push_str(t.galley.text());
                        out.push('\n');
                    }
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                    _ => {}
                }
            }
            full.shapes.iter().for_each(|c| walk(&c.shape, &mut out));
        }
        out
    }

    #[test]
    fn every_tab_says_what_it_runs_before_it_runs() {
        for (tab, want) in [
            (Tab::Scan, "runs: e2fsck -fn /dev/sda2"),
            (Tab::Fragmentation, "No password is needed"),
            (Tab::Blocks, "runs: dumpe2fs, debugfs (read-only)"),
            (Tab::Bad, "runs: smartctl -a /dev/sda"),
        ] {
            let text = draw(&mut tools(tab));
            assert!(text.contains(want), "{tab:?}: {text}");
        }
    }

    #[test]
    fn an_unsupported_filesystem_offers_no_button() {
        let mut t = tools(Tab::Scan);
        t.selected = 1;
        let text = draw(&mut t);
        assert!(text.contains("zpool scrub"), "{text}");
        assert!(!text.lines().any(|l| l == "Scan"), "{text}");
    }

    #[test]
    fn block_types_are_totalled_and_looked_up() {
        let mut t = tools(Tab::Blocks);
        t.finish(Check::Blocks, Ok(Done::Map(map())));
        t.lookup = "40,001".into();
        let text = draw(&mut t);
        for want in [
            "Superblock",
            "Group descriptors (GDT)",
            "Journal",
            "Marked bad",
            "blocks 40,000 to 44,095, 156.2 MiB into the filesystem",
        ] {
            assert!(text.contains(want), "missing {want}: {text}");
        }
        t.lookup = "102400".into();
        assert!(draw(&mut t).contains("from 0 to 102,399"));
    }

    #[test]
    fn unreadable_blocks_name_what_they_hold() {
        let mut t = tools(Tab::Bad);
        t.finish(Check::Blocks, Ok(Done::Map(map())));
        let r = Report::new(Level::Bad, "1 block could not be read.");
        t.finish(Check::Read, Ok(Done::Read(r, vec![40002])));
        let text = draw(&mut t);
        assert!(text.contains("block 40,002, 156.3 MiB into the filesystem: Journal"));
    }

    #[test]
    fn a_refused_password_is_reported_on_its_own_check_only() {
        let mut t = tools(Tab::Bad);
        t.finish(Check::Health, Err(RunError::Denied));
        let text = draw(&mut t);
        assert_eq!(text.matches("password was not given").count(), 1);
        t.tab = Tab::Scan;
        assert!(!draw(&mut t).contains("password was not given"));
    }

    #[test]
    fn room_wording_rounds_down_and_names_what_is_left() {
        assert_eq!(room_percent(12.9), "12%");
        assert_eq!(room_percent(4.29), "4.2%");
        assert_eq!(
            room_left(&FileRoom::Inodes {
                total: 100_000,
                free: 4_200
            }),
            "4.2% inodes free (4,200 of 100,000)"
        );
        assert_eq!(room_left(&FileRoom::NoLimit), "-");
        let v = volume("ext4");
        assert!(file_room_advice(&v, &FileRoom::NoLimit).is_none());
        let low = FileRoom::Inodes {
            total: 100,
            free: 4,
        };
        let advice = file_room_advice(&v, &low).unwrap();
        assert!(
            advice.contains("New files may fail at any time"),
            "{advice}"
        );
        let warn = file_room_warning(&v, &low).unwrap();
        assert!(warn.starts_with("/:"), "{warn}");
    }

    fn info() -> Info {
        let space = |total: u64, used: u64, files| space::Space {
            total: total << 30,
            used: used << 30,
            available: (total - used) << 30,
            files,
        };
        let sized = |mut v: Volume, gib: u64| {
            v.size_bytes = gib << 30;
            v
        };
        Info {
            disk: "sda".into(),
            capacity: Some(1000 << 30),
            volumes: vec![
                (
                    sized(volume("ext4"), 400),
                    Some(space(
                        400,
                        100,
                        FileRoom::Inodes {
                            total: 1000,
                            free: 949,
                        },
                    )),
                ),
                (
                    sized(volume("btrfs"), 400),
                    Some(space(
                        400,
                        300,
                        FileRoom::Metadata {
                            total: 1000,
                            free: 42,
                        },
                    )),
                ),
                (
                    sized(volume("vfat"), 0),
                    Some(space(0, 0, FileRoom::NoLimit)),
                ),
            ],
        }
    }

    #[test]
    fn warnings_start_below_ten_percent() {
        let w = |free| file_room_warning(&volume("ext4"), &FileRoom::Inodes { total: 1000, free });
        assert_eq!(w(100), None);
        assert!(
            w(99)
                .unwrap()
                .contains("9.9% of inodes left. New files will soon")
        );
        assert!(w(49).unwrap().contains("may fail at any time"));
        assert_eq!(file_room_warning(&volume("vfat"), &FileRoom::NoLimit), None);
        assert_eq!(room_percent(99.99), "99%");
    }

    #[test]
    fn info_shows_capacity_free_space_and_inodes() {
        let ctx = egui::Context::default();
        let mut text = String::new();
        let full = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| info_ui(ui, &info()));
        });
        for c in &full.shapes {
            if let egui::Shape::Text(t) = &c.shape {
                text.push_str(t.galley.text());
                text.push('\n');
            }
        }
        for want in [
            "1,000.0 GiB total",
            "50.0% free",
            "75.0% (300.0 GiB)",
            "94% inodes free",
            "4.2% metadata space free",
            "New files may fail at any time",
            "btrfs balance start -dusage=10 /",
            "No inode limit",
        ] {
            assert!(text.contains(want), "missing {want}: {text}");
        }
    }

    #[test]
    fn clicking_the_icon_opens_live_info_and_clicking_away_closes_it() {
        let ctx = egui::Context::default();
        let mut t = DiskTools::default();
        let mut at = egui::Pos2::ZERO;
        let mut frame = |events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    at = ui.cursor().min + egui::vec2(8.0, 8.0);
                    // any name will do: the popup opens for a disk that is gone too
                    t.info_button(ui, "sdtest");
                });
            });
            at
        };
        let at = frame(vec![]);
        let mut click = |pos| {
            let press = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            frame(vec![egui::Event::PointerMoved(pos)]);
            frame(vec![press(true)]);
            frame(vec![press(false)]);
            frame(vec![]);
            egui::Popup::is_any_open(&ctx)
        };
        assert!(click(at), "opens");
        assert!(!click(at + egui::vec2(600.0, 500.0)), "closes");
        assert!(t.info.is_some());
    }

    /// `RSTMOG_SHOTS=dir cargo test shots -- --ignored` writes each tab
    /// with example results as a PNG.
    #[test]
    #[ignore]
    fn shots() {
        let dir = std::env::var("RSTMOG_SHOTS").expect("RSTMOG_SHOTS");
        let mut app = crate::gui::App::new_for_capture(50);
        std::thread::sleep(std::time::Duration::from_secs(2));
        app.pull_snapshot();
        for (name, tab) in [
            ("scan", Tab::Scan),
            ("frag", Tab::Fragmentation),
            ("blocks", Tab::Blocks),
            ("bad", Tab::Bad),
        ] {
            let mut t = tools(tab);
            t.lookup = "40001".into();
            t.finish(Check::Blocks, Ok(Done::Map(map())));
            let sec = |name: &str, code, text: &str| Section {
                name: name.into(),
                code: Some(code),
                missing: None,
                lines: text.lines().map(str::to_string).collect(),
            };
            let v = volume("ext4");
            let live = "Free blocks count wrong (5, counted=6).\nFix? no";
            let scan = scan::interpret(&v, &[sec("scan", 4, live)]);
            t.finish(Check::Scan, Ok(Done::Report(scan)));
            let st = frag::Stats {
                files: 211545,
                pieces: 262315,
                split: 5198,
                scattered: 4900,
                skipped: 352,
                worst: vec![frag::Worst {
                    path: "/var/log/example.log".into(),
                    pieces: 1506,
                    size: 9 << 20,
                }],
            };
            let frag = frag::interpret(&v, &st, Some(1));
            t.finish(Check::Fragmentation, Ok(Done::Report(frag)));
            let smart = r#"{"smart_status":{"passed":true},"ata_smart_attributes":{"table":[{"id":5,"raw":{"value":8}},{"id":197,"raw":{"value":0}}]}}"#;
            let health = badblocks::interpret_health(
                &[sec("smart", 0, smart), sec("marked", 0, "")],
                vec![],
            );
            t.finish(Check::Health, Ok(Done::Report(health)));
            app.disk_tools = t;
            let out = std::path::Path::new(&dir).join(format!("{name}.png"));
            crate::headless::capture(&mut app, crate::gui::Page::Disks, &out).unwrap();
        }
        for theme in ["dark", "light"] {
            let out = std::path::Path::new(&dir).join(format!("info-{theme}.png"));
            let live = app.snap.disks.first().map(|d| Info::read(&d.name));
            let v = crate::gui::theme_visuals(theme);
            crate::headless::render(v, &out, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    info_icon(ui);
                    egui::Frame::popup(ui.style()).show(ui, |ui| info_ui(ui, &info()));
                    if let Some(i) = &live {
                        egui::Frame::popup(ui.style())
                            .show(ui, |ui| ui.push_id("live", |ui| info_ui(ui, i)));
                    }
                    let map = MapView::new(map());
                    map_ui(ui, &map, &mut "35000".to_string(), &[]);
                });
            })
            .unwrap();
        }
    }
}
