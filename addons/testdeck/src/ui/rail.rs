//! The machine rail of the Overview: one square per core, the RAM split, the DB lanes strip, and what the cache and the
//! guard did.
use super::overview::ram_text;
use super::{clock, theme, Snapshot};
use crate::history::kind_str;
use crate::lanes::{Lane, Status};
use egui::{vec2, Align, Color32, Layout, RichText, Sense, Stroke, StrokeKind, Ui};
use theme::{AMBER, LANES, OTHER, RED, TEXT, TEXT2};

/// True when "Open page" was clicked.
pub(crate) fn show(ui: &mut Ui, snap: &Snapshot) -> bool {
    cpu(ui, snap);
    ram(ui, snap);
    others(ui, snap);
    let open = lanes(ui, snap);
    since_start(ui, snap);
    open
}

fn card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.0;
        add(ui);
    });
}

fn heading(ui: &mut Ui, title: &str, figure: String, rest: String) {
    ui.horizontal(|ui| {
        theme::title(ui, title);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.colored_label(TEXT2, rest);
            ui.label(theme::mono(figure).color(TEXT));
        });
    });
}

/// A swatch, its words and its number. A missing swatch colour draws the outlined one of the owner's cores.
fn legend(ui: &mut Ui, color: Option<Color32>, words: &str, number: String) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
        match color {
            Some(c) => {
                ui.painter().rect_filled(r, 2.0, c);
            }
            None => {
                ui.painter()
                    .rect_stroke(r, 2.0, Stroke::new(1.0, TEXT2), StrokeKind::Inside);
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(theme::mono(number).color(TEXT));
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(words).color(TEXT2)).truncate());
            });
        });
    });
}

fn mysqld_cores(snap: &Snapshot) -> f32 {
    let lanes = snap.lanes.lanes.iter();
    lanes.filter_map(|l| l.mysqld.as_ref()?.cores).sum()
}

fn mysqld_ram_mb(snap: &Snapshot) -> f32 {
    let lanes = snap.lanes.lanes.iter();
    lanes.filter_map(|l| Some(l.mysqld.as_ref()?.ram_mb)).sum()
}

fn cpu(ui: &mut Ui, snap: &Snapshot) {
    // Who uses cores, in square order: the jobs (grouped by kind, which gives the colour), the lanes, the rest.
    let mut jobs: Vec<_> = snap.running.iter().collect();
    jobs.sort_by_key(|r| kind_str(r.kind));
    let mut users: Vec<(Color32, String, f32)> = jobs
        .iter()
        .map(|r| {
            (
                theme::kind_color(kind_str(r.kind)),
                format!("{} {}", r.requester, r.label),
                r.load.map_or(0.0, |l| l.cpu),
            )
        })
        .collect();
    let of_jobs: f32 = users.iter().map(|u| u.2).sum();
    let of_lanes = mysqld_cores(snap);
    let other = (snap.cpu_busy - of_jobs - of_lanes).max(0.0);
    users.push((LANES, "DB lanes (mysqld)".into(), of_lanes));
    users.push((OTHER, "Other programs".into(), other));
    let used = of_jobs + of_lanes + other;
    card(ui, |ui| {
        heading(
            ui,
            "CPU",
            format!("{:.1}", used.min(snap.cores_usable as f32)),
            format!("of {} cores", snap.cores_usable),
        );
        seats(ui, &users, snap.cores_usable, snap.cores_owner);
        // One line per colour, with every name in it.
        let mut rows: Vec<(Color32, String, f32)> = Vec::new();
        for (color, name, cores) in users {
            match rows.last_mut().filter(|r| r.0 == color) {
                Some(r) => {
                    r.1 = format!("{}, {name}", r.1);
                    r.2 += cores;
                }
                None => rows.push((color, name, cores)),
            }
        }
        for (color, names, cores) in rows {
            legend(ui, Some(color), &names, format!("{cores:.1}"));
        }
        legend(ui, None, "Kept for you", snap.cores_owner.to_string());
    });
}

/// One square per usable core, filled in the order of `users` (rounded on the running total, so the squares add up),
/// then the cores kept for the owner as outlines.
fn seats(ui: &mut Ui, users: &[(Color32, String, f32)], usable: u32, owner: u32) {
    const SIDE: f32 = 16.0;
    const SPACE: f32 = 3.0;
    let mut filled: Vec<(Color32, &str)> = Vec::new();
    let mut total = 0.0;
    for (color, name, cores) in users {
        total += cores;
        let end = (total.round() as usize).min(usable as usize);
        filled.resize(end.max(filled.len()), (*color, name));
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(SPACE, SPACE);
        ui.spacing_mut().interact_size.y = SIDE;
        for i in 0..(usable + owner) as usize {
            let (r, response) = ui.allocate_exact_size(vec2(SIDE, SIDE), Sense::hover());
            if i >= usable as usize {
                ui.painter()
                    .rect_stroke(r, 3.0, Stroke::new(1.0, TEXT2), StrokeKind::Inside);
                response.on_hover_text("Kept for you");
            } else {
                let (color, name) = filled.get(i).copied().unwrap_or((theme::TRACK, "Free"));
                ui.painter().rect_filled(r, 3.0, color);
                response.on_hover_text(name);
            }
        }
    });
}

fn ram(ui: &mut Ui, snap: &Snapshot) {
    let jobs: f32 = snap
        .running
        .iter()
        .filter_map(|r| r.load.map(|l| l.ram_mb))
        .sum::<f32>()
        / 1024.0;
    let lanes = mysqld_ram_mb(snap) / 1024.0;
    let other = (snap.ram_total_gb - snap.ram_free_gb - jobs - lanes).max(0.0);
    card(ui, |ui| {
        heading(
            ui,
            "RAM",
            format!("{:.1}", snap.ram_free_gb),
            format!("GB free of {:.0}", snap.ram_total_gb),
        );
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
        ui.painter().rect_filled(bar, 3.0, theme::TRACK);
        let mut left = bar.left();
        let parts = [(theme::JOBS, jobs), (LANES, lanes), (OTHER, other)];
        for (color, part) in parts {
            let width = bar.width() * (part / snap.ram_total_gb.max(1.0)).clamp(0.0, 1.0);
            let right = (left + width).min(bar.right());
            let mut r = bar;
            (r.min.x, r.max.x) = (left, right);
            ui.painter().rect_filled(r, 0.0, color);
            left = right;
        }
        legend(ui, Some(theme::JOBS), "Test jobs", format!("{jobs:.1}"));
        legend(ui, Some(LANES), "DB lanes", format!("{lanes:.1}"));
        legend(ui, Some(OTHER), "Other programs", format!("{other:.1}"));
        legend(
            ui,
            Some(theme::TRACK),
            "Reserve kept free",
            format!("{:.1}", snap.config.ram_free_min_gb),
        );
    });
}

/// Width of the cores and the GB column; a figure like `12.4` in Consolas fits with room to spare.
const FIGURE: f32 = 42.0;

/// A name on the left, then the cores and GB columns on the right.
fn figures(ui: &mut Ui, name: impl FnOnce(&mut Ui), cores: RichText, gb: RichText) {
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            for text in [gb, cores] {
                let size = vec2(FIGURE, ui.spacing().interact_size.y);
                ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), |ui| {
                    ui.label(text)
                });
            }
            ui.with_layout(Layout::left_to_right(Align::Center), name);
        });
    });
}

/// Who the other programs are: the agents, then the largest programs by name, then the rest (`others.rs`).
fn others(ui: &mut Ui, snap: &Snapshot) {
    if snap.others.is_empty() {
        return;
    }
    card(ui, |ui| {
        let caption = |text: &str| RichText::new(text.to_string()).color(TEXT2);
        figures(
            ui,
            |ui| theme::title(ui, "Other programs"),
            caption("cores"),
            caption("GB"),
        );
        for g in &snap.others {
            figures(
                ui,
                |ui| {
                    ui.add(egui::Label::new(RichText::new(&g.name).color(TEXT2)).truncate());
                },
                theme::mono(format!("{:.1}", g.cores)).color(TEXT),
                theme::mono(format!("{:.1}", g.ram_gb)).color(TEXT),
            );
        }
    });
}

fn lanes(ui: &mut Ui, snap: &Snapshot) -> bool {
    let mut open = false;
    card(ui, |ui| {
        ui.horizontal(|ui| {
            theme::title(ui, "DB lanes");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                open = ui.link("Open page").clicked();
            });
        });
        if snap.lanes.lanes.is_empty() {
            ui.colored_label(TEXT2, snap.lanes.error.as_deref().unwrap_or("Checking..."));
        }
        let peak = snap
            .lanes
            .lanes
            .iter()
            .filter_map(|l| Some(l.mysqld.as_ref()?.ram_mb))
            .fold(1.0, f32::max);
        for pair in snap.lanes.lanes.chunks(2) {
            ui.columns(2, |columns| {
                for (ui, l) in columns.iter_mut().zip(pair) {
                    tile(ui, l, peak);
                }
            });
        }
    });
    open
}

/// The state of a lane in a few words, its colour, and the line under it.
fn lane_words(l: &Lane) -> (String, Color32, String) {
    let holder = l.holder.as_ref();
    match l.status {
        Status::Down => ("Down".into(), TEXT2, "Starts on demand".into()),
        Status::Starting => (
            l.starting_secs.map_or("Starting".into(), |s| {
                format!("Starting {}", clock(s as f64))
            }),
            AMBER,
            match (&l.started_for, l.usual_start_secs) {
                (Some(job), Some(s)) => format!("For {job}, usual {}", clock(s as f64)),
                (Some(job), None) => format!("For {job}"),
                (None, Some(s)) => format!("Usual {}", clock(s as f64)),
                (None, None) => String::new(),
            },
        ),
        Status::Idle => (
            "Up, idle".into(),
            theme::GREEN,
            l.stops_in_secs.map_or(String::new(), |s| {
                format!("Stops in {} min", s.div_ceil(60))
            }),
        ),
        Status::Held => {
            let who = holder
                .and_then(|h| h.requester.clone())
                .unwrap_or_else(|| "Held".into());
            let age = holder
                .and_then(|h| h.age_secs)
                .map_or(String::new(), |a| format!(" {}", clock(a as f64)));
            let ticket = holder
                .and_then(|h| h.ticket)
                .map_or(String::new(), |t| format!("Ticket {t}"));
            (format!("{who}{age}"), AMBER, ticket)
        }
        Status::Failed => (
            "Failed to start".into(),
            RED,
            l.failure.clone().unwrap_or_default(),
        ),
        Status::WrongServer => (
            "Wrong server".into(),
            RED,
            "Another server answers on this port".into(),
        ),
    }
}

fn tile(ui: &mut Ui, l: &Lane, ram_peak: f32) {
    let (state, color, detail) = lane_words(l);
    theme::tile().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.horizontal(|ui| {
            ui.label(theme::strong(l.name));
            ui.add(egui::Label::new(RichText::new(state).color(color)).truncate());
        });
        ui.add(egui::Label::new(RichText::new(&detail).small().color(TEXT2)).truncate())
            .on_hover_text(&detail);
        let server = l.mysqld.as_ref();
        let cores = server.and_then(|m| m.cores);
        mini(
            ui,
            "CPU",
            cores.map(|c| c.min(1.0)),
            cores.map_or("-".into(), |c| format!("{c:.1}")),
        );
        mini(
            ui,
            "RAM",
            server.map(|m| m.ram_mb / ram_peak),
            server.map_or("-".into(), |m| ram_text(m.ram_mb)),
        );
    });
}

/// Label, number and a thin bar under them.
fn mini(ui: &mut Ui, label: &str, frac: Option<f32>, value: String) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).small().color(TEXT2));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(theme::mono(value).color(TEXT));
        });
    });
    theme::bar(ui, frac, LANES, 4.0);
}

fn since_start(ui: &mut Ui, snap: &Snapshot) {
    let c = snap.cache;
    card(ui, |ui| {
        theme::title(ui, "Since Testdeck started");
        let rate = hit_rate(c).map_or(String::new(), |r| format!(", hit rate {r} %"));
        ui.label(format!(
            "{} runs from cache, {} joined a twin{rate}",
            c.hits, c.joined
        ));
        for (minutes, message) in &snap.guard_log {
            let line = format!("{:02}:{:02} {message}", minutes / 60, minutes % 60);
            ui.add(egui::Label::new(RichText::new(line).small().color(TEXT2)).wrap());
        }
        for e in snap.lanes.events.iter().take(3) {
            let line = format!("{} {}", e.time, e.text);
            ui.add(egui::Label::new(RichText::new(line).small().color(TEXT2)).wrap());
        }
    });
}

/// Percent of the cache questions answered without a run; None before the first one.
pub(super) fn hit_rate(c: crate::state::CacheStats) -> Option<u32> {
    let answered = c.hits + c.joined;
    (answered * 100).checked_div(answered + c.misses)
}
