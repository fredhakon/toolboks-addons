//! DB lanes: the real-DB test lanes as the broker's poller sees them, one card each with who holds it, its mysqld
//! figures and Start or Stop (both through the gate's own lane script), and the recent lines of the lane log.
use super::overview::{gb, ram_text};
use super::{clock, strip_gate_script, theme, Snapshot};
use crate::lanes::{Lane, Status};
use crate::state::Shared;
use egui::{pos2, vec2, Rect, RichText, Sense, Ui};
use theme::{AMBER, GREEN, LANES, RED, TEXT, TEXT2};

#[derive(Default)]
pub(crate) struct State {
    /// Why the last click did nothing.
    error: Option<String>,
}

/// From this width the lane cards sit two beside each other.
const TWO_COLUMNS: f32 = 700.0;
/// Bars of the CPU history; the 30 minutes of samples are averaged into them.
const HISTORY_BARS: usize = 60;

/// Opens the log in notepad; a missing file is reported, as notepad would offer to create it.
fn open_log(log: &std::path::Path) -> Result<(), String> {
    if !log.is_file() {
        return Err(format!("No log file at {}", log.display()));
    }
    std::process::Command::new("notepad.exe")
        .arg(log)
        .spawn()
        .map(drop)
        .map_err(|e| format!("Could not open the log: {e}"))
}

pub(crate) fn show(ui: &mut Ui, st: &mut State, snap: &Snapshot, shared: &Shared) {
    let now = shared.now();
    let lanes = &snap.lanes;
    let width = ui.available_width() - 14.0;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 10.0;
            header(ui, st, snap, shared);
            if lanes.lanes.is_empty() {
                ui.colored_label(TEXT2, lanes.error.as_deref().unwrap_or("Checking..."));
            }
            let per_row = if width >= TWO_COLUMNS { 2 } else { 1 };
            let ram_peak = lanes
                .lanes
                .iter()
                .filter_map(|l| Some(l.mysqld.as_ref()?.ram_mb))
                .fold(1.0, f32::max);
            for (row, cards) in lanes.lanes.chunks(per_row).enumerate() {
                ui.columns(per_row, |columns| {
                    for (i, (ui, l)) in columns.iter_mut().zip(cards).enumerate() {
                        theme::card().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            card(ui, l, snap, ram_peak);
                            buttons(ui, st, l, row * per_row + i, now, shared);
                        });
                    }
                });
            }
            for e in st.error.iter().chain(lanes.note.iter()) {
                ui.colored_label(RED, e.as_str());
            }
            events(ui, snap);
        });
}

fn header(ui: &mut Ui, st: &mut State, snap: &Snapshot, shared: &Shared) {
    let l = &snap.lanes;
    let count = |s: &[Status]| l.lanes.iter().filter(|l| s.contains(&l.status)).count();
    let servers = || l.lanes.iter().filter_map(|l| l.mysqld.as_ref());
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        ui.heading("DB lanes");
        if !l.lanes.is_empty() {
            let waiting = if l.waiting == 1 {
                "1 job waiting for a lane".to_string()
            } else {
                format!("{} jobs waiting for a lane", l.waiting)
            };
            ui.colored_label(
                TEXT2,
                format!(
                    "{} up \u{B7} {} starting \u{B7} {waiting} \u{B7} mysqld total {:.1} cores, {} GB",
                    count(&[Status::Idle, Status::Held]),
                    count(&[Status::Starting]),
                    servers().filter_map(|m| m.cores).sum::<f32>(),
                    gb(servers().map(|m| m.ram_mb).sum()),
                ),
            );
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        let mut config = snap.config.clone();
        if ui
            .checkbox(
                &mut config.lane_prewarm,
                "Start a lane early when a real-DB job is queued",
            )
            .changed()
        {
            st.error = shared.set_config(config).err().map(|e| e.to_string());
        }
        if !l.lanes.is_empty() {
            let idle = match l.idle_min {
                0 => "Idle lanes are not stopped".to_string(),
                m => format!("Idle lanes stop after {m} min"),
            };
            ui.colored_label(TEXT2, idle);
            ui.colored_label(TEXT2, "Lanes read from team-setup.env");
        }
    });
}

fn status_words(l: &Lane) -> (String, egui::Color32) {
    match l.status {
        Status::Down => ("Down".into(), TEXT2),
        Status::Starting => (
            l.starting_secs.map_or("Starting".into(), |s| {
                format!("Starting {}", clock(s as f64))
            }),
            AMBER,
        ),
        Status::Idle => ("Up, idle".into(), GREEN),
        Status::Held => ("Held".into(), AMBER),
        Status::Failed => ("Failed to start".into(), RED),
        Status::WrongServer => ("Another server answers on this port".into(), RED),
    }
}

/// The facts under a lane's name, as label and value.
fn facts(l: &Lane, snap: &Snapshot) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if let Some(h) = &l.holder {
        let who = match (h.requester.as_deref(), h.ticket) {
            (Some(r), Some(t)) => format!("{r}, ticket {t}"),
            (None, Some(t)) => format!("ticket {t}"),
            _ if h.pid.is_empty() => "A run that is starting".to_string(),
            _ => format!("pid {}", h.pid),
        };
        let age = h
            .age_secs
            .map_or(String::new(), |a| format!(", for {}", clock(a as f64)));
        rows.push(("Held by", format!("{who}{age}")));
        // The job's own name when the broker knows the ticket, else the command the lock holder recorded.
        let job = snap
            .running
            .iter()
            .find(|r| Some(r.ticket) == h.ticket)
            .map(|r| r.label.clone())
            .or_else(|| (!h.cmd.is_empty()).then(|| strip_gate_script(&h.cmd).to_string()));
        if let Some(job) = job {
            rows.push(("Job", job));
        }
    } else if l.status == Status::Idle {
        let since = l.used_unix.map_or(String::new(), |u| {
            let ago = (snap.now_unix - u as f64).max(0.0);
            format!(", last used {} ago", clock(ago))
        });
        rows.push(("Held by", format!("Nobody{since}")));
    }
    if let Some(s) = l.stops_in_secs {
        rows.push((
            "Stops",
            format!("In {} min if no job takes it", s.div_ceil(60)),
        ));
    }
    if let Some(job) = &l.started_for {
        rows.push(("Started for", job.clone()));
    }
    if l.status != Status::Idle && l.status != Status::Held {
        if let Some(s) = l.usual_start_secs {
            rows.push((
                "Usual start",
                format!("{} (last 5 starts)", clock(s as f64)),
            ));
        }
    }
    if let Some(m) = &l.mysqld {
        rows.push(("Up for", clock(m.up_secs as f64)));
    }
    rows
}

fn card(ui: &mut Ui, l: &Lane, snap: &Snapshot, ram_peak: f32) {
    let (state, color) = status_words(l);
    ui.horizontal_wrapped(|ui| {
        theme::title(ui, &format!("Lane {}", l.name));
        ui.colored_label(color, state);
        ui.label(
            theme::mono(format!(
                "mysql :{} \u{B7} redis :{}",
                l.mysql_port, l.redis_port
            ))
            .color(TEXT2),
        );
    });
    if let Some(why) = &l.failure {
        ui.colored_label(RED, why.as_str());
    }
    egui::Grid::new(("lane", l.name))
        .num_columns(2)
        .spacing([14.0, 4.0])
        .show(ui, |ui| {
            for (label, value) in facts(l, snap) {
                ui.colored_label(TEXT2, label);
                ui.add(egui::Label::new(RichText::new(&value).color(TEXT)).truncate())
                    .on_hover_text(&value);
                ui.end_row();
            }
        });
    let server = l.mysqld.as_ref();
    let cores = server.and_then(|m| m.cores);
    meter(
        ui,
        "CPU",
        cores.map(|c| c.min(1.0)),
        cores.map_or("-".into(), |c| format!("{c:.1} cores")),
    );
    meter(
        ui,
        "RAM",
        server.map(|m| m.ram_mb / ram_peak),
        server.map_or("-".into(), |m| ram_text(m.ram_mb)),
    );
    ui.colored_label(TEXT2, "mysqld CPU, last 30 min");
    history(ui, &l.cpu_history);
}

fn meter(ui: &mut Ui, label: &str, frac: Option<f32>, value: String) {
    ui.horizontal(|ui| {
        ui.colored_label(TEXT2, label);
        ui.label(theme::mono(value).color(TEXT));
    });
    theme::bar(ui, frac, LANES, 6.0);
}

/// Bars scaled to the largest sample, at least one core.
fn history(ui: &mut Ui, samples: &[f32]) {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
    ui.painter().rect_filled(rect, 3.0, theme::TRACK);
    if samples.is_empty() {
        return;
    }
    let peak = samples.iter().copied().fold(1.0, f32::max);
    let per_bar = samples.len().div_ceil(HISTORY_BARS);
    let step = rect.width() / HISTORY_BARS as f32;
    for (i, chunk) in samples.chunks(per_bar).enumerate() {
        let mean = chunk.iter().sum::<f32>() / chunk.len() as f32;
        let left = rect.left() + i as f32 * step;
        let bar = Rect::from_min_max(
            pos2(left, rect.bottom() - rect.height() * (mean / peak)),
            pos2(left + (step - 1.0).max(1.0), rect.bottom()),
        );
        ui.painter().rect_filled(bar, 0.0, LANES);
    }
    response.on_hover_text(format!("Highest sample: {peak:.1} cores or less"));
}

fn buttons(ui: &mut Ui, st: &mut State, l: &Lane, i: usize, now: f64, shared: &Shared) {
    ui.horizontal_wrapped(|ui| {
        if matches!(l.status, Status::Idle | Status::Held) {
            let stop = ui.add_enabled(l.stop_refused.is_none(), egui::Button::new("Stop"));
            let stop = match l.stop_refused {
                Some(why) => stop.on_disabled_hover_text(why),
                None => stop,
            };
            if theme::clicked(ui, &stop, ("lane-stop", i)) {
                st.error = None;
                shared.lanes.stop(i);
            }
            // Said in words too: a disabled button alone does not tell why.
            if let Some(why) = l.stop_refused {
                ui.label(RichText::new(why).small().color(TEXT2));
            }
        } else {
            let start = ui.add_enabled(l.can_start, egui::Button::new("Start"));
            if theme::clicked(ui, &start, ("lane-start", i)) {
                st.error = shared.lanes.start(i, now).err();
            }
        }
        if let Some(log) = &l.log {
            let open = ui
                .button("Open log")
                .on_hover_text(log.display().to_string());
            if theme::clicked(ui, &open, ("lane-log", i)) {
                st.error = open_log(log).err();
            }
        }
    });
}

fn events(ui: &mut Ui, snap: &Snapshot) {
    if snap.lanes.events.is_empty() {
        return;
    }
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            theme::title(ui, "Recent lane events");
            ui.colored_label(TEXT2, "from .rdb-lanes.log");
        });
        egui::Grid::new("lane-events")
            .num_columns(3)
            .spacing([14.0, 4.0])
            .show(ui, |ui| {
                for h in ["Time", "Lane", "Event"] {
                    ui.colored_label(TEXT2, h);
                }
                ui.end_row();
                for e in &snap.lanes.events {
                    ui.label(theme::mono(&e.time));
                    ui.label(e.lane.map_or("-".to_string(), String::from));
                    ui.add(egui::Label::new(&e.text).truncate())
                        .on_hover_text(&e.text);
                    ui.end_row();
                }
            });
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_missing_log_is_reported_and_nothing_is_started() {
        let gone = std::env::temp_dir().join("testdeck-no-such-lane.log");
        let said = super::open_log(&gone).unwrap_err();
        assert!(said.starts_with("No log file at"), "{said}");
    }
}
