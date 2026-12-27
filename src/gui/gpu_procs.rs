//! GPU Processes: who is using which GPU, with the columns nvtop has. The
//! tab stays out of the list on the left until a GPU graph is
//! double-clicked. Selection and the right-click menu are shared with the
//! Processes page.

use super::proc_table::{
    self, CELL_PAD, ProcTableState, cells, mem_h, paint_cell, row_color, row_menu,
};
use super::status_bar::gpu_tag;
use crate::sampler::Snapshot;
use eframe::egui;
use std::cmp::Ordering;
use tmog_core::gpu::{GpuClient, GpuInfo};
use tmog_core::process_table::{self, Row, SortDir};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Col {
    Pid,
    Name,
    User,
    Gpu,
    Type,
    Load,
    #[default]
    Memory,
    Encode,
    Decode,
    Cpu,
    HostMemory,
    Command,
}

/// Left to right: header, width in characters, explanation.
const COLUMNS: [(Col, &str, f32, &str); 12] = [
    (Col::Pid, "pid", 7.0, ""),
    (Col::Name, "name", 14.0, ""),
    (Col::User, "user", 9.0, ""),
    (Col::Gpu, "gpu", 5.0, "Which GPU"),
    (
        Col::Type,
        "type",
        8.0,
        "What it uses the GPU for. G+C is graphics and compute, V is video.",
    ),
    (Col::Load, "gpu%", 6.0, "Share of the GPU's time"),
    (
        Col::Memory,
        "gpu mem",
        13.0,
        "GPU memory it holds, and its share of the total",
    ),
    (Col::Encode, "enc%", 6.0, "Share of the video encoder"),
    (
        Col::Decode,
        "dec%",
        6.0,
        "Share of the video decoder. Intel GPUs count encoding here too.",
    ),
    (Col::Cpu, "cpu%", 6.0, "Share of all CPU cores"),
    (Col::HostMemory, "mem", 9.0, "Ordinary memory (RAM)"),
    (Col::Command, "command", 10.0, ""),
];

type Widths = [f32; COLUMNS.len()];

#[derive(Default)]
pub struct GpuProcs {
    sort: Col,
    dir: SortDir,
    filter: String,
    /// id of the one GPU to list; `None` lists all
    pub gpu: Option<String>,
    /// pids drawn last, for the sampler to read the details of
    pub on_screen: Vec<u32>,
}

struct Entry<'a> {
    gpu: &'a GpuInfo,
    tag: String,
    client: &'a GpuClient,
    /// missing for a process that just started or ended
    row: Option<&'a Row>,
}

fn entries(s: &Snapshot) -> Vec<Entry<'_>> {
    let rows: std::collections::HashMap<u32, &Row> =
        s.procs.iter().map(|r| (r.proc.pid, r)).collect();
    let mut out = Vec::new();
    for gpu in &s.gpus {
        let tag = gpu_tag(gpu, &s.gpus);
        out.extend(gpu.clients.iter().map(|client| Entry {
            gpu,
            tag: tag.clone(),
            client,
            row: rows.get(&client.pid).copied(),
        }));
    }
    out
}

/// Unknown values go last in both directions.
fn by<T: PartialOrd>(a: Option<T>, b: Option<T>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => {
            let ord = a.partial_cmp(&b).unwrap_or(Ordering::Equal);
            match dir {
                SortDir::Asc => ord,
                SortDir::Desc => ord.reverse(),
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn compare(a: &Entry, b: &Entry, col: Col, dir: SortDir) -> Ordering {
    let name = |e: &Entry| e.row.map(|r| r.proc.display_name().to_lowercase());
    let user = |e: &Entry| e.row.and_then(|r| r.proc.user.clone());
    let command = |e: &Entry| {
        e.row
            .map(|r| r.proc.cmdline.clone())
            .filter(|c| !c.is_empty())
    };
    let (x, y) = (a.client, b.client);
    let ord = match col {
        Col::Pid => by(Some(x.pid), Some(y.pid), dir),
        Col::Name => by(name(a), name(b), dir),
        Col::User => by(user(a), user(b), dir),
        Col::Gpu => by(Some(&a.tag), Some(&b.tag), dir),
        Col::Type => by(Some(x.kind_label()), Some(y.kind_label()), dir),
        Col::Load => by(x.gpu_percent, y.gpu_percent, dir),
        Col::Memory => by(x.mem_bytes, y.mem_bytes, dir),
        Col::Encode => by(x.enc_percent, y.enc_percent, dir),
        Col::Decode => by(x.dec_percent, y.dec_percent, dir),
        Col::Cpu => by(a.row.and_then(|r| r.cpu), b.row.and_then(|r| r.cpu), dir),
        Col::HostMemory => {
            let mem = |e: &Entry| e.row.map(Row::mem_bytes);
            by(mem(a), mem(b), dir)
        }
        Col::Command => by(command(a), command(b), dir),
    };
    // most rows sit at 0%, so ties are common: biggest first, then by pid
    ord.then_with(|| by(x.mem_bytes, y.mem_bytes, SortDir::Desc))
        .then_with(|| (x.pid, &a.gpu.id).cmp(&(y.pid, &b.gpu.id)))
}

fn matches(e: &Entry, filter: &str) -> bool {
    match e.row {
        Some(r) => process_table::matches(r, filter),
        None => e.client.pid.to_string().contains(filter),
    }
}

/// Column widths that fill `avail`; 0 hides a column. Columns go one step
/// at a time when there is no room, least useful first.
fn column_widths(avail: f32, char_w: f32) -> Widths {
    let mut w = COLUMNS.map(|(_, _, chars, _)| (chars * char_w + 2.0 * CELL_PAD).ceil());
    let at = |col: Col| COLUMNS.iter().position(|c| c.0 == col).unwrap_or(0);
    let steps: [&[Col]; 7] = [
        &[Col::User],
        &[Col::Encode, Col::Decode],
        &[Col::HostMemory],
        &[Col::Cpu],
        &[Col::Type],
        &[Col::Command],
        &[Col::Gpu],
    ];
    for step in steps {
        if w.iter().sum::<f32>() <= avail {
            break;
        }
        step.iter().for_each(|c| w[at(*c)] = 0.0);
    }
    let spare = avail - w.iter().sum::<f32>();
    let (name, command) = (at(Col::Name), at(Col::Command));
    if w[command] > 0.0 {
        // names are short: they take a little, the command the rest
        let more = (spare * 0.25).round().clamp(0.0, 14.0 * char_w);
        w[name] += more;
        w[command] += spare - more;
    } else {
        w[name] = (w[name] + spare).max(4.0 * char_w);
    }
    w
}

fn percent(v: Option<f64>) -> String {
    v.map_or("-".into(), |v| format!("{v:.0}"))
}

fn cell_text(e: &Entry, col: Col, width: f32) -> String {
    let c = e.client;
    let of_row = |f: &dyn Fn(&Row) -> String| e.row.map_or("-".into(), f);
    match col {
        Col::Pid => c.pid.to_string(),
        Col::Name => of_row(&|r| r.proc.display_name()),
        Col::User => of_row(&|r| match (&r.proc.user, r.proc.uid) {
            (Some(u), _) => u.clone(),
            (None, Some(uid)) => uid.to_string(),
            (None, None) => "-".into(),
        }),
        Col::Gpu => e.tag.clone(),
        Col::Type => c.kind_label(),
        Col::Load => percent(c.gpu_percent),
        Col::Memory => match (c.mem_bytes, e.gpu.client_memory_total()) {
            (Some(m), Some(total)) => {
                let share = m as f64 * 100.0 / total as f64;
                format!("{} {share:>3.0}%", mem_h(m))
            }
            (Some(m), None) => mem_h(m),
            (None, _) => "-".into(),
        },
        Col::Encode => percent(c.enc_percent),
        Col::Decode => percent(c.dec_percent),
        Col::Cpu => of_row(&|r| r.cpu.map_or("-".into(), |c| format!("{c:.1}"))),
        Col::HostMemory => of_row(&|r| mem_h(r.mem_bytes())),
        Col::Command => of_row(&|r| {
            let most = (width / 2.0) as usize;
            r.proc.display_command(most).unwrap_or_default()
        }),
    }
}

/// `procs` is the Processes page's state: a process selected in one list is
/// selected in the other, and menu choices run the same way.
pub fn ui(ui: &mut egui::Ui, s: &Snapshot, st: &mut GpuProcs, procs: &mut ProcTableState) {
    ui.heading("GPU Processes");
    st.on_screen.clear();
    if s.gpus.is_empty() {
        ui.label("no GPU reported");
        return;
    }
    // the chosen GPU may have been unplugged
    if !s.gpus.iter().any(|g| Some(&g.id) == st.gpu.as_ref()) {
        st.gpu = None;
    }
    let mut list = entries(s);
    list.retain(|e| st.gpu.as_ref().is_none_or(|id| *id == e.gpu.id));
    let total = list.len();

    ui.horizontal(|ui| {
        let filter_w = (ui.available_width() - 330.0).clamp(60.0, 220.0);
        ui.add(
            egui::TextEdit::singleline(&mut st.filter)
                .hint_text("filter name/cmdline/user/pid")
                .desired_width(filter_w),
        );
        if s.gpus.len() > 1 {
            let label = |g: &GpuInfo| format!("{}: {}", gpu_tag(g, &s.gpus), g.name);
            let chosen = s.gpus.iter().find(|g| Some(&g.id) == st.gpu.as_ref());
            egui::ComboBox::from_id_salt("gpu_procs_gpu")
                .selected_text(chosen.map_or("All GPUs".into(), label))
                .width(180.0)
                .truncate()
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut st.gpu, None, "All GPUs");
                    for g in &s.gpus {
                        ui.selectable_value(&mut st.gpu, Some(g.id.clone()), label(g));
                    }
                });
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(format!("{total} procs"));
        });
    });
    let shown = |g: &&GpuInfo| st.gpu.as_ref().is_none_or(|id| *id == g.id);
    if s.gpu_procs_denied && s.gpus.iter().filter(shown).any(|g| g.driver != "nvidia") {
        ui.label(
            egui::RichText::new("AMD and Intel GPUs: only your own processes can be seen")
                .weak()
                .small(),
        );
    }

    list.retain(|e| matches(e, &st.filter));
    list.sort_by(|a, b| compare(a, b, st.sort, st.dir));

    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let (char_w, text_h) = ui.fonts_mut(|f| (f.glyph_width(&font, '0'), f.row_height(&font)));
    let row_h = (text_h + 4.0).ceil();
    let border = egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color);
    let avail = ui.available_width() - ui.spacing().scroll.allocated_width();
    let widths = column_widths(avail, char_w);
    let table_w: f32 = widths.iter().sum();
    ui.spacing_mut().item_spacing.y = 0.0;

    let (head, _) = ui.allocate_exact_size(egui::vec2(table_w, row_h), egui::Sense::hover());
    let mut click = None;
    for (i, rect) in cells(head, &widths) {
        let (col, label, _, about) = COLUMNS[i];
        let mut resp = ui
            .interact(rect, ui.id().with(("gpu-head", i)), egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if !about.is_empty() {
            resp = resp.on_hover_text(about);
        }
        if resp.clicked() {
            click = Some(col);
        }
        let text = proc_table::with_arrow(label, st.sort == col, st.dir);
        let color = ui.visuals().strong_text_color();
        paint_cell(ui, rect, text, &font, color, false);
    }
    ui.painter()
        .rect_stroke(head, 0.0, border, egui::StrokeKind::Inside);

    let mut selected = None;
    egui::ScrollArea::vertical()
        .id_salt("gpu_proc_body")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if list.is_empty() {
                ui.add_space(6.0);
                ui.weak(if total == 0 {
                    "nothing is using the GPU"
                } else {
                    "nothing matches the filter"
                });
            }
            for (n, e) in list.iter().enumerate() {
                let pid = e.client.pid;
                let (_, rect) = ui.allocate_space(egui::vec2(table_w, row_h));
                let born = e.row.map(|r| r.proc.starttime);
                let id = egui::Id::new(("gpu-proc-row", &e.gpu.id, pid, born));
                let resp = ui.interact(rect, id, egui::Sense::click());
                if resp.clicked() || resp.secondary_clicked() {
                    selected = Some(pid);
                }
                if resp.secondary_clicked() {
                    procs.confirm_kill = None;
                }
                if let Some(r) = e.row {
                    egui::Popup::context_menu(&resp)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .show(|ui| row_menu(ui, r, procs));
                }
                if !ui.clip_rect().intersects(rect) {
                    continue;
                }
                st.on_screen.push(pid);
                let fill = if procs.selected == Some(pid) {
                    Some(ui.visuals().selection.bg_fill)
                } else {
                    (n % 2 == 1).then_some(ui.visuals().faint_bg_color)
                };
                if let Some(fill) = fill {
                    ui.painter().rect_filled(rect, 0.0, fill);
                }
                draw_row(ui, rect, &widths, e, &resp, &font);
                ui.painter()
                    .rect_stroke(rect, 0.0, border, egui::StrokeKind::Inside);
            }
        });

    if selected.is_some() {
        procs.selected = selected;
    }
    if let Some(col) = click {
        if st.sort == col {
            st.dir = match st.dir {
                SortDir::Asc => SortDir::Desc,
                SortDir::Desc => SortDir::Asc,
            };
        } else {
            st.sort = col;
        }
    }
}

fn draw_row(
    ui: &egui::Ui,
    rect: egui::Rect,
    widths: &Widths,
    e: &Entry,
    resp: &egui::Response,
    font: &egui::FontId,
) {
    let color = row_color(ui.visuals(), e.row.map_or('S', |r| r.proc.state));
    for (i, cell) in cells(rect, widths) {
        let col = COLUMNS[i].0;
        let left = matches!(
            col,
            Col::Name | Col::User | Col::Gpu | Col::Type | Col::Command
        );
        let text = cell_text(e, col, cell.width());
        let cut = paint_cell(ui, cell, text, font, color, !left);
        let hovered = resp.hover_pos().is_some_and(|p| cell.contains(p));
        if cut && hovered && !egui::Popup::is_any_open(ui.ctx()) {
            let full = cell_text(e, col, 4000.0);
            resp.clone().on_hover_ui_at_pointer(|ui| {
                ui.set_max_width(600.0);
                ui.label(egui::RichText::new(full).monospace());
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_fill_the_window_and_keep_the_gpu_ones_longest() {
        for px in (300..4000).step_by(7) {
            let w = column_widths(px as f32, 7.0);
            assert!((w.iter().sum::<f32>() - px as f32).abs() < 0.01, "{px}");
        }
        let shown = |px| -> Vec<&str> {
            let w = column_widths(px, 7.0);
            let on = COLUMNS.iter().zip(w).filter(|(_, w)| *w > 0.0);
            on.map(|(c, _)| c.1).collect()
        };
        assert_eq!(shown(1000.0).len(), COLUMNS.len());
        assert_eq!(shown(350.0), ["pid", "name", "gpu%", "gpu mem"]);
    }

    #[test]
    fn unknown_values_sort_last_both_ways() {
        let gpu = GpuInfo::default();
        let clients: Vec<GpuClient> = [Some(5.0), None, Some(80.0)]
            .iter()
            .zip(1..)
            .map(|(p, pid)| GpuClient {
                pid,
                gpu_percent: *p,
                ..Default::default()
            })
            .collect();
        let order = |dir| {
            let mut list: Vec<Entry> = clients
                .iter()
                .map(|client| Entry {
                    gpu: &gpu,
                    tag: "GPU".into(),
                    client,
                    row: None,
                })
                .collect();
            list.sort_by(|a, b| compare(a, b, Col::Load, dir));
            list.iter().map(|e| e.client.pid).collect::<Vec<_>>()
        };
        assert_eq!(order(SortDir::Desc), [3, 1, 2]);
        assert_eq!(order(SortDir::Asc), [1, 3, 2]);
    }

    #[test]
    fn cells_and_filter_cover_a_missing_process_row() {
        assert_eq!(percent(None), "-");
        assert_eq!(percent(Some(12.4)), "12");
        let gpu = GpuInfo {
            mem_total_mib: Some(8),
            kind: tmog_core::gpu::GpuKind::Discrete,
            ..Default::default()
        };
        let client = GpuClient {
            pid: 42,
            mem_bytes: Some(2 << 20),
            gpu_percent: Some(7.0),
            graphics: true,
            ..Default::default()
        };
        let e = Entry {
            gpu: &gpu,
            tag: "GPU".into(),
            client: &client,
            row: None,
        };
        assert_eq!(cell_text(&e, Col::Pid, 80.0), "42");
        assert_eq!(cell_text(&e, Col::Name, 80.0), "-");
        assert_eq!(cell_text(&e, Col::Type, 80.0), "graphics");
        assert_eq!(cell_text(&e, Col::Load, 80.0), "7");
        assert!(cell_text(&e, Col::Memory, 80.0).contains("2 MiB"));
        assert!(matches(&e, "42"));
        assert!(!matches(&e, "fire"));
        assert!(matches(&e, ""));
    }
}
