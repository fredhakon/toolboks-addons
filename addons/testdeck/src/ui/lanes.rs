//! Lanes tab: the real-DB test lanes as the broker's poller sees them, who holds each one, its mysqld figures, the
//! recent lane events, and Start and Stop. Both go through the gate's own lane script.
use super::{command_label, fmt_dur, ok_color};
use crate::lanes::{Holder, Lane, Status};
use crate::state::Shared;
use egui::{RichText, Ui};

#[derive(Default)]
pub(crate) struct State {
    /// Why the last click did nothing.
    error: Option<String>,
}

pub(crate) fn show(ui: &mut Ui, st: &mut State, shared: &Shared) {
    let now = shared.now();
    shared.lanes.viewed(now);
    let snap = shared.lanes.snapshot();

    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        ui.weak("Local throwaway servers for the real-DB jest runs, from team-setup.env. Checked every 5 s by reading the MySQL greeting.");
        let mut config = shared.lock().config.clone();
        if ui
            .checkbox(&mut config.lane_prewarm, "Start a lane early when a real-DB job is queued")
            .changed()
        {
            st.error = shared.set_config(config).err().map(|e| e.to_string());
        }
        if snap.waiting > 0 {
            ui.label(format!("Jobs waiting for a lane: {}", snap.waiting));
        }
        if snap.lanes.is_empty() {
            ui.add_space(8.0);
            ui.weak(snap.error.as_deref().unwrap_or("Checking..."));
        }
        for (i, l) in snap.lanes.iter().enumerate() {
            ui.add_space(8.0);
            super::theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                lane(ui, l);
                ui.horizontal(|ui| {
                    let start = ui.add_enabled(l.can_start, egui::Button::new("Start"));
                    if start.clicked() {
                        st.error = shared.lanes.start(i, now).err();
                    }
                    let stop =
                        ui.add_enabled(l.stop_refused.is_none(), egui::Button::new("Stop"));
                    let stop = match l.stop_refused {
                        Some(why) => stop.on_disabled_hover_text(why),
                        None => stop,
                    };
                    if stop.clicked() {
                        st.error = shared.lanes.stop(i).err();
                    }
                    if let Some(log) = &l.log {
                        ui.weak(log.display().to_string());
                    }
                });
            });
        }
        for e in st.error.iter().chain(snap.note.iter()) {
            ui.add_space(8.0);
            ui.colored_label(ui.visuals().error_fg_color, e.as_str());
        }
        if !snap.events.is_empty() {
            ui.add_space(8.0);
            ui.label(RichText::new("Recent lane events").heading());
            for e in &snap.events {
                ui.weak(format!("{}  {}", e.time, e.text));
            }
        }
    });
}

fn lane(ui: &mut Ui, l: &Lane) {
    ui.label(RichText::new(format!("Lane {}", l.name)).heading());
    ui.weak(format!(
        "mysql :{} \u{B7} redis :{}",
        l.mysql_port, l.redis_port
    ));
    let secs = |s: u64| fmt_dur(s as f64);
    let (color, text) = match l.status {
        Status::Down => (ui.visuals().weak_text_color(), "Down".to_string()),
        Status::Starting => (
            ui.visuals().warn_fg_color,
            match l.starting_secs {
                Some(s) => format!("Starting {}", secs(s)),
                None => "Starting".into(),
            },
        ),
        Status::Idle => (ok_color(ui), "Up, idle".into()),
        Status::Held => (ui.visuals().warn_fg_color, "Held".into()),
        Status::Failed => (ui.visuals().error_fg_color, "Failed to start".into()),
        Status::WrongServer => (
            ui.visuals().error_fg_color,
            "Another server answers on this port".into(),
        ),
    };
    ui.colored_label(color, text);
    if let Some(why) = &l.failure {
        ui.colored_label(ui.visuals().error_fg_color, why.as_str());
    }
    if let Some(job) = &l.started_for {
        ui.weak(format!("Started early for {job}"));
    }
    if let Some(s) = l.usual_start_secs {
        ui.weak(format!("Usual start {}", secs(s)));
    }
    if let Some(s) = l.stops_in_secs {
        ui.weak(format!("Stops in {} if no job takes it", secs(s)));
    }
    if let Some(m) = &l.mysqld {
        let cores = m.cores.map_or("-".into(), |c| format!("{c:.1}"));
        ui.label(format!(
            "mysqld: {cores} cores, {:.0} MB, up {}",
            m.ram_mb,
            secs(m.up_secs)
        ));
    }
    if let Some(h) = &l.holder {
        holder(ui, h);
    }
}

fn holder(ui: &mut Ui, h: &Holder) {
    ui.horizontal(|ui| {
        let who = match (h.requester.as_deref(), h.ticket) {
            (Some(r), Some(t)) => format!("{r}, ticket {t}"),
            (None, Some(t)) => format!("ticket {t}"),
            _ if h.pid.is_empty() => "starting".to_string(),
            _ => format!("pid {}", h.pid),
        };
        let age = h
            .age_secs
            .map(|a| format!(", {}", fmt_dur(a as f64)))
            .unwrap_or_default();
        ui.weak(format!("Held by {who}{age}"));
        if !h.cmd.is_empty() {
            command_label(ui, &h.cmd, (ui.available_width() - 20.0).max(120.0));
        }
    });
}
