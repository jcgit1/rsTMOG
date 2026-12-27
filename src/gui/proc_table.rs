//! Interactive processes table: sortable (header-click), live filter,
//! tree toggle, selection that survives refreshes (by pid), follow mode,
//! and a right-click context menu. State lives in `ProcTableState`, which
//! `App` owns across frames; the rows come from the immutable snapshot.

use crate::sampler::Snapshot;
use eframe::egui;
use tmog_core::actions::ProcRef;
use tmog_core::process_table::{self, Row, SortDir, SortKey, TreeRow};

/// What the context menu can do to a row (the GUI never calls the kernel
/// directly — it emits intents that `App` executes via core::actions).
/// Targets carry the process start time so a recycled pid is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcAction {
    EndTask(ProcRef),
    ForceKill(ProcRef),
    Suspend(ProcRef),
    Resume(ProcRef),
    SetNice(ProcRef, i32),
    CopyCmdline(String),
    MemoryDump(super::mem_dump::Request),
}

#[derive(Default)]
pub struct ProcTableState {
    pub sort: SortKey,
    pub dir: SortDir,
    pub filter: String,
    pub tree: bool,
    pub follow: bool,
    /// selected pid (survives refresh; None = nothing selected)
    pub selected: Option<u32>,
    /// last action requested by the context menu, drained by App
    pub pending_action: Option<ProcAction>,
    /// "Force kill" was clicked once for this process; the next click
    /// confirms (no single-click SIGKILL)
    pub confirm_kill: Option<ProcRef>,
    /// Pids whose rows intersected the viewport on the last draw.
    /// This is the interest set the sampler enriches; App does not
    /// re-derive it from sort order.
    pub on_screen: Vec<u32>,
}

impl ProcTableState {
    /// Load persisted defaults (sort/tree/follow from settings).
    pub fn from_settings(s: &tmog_core::settings::Settings) -> Self {
        let sort = match s.proc_sort.as_str() {
            "pid" => SortKey::Pid,
            "name" => SortKey::Name,
            "mem" => SortKey::Mem,
            "user" => SortKey::User,
            "threads" => SortKey::Threads,
            "command" => SortKey::Command,
            _ => SortKey::Cpu,
        };
        ProcTableState {
            sort,
            dir: if s.proc_sort_desc {
                SortDir::Desc
            } else {
                SortDir::Asc
            },
            tree: s.proc_tree,
            follow: s.proc_follow,
            ..Default::default()
        }
    }

    pub fn persist_into(&self, s: &mut tmog_core::settings::Settings) {
        s.proc_sort = match self.sort {
            SortKey::Pid => "pid",
            SortKey::Name => "name",
            SortKey::Cpu => "cpu",
            SortKey::Mem => "mem",
            SortKey::User => "user",
            SortKey::Threads => "threads",
            SortKey::Command => "command",
        }
        .to_string();
        s.proc_sort_desc = self.dir == SortDir::Desc;
        s.proc_tree = self.tree;
        s.proc_follow = self.follow;
    }
}

/// Space between a cell's text and the column edges.
pub(super) const CELL_PAD: f32 = 6.0;

/// Columns left to right, with the order `Widths` uses.
const COLUMNS: [(&str, SortKey); 6] = [
    ("pid", SortKey::Pid),
    ("name", SortKey::Name),
    ("cpu%", SortKey::Cpu),
    ("mem", SortKey::Mem),
    ("user", SortKey::User),
    ("command", SortKey::Command),
];

/// Column widths in points; 0 hides the column.
type Widths = [f32; 6];

/// Share `avail` points between the columns so they fill it exactly. Pid,
/// cpu, mem and user need a known amount; name and command split the rest.
/// When that is too little, user narrows, then goes, then command goes.
fn column_widths(avail: f32, char_w: f32, tree: bool) -> Widths {
    let w = |chars: f32| (chars * char_w + 2.0 * CELL_PAD).ceil();
    let (pid, cpu, mem) = (w(7.0), w(6.0), w(9.0));
    let (name_min, name_max) = (w(16.0), w(if tree { 48.0 } else { 32.0 }));
    let command_min = w(16.0);
    let fixed = pid + cpu + mem;
    for user in [w(12.0), w(8.0), 0.0] {
        let rest = avail - fixed - user;
        if rest >= name_min + command_min {
            let name = (rest * 0.35).round().clamp(name_min, name_max);
            return [pid, name, cpu, mem, user, rest - name];
        }
    }
    [pid, (avail - fixed).max(w(4.0)), cpu, mem, 0.0, 0.0]
}

/// Header text with the sort arrow appended when this column is active.
pub(super) fn with_arrow(label: &str, active: bool, dir: SortDir) -> String {
    let arrow = match (active, dir) {
        (false, _) => "",
        (true, SortDir::Asc) => " ▲",
        (true, SortDir::Desc) => " ▼",
    };
    format!("{label}{arrow}")
}

/// Paint one cell's text, cut with an ellipsis at the column edge. Returns
/// whether it was cut.
pub(super) fn paint_cell(
    ui: &egui::Ui,
    cell: egui::Rect,
    text: String,
    font: &egui::FontId,
    color: egui::Color32,
    right: bool,
) -> bool {
    let room = cell.width() - 2.0 * CELL_PAD;
    let mut job = egui::text::LayoutJob::simple_singleline(text, font.clone(), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(room);
    let galley = ui.painter().layout_job(job);
    let x = if right {
        cell.right() - CELL_PAD - galley.size().x
    } else {
        cell.left() + CELL_PAD
    };
    let y = cell.center().y - galley.size().y / 2.0;
    let cut = galley.elided;
    ui.painter().galley(egui::pos2(x, y), galley, color);
    cut
}

/// The cells of a row, left to right, skipping hidden columns.
pub(super) fn cells(row: egui::Rect, widths: &[f32]) -> impl Iterator<Item = (usize, egui::Rect)> {
    let mut x = row.left();
    widths
        .iter()
        .enumerate()
        .filter(|(_, w)| **w > 0.0)
        .map(move |(i, w)| {
            let r =
                egui::Rect::from_min_size(egui::pos2(x, row.top()), egui::vec2(*w, row.height()));
            x += w;
            (i, r)
        })
        .collect::<Vec<_>>()
        .into_iter()
}

pub fn processes_table_ui(ui: &mut egui::Ui, s: &Snapshot, st: &mut ProcTableState) {
    ui.heading("Processes");

    // ---- toolbar ----
    ui.horizontal(|ui| {
        let filter_w = (ui.available_width() - 210.0).clamp(60.0, 220.0);
        ui.add(
            egui::TextEdit::singleline(&mut st.filter)
                .hint_text("filter name/cmdline/user/pid")
                .desired_width(filter_w),
        );
        if ui.checkbox(&mut st.tree, "tree").changed() && st.tree {
            // tree + cpu sort is confusing (parents float); keep it allowed
            // but it's the reference behavior too
        }
        ui.checkbox(&mut st.follow, "follow");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(format!("{} procs", s.procs.len()));
        });
    });

    // ---- build the visible row set ----
    // filter
    let mut rows: Vec<Row> = s
        .procs
        .iter()
        .filter(|r| process_table::matches(r, &st.filter))
        .cloned()
        .collect();
    // sort
    process_table::sort_rows(&mut rows, st.sort, st.dir);

    // flatten to tree order if tree mode (children follow sort order,
    // filtered-out parents float children to root)
    let display: Vec<TreeRow> = if st.tree {
        process_table::tree_rows(&rows)
    } else {
        rows.iter()
            .enumerate()
            .map(|(i, _)| TreeRow { depth: 0, row: i })
            .collect()
    };

    // ---- table: the header stays put, the body scrolls. Both use the same
    // widths, worked out from the window every frame ----
    let mut click: Option<SortKey> = None;
    // row clicked this frame (applied after the loop so the highlight and
    // the re-sorted rows appear on the same frame)
    let mut clicked_pid: Option<u32> = None;

    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let (char_w, text_h) = ui.fonts_mut(|f| (f.glyph_width(&font, '0'), f.row_height(&font)));
    let row_h = (text_h + 4.0).ceil();
    let border = egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color);
    let avail = ui.available_width() - ui.spacing().scroll.allocated_width();
    let widths = column_widths(avail, char_w, st.tree);
    let table_w: f32 = widths.iter().sum();
    ui.spacing_mut().item_spacing.y = 0.0;

    let (head, _) = ui.allocate_exact_size(egui::vec2(table_w, row_h), egui::Sense::hover());
    for (i, rect) in cells(head, &widths) {
        let (label, key) = COLUMNS[i];
        let resp = ui
            .interact(rect, ui.id().with(("proc-head", i)), egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            click = Some(key);
        }
        let color = ui.visuals().strong_text_color();
        let text = with_arrow(label, st.sort == key, st.dir);
        paint_cell(ui, rect, text, &font, color, false);
    }
    ui.painter()
        .rect_stroke(head, 0.0, border, egui::StrokeKind::Inside);

    st.on_screen.clear();
    egui::ScrollArea::vertical()
        .id_salt("proc_body")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (n, tr) in display.iter().enumerate() {
                let r = &rows[tr.row];
                let pid = r.proc.pid;
                let (_, row) = ui.allocate_space(egui::vec2(table_w, row_h));
                // One click target per row, so a click or right-click
                // anywhere on it selects / opens the menu. The id is keyed
                // by process identity, not layout position, so an open
                // menu survives the table re-sorting.
                let resp = ui.interact(
                    row,
                    egui::Id::new(("proc-row", pid, r.proc.starttime)),
                    egui::Sense::click(),
                );
                if resp.clicked() {
                    clicked_pid = Some(pid);
                } else if resp.secondary_clicked() {
                    clicked_pid = Some(pid);
                    st.confirm_kill = None; // fresh menu, fresh confirm
                }
                // close on outside clicks only: items close the menu
                // themselves, and "Force kill" must stay open for its
                // confirm click
                egui::Popup::context_menu(&resp)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| row_menu(ui, r, st));
                // follow mode: keep the selected row centered as the
                // list re-sorts under us (egui scrolls it into view)
                if st.follow && st.selected == Some(pid) {
                    resp.scroll_to_me(Some(egui::Align::Center));
                }
                if !ui.clip_rect().intersects(row) {
                    continue;
                }
                st.on_screen.push(pid);
                draw_row(ui, row, &widths, r, tr.depth, &resp, {
                    if st.selected == Some(pid) {
                        Some(ui.visuals().selection.bg_fill)
                    } else {
                        (n % 2 == 1).then_some(ui.visuals().faint_bg_color)
                    }
                });
                ui.painter()
                    .rect_stroke(row, 0.0, border, egui::StrokeKind::Inside);
            }
        });

    if let Some(pid) = clicked_pid {
        st.selected = Some(pid);
    }
    if let Some(k) = click {
        if st.sort == k {
            st.dir = match st.dir {
                SortDir::Asc => SortDir::Desc,
                SortDir::Desc => SortDir::Asc,
            };
        } else {
            st.sort = k;
        }
    }
}

fn draw_row(
    ui: &egui::Ui,
    row: egui::Rect,
    widths: &Widths,
    r: &Row,
    depth: usize,
    resp: &egui::Response,
    fill: Option<egui::Color32>,
) {
    if let Some(c) = fill {
        ui.painter().rect_filled(row, 0.0, c);
    }
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let color = row_color(ui.visuals(), r.proc.state);
    for (i, rect) in cells(row, widths) {
        let text = match COLUMNS[i].1 {
            SortKey::Pid => r.proc.pid.to_string(),
            SortKey::Name if depth > 0 => {
                format!("{}└ {}", "  ".repeat(depth.min(16)), r.proc.display_name())
            }
            SortKey::Name => r.proc.display_name(),
            SortKey::Cpu => r.cpu.map_or("-".into(), |c| format!("{c:.1}")),
            SortKey::Mem => mem_h(r.proc.rss_bytes),
            // unknown name: show the numeric uid, not a blank
            SortKey::User => match (&r.proc.user, r.proc.uid) {
                (Some(u), _) => u.clone(),
                (None, Some(uid)) => uid.to_string(),
                (None, None) => "-".into(),
            },
            // more characters than fit, so a cut one is marked as cut
            SortKey::Command => r
                .proc
                .display_command((rect.width() / 2.0) as usize)
                .unwrap_or_default(),
            SortKey::Threads => r.proc.threads.to_string(),
        };
        let right = matches!(COLUMNS[i].1, SortKey::Pid | SortKey::Cpu | SortKey::Mem);
        let cut = paint_cell(ui, rect, text, &font, color, right);
        let hovered = resp.hover_pos().is_some_and(|p| rect.contains(p));
        if cut && hovered && !egui::Popup::is_any_open(ui.ctx()) {
            let full = match COLUMNS[i].1 {
                SortKey::Command => r.proc.display_command(2000),
                SortKey::Name => Some(r.proc.display_name()),
                SortKey::User => r.proc.user.clone(),
                _ => None,
            };
            if let Some(full) = full {
                resp.clone().on_hover_ui_at_pointer(|ui| {
                    ui.set_max_width(600.0);
                    ui.label(egui::RichText::new(full).monospace());
                });
            }
        }
    }
}

pub(super) fn mem_h(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    if bytes >= 10 * GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

/// Row text color by process state: zombies red, stopped amber.
pub(super) fn row_color(v: &egui::Visuals, state: char) -> egui::Color32 {
    match (state, v.dark_mode) {
        ('Z' | 'X', true) => egui::Color32::from_rgb(220, 90, 90),
        ('Z' | 'X', false) => egui::Color32::from_rgb(180, 40, 40),
        ('T', true) => egui::Color32::from_rgb(230, 176, 90),
        ('T', false) => egui::Color32::from_rgb(150, 95, 0),
        (_, true) => egui::Color32::from_rgb(200, 200, 200),
        (_, false) => v.text_color(),
    }
}

/// Right-click menu for one row. Rendered by egui's popup machinery, so it
/// stays open across frames until an item is chosen or the user clicks away.
pub(super) fn row_menu(ui: &mut egui::Ui, r: &Row, st: &mut ProcTableState) {
    let target = ProcRef {
        pid: r.proc.pid,
        starttime: r.proc.starttime,
    };
    ui.label(egui::RichText::new(format!("{} ({})", r.proc.display_name(), target.pid)).strong());
    ui.separator();
    if ui.button("End task").clicked() {
        st.pending_action = Some(ProcAction::EndTask(target));
        ui.close();
    }
    let confirming = st.confirm_kill == Some(target);
    let kill_label = if confirming {
        egui::RichText::new("Click again to force kill").color(egui::Color32::from_rgb(235, 90, 90))
    } else {
        egui::RichText::new("Force kill")
    };
    if ui.button(kill_label).clicked() {
        if confirming {
            st.pending_action = Some(ProcAction::ForceKill(target));
            st.confirm_kill = None;
            ui.close();
        } else {
            st.confirm_kill = Some(target);
        }
    }
    ui.separator();
    if r.proc.state == 'T' {
        if ui.button("Resume").clicked() {
            st.pending_action = Some(ProcAction::Resume(target));
            ui.close();
        }
    } else if ui.button("Suspend").clicked() {
        st.pending_action = Some(ProcAction::Suspend(target));
        ui.close();
    }
    ui.separator();
    ui.label("priority:");
    for (label, nice) in [("High", -10), ("Normal", 0), ("Low", 10), ("Idle", 19)] {
        if ui.button(label).clicked() {
            st.pending_action = Some(ProcAction::SetNice(target, nice));
            ui.close();
        }
    }
    ui.separator();
    // kernel threads and exited processes have no memory of their own
    let has_memory = !r.proc.kthread && r.mem_bytes() > 0 && !"ZX".contains(r.proc.state);
    if ui
        .add_enabled(has_memory, egui::Button::new("Create memory dump..."))
        .on_disabled_hover_text("This process has no memory to dump")
        .clicked()
    {
        st.pending_action = Some(ProcAction::MemoryDump(super::mem_dump::Request {
            target,
            name: r.proc.display_name().to_string(),
            uid: r.proc.uid,
            memory: r.mem_bytes() + r.proc.vm_swap_kib * 1024,
        }));
        ui.close();
    }
    let cmdline = r.proc.cmdline.join(" ");
    if ui
        .add_enabled(!cmdline.is_empty(), egui::Button::new("Copy command line"))
        .clicked()
    {
        st.pending_action = Some(ProcAction::CopyCmdline(cmdline));
        ui.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_fill_the_window_and_drop_the_least_useful_first() {
        let sum = |w: Widths| w.iter().sum::<f32>();
        for tree in [false, true] {
            for px in (300..4000).step_by(7) {
                let w = column_widths(px as f32, 7.0, tree);
                assert!((sum(w) - px as f32).abs() < 0.01, "{px}: {w:?}");
            }
        }
        let shown = |px| column_widths(px, 7.0, false).map(|w| w > 0.0);
        assert_eq!(shown(1000.0), [true; 6]);
        assert_eq!(shown(440.0), [true, true, true, true, false, true]);
        assert_eq!(shown(320.0), [true, true, true, true, false, false]);
        // extra width goes to the command, not the name
        let (a, b) = (
            column_widths(1400.0, 7.0, false),
            column_widths(2400.0, 7.0, false),
        );
        assert_eq!((a[1], b[5] - a[5]), (b[1], 1000.0));
    }

    #[test]
    fn memory_and_sort_arrows_read_as_the_table_shows_them() {
        assert_eq!(mem_h(512), "0 KiB");
        assert_eq!(mem_h(2 * 1024 * 1024), "2 MiB");
        assert_eq!(mem_h(10 * 1024 * 1024 * 1024), "10.0 GiB");
        assert_eq!(with_arrow("cpu%", false, SortDir::Desc), "cpu%");
        assert_eq!(with_arrow("cpu%", true, SortDir::Asc), "cpu% ▲");
        assert_eq!(with_arrow("cpu%", true, SortDir::Desc), "cpu% ▼");
    }

    #[test]
    fn hidden_columns_are_skipped_and_settings_round_trip() {
        let row = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 10.0));
        let shown: Vec<usize> = cells(row, &[10.0, 0.0, 20.0]).map(|(i, _)| i).collect();
        assert_eq!(shown, vec![0, 2]);

        let mut s = tmog_core::settings::Settings {
            proc_sort: "mem".into(),
            proc_sort_desc: false,
            proc_tree: true,
            proc_follow: true,
            ..Default::default()
        };
        let st = ProcTableState::from_settings(&s);
        assert_eq!(st.sort, SortKey::Mem);
        assert_eq!(st.dir, SortDir::Asc);
        assert!(st.tree && st.follow);
        s.proc_sort = "nope".into();
        assert_eq!(ProcTableState::from_settings(&s).sort, SortKey::Cpu);
        let mut back = tmog_core::settings::Settings::default();
        st.persist_into(&mut back);
        assert_eq!(back.proc_sort, "mem");
        assert!(!back.proc_sort_desc);
        assert!(back.proc_tree && back.proc_follow);
    }
}
