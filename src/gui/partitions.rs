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
        ui.label("Show partitions as");
        let mut changed = false;
        for (value, label) in [
            ("cards", "Cards"),
            ("rows", "Single lines"),
            ("hidden", "Hidden"),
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
                None => format!("{}, not mounted", human_bytes(p.size)),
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

/// One line. The columns have set widths so they line up from disk to disk;
/// a narrow window loses the size, then the totals.
fn row(ui: &mut egui::Ui, t: &Texts, avail: f32) {
    let avail = avail - 18.0;
    let wide = avail >= 790.0;
    let totals = avail >= 610.0;
    let h = ui.text_style_height(&egui::TextStyle::Body);
    let r = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.add_space(10.0);
        let cell = |ui: &mut egui::Ui, w: f32, label: egui::Label| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
            let at = egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center));
            ui.new_child(at).add(label);
        };
        cell(ui, 110.0, plain(RichText::new(&t.title).strong()));
        cell(ui, 110.0, plain(RichText::new(&t.device).small().weak()));
        let (bar, _) = ui.allocate_exact_size(egui::vec2(60.0, 8.0), egui::Sense::hover());
        if let Some((frac, shade, _)) = &t.meter {
            load_meter::paint(ui, bar, *frac, *shade);
        }
        let pct = t.meter.as_ref().map_or("", |m| m.2.as_str());
        if wide {
            let space = match pct {
                "" => t.space.clone(),
                pct => format!("{pct} · {}", t.space),
            };
            cell(ui, 220.0, plain(space));
        } else {
            cell(ui, 36.0, plain(pct));
        }
        if totals {
            cell(ui, 105.0, plain(RichText::new(&t.read).weak()));
            cell(ui, 120.0, plain(RichText::new(&t.written).weak()));
        }
        cell(ui, 70.0, plain(RichText::new(&t.busy).weak()));
    });
    if let Some(h) = &t.hover {
        r.response.on_hover_text(h);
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
