//! The AI setup section of Settings: whether the scripts agents run are there and current, and the instruction text
//! for CLAUDE.md. The scripts belong to claude-team-setup; nothing here writes them.
use super::theme;
use crate::integration::{self, Dirs, Script, Status};
use egui::{Align, Layout, RichText};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

/// One source for the page and the docs.
const SNIPPET: &str = include_str!("../../docs/AGENTS-SNIPPET.md");

#[derive(Default)]
pub(crate) struct State {
    /// Where to look; None is this user's `.claude`. Tests give a scratch folder.
    pub(super) dirs: Option<Dirs>,
    scripts: Option<Vec<Script>>,
    pending: Option<Receiver<Vec<Script>>>,
    error: Option<String>,
}

impl State {
    fn dirs(&self) -> Dirs {
        self.dirs.clone().unwrap_or_else(Dirs::from_env)
    }

    /// Reads the scripts off the UI thread.
    fn refresh(&mut self) {
        let dirs = self.dirs();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(integration::check(&dirs));
        });
        self.pending = Some(rx);
    }

    #[cfg(test)]
    pub(super) fn ready(&self) -> bool {
        self.scripts.is_some()
    }
}

pub(crate) fn show(ui: &mut egui::Ui, st: &mut State, script_seen: Option<u32>) {
    if st.scripts.is_none() && st.pending.is_none() {
        st.refresh();
    }
    if let Some(rx) = &st.pending {
        match rx.try_recv() {
            Ok(s) => {
                st.scripts = Some(s);
                st.pending = None;
            }
            Err(_) => ui.ctx().request_repaint_after(Duration::from_secs(1)),
        }
    }
    super::cleanup::section(ui, theme::card(), |ui| {
        super::cleanup::heading(ui, "AI setup", |ui| {
            if ui
                .add_enabled(st.pending.is_none(), egui::Button::new("Check again"))
                .clicked()
            {
                st.refresh();
                ui.ctx().request_repaint();
            }
        });
        super::cleanup::muted(
            ui,
            "The scripts agents run come from the claude-team-setup repository. Testdeck only checks that they are \
             there and talk to this broker.",
        );
        for s in st.scripts.iter().flatten() {
            let (word, color, why) = match s.status {
                Status::Present => ("Present", theme::GREEN, None),
                Status::Missing => ("Missing", theme::RED, Some("Not found.")),
                Status::Older(why) => ("Older than the broker", theme::AMBER, Some(why)),
                Status::Unregistered => (
                    "Not registered",
                    theme::AMBER,
                    Some("settings.json does not run it before Bash commands."),
                ),
            };
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(theme::mono(&s.name));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(word).color(color));
                });
            });
            if let Some(why) = why {
                let text = format!("{why} Update claude-team-setup and run its install.sh.");
                ui.add(egui::Label::new(RichText::new(text).small().color(theme::TEXT2)).wrap());
            }
        }
        if st.scripts.is_none() {
            super::cleanup::muted(ui, "Checking.");
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Last request from a script");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let seen = script_seen.map_or_else(|| "-".into(), super::hhmm);
                ui.label(theme::mono(seen));
            });
        });
        ui.horizontal_wrapped(|ui| {
            if ui.button("Copy CLAUDE.md lines").clicked() {
                ui.ctx().copy_text(SNIPPET.into());
            }
            let gate = st.dirs().gate;
            if ui
                .link("Gate folder")
                .on_hover_text(gate.display().to_string())
                .clicked()
            {
                st.error = open_folder(&gate).err();
            }
        });
        if let Some(e) = &st.error {
            ui.label(RichText::new(e).color(theme::RED));
        }
    });
}

fn open_folder(dir: &std::path::Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("No folder at {}", dir.display()));
    }
    std::process::Command::new("explorer.exe")
        .arg(dir)
        .spawn()
        .map(drop)
        .map_err(|e| format!("Could not open the folder: {e}"))
}
