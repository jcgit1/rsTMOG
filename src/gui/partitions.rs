//! Partitions under each disk on the Disks page, as cards or single lines.

use super::load_meter::{self, Shade};
use crate::sampler::Snapshot;
use eframe::egui::{self, RichText};
use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use tmog_core::diskstats::DiskCounters;
use tmog_core::disktools::space::{ROOM_CRITICAL, ROOM_LOW};
use tmog_core::disktools::{human_bytes, partition::Partition};

const EVERY: Duration = Duration::from_secs(5);
const CARD_MIN: f32 = 240.0;
const CARD_MAX: f32 = 360.0;
const GAP: f32 = 10.0;

/// What is on each partition, by kernel name.
#[derive(Default)]
pub struct Partitions {
    found: HashMap<String, Partition>,
    reading: Option<Receiver<HashMap<String, Partition>>>,
    read_at: Option<Instant>,
}

fn read_all(names: &[String]) -> HashMap<String, Partition> {
    let one = |n: &String| (n.clone(), Partition::read(Path::new("/"), n));
    names.iter().map(one).collect()
}

fn names(s: &Snapshot) -> Vec<String> {
    let part = |d: &&DiskCounters| s.disk_ids.get(&d.name).is_some_and(|i| i.partition);
    s.disks
        .iter()
        .filter(part)
        .map(|d| d.name.clone())
        .collect()
}

impl Partitions {
    /// Keep the contents fresh while the page is shown. Reading runs on its
    /// own thread because a failing disk can block it; no second read
    /// starts until the first is back.
    pub fn poll(&mut self, ctx: &egui::Context, s: &Snapshot) {
        if let Some(found) = self.reading.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.found = found;
            self.reading = None;
        }
        let stale = self.read_at.is_none_or(|t| t.elapsed() >= EVERY);
        if self.reading.is_some() || !stale {
            return;
        }
        let names = names(s);
        if names.is_empty() {
            return;
        }
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("rstmog-partitions".into())
            .spawn(move || {
                let _ = tx.send(read_all(&names));
                ctx.request_repaint();
            });
        self.reading = spawned.is_ok().then_some(rx);
        self.read_at = Some(Instant::now());
    }

    /// Read on this thread, for one-off captures.
    pub fn read_now(&mut self, s: &Snapshot) {
        self.found = read_all(&names(s));
        self.read_at = Some(Instant::now());
    }

    pub fn ui(
        &self,
        ui: &mut egui::Ui,
        s: &Snapshot,
        parts: &[&DiskCounters],
        layout: &str,
        avail: f32,
    ) {
        if parts.is_empty() || layout == "hidden" {
            return;
        }
        let texts = parts.iter().map(|d| {
            let busy = s.disk_util.iter().find(|(n, _)| *n == d.name);
            Texts::new(d, busy.and_then(|(_, u)| *u), self.found.get(&d.name))
        });
        if layout == "rows" {
            texts.for_each(|t| row(ui, &t, avail));
            return;
        }
        let texts: Vec<Texts> = texts.collect();
        let (per_line, width) = card_grid(avail);
        for line in texts.chunks(per_line) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                for t in line {
                    card(ui, t, width);
                }
            });
            ui.add_space(4.0);
        }
    }
}

/// The choice under Settings. True when it changed.
pub fn layout_ui(ui: &mut egui::Ui, layout: &mut String) -> bool {
    ui.horizontal(|ui| {
        ui.label("Show disks as");
        let mut changed = false;
        for (value, label) in [
            ("cards", "Cards"),
            ("rows", "Single lines"),
            ("hidden", "Graphs only"),
        ] {
            changed |= ui.radio_value(layout, value.into(), label).changed();
        }
        changed
    })
    .inner
}

/// Cards per line and their width.
fn card_grid(avail: f32) -> (usize, f32) {
    let n = ((avail + GAP) / (CARD_MIN + GAP)).floor().max(1.0);
    let width = (avail - GAP * (n - 1.0)) / n;
    (n as usize, width.min(CARD_MAX).floor())
}

/// `57%`, rounded up like `df` so a nearly full partition never looks
/// emptier than it is.
fn used_text(free_percent: f64) -> String {
    format!("{:.0}%", (100.0 - free_percent).ceil())
}

/// Everything one partition shows, worded.
struct Texts {
    title: String,
    device: String,
    /// used part of the meter, its shade, and the percentage
    meter: Option<(f32, Shade, String)>,
    space: String,
    read: String,
    written: String,
    busy: String,
    hover: Option<String>,
}

impl Texts {
    fn new(d: &DiskCounters, busy: Option<f64>, p: Option<&Partition>) -> Texts {
        let free = p.and_then(|p| p.space?.free_percent());
        let shade = |f: f64| match f {
            f if f < ROOM_CRITICAL => Shade::Over,
            f if f < ROOM_LOW => Shade::High,
            _ => Shade::Normal,
        };
        let space = match p {
            None => String::new(),
            Some(p) => match p.space {
                Some(s) => format!("{} of {} used", human_bytes(s.used), human_bytes(s.total)),
                None if p.fs_type == "swap" => format!("{} swap", human_bytes(p.size)),
                None => {
                    // part of something larger, which is what gets mounted
                    let state = match p.fs_type.as_str() {
                        "zfs_member" => "in a ZFS pool",
                        "linux_raid_member" => "in a RAID array",
                        "LVM2_member" => "in an LVM group",
                        "crypto_LUKS" => "encrypted, locked",
                        _ => "not mounted",
                    };
                    format!("{}, {state}", human_bytes(p.size))
                }
            },
        };
        let fs = p.map_or("", |p| p.fs_type.as_str());
        Texts {
            title: match p {
                Some(p) if !p.mounts.is_empty() => p.mounts.join(", "),
                _ => d.name.clone(),
            },
            device: match (p.is_some_and(|p| !p.mounts.is_empty()), fs) {
                (true, "") => d.name.clone(),
                (true, fs) => format!("{} · {fs}", d.name),
                (false, fs) => fs.to_string(),
            },
            meter: free.map(|f| ((1.0 - f / 100.0) as f32, shade(f), used_text(f))),
            space,
            read: format!("read {}", human_bytes(d.read_bytes)),
            written: format!("written {}", human_bytes(d.write_bytes)),
            busy: busy.map_or("busy -".into(), |b| format!("busy {b:.0}%")),
            hover: p.and_then(hover_text),
        }
    }
}

fn hover_text(p: &Partition) -> Option<String> {
    let mut lines = Vec::new();
    if !p.also_mounted.is_empty() {
        lines.push(format!("also mounted at {}", p.also_mounted.join(", ")));
    }
    if p.shared {
        lines.push("the filesystem spans several devices; the space is for all of it".into());
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn card(ui: &mut egui::Ui, t: &Texts, width: f32) {
    let line = ui.text_style_height(&egui::TextStyle::Body);
    let pad = egui::vec2(10.0, 8.0);
    let height = 4.0 * line + 8.0 + 4.0 * 4.0 + 2.0 * pad.y;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let edge = ui.visuals().widgets.noninteractive.bg_stroke;
    ui.painter()
        .rect_stroke(rect, 3.0, edge, egui::StrokeKind::Inside);
    let inner = egui::UiBuilder::new()
        .max_rect(rect.shrink2(pad))
        .layout(egui::Layout::top_down(egui::Align::Min));
    {
        // a child, so the contents do not take space next to the card
        let ui = &mut ui.new_child(inner);
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), line),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(RichText::new(&t.device).small().weak());
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(plain(RichText::new(&t.title).strong()));
                });
            },
        );
        let bar = egui::vec2(ui.available_width(), 8.0);
        let (bar, _) = ui.allocate_exact_size(bar, egui::Sense::hover());
        if let Some((frac, shade, _)) = &t.meter {
            load_meter::paint(ui, bar.shrink2(egui::vec2(1.0, 0.0)), *frac, *shade);
        }
        let space = match &t.meter {
            Some((_, _, pct)) => format!("{} · {pct}", t.space),
            None => t.space.clone(),
        };
        ui.add(plain(space));
        ui.add(plain(format!("{} · {}", t.read, t.written)));
        ui.add(plain(t.busy.clone()));
    }
    if let Some(h) = &t.hover {
        resp.on_hover_text(h);
    }
}

fn plain(text: impl Into<egui::WidgetText>) -> egui::Label {
    egui::Label::new(text).truncate().selectable(false)
}

/// What the single lines have room for. The columns have set widths so they
/// line up from disk to disk; a narrow window loses the size and the disk's
/// graph, then the totals.
#[derive(Clone, Copy, PartialEq)]
struct Room {
    wide: bool,
    totals: bool,
}

const TITLE: f32 = 110.0;
const DEVICE: f32 = 100.0;
const METER: f32 = 60.0;
const SPACE: f32 = 200.0;
const PERCENT: f32 = 36.0;
const READ_W: f32 = 105.0;
const WRITTEN_W: f32 = 115.0;
const BUSY_W: f32 = 65.0;
const COL_GAP: f32 = 8.0;
/// the info and Tools buttons after a disk's columns
const BUTTONS: f32 = 85.0;

impl Room {
    fn for_width(avail: f32) -> Room {
        let base = TITLE + DEVICE + METER + BUSY_W + BUTTONS + 5.0 * COL_GAP;
        let totals = READ_W + WRITTEN_W + 2.0 * COL_GAP;
        Room {
            wide: avail >= base + totals + SPACE,
            totals: avail >= base + totals + PERCENT,
        }
    }
}

fn cell(ui: &mut egui::Ui, w: f32, label: egui::Label) {
    let h = ui.text_style_height(&egui::TextStyle::Body);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    let at = egui::UiBuilder::new()
        .max_rect(rect)
        .layout(egui::Layout::left_to_right(egui::Align::Center));
    ui.new_child(at).add(label);
}

fn row(ui: &mut egui::Ui, t: &Texts, avail: f32) {
    let room = Room::for_width(avail);
    let r = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = COL_GAP;
        // indented under its disk, with the later columns still in line
        ui.add_space(12.0);
        cell(ui, TITLE - 12.0, plain(&t.title));
        cell(ui, DEVICE, plain(RichText::new(&t.device).small().weak()));
        let (bar, _) = ui.allocate_exact_size(egui::vec2(METER, 8.0), egui::Sense::hover());
        if let Some((frac, shade, _)) = &t.meter {
            load_meter::paint(ui, bar, *frac, *shade);
        }
        let pct = t.meter.as_ref().map_or("", |m| m.2.as_str());
        if room.wide {
            let space = match pct {
                "" => t.space.clone(),
                pct => format!("{pct} · {}", t.space),
            };
            cell(ui, SPACE, plain(space));
        } else {
            cell(ui, PERCENT, plain(pct));
        }
        if room.totals {
            cell(ui, READ_W, plain(RichText::new(&t.read).weak()));
            cell(ui, WRITTEN_W, plain(RichText::new(&t.written).weak()));
        }
        cell(ui, BUSY_W, plain(RichText::new(&t.busy).weak()));
    });
    if let Some(h) = &t.hover {
        r.response.on_hover_text(h);
    }
}

pub const READ: egui::Color32 = egui::Color32::from_rgb(80, 200, 120);
pub const WRITE: egui::Color32 = egui::Color32::from_rgb(230, 170, 60);
/// Samples the small graph shows.
const SPARK: usize = 60;

/// A small graph of read and write speed; the pair is bytes per second now.
fn spark(ui: &mut egui::Ui, read: &[(u64, f64)], write: &[(u64, f64)]) {
    let size = egui::vec2(SPACE, 16.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let frame = ui.visuals().widgets.noninteractive.bg_stroke;
    ui.painter()
        .rect_filled(rect, 1.0, egui::Color32::from_gray(18));
    let tail = |h: &[(u64, f64)]| -> Vec<f64> {
        let from = h.len().saturating_sub(SPARK);
        h[from..].iter().map(|(_, v)| *v).collect()
    };
    let (read, write) = (tail(read), tail(write));
    // an idle disk stays flat instead of magnifying a few bytes
    let top = read
        .iter()
        .chain(&write)
        .fold(1_000_000.0, |a: f64, b| a.max(*b));
    let plot = rect.shrink(1.5);
    for (h, color) in [(&read, READ), (&write, WRITE)] {
        let points: Vec<egui::Pos2> = h
            .iter()
            .rev()
            .enumerate()
            .map(|(i, v)| {
                let x = plot.right() - plot.width() * i as f32 / (SPARK - 1) as f32;
                egui::pos2(x, plot.bottom() - plot.height() * (v / top) as f32)
            })
            .collect();
        let line = egui::Stroke::new(1.0_f32, color);
        ui.painter().add(egui::Shape::line(points, line));
    }
    ui.painter()
        .rect_stroke(rect, 1.0, frame, egui::StrokeKind::Outside);
    let now = |h: &[f64]| human_bytes(h.last().copied().unwrap_or(0.0) as u64);
    resp.on_hover_text(format!(
        "reading {}/s, writing {}/s\nfull height is {}/s",
        now(&read),
        now(&write),
        human_bytes(top as u64)
    ));
}

impl Partitions {
    /// A whole disk on one line, in the same columns as its partitions.
    pub fn disk_row(
        &self,
        ui: &mut egui::Ui,
        s: &Snapshot,
        d: &DiskCounters,
        tools: &mut super::disk_tools::DiskTools,
        avail: f32,
    ) {
        let room = Room::for_width(avail);
        let id = s.disk_ids.get(&d.name);
        let model = id.and_then(|i| i.model.clone()).unwrap_or("-".into());
        let kind = match id.and_then(|i| i.rotational) {
            Some(1) => "HDD",
            Some(_) => "SSD",
            None => "?",
        };
        let busy = s.disk_util.iter().find(|(n, _)| *n == d.name);
        let t = Texts::new(d, busy.and_then(|(_, u)| *u), None);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = COL_GAP;
            cell(ui, TITLE, plain(RichText::new(&d.name).strong()));
            // the model takes the device and meter columns
            let mut w = DEVICE + COL_GAP + METER;
            if !room.wide {
                w += COL_GAP + PERCENT;
            }
            cell(ui, w, plain(format!("{kind} {model}")));
            if room.wide {
                let none = (d.name.clone(), Vec::new(), Vec::new());
                let h = s.hist_disk.iter().find(|e| e.0 == d.name).unwrap_or(&none);
                spark(ui, &h.1, &h.2);
            }
            if room.totals {
                cell(ui, READ_W, plain(&t.read));
                cell(ui, WRITTEN_W, plain(&t.written));
            }
            cell(ui, BUSY_W, plain(&t.busy));
            tools.info_button(ui, &d.name);
            tools.button(ui, s, &d.name);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmog_core::disktools::space::{FileRoom, Space};

    fn part(used: u64, total: u64, mounts: &[&str], fs: &str) -> Partition {
        Partition {
            fs_type: fs.into(),
            mounts: mounts.iter().map(|m| m.to_string()).collect(),
            also_mounted: vec![],
            size: total << 30,
            space: (!mounts.is_empty()).then_some(Space {
                total: total << 30,
                used: used << 30,
                available: (total - used) << 30,
                files: FileRoom::NoLimit,
            }),
            shared: false,
        }
    }

    fn counters(name: &str) -> DiskCounters {
        tmog_core::diskstats::parse_diskstats_line(&format!(
            "259 2 {name} 10 0 45056000 0 10 0 2097152 0 0 0 0"
        ))
        .unwrap()
    }

    #[test]
    fn cards_fill_the_line_without_overflowing_it() {
        for px in 100..3000 {
            let (n, w) = card_grid(px as f32);
            assert!(n as f32 * w + (n - 1) as f32 * GAP <= px as f32, "{px}");
            assert!(
                w <= CARD_MAX && (n == 1 || w >= CARD_MIN - 1.0),
                "{px}: {w}"
            );
        }
        assert_eq!(card_grid(950.0).0, 3);
    }

    #[test]
    fn wording_covers_mounted_swap_unmounted_and_not_read_yet() {
        let d = counters("sda2");
        let t = Texts::new(&d, Some(3.2), Some(&part(95, 100, &["/"], "ext4")));
        assert_eq!((t.title.as_str(), t.device.as_str()), ("/", "sda2 · ext4"));
        assert_eq!(t.space, "95.0 GiB of 100.0 GiB used");
        assert_eq!(
            (t.read.as_str(), t.busy.as_str()),
            ("read 21.5 GiB", "busy 3%")
        );
        let m = t.meter.unwrap();
        assert_eq!((m.1, m.2.as_str()), (Shade::High, "95%"));
        let t = Texts::new(&d, None, Some(&part(0, 8, &[], "swap")));
        assert_eq!(
            (t.title.as_str(), t.space.as_str()),
            ("sda2", "8.0 GiB swap")
        );
        let t = Texts::new(&d, None, Some(&part(0, 8, &[], "")));
        assert_eq!(
            (t.space.as_str(), t.busy.as_str()),
            ("8.0 GiB, not mounted", "busy -")
        );
        assert!(t.meter.is_none());
        let t = Texts::new(&d, None, Some(&part(0, 8, &[], "zfs_member")));
        assert_eq!(t.space, "8.0 GiB, in a ZFS pool");
        let t = Texts::new(&d, None, None);
        assert_eq!((t.title.as_str(), t.space.as_str()), ("sda2", ""));
        // df rounds up: 5.1% used is 6%
        assert_eq!(used_text(94.9), "6%");
    }

    /// Twelve disks do not fit the window; the last must be reachable.
    #[test]
    fn many_disks_scroll_in_every_layout() {
        let mut app = super::super::App::new_for_capture(50);
        let mut snap = crate::sampler::Snapshot::default();
        for i in 0..12 {
            let c = (b'a' + i) as char;
            for (name, partition) in [(format!("sd{c}"), false), (format!("sd{c}1"), true)] {
                snap.disks.push(counters(&name));
                let id = tmog_core::diskstats::DiskIdentity {
                    model: Some("Test".into()),
                    rotational: Some(1),
                    partition,
                };
                snap.disk_ids.insert(name, id);
            }
        }
        for layout in ["cards", "rows", "hidden"] {
            app.settings.disk_partitions = layout.into();
            let ctx = egui::Context::default();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 200.0));
            // where the last disk's name is drawn, after each frame
            let mut frame = |events: Vec<egui::Event>| {
                let raw = egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                };
                let out = ctx.run(raw, |c| {
                    egui::CentralPanel::default().show(c, |ui| {
                        app.render_central(ui, &snap, super::super::Page::Disks)
                    });
                });
                out.shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == "sdl" => Some(t.pos.y),
                    _ => None,
                })
            };
            let before = frame(vec![]);
            assert!(
                before.is_none_or(|y| y > 200.0),
                "{layout}: test needs overflow"
            );
            frame(vec![egui::Event::PointerMoved(egui::pos2(300.0, 100.0))]);
            for _ in 0..3 {
                frame(vec![egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -5000.0),
                    modifiers: Default::default(),
                }]);
            }
            let mut after = None;
            for _ in 0..60 {
                after = frame(vec![]);
            }
            assert!(
                after.is_some_and(|y| (0.0..200.0).contains(&y)),
                "{layout}: {after:?}"
            );
        }
    }

    /// A file server: 12 drives in a ZFS pool and a few others.
    #[test]
    #[ignore]
    fn file_server_shots() {
        let dir = std::env::var("RSTMOG_SHOTS").expect("RSTMOG_SHOTS");
        let mut snap = Snapshot::default();
        let mut view = Partitions::default();
        for i in (0..15).rev() {
            let disk = format!("sd{}", (b'a' + i) as char);
            let kinds = match i {
                0 => vec![
                    part(1, 2, &["/boot/efi"], "vfat"),
                    part(90, 223, &["/"], "ext4"),
                ],
                13 => vec![part(520, 1863, &["/home"], "ext4")],
                14 => vec![part(0, 232, &[], "ntfs")],
                _ => vec![part(0, 5589, &[], "zfs_member"), part(0, 1, &[], "")],
            };
            let id = |partition| tmog_core::diskstats::DiskIdentity {
                model: Some("HUS726060AL4210".into()),
                rotational: Some(1),
                partition,
            };
            snap.disks.push(counters(&disk));
            snap.disk_ids.insert(disk.clone(), id(false));
            snap.disk_util.push((disk.clone(), Some(i as f64 * 3.0)));
            let wave = |k: f64| -> Vec<(u64, f64)> {
                let at = |t: u64| 3e6 * k * (1.0 + (t as f64 / 4.0 + i as f64).sin());
                (0..80).map(|t| (t, at(t))).collect()
            };
            snap.hist_disk.push((disk.clone(), wave(0.4), wave(1.0)));
            for (n, k) in kinds.into_iter().enumerate() {
                let name = format!("{disk}{}", n + 1);
                snap.disks.push(counters(&name));
                snap.disk_ids.insert(name.clone(), id(true));
                view.found.insert(name, k);
            }
        }
        for (tag, theme, w, h) in [
            ("server", "dark", 970, 900),
            ("server-light", "light", 760, 420),
            ("server-narrow", "dark", 560, 420),
        ] {
            let out = Path::new(&dir).join(format!("{tag}.png"));
            let visuals = super::super::theme_visuals(theme);
            crate::headless::render_sized(visuals, (w, h), &out, |c| {
                egui::CentralPanel::default().show(c, |ui| {
                    let mut tools = Default::default();
                    super::super::pages::disks_ui(ui, &snap, &mut tools, &view, "rows");
                });
            })
            .unwrap();
        }
    }

    #[test]
    #[ignore]
    fn layout_setting_shots() {
        let dir = std::env::var("RSTMOG_SHOTS").expect("RSTMOG_SHOTS");
        let out = Path::new(&dir).join("part-setting.png");
        let v = super::super::theme_visuals("dark");
        crate::headless::render_sized(v, (420, 60), &out, |c| {
            egui::CentralPanel::default().show(c, |ui| layout_ui(ui, &mut "cards".to_string()));
        })
        .unwrap();
    }

    /// `RSTMOG_SHOTS=dir cargo test shots -- --ignored`
    #[test]
    #[ignore]
    fn partition_shots() {
        let dir = std::env::var("RSTMOG_SHOTS").expect("RSTMOG_SHOTS");
        let mut app = super::super::App::new_for_capture(50);
        std::thread::sleep(Duration::from_millis(400));
        app.pull_snapshot();
        let real = app.snap.clone();
        for (tag, theme, w, h, layout, many) in [
            ("cards", "dark", 1100, 640, "cards", false),
            ("cards-light", "light", 700, 640, "cards", false),
            ("cards-narrow", "dark", 420, 700, "cards", false),
            ("rows", "dark", 1100, 640, "rows", false),
            ("rows-narrow", "dark", 560, 500, "rows", false),
            ("hidden", "dark", 700, 400, "hidden", false),
            ("many-cards", "dark", 1100, 420, "cards", true),
            ("many-rows", "dark", 1100, 260, "rows", true),
        ] {
            let mut view = Partitions::default();
            view.read_now(&real);
            let names = ["sda1", "sda2", "sda3", "sda4", "sda5"];
            let made: Vec<DiskCounters> = names.iter().map(|n| counters(n)).collect();
            let kinds = [
                part(1, 4, &["/boot/efi"], "vfat"),
                part(91, 100, &["/", "/home"], "ext4"),
                part(
                    97,
                    100,
                    &["/run/media/someone/A very long volume name"],
                    "ntfs3",
                ),
                part(0, 16, &[], "swap"),
                part(0, 500, &[], "ext4"),
            ];
            view.found
                .extend(names.iter().map(|n| n.to_string()).zip(kinds));
            let made: Vec<&DiskCounters> = made.iter().collect();
            let out = Path::new(&dir).join(format!("part-{tag}.png"));
            let visuals = super::super::theme_visuals(theme);
            crate::headless::render_sized(visuals, (w, h), &out, |c| {
                egui::CentralPanel::default().show(c, |ui| {
                    if many {
                        view.ui(ui, &real, &made, layout, ui.available_width());
                    } else {
                        let mut tools = Default::default();
                        super::super::pages::disks_ui(ui, &real, &mut tools, &view, layout);
                    }
                });
            })
            .unwrap();
        }
    }
}
