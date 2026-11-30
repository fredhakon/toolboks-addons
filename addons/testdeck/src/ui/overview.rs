//! Overview: the header switches, the gate question, the ribbon of the last 30 minutes, one dense row per running and
//! waiting job, and the leftovers. The machine rail (`rail.rs`) sits beside it, or under it in a narrow window.
use super::{clock, rail, strip_gate_script, theme, QueueRow, RunRow, Snapshot};
use crate::history::kind_str;
use crate::progress::JobProgress;
use crate::state::{Done, Leftover, Outcome, Shared, RIBBON_SECS};
use egui::{pos2, vec2, Align, Color32, Layout, Rect, RichText, Sense, Shape, Stroke, Ui};
use theme::{AMBER, GREEN, RED, TEXT, TEXT2};

#[derive(Default)]
pub(crate) struct State {
    /// The job whose Kill waits for a second click.
    kill_pending: Option<crate::scheduler::Ticket>,
}

/// From this width the machine rail has its own column.
const TWO_COLUMNS: f32 = 840.0;
const RAIL: f32 = 330.0;
const GAP: f32 = 14.0;
/// Under this width a job row is stacked instead of laid out in columns.
const DENSE: f32 = 520.0;

/// True when "Open page" of the DB lanes card was clicked.
pub(crate) fn show(ui: &mut Ui, st: &mut State, snap: &Snapshot, shared: &Shared) -> bool {
    let mut open_lanes = false;
    // Fixed to the panel (minus the scroll bar) so a wide row can never widen the whole page.
    let width = ui.available_width() - 14.0;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 10.0;
            header(ui, snap, shared);
            if width >= TWO_COLUMNS {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = GAP;
                    column(ui, width - RAIL - GAP, |ui| main(ui, st, snap, shared));
                    column(ui, RAIL, |ui| open_lanes = rail::show(ui, snap));
                });
            } else {
                main(ui, st, snap, shared);
                open_lanes = rail::show(ui, snap);
            }
        });
    open_lanes
}

pub(super) fn column(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(vec2(width, 10.0), Layout::top_down(Align::Min), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
        add(ui);
    });
}

fn header(ui: &mut Ui, snap: &Snapshot, shared: &Shared) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        ui.heading("Overview");
        load_select(ui, shared, &snap.config);
        let hint =
            "Keeps more cores free and runs jobs at low priority so the PC stays responsive. \
                    Also switches on by itself when you use the keyboard or mouse (see Settings).";
        let label = if snap.user_mode && !snap.user_manual {
            "I am using the PC (auto)"
        } else {
            "I am using the PC"
        };
        let mut on = snap.user_manual;
        if ui.checkbox(&mut on, label).on_hover_text(hint).changed() {
            shared.set_user_mode(on);
        }
        let label = if snap.paused {
            "Resume queue"
        } else {
            "Pause queue"
        };
        if ui
            .button(label)
            .on_hover_text("A paused queue grants nothing; running jobs continue")
            .clicked()
        {
            shared.set_paused(!snap.paused);
        }
    });
    if snap.paused {
        ui.colored_label(AMBER, "Queue paused: nothing is granted until you resume.");
    }
    if snap.user_mode {
        let how = match snap.idle_secs {
            _ if snap.user_manual => "on".to_string(),
            Some(s) => format!("auto, last input {} ago", clock(s as f64)),
            None => "auto".to_string(),
        };
        ui.colored_label(
            AMBER,
            format!(
                "User mode {how}: {} cores kept for you, low priority.",
                snap.cores_owner
            ),
        );
    }
    if snap.foreign_busy >= crate::mirror::FOREIGN_EXCL_WEIGHT {
        ui.colored_label(TEXT2, "An old script holds the whole PC");
    } else if snap.foreign_busy > 0 {
        ui.colored_label(
            TEXT2,
            format!("{} job(s) of old scripts run", snap.foreign_busy),
        );
    }
}

/// Light to Heavy, applied and saved at once. Custom when the limits were set by hand.
fn load_select(ui: &mut Ui, shared: &Shared, cfg: &crate::config::Config) {
    use crate::config::{threads, LOAD_LEVELS};
    ui.label(RichText::new("Load").color(TEXT2));
    let name = cfg
        .load_level
        .map_or("Custom", |l| LOAD_LEVELS[usize::from(l)]);
    egui::ComboBox::from_id_salt("test-load")
        .selected_text(name)
        .width(80.0)
        .show_ui(ui, |ui| {
            for (level, text) in LOAD_LEVELS.iter().enumerate() {
                let mut preset = cfg.clone();
                preset.set_load(level as u8, threads());
                let tip = format!(
                    "{} cores kept for you, new jobs wait from {:.0} % CPU, {:.0} GB RAM kept free, at most {} workers per jest run",
                    preset.cores_reserved,
                    preset.cpu_threshold,
                    preset.ram_free_min_gb,
                    preset.max_workers_per_job,
                );
                let selected = cfg.load_level == Some(level as u8);
                if ui
                    .selectable_label(selected, *text)
                    .on_hover_text(tip)
                    .clicked()
                {
                    let _ = shared.set_config(preset);
                }
            }
        })
        .response
        .on_hover_text("Test load: how much of this PC the tests may use");
}

fn main(ui: &mut Ui, st: &mut State, snap: &Snapshot, shared: &Shared) {
    gate_question(ui, snap, shared);
    ribbon(ui, snap);
    section(ui, "Running", &snap.running.len().to_string(), |ui| {
        if snap.running.is_empty() {
            ui.colored_label(TEXT2, "Nothing is running.");
        }
        for r in &snap.running {
            ui.separator();
            running(ui, st, r, snap.progress.get(&r.ticket), shared);
        }
    });
    let count = format!("{}, top starts first", snap.queue.len());
    section(ui, "Waiting", &count, |ui| {
        if snap.queue.is_empty() {
            ui.colored_label(
                TEXT2,
                if snap.paused {
                    "The queue is empty and paused."
                } else {
                    "The queue is empty."
                },
            );
        }
        for q in &snap.queue {
            ui.separator();
            waiting(ui, q, shared);
        }
    });
    for l in &snap.leftovers {
        leftover(ui, l, snap.now, shared);
    }
}

fn section(ui: &mut Ui, title: &str, count: &str, rows: impl FnOnce(&mut Ui)) {
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            theme::title(ui, title);
            ui.colored_label(TEXT2, count);
        });
        rows(ui);
    });
}

fn gate_question(ui: &mut Ui, snap: &Snapshot, shared: &Shared) {
    let Some((ticket, who)) = &snap.gate_asking else {
        return;
    };
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                AMBER,
                format!("{who}'s gate can start, but you are using the PC."),
            );
            let allow = ui.button("Allow").on_hover_text("Start the gate now");
            if theme::clicked(ui, &allow, ("allow", ticket)) {
                shared.allow_gate(*ticket);
            }
            let later = ui
                .button("Later 30 min")
                .on_hover_text("Hold the gate for 30 minutes");
            if theme::clicked(ui, &later, ("later", ticket)) {
                shared.snooze_gate(*ticket);
            }
        });
    });
}

/// One job row: who and what kind, the work, up to three figures, and a button. Stacked when narrow.
fn job_row(
    ui: &mut Ui,
    who: impl FnOnce(&mut Ui),
    work: impl FnOnce(&mut Ui),
    figures: &[(f32, String, String)],
    buttons: impl FnOnce(&mut Ui),
) {
    let figure = |ui: &mut Ui, value: &str, caption: &str| {
        ui.label(theme::mono(value).color(TEXT));
        ui.label(RichText::new(caption).small().color(TEXT2));
    };
    let width = ui.available_width();
    if width < DENSE {
        ui.horizontal(|ui| {
            who(ui);
            ui.with_layout(Layout::right_to_left(Align::Min), buttons);
        });
        work(ui);
        ui.horizontal_wrapped(|ui| {
            for (_, value, caption) in figures {
                figure(ui, value, caption);
            }
        });
        return;
    }
    const WHO: f32 = 112.0;
    // Fits Cancel, and Up and Down side by side; a column that is too narrow widens the whole card once per row.
    const BUTTONS: f32 = 96.0;
    const SPACE: f32 = 10.0;
    let fixed: f32 = figures.iter().map(|f| f.0 + SPACE).sum();
    let work_width = width - WHO - BUTTONS - 2.0 * SPACE - fixed;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = SPACE;
        column(ui, WHO, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            who(ui);
        });
        column(ui, work_width, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            work(ui);
        });
        for (w, value, caption) in figures {
            ui.allocate_ui_with_layout(vec2(*w, 10.0), Layout::top_down(Align::Max), |ui| {
                ui.set_width(*w);
                ui.spacing_mut().item_spacing.y = 2.0;
                figure(ui, value, caption);
            });
        }
        column(ui, BUTTONS, buttons);
    });
}

fn truncated(ui: &mut Ui, text: RichText, hover: &str) {
    ui.add(egui::Label::new(text).truncate())
        .on_hover_text(hover);
}

fn running(
    ui: &mut Ui,
    st: &mut State,
    r: &RunRow,
    progress: Option<&JobProgress>,
    shared: &Shared,
) {
    let kind = kind_str(r.kind);
    let kind_line = match &r.lane {
        Some(lane) if r.phase.as_deref() != Some("lane-wait") => {
            format!("{kind} \u{B7} lane {lane}")
        }
        _ if r.kind == crate::scheduler::Kind::Jest => format!(
            "{kind} \u{B7} {} worker{}",
            r.workers,
            if r.workers == 1 { "" } else { "s" }
        ),
        _ => kind.to_string(),
    };
    // Cores and RAM come from the job object; a job that was not sampled yet shows no number rather than a zero.
    let (cores, ram) = r.load.map_or(("-".into(), "-".into()), |l| {
        (format!("{:.1}", l.cpu), gb(l.ram_mb))
    });
    let usual = r
        .expected_secs
        .map_or("elapsed".into(), |s| format!("usual {}", clock(s)));
    let figures = [
        (44.0, cores, "cores".to_string()),
        (48.0, ram, "GB".to_string()),
        (78.0, clock(r.elapsed), usual),
    ];
    let asking = st.kill_pending == Some(r.ticket);
    let mut pending = st.kill_pending;
    job_row(
        ui,
        |ui| {
            truncated(ui, theme::mono(&r.requester).color(TEXT), &r.requester);
            ui.label(
                RichText::new(kind_line)
                    .small()
                    .color(theme::kind_color(kind)),
            );
            if r.stalled {
                ui.colored_label(AMBER, "stalled").on_hover_text(
                    "Almost no CPU use and no log output for the stall time (Settings)",
                );
            } else if r.phase.as_deref() == Some("lane-wait") {
                ui.colored_label(AMBER, "waits for a lane");
            }
        },
        |ui| {
            truncated(ui, RichText::new(&r.label).color(TEXT), &r.command);
            let (frac, note) = bar_of(r, progress);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(note).small().color(TEXT2));
                if let Some(p) = progress.filter(|p| !p.failing.is_empty()) {
                    ui.label(
                        RichText::new(format!("{} failed", p.failing.len()))
                            .small()
                            .color(RED),
                    )
                    .on_hover_text(p.failing.join("\n"));
                }
                if asking {
                    ui.colored_label(AMBER, "Kill this job and all its processes?");
                }
            });
            theme::bar(ui, frac, theme::kind_color(kind), 6.0);
        },
        &figures,
        |ui| kill_buttons(ui, r, asking, &mut pending, shared),
    );
    st.kill_pending = pending;
}

/// Kill, which asks once more unless the job is stalled (the guard already asked by toast).
fn kill_buttons(
    ui: &mut Ui,
    r: &RunRow,
    asking: bool,
    pending: &mut Option<crate::scheduler::Ticket>,
    shared: &Shared,
) {
    if asking {
        let yes = ui.button(RichText::new("Kill").color(RED));
        if theme::clicked(ui, &yes, ("kill-yes", r.ticket)) {
            shared.kill(r.ticket);
            *pending = None;
        }
        let keep = ui.button("Keep");
        if theme::clicked(ui, &keep, ("keep", r.ticket)) {
            *pending = None;
        }
        return;
    }
    let b = ui
        .button("Kill")
        .on_hover_text(format!("Ends every process of job {}", r.ticket));
    if theme::clicked(ui, &b, ("kill", r.ticket)) {
        if r.stalled {
            shared.kill(r.ticket);
        } else {
            *pending = Some(r.ticket);
        }
    }
}

/// The filled part of a job's bar and what it measures: jest suites done of the expected count, else the elapsed time
/// against the usual time of this work (held at 99 % while it runs, since the usual time is a guess).
fn bar_of(r: &RunRow, progress: Option<&JobProgress>) -> (Option<f32>, String) {
    if let Some((done, total)) =
        progress.and_then(|p| p.expected.filter(|e| *e > 0).map(|e| (p.done, e)))
    {
        let frac = (done as f32 / total as f32).min(1.0);
        return (Some(frac), format!("{done} of {total} suites"));
    }
    let suites = progress.map_or(String::new(), |p| format!("{} suites done, ", p.done));
    match r.expected_secs.filter(|e| *e > 0.0) {
        Some(usual) => (
            Some((r.elapsed / usual).min(0.99) as f32),
            format!("{suites}time against usual"),
        ),
        None => (None, format!("{suites}no usual time yet")),
    }
}

fn waiting(ui: &mut Ui, q: &QueueRow, shared: &Shared) {
    let kind = kind_str(q.kind);
    let kind_line = if q.rdb {
        format!("{kind} \u{B7} real-DB")
    } else {
        kind.to_string()
    };
    let figures = [(78.0, clock(q.waited), "waited".to_string())];
    job_row(
        ui,
        |ui| {
            ui.add(egui::Label::new(theme::mono(&q.requester).color(TEXT)).truncate());
            ui.label(
                RichText::new(kind_line)
                    .small()
                    .color(theme::kind_color(kind)),
            );
        },
        |ui| {
            truncated(ui, RichText::new(&q.label).color(TEXT), &q.command);
            ui.add(egui::Label::new(RichText::new(&q.why).color(TEXT2)).wrap());
        },
        &figures,
        |ui| {
            let b = ui.button("Cancel").on_hover_text(format!(
                "Cancels job {}; its script gets a cancelled answer",
                q.ticket
            ));
            if theme::clicked(ui, &b, ("cancel", q.ticket)) {
                shared.cancel(q.ticket);
            }
            // Wrapped, so a wider font puts Down under Up instead of pushing the machine rail out of the window.
            ui.horizontal_wrapped(|ui| {
                for (text, up) in [("Up", true), ("Down", false)] {
                    let hover = format!(
                        "Moves job {} {} in the queue",
                        q.ticket,
                        text.to_lowercase()
                    );
                    let b = ui.small_button(text).on_hover_text(hover);
                    if theme::clicked(ui, &b, (text, q.ticket)) {
                        shared.move_ticket(q.ticket, up);
                    }
                }
            });
        },
    );
}

fn leftover(ui: &mut Ui, l: &Leftover, now: f64, shared: &Shared) {
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let many = if l.processes == 1 {
            " still runs and holds"
        } else {
            "es still run and hold"
        };
        let shell = if l.client_alive {
            " Its shell still runs."
        } else {
            ""
        };
        let text = format!(
            "Leftovers: {}, ticket {} ended {} min ago; {} process{many} {} GB.{shell}",
            l.requester,
            l.ticket,
            ((now - l.ended_at).max(0.0) / 60.0) as u64,
            l.processes,
            gb(l.ram_mb),
        );
        ui.add(egui::Label::new(RichText::new(text).color(AMBER)).wrap())
            .on_hover_text(strip_gate_script(&l.command));
        ui.horizontal(|ui| {
            let b = ui
                .button(RichText::new("Kill").color(RED))
                .on_hover_text("Ends every process still running from this job");
            if theme::clicked(ui, &b, ("leftover-kill", l.ticket)) {
                shared.kill_leftover(l.ticket);
            }
            let b = ui
                .button("Ignore")
                .on_hover_text("Leaves them running and removes this row");
            if theme::clicked(ui, &b, ("leftover-ignore", l.ticket)) {
                shared.ignore_leftover(l.ticket);
            }
        });
    });
}

/// MB as a GB figure, with a second decimal under 0.1 GB so a small job does not show as nothing.
pub(crate) fn gb(mb: f32) -> String {
    let gb = mb / 1024.0;
    if gb < 0.1 {
        format!("{gb:.2}")
    } else {
        format!("{gb:.1}")
    }
}

/// A server's RAM: "780 MB", "1.2 GB".
pub(crate) fn ram_text(mb: f32) -> String {
    if mb < 1024.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{} GB", gb(mb))
    }
}

/// "wB466 real-db/x failed"; a cache answer has no name.
fn who(d: &Done) -> String {
    if d.outcome == Outcome::Cached {
        return d.outcome.word().into();
    }
    format!("{} {} {}", d.requester, d.label, d.outcome.word())
}

/// Height and colour of a ribbon block. The height differs too, and the line under the ribbon names each state.
fn block(outcome: Outcome) -> (f32, Color32) {
    match outcome {
        Outcome::Failed => (16.0, RED),
        Outcome::Requeued | Outcome::Killed | Outcome::Lost => (12.0, AMBER),
        Outcome::Passed => (7.0, GREEN),
        Outcome::Ended | Outcome::Cached => (4.0, TEXT2),
    }
}

/// CPU load of the last 30 minutes as a line, with one block per ended job from its start to its end and a tick where
/// each running job started. The lists are bounded (`RIBBON_SECS`, one point a second), not by the history.
fn ribbon(ui: &mut Ui, snap: &Snapshot) {
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
        let x = |t: f64| {
            let age = ((snap.now - t) / RIBBON_SECS).clamp(0.0, 1.0) as f32;
            rect.right() - age * rect.width()
        };
        ui.painter().hline(
            rect.x_range(),
            rect.bottom(),
            Stroke::new(1.0, theme::TRACK),
        );
        let step = (snap.points.len() / (rect.width().max(2.0) as usize / 2)).max(1);
        let line: Vec<_> = snap
            .points
            .iter()
            .step_by(step)
            .map(|p| {
                pos2(
                    x(p.t),
                    rect.bottom() - rect.height() * (p.cpu / 100.0).clamp(0.0, 1.0),
                )
            })
            .collect();
        ui.painter().add(Shape::line(line, Stroke::new(1.0, TEXT2)));
        for (i, d) in snap.ribbon.iter().enumerate() {
            let (height, color) = block(d.outcome);
            let (left, right) = (x(d.start), x(d.end));
            let r = Rect::from_min_max(
                pos2(left.min(right - 3.0), rect.bottom() - height),
                pos2(right, rect.bottom()),
            );
            ui.painter().rect_filled(r, 1.0, color);
            ui.interact(r, ui.scope_id().with(("done", i)), Sense::hover())
                .on_hover_text(who(d));
        }
        for r in &snap.running {
            ui.painter().vline(
                x(snap.now - r.elapsed),
                rect.y_range(),
                Stroke::new(1.0, theme::kind_color(kind_str(r.kind))),
            );
        }
        let count = |o: Outcome| snap.ribbon.iter().filter(|d| d.outcome == o).count();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            let cached = count(Outcome::Cached);
            ui.colored_label(
                TEXT2,
                format!("{} finished in 30 min", snap.ribbon.len() - cached),
            );
            // The newest ones that need a look, by name.
            for d in snap
                .ribbon
                .iter()
                .rev()
                .filter(|d| {
                    !matches!(
                        d.outcome,
                        Outcome::Passed | Outcome::Cached | Outcome::Ended
                    )
                })
                .take(3)
            {
                ui.colored_label(block(d.outcome).1, who(d));
            }
            if cached > 0 {
                ui.colored_label(TEXT2, format!("{cached} from cache"));
            }
            let passed = count(Outcome::Passed);
            if passed > 0 {
                ui.colored_label(GREEN, format!("{passed} passed"));
            }
        });
        ui.label(
            RichText::new("Line: CPU load. Blocks: finished jobs. Marks: running jobs started.")
                .small()
                .color(TEXT2),
        );
    });
}
