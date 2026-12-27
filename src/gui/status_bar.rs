//! The bar along the bottom of the window. Right-clicking it chooses what
//! it shows.

use super::load_meter;
use crate::sampler::Snapshot;
use eframe::egui::{self, RichText};
use std::time::Instant;
use tmog_core::gpu::{GpuInfo, GpuKind};
use tmog_core::loadavg::LoadAvg;

enum Content {
    Text(String),
    Load(LoadAvg),
}

/// One thing the bar can show.
struct Item {
    /// what the settings file calls it
    key: String,
    /// what the menu calls it
    name: String,
    content: Content,
}

const VERSION: &str = "version";

/// Everything this machine has to show, hidden or not, in order.
fn items(s: &Snapshot) -> Vec<Item> {
    let item = |key: &str, name: String, content| Item {
        key: key.into(),
        name,
        content,
    };
    let mut items = Vec::new();
    if let Some(up) = s.uptime_s {
        let text = format!("up {}", tmog_core::sysinfo::format_uptime(up));
        items.push(item("uptime", "Uptime".into(), Content::Text(text)));
    }
    if let Some(l) = s.load {
        items.push(item("load", "Load average".into(), Content::Load(l)));
    }
    let procs = Content::Text(format!("{} procs", s.procs.len()));
    items.push(item("processes", "Processes".into(), procs));
    let gpus = if !s.gpus.is_empty() {
        s.gpus.as_slice()
    } else {
        s.gpu.as_slice()
    };
    for g in gpus {
        let tag = gpu_tag(g, gpus);
        let busy = match g.busy_percent {
            Some(v) => format!("{:.0}%", v.round()),
            None => "-".into(),
        };
        let temp = g.temp_c.map_or(String::new(), |c| format!(" {c:.0}°C"));
        let name = match g.name.as_str() {
            "" => tag.clone(),
            name => format!("{tag}: {name}"),
        };
        let text = Content::Text(format!("{tag} {busy}{temp}"));
        items.push(item(&format!("gpu {}", g.id), name, text));
    }
    if let Some(t) = &s.cpu_temp {
        let text = format!("CPU ({}) {:.0}°C", t.label, t.value);
        let name = "CPU temperature".into();
        items.push(item("cpu_temperature", name, Content::Text(text)));
    }
    items
}

/// `GPU` or `iGPU`, numbered when there are several of the kind.
pub(super) fn gpu_tag(g: &GpuInfo, all: &[GpuInfo]) -> String {
    let same = match g.kind {
        GpuKind::Other => all.len(),
        kind => all.iter().filter(|g| g.kind == kind).count(),
    };
    let tag = match g.kind {
        GpuKind::Integrated => "iGPU",
        _ => "GPU",
    };
    match same {
        0 | 1 => tag.into(),
        _ => format!("{tag}{}", g.index),
    }
}

/// Draw the bar. True when `hidden` changed and needs saving.
pub fn show(
    ctx: &egui::Context,
    s: &Snapshot,
    hidden: &mut Vec<String>,
    toast: &mut Option<(String, Instant)>,
) -> bool {
    let items = items(s);
    let bar = egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
        // Clicks belong to the whole bar, so text must not take them. It
        // comes first to stay below the load meters and their tooltip.
        ui.style_mut().interaction.selectable_labels = false;
        let area = ui.max_rect().expand2(ui.spacing().item_spacing);
        let bar = ui.interact(area, ui.id().with("menu"), egui::Sense::click());
        let shown = |key: &str| !hidden.iter().any(|h| h == key);
        ui.horizontal(|ui| {
            // still there to click when everything is hidden
            ui.set_min_height(ui.spacing().interact_size.y);
            let mut first = true;
            let mut separate = |ui: &mut egui::Ui| {
                if !std::mem::take(&mut first) {
                    ui.separator();
                }
            };
            for i in items.iter().filter(|i| shown(&i.key)) {
                separate(ui);
                match &i.content {
                    Content::Text(t) => {
                        ui.label(t);
                    }
                    Content::Load(l) => {
                        let threads = match s.per_core.len() {
                            0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
                            n => n,
                        };
                        load_meter::load_ui(ui, l, threads);
                    }
                }
            }
            // action-result toast (end task / kill / priority), fades
            // out after a few seconds
            toast.take_if(|(_, until)| *until <= Instant::now());
            if let Some((msg, _)) = toast {
                separate(ui);
                let color = if msg.contains("failed") {
                    egui::Color32::from_rgb(235, 90, 90)
                } else {
                    egui::Color32::from_rgb(120, 220, 140)
                };
                ui.colored_label(color, msg.as_str());
            }
            // build version pinned to the right edge (what the friend
            // asks about when a bug report comes in)
            if shown(VERSION) {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.weak(format!("v{}", env!("CARGO_PKG_VERSION")));
                });
            }
        });
        bar
    });
    let mut changed = false;
    // stays open, to switch several in one go
    egui::Popup::context_menu(&bar.inner)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.label(RichText::new("Show in this bar").strong());
            let all = items.iter().map(|i| (i.key.as_str(), i.name.as_str()));
            for (key, name) in all.chain([(VERSION, "Version")]) {
                let mut on = !hidden.iter().any(|h| h == key);
                if ui.checkbox(&mut on, name).changed() {
                    hidden.retain(|h| h != key);
                    if !on {
                        hidden.push(key.into());
                    }
                    changed = true;
                }
            }
        });
    changed
}
