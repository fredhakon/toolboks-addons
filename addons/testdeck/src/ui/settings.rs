//! Settings: cards that change the config at once and save it to config.toml, with AI setup beside them.
use super::{ai, theme, Snapshot};
use crate::config::{Config, LOAD_LEVELS};
use crate::state::Shared;
use egui::{Align, DragValue, Id, Layout, RichText, Ui};

/// The narrowest a card column gets, and the AI setup column beside them from `BESIDE` up.
const CARD: f32 = 300.0;
const ASIDE: f32 = 320.0;
const BESIDE: f32 = 940.0;
const GAP: f32 = 14.0;
const CARDS: usize = 8;
/// The width a switch, a number and a list need at the right edge of a setting.
const SWITCH: f32 = 52.0;
const NUMBER: f32 = 90.0;
const LIST: f32 = 120.0;

#[derive(Default)]
pub(crate) struct State {
    /// An edit still being dragged: applied when the pointer is let go.
    pending: Option<Config>,
    /// The two night window texts as typed; only a valid time reaches the config.
    night: [String; 2],
    /// Why the last change was not saved.
    error: Option<String>,
    lists: super::lists::State,
    pub(super) ai: ai::State,
}

pub(crate) fn show(ui: &mut Ui, st: &mut State, snap: &Snapshot, shared: &Shared) {
    super::page_header(
        ui,
        "Settings",
        "Changes apply at once and are saved to config.toml.",
    );
    if let Some(e) = &st.error {
        ui.label(RichText::new(e).color(theme::RED));
    }
    let mut d = st.pending.take().unwrap_or_else(|| snap.config.clone());
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let width = ui.available_width();
            if width < BESIDE {
                cards(ui, st, &mut d, snap, shared);
                ui.add_space(GAP);
                ai::show(ui, &mut st.ai, snap.script_seen);
                return;
            }
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                let main = width - ASIDE - GAP;
                super::overview::column(ui, main, |ui| cards(ui, st, &mut d, snap, shared));
                super::overview::column(ui, ASIDE, |ui| ai::show(ui, &mut st.ai, snap.script_seen));
            });
        });
    if d != snap.config {
        if ui.input(|i| i.pointer.any_down()) {
            st.pending = Some(d);
        } else {
            save(st, shared, d);
            ui.ctx().request_repaint();
        }
    }
}

fn save(st: &mut State, shared: &Shared, d: Config) {
    st.error = shared
        .set_config(d)
        .err()
        .map(|e| format!("Applied, but saving config.toml failed: {e:#}"));
}

/// Saves what the page still holds when it stops being drawn: a dragged value, or a text box that kept the focus.
pub(crate) fn leave(st: &mut State, shared: &Shared) {
    let pending = st.pending.take();
    if pending.is_none() && !st.lists.unsaved() {
        return;
    }
    let mut d = pending.unwrap_or_else(|| shared.lock().config.clone());
    st.lists.commit(&mut d.flaky_suites);
    save(st, shared, d);
}

/// The cards in as many columns as fit, filled row by row.
fn cards(ui: &mut Ui, st: &mut State, d: &mut Config, snap: &Snapshot, shared: &Shared) {
    let fit = ((ui.available_width() + GAP) / (CARD + GAP)) as usize;
    let count = fit.clamp(1, 3);
    ui.spacing_mut().item_spacing.x = GAP;
    ui.columns(count, |columns| {
        for i in 0..CARDS {
            let ui = &mut columns[i % count];
            super::cleanup::section(ui, theme::card(), |ui| match i {
                0 => load(ui, d, snap),
                1 => pc_use(ui, d),
                2 => gates(ui, d, &mut st.night),
                3 => guards(ui, d),
                4 => cache(ui, d, snap),
                5 => disk(ui, d),
                6 => broker(ui, d),
                _ => {
                    theme::title(ui, "Suite lists");
                    super::lists::flaky(ui, &mut st.lists, &mut d.flaky_suites);
                    ui.add_space(10.0);
                    super::lists::known_red(ui, &mut st.lists, shared);
                }
            });
            ui.add_space(GAP - ui.spacing().item_spacing.y);
        }
    });
}

/// One setting: its name (wrapped to leave `room` for the control), the control at the right edge, labelled by the
/// name, and the help line.
fn set(ui: &mut Ui, name: &str, help: &str, room: f32, control: impl FnOnce(&mut Ui, Id)) {
    ui.separator();
    ui.horizontal(|ui| {
        let width = (ui.available_width() - room).max(60.0);
        let top = Layout::top_down(Align::Min);
        let id = ui
            .allocate_ui_with_layout(egui::vec2(width, 18.0), top, |ui| {
                ui.set_width(width);
                ui.add(egui::Label::new(name).wrap()).id
            })
            .inner;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| control(ui, id));
    });
    ui.add(egui::Label::new(RichText::new(help).small().color(theme::TEXT2)).wrap());
}

fn check(ui: &mut Ui, name: &str, help: &str, v: &mut bool) {
    set(ui, name, help, SWITCH, |ui, id| {
        ui.add(egui::Checkbox::without_text(v)).labelled_by(id);
    });
}

/// A number: dragged or typed; a typed one counts when the entry is finished.
fn number<T: egui::emath::Numeric>(
    ui: &mut Ui,
    name: &str,
    help: &str,
    v: &mut T,
    range: std::ops::RangeInclusive<T>,
    suffix: &str,
) {
    set(ui, name, help, NUMBER, |ui, id| {
        let mut drag = DragValue::new(v)
            .range(range)
            .suffix(suffix)
            .clamp_existing_to_range(false)
            .update_while_editing(false);
        if !T::INTEGRAL {
            drag = drag.max_decimals(1);
        }
        ui.add(drag).labelled_by(id);
    });
}

fn load(ui: &mut Ui, d: &mut Config, snap: &Snapshot) {
    theme::title(ui, "Test load");
    let threads = crate::config::threads();
    let help = format!(
        "Sets the four limits below for this PC ({threads} threads, {:.0} GB).",
        snap.ram_total_gb
    );
    set(ui, "Preset", &help, LIST, |ui, id| {
        let name = |l: Option<u8>| l.map_or("Custom", |l| LOAD_LEVELS[usize::from(l.min(3))]);
        let before = d.matching_load(threads);
        let mut level = before;
        egui::ComboBox::from_id_salt("load-preset")
            .selected_text(name(level))
            .show_ui(ui, |ui| {
                for l in 0..LOAD_LEVELS.len() as u8 {
                    ui.selectable_value(&mut level, Some(l), name(Some(l)));
                }
                ui.selectable_value(&mut level, None, "Custom");
            })
            .response
            .labelled_by(id);
        if let Some(l) = level.filter(|_| level != before) {
            d.set_load(l, threads);
        }
    });
    let rest = threads.saturating_sub(d.cores_reserved);
    let help = format!("Tests may use the other {rest}.");
    number(
        ui,
        "Cores kept for you",
        &help,
        &mut d.cores_reserved,
        0..=64,
        "",
    );
    number(
        ui,
        "Start new jobs below CPU",
        "10 s average of the whole PC.",
        &mut d.cpu_threshold,
        5.0..=100.0,
        " %",
    );
    number(
        ui,
        "RAM reserve",
        "New jobs wait while free RAM is below this plus what they need.",
        &mut d.ram_free_min_gb,
        0.0..=128.0,
        " GB",
    );
    number(
        ui,
        "Workers per jest run, at most",
        "A script that sends no cap of its own gets at most this.",
        &mut d.max_workers_per_job,
        1..=32,
        "",
    );
}

fn pc_use(ui: &mut Ui, d: &mut Config) {
    theme::title(ui, "Using the PC");
    check(
        ui,
        "Detect PC use",
        "Keyboard or mouse input switches user mode on.",
        &mut d.auto_user_mode,
    );
    number(
        ui,
        "Input counts for",
        "After the last input.",
        &mut d.idle_minutes,
        1..=240,
        " min",
    );
    let help = format!(
        "Cores, instead of {}. Running jobs keep their workers.",
        d.cores_reserved
    );
    number(
        ui,
        "In user mode keep free",
        &help,
        &mut d.cores_reserved_user,
        0..=64,
        "",
    );
}

fn gates(ui: &mut Ui, d: &mut Config, night: &mut [String; 2]) {
    theme::title(ui, "Gates");
    check(
        ui,
        "Gate waits for the whole PC",
        "A gate starts only when nothing else runs.",
        &mut d.gate_exclusive,
    );
    check(
        ui,
        "Gate goes first",
        "Gate jobs jump the queue.",
        &mut d.gate_first,
    );
    check(
        ui,
        "Ask before a gate in user mode",
        "Allow or Later; Later waits 30 minutes.",
        &mut d.gate_ask_in_user_mode,
    );
    let ok = night.iter().all(|t| t.is_empty() || valid_time(t));
    let help = if ok {
        "Local time; the window may cross midnight."
    } else {
        "Not a time. Use HH:MM, for example 22:00."
    };
    set(
        ui,
        "Gates only at night",
        help,
        SWITCH + 2.0 * NUMBER,
        |ui, id| {
            // Right to left: until, "to", from, the switch.
            time(ui, "Night to", &mut night[1], &mut d.night_end);
            ui.label(RichText::new("to").color(theme::TEXT2));
            time(ui, "Night from", &mut night[0], &mut d.night_start);
            ui.add(egui::Checkbox::without_text(&mut d.night_window_enabled))
                .labelled_by(id);
        },
    );
}

/// A time field: `typed` follows the config while it has no focus, and reaches it once it is a time.
fn time(ui: &mut Ui, name: &str, typed: &mut String, saved: &mut String) {
    let id = Id::NULL.with(name);
    if !ui.memory(|m| m.has_focus(id)) {
        typed.clone_from(saved);
    }
    let valid = valid_time(typed);
    let mut edit = egui::TextEdit::singleline(typed)
        .id(id)
        .char_limit(5)
        .desired_width(48.0)
        .hint_text("HH:MM");
    if !valid {
        edit = edit.text_color(theme::RED);
    }
    if ui.add(edit).on_hover_text(name).changed() && valid_time(typed) {
        saved.clone_from(typed);
    }
}

fn guards(ui: &mut Ui, d: &mut Config) {
    theme::title(ui, "Guards");
    number(
        ui,
        "Stop the newest job below",
        "Free RAM. The job is put back at the head of the queue.",
        &mut d.ram_kill_free_gb,
        0.0..=128.0,
        " GB",
    );
    number(
        ui,
        "Mark stalled after",
        "With almost no CPU use and no new log output.",
        &mut d.stall_minutes,
        1..=240,
        " min",
    );
    number(
        ui,
        "Release a silent job after",
        "No heartbeat from its script. Its processes still count as load.",
        &mut d.heartbeat_timeout_secs,
        5..=600,
        " s",
    );
    check(
        ui,
        "End leftovers automatically",
        "30 s after their job ends. Off: they show on Cleanup.",
        &mut d.kill_leftovers,
    );
}

fn cache(ui: &mut Ui, d: &mut Config, snap: &Snapshot) {
    theme::title(ui, "Cache");
    let c = snap.cache;
    let rate = super::rail::hit_rate(c).map_or(String::new(), |r| format!(" Hit rate {r} %."));
    let help = format!(
        "Since Testdeck started: {} answered, {} joined a twin.{rate}",
        c.hits, c.joined
    );
    check(
        ui,
        "Reuse results of identical runs",
        &help,
        &mut d.cache_enabled,
    );
    number(
        ui,
        "Keep a result for",
        "Older results are dropped.",
        &mut d.cache_ttl_hours,
        1..=720,
        " h",
    );
}

fn disk(ui: &mut Ui, d: &mut Config) {
    theme::title(ui, "Disk");
    number(
        ui,
        "Warn when jest folders pass",
        "Shown on Cleanup.",
        &mut d.disk_limit_gb,
        1.0..=2000.0,
        " GB",
    );
    check(
        ui,
        "Remove jt-* folders older than 1 day",
        "Every 30 minutes.",
        &mut d.disk_auto_clean_jt,
    );
    set(
        ui,
        "Keep jest caches under",
        "Oldest unused folder first.",
        SWITCH + NUMBER,
        |ui, id| {
            let size = DragValue::new(&mut d.disk_cache_cap_gb)
                .range(1.0..=2000.0)
                .suffix(" GB")
                .max_decimals(0)
                .clamp_existing_to_range(false)
                .update_while_editing(false);
            ui.add(size).labelled_by(id);
            ui.add(egui::Checkbox::without_text(&mut d.disk_cache_cap_enabled))
                .labelled_by(id);
        },
    );
}

fn broker(ui: &mut Ui, d: &mut Config) {
    theme::title(ui, "Broker");
    number(
        ui,
        "Port",
        "On 127.0.0.1 only. Agents must use the new port after a change.",
        &mut d.port,
        1024..=65535,
        "",
    );
}

/// "HH:MM", 00:00 to 23:59.
fn valid_time(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && [0, 1, 3, 4].iter().all(|&i| b[i].is_ascii_digit())
        && t[..2].parse::<u8>().is_ok_and(|h| h < 24)
        && t[3..].parse::<u8>().is_ok_and(|m| m < 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_applies_at_once_but_not_while_it_is_dragged() {
        let dir = std::env::temp_dir().join(format!("testdeck-settings-{}", std::process::id()));
        let _scratch_dir = crate::mirror::Scratch(dir.clone());
        let path = dir.join("config.toml");
        let base = Config {
            mirror_dir: dir.join("mirror").to_string_lossy().into_owned(),
            // Out of the field's range, as a hand edit can be: showing the page must not change it.
            disk_limit_gb: 5000.0,
            ..Config::default()
        };
        let shared =
            crate::state::AppState::new(base, Some(path.clone()), crate::state::Deps::fake());
        let hub = super::super::Hub {
            shared: shared.clone(),
            history: std::sync::Arc::new(
                crate::history::History::open(std::path::Path::new(":memory:")).unwrap(),
            ),
        };
        let mut st = State::default();
        st.ai.dirs = Some(crate::scripts::Dirs {
            gate: dir.join("gate"),
            claude: dir.clone(),
        });
        let mut draft = hub.snapshot().config;
        draft.stall_minutes = 33;
        st.pending = Some(draft);
        let ctx = egui::Context::default();
        let frame = |st: &mut State, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| show(ui, st, &hub.snapshot(), &shared))
                .textures_delta
                .clear();
        };
        let button = |pressed| egui::Event::PointerButton {
            pos: egui::pos2(1.0, 1.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(&mut st, vec![button(true)]);
        assert_eq!(shared.lock().config.stall_minutes, 10, "still held");
        frame(&mut st, vec![button(false)]);
        assert_eq!(shared.lock().config.stall_minutes, 33);
        assert_eq!(Config::load(&path).unwrap().stall_minutes, 33, "saved");
        frame(&mut st, Vec::new());
        assert_eq!(shared.lock().config.disk_limit_gb, 5000.0);
        // A value still held when the page stops being drawn is saved too.
        let mut held = hub.snapshot().config;
        held.stall_minutes = 44;
        st.pending = Some(held);
        leave(&mut st, &shared);
        assert_eq!(Config::load(&path).unwrap().stall_minutes, 44);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
