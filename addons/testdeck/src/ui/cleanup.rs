//! Cleanup: what tests left behind. Leftovers (exact, from the job objects), orphans (found by name) and the jest
//! folders. Nothing is removed without a click, except by the two automatic rules the page names.
use super::{disk, orphans, theme, Snapshot};
use crate::history::History;
use crate::scheduler::EndReason;
use crate::state::{Leftover, Shared};
use egui::{vec2, Align, Layout, RichText, Stroke, Ui};
use std::sync::Arc;

/// Under this width a table row wraps its cells and the header row is left out.
const NARROW: f32 = 720.0;
const GAP: f32 = 12.0;
const LEFTOVER_COLUMNS: [f32; 6] = [60.0, 80.0, 0.0, -80.0, -80.0, 130.0];

/// Draws the page. True when the owner asked for Settings.
pub(crate) fn show(
    ui: &mut Ui,
    orphan_state: &mut orphans::State,
    disk_state: &mut disk::State,
    snap: &Snapshot,
    shared: &Shared,
    history: &Arc<History>,
) -> bool {
    let mut settings = false;
    super::page_header(
        ui,
        "Cleanup",
        "Processes and folders that tests left behind. Nothing here is removed without a click, except the two \
         automatic rules shown.",
    );
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            leftovers(ui, snap, shared);
            ui.add_space(8.0);
            orphans::show(ui, orphan_state, shared);
            ui.add_space(8.0);
            settings = disk::show(ui, disk_state, snap, shared, history);
        });
    settings
}

/// A section: a full-width card.
pub(super) fn section(ui: &mut Ui, frame: egui::Frame, add: impl FnOnce(&mut Ui)) {
    frame.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        add(ui);
    });
}

/// A section's first line: the title, and its controls at the right edge.
pub(super) fn heading(ui: &mut Ui, title: &str, controls: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        theme::title(ui, title);
        ui.with_layout(Layout::right_to_left(Align::Center), controls);
    });
}

pub(super) fn muted(ui: &mut Ui, text: impl Into<String>) {
    ui.add(egui::Label::new(RichText::new(text).color(theme::TEXT2)).wrap());
}

/// One table row: a width of 0 shares what the fixed cells leave, a negative width is right-aligned.
pub(super) fn cells(ui: &mut Ui, widths: &[f32], mut cell: impl FnMut(&mut Ui, usize)) {
    ui.separator();
    let width = ui.available_width();
    if width < NARROW {
        ui.horizontal_wrapped(|ui| (0..widths.len()).for_each(|i| cell(ui, i)));
        return;
    }
    let fixed = widths.iter().map(|w| w.abs()).sum::<f32>() + GAP * widths.len() as f32;
    let shares = widths.iter().filter(|w| **w == 0.0).count().max(1);
    let share = (width - fixed).max(0.0) / shares as f32;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        for (i, &w) in widths.iter().enumerate() {
            let layout = if w < 0.0 {
                Layout::right_to_left(Align::Center)
            } else {
                Layout::left_to_right(Align::Center)
            };
            let w = if w == 0.0 { share } else { w.abs() };
            ui.allocate_ui_with_layout(vec2(w, 20.0), layout, |ui| {
                ui.set_width(w);
                cell(ui, i);
            });
        }
    });
}

pub(super) fn table_head(ui: &mut Ui, widths: &[f32], names: &[&str]) {
    if ui.available_width() >= NARROW {
        cells(ui, widths, |ui, i| {
            ui.label(RichText::new(names[i]).small().color(theme::TEXT2));
        });
    }
}

/// Text that may be long: one line cut with the full text on hover, wrapped on a narrow page.
pub(super) fn long(ui: &mut Ui, text: RichText, hover: &str) {
    let label = egui::Label::new(text);
    if ui.layout().main_wrap() {
        ui.add(label.wrap());
    } else {
        ui.add(label.truncate()).on_hover_text(hover);
    }
}

fn leftovers(ui: &mut Ui, snap: &Snapshot, shared: &Shared) {
    let mut frame = theme::card();
    if !snap.leftovers.is_empty() {
        frame = frame.stroke(Stroke::new(1.0, theme::RED.gamma_multiply(0.45)));
    }
    section(ui, frame, |ui| {
        heading(ui, "Leftovers", |ui| {
            let mut on = snap.config.kill_leftovers;
            if ui
                .checkbox(&mut on, "End leftovers 30 s after their job ends")
                .changed()
            {
                let mut config = snap.config.clone();
                config.kill_leftovers = on;
                if let Err(e) = shared.set_config(config) {
                    eprintln!("testdeck: cannot save config.toml: {e:#}");
                }
            }
        });
        muted(
            ui,
            "Processes still in a finished job. Testdeck knows exactly which job they came from.",
        );
        if snap.leftovers.is_empty() {
            ui.separator();
            muted(ui, "No leftovers.");
            return;
        }
        table_head(
            ui,
            &LEFTOVER_COLUMNS,
            &["Ticket", "Agent", "Job", "Processes", "RAM", ""],
        );
        for l in &snap.leftovers {
            cells(ui, &LEFTOVER_COLUMNS, |ui, i| match i {
                0 => {
                    ui.label(theme::mono(l.ticket.to_string()));
                }
                1 => long(ui, theme::mono(&l.requester), &l.requester),
                2 => long(
                    ui,
                    RichText::new(job_line(l, snap.now)).color(theme::TEXT),
                    &l.command,
                ),
                3 => {
                    ui.label(theme::mono(processes(l.processes)));
                }
                4 => {
                    ui.label(theme::mono(super::overview::ram_text(l.ram_mb)));
                }
                _ => {
                    let kill = ui
                        .button(RichText::new("Kill").color(theme::RED))
                        .on_hover_text(format!("Kill leftovers of ticket {}", l.ticket));
                    if theme::clicked(ui, &kill, ("clean-kill", l.ticket)) {
                        shared.kill_leftover(l.ticket);
                    }
                    let ignore = ui
                        .button("Ignore")
                        .on_hover_text("Leaves them running and stops listing them");
                    if theme::clicked(ui, &ignore, ("clean-ignore", l.ticket)) {
                        shared.ignore_leftover(l.ticket);
                    }
                }
            });
        }
    });
}

fn processes(n: u32) -> String {
    format!("{n} process{}", if n == 1 { "" } else { "es" })
}

/// "real-db/x \u{B7} ended 4 min ago".
fn job_line(l: &Leftover, now: f64) -> String {
    let how = match l.reason {
        EndReason::Released => "ended",
        EndReason::Stale => "went silent",
        EndReason::Killed => "killed",
        EndReason::Requeued => "requeued",
    };
    format!(
        "{} \u{B7} {how} {} min ago",
        super::strip_gate_script(&l.command),
        ((now - l.ended_at).max(0.0) / 60.0) as u64
    )
}
