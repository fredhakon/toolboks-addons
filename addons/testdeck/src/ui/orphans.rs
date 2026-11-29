//! The Orphans section of Cleanup: node (jest, tsc, next) and tsc processes with no ticket and no parent. Scans run
//! off the UI thread, on demand and every 30 s while the page is open. Nothing is killed without a click.
use super::cleanup::{cells, heading, long, muted, section, table_head};
use super::theme;
use crate::orphans::{self as finder, Orphan};
use crate::state::Shared;
use egui::RichText;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const RESCAN: Duration = Duration::from_secs(30);
const COLUMNS: [f32; 7] = [56.0, 80.0, 0.0, -70.0, -66.0, 100.0, 48.0];

#[derive(Default)]
struct Inner {
    rows: Arc<Vec<Orphan>>,
    /// When the last scan ended, and the wall clock then (local minutes of the day).
    scanned: Option<(Instant, u32)>,
    busy: bool,
    note: String,
}

#[derive(Default)]
pub(crate) struct State {
    inner: Arc<Mutex<Inner>>,
}

impl State {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A finished scan that found `rows`, so a test draws them without reading this PC's processes.
    #[cfg(test)]
    pub(super) fn seed(&self, rows: Vec<Orphan>) {
        let mut i = self.lock();
        i.rows = Arc::new(rows);
        i.scanned = Some((Instant::now(), 15 * 60 + 41));
    }

    /// Kills `kill` (when given) and rescans, on a background thread; ignored while one runs.
    fn spawn(&self, shared: &Shared, kill: Option<Orphan>) {
        {
            let mut i = self.lock();
            if i.busy {
                return;
            }
            i.busy = true;
        }
        let (inner, shared) = (Arc::clone(&self.inner), shared.clone());
        std::thread::spawn(move || {
            let note = kill.map(|o| {
                if finder::kill(&shared, o.pid, o.start_unix) {
                    format!("Killed pid {} and its child processes.", o.pid)
                } else {
                    format!(
                        "pid {} is gone or no longer an orphan; nothing was killed.",
                        o.pid
                    )
                }
            });
            let rows = finder::scan(&shared);
            let mut i = inner.lock().unwrap_or_else(|e| e.into_inner());
            i.rows = Arc::new(rows);
            i.scanned = Some((Instant::now(), crate::winproc::local_minutes()));
            i.busy = false;
            if let Some(n) = note {
                i.note = n;
            }
        });
    }
}

pub(crate) fn show(ui: &mut egui::Ui, st: &mut State, shared: &Shared) {
    let due = {
        let i = st.lock();
        !i.busy && i.scanned.is_none_or(|(t, _)| t.elapsed() >= RESCAN)
    };
    if due {
        st.spawn(shared, None);
    }
    let (rows, busy, scanned, note) = {
        let i = st.lock();
        (i.rows.clone(), i.busy, i.scanned, i.note.clone())
    };
    super::wake_for_scan(ui, busy, scanned.map(|s| s.0), RESCAN);
    let mut kill = None;
    section(ui, theme::card(), |ui| {
        heading(ui, "Orphans", |ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Scan now"))
                .clicked()
            {
                st.spawn(shared, None);
                ui.ctx().request_repaint();
            }
            let when = match scanned {
                _ if busy => "Scanning".to_string(),
                Some((_, m)) => format!("Scanned {}", super::hhmm(m)),
                None => String::new(),
            };
            ui.label(RichText::new(when).color(theme::TEXT2));
        });
        muted(
            ui,
            "node and jest processes with no running job, found by name. Check the command line before you kill one.",
        );
        if !note.is_empty() {
            ui.label(&note);
        }
        if rows.is_empty() {
            ui.separator();
            muted(
                ui,
                if scanned.is_some() {
                    "No orphans found."
                } else {
                    "Scanning for the first time."
                },
            );
            return;
        }
        table_head(
            ui,
            &COLUMNS,
            &["PID", "Name", "Command line", "RAM", "Age", "Worktree", ""],
        );
        for o in rows.iter() {
            cells(ui, &COLUMNS, |ui, i| match i {
                0 => {
                    ui.label(theme::mono(o.pid.to_string()));
                }
                1 => long(ui, RichText::new(&o.name), &o.name),
                2 => long(ui, theme::mono(&o.cmd).color(theme::TEXT2), &o.cmd),
                3 => {
                    ui.label(theme::mono(super::overview::ram_text(o.ram_mb)));
                }
                4 => {
                    ui.label(theme::mono(super::clock(o.age_secs as f64)));
                }
                5 => {
                    let tree = if o.worktree.is_empty() {
                        "-"
                    } else {
                        &o.worktree
                    };
                    long(ui, theme::mono(tree), tree);
                }
                _ => {
                    let button = egui::Button::new(RichText::new("Kill").color(theme::RED));
                    let r = ui
                        .add_enabled(!busy, button)
                        .on_hover_text(format!("Kill pid {} and its children", o.pid));
                    if theme::clicked(ui, &r, ("orphan-kill", o.pid)) {
                        kill = Some(o.clone());
                    }
                }
            });
        }
    });
    if kill.is_some() {
        st.spawn(shared, kill);
        ui.ctx().request_repaint();
    }
}
