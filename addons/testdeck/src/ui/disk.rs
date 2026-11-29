//! The Jest folders section of Cleanup: the folders jest and `jt.sh` leave behind (see `folders.rs`), their sizes
//! against the limit, and a Clean up button that asks Confirm / Cancel first. Measuring, grouping and deleting run off
//! the UI thread; a frame draws the finished summary.
use super::cleanup::{cells, heading, long, muted, section, table_head};
use super::{theme, Snapshot};
use crate::folders::{self, Folder, Kind, GB};
use crate::history::History;
use crate::state::Shared;
use egui::RichText;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RESCAN: Duration = Duration::from_secs(120);
/// Most jest caches listed one by one; the rest share a row.
const LISTED: usize = 40;
const COLUMNS: [f32; 5] = [0.0, -70.0, -80.0, 90.0, 0.0];

/// One table row: a jest cache, or a group of folders.
struct Line {
    name: String,
    count: usize,
    size: u64,
    partial: bool,
    newest: u64,
    belongs: String,
}

#[derive(Default)]
struct View {
    lines: Vec<Line>,
    /// Bytes in jest caches and in `jt-*` run folders.
    caches: u64,
    runs: u64,
    partial: bool,
    /// What Clean up removes.
    todo: Vec<Folder>,
}

#[derive(Default)]
struct Inner {
    view: Arc<View>,
    scanned_at: Option<Instant>,
    busy: bool,
    note: String,
}

#[derive(Default)]
pub(crate) struct State {
    inner: Arc<Mutex<Inner>>,
    /// The temp folder to look in; None is this PC's. Tests give a scratch folder.
    pub(super) temp: Option<PathBuf>,
    /// The folders the Confirm / Cancel list asks about.
    confirm: Option<Vec<Folder>>,
}

impl State {
    #[cfg(test)]
    pub(super) fn ready(&self) -> bool {
        let i = lock(&self.inner);
        !i.busy && i.scanned_at.is_some()
    }
}

pub(crate) fn fmt_bytes(b: u64) -> String {
    let (gb, mb) = (b as f64 / GB as f64, b as f64 / (1u64 << 20) as f64);
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else if mb >= 1.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{} KB", b.div_ceil(1024))
    }
}

/// "Now", "12 min ago", "3 h ago", "6 days ago".
fn ago(newest: u64, now: u64) -> String {
    let s = now.saturating_sub(newest);
    match s {
        _ if newest == 0 => "-".into(),
        0..=299 => "Now".into(),
        300..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        86_400..=172_799 => "1 day ago".into(),
        _ => format!("{} days ago", s / 86_400),
    }
}

fn shown_path(path: &Path, temp: &Path) -> String {
    match path.strip_prefix(temp) {
        Ok(rest) => format!("%TEMP%\\{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Groups the measured folders into the rows and totals the section shows.
fn view(found: &[Folder], ctx: &folders::Ctx) -> View {
    let mut v = View::default();
    // Run folders by why they are here: young, ready for a cleanup, or old and still kept.
    let group = |name: &str, belongs: &str| Line {
        name: format!("%TEMP%\\jt-* ({name})"),
        count: 0,
        size: 0,
        partial: false,
        newest: 0,
        belongs: belongs.into(),
    };
    let mut groups = [
        group("newer than 1 day", "Kept: other scripts read result.json"),
        group("older than 1 day", "Removed by Clean up"),
        group("kept", "In use, a link or not measured yet"),
    ];
    // `found` is not in size order (run folders are measured first).
    let mut caches: Vec<&Folder> = Vec::new();
    for f in found {
        v.partial |= f.partial;
        let auto = folders::auto_safe(f, ctx);
        if auto {
            v.todo.push(f.clone());
        }
        if f.kind == Kind::Cache {
            v.caches += f.size;
            caches.push(f);
            continue;
        }
        v.runs += f.size;
        let young = ctx.now_unix.saturating_sub(f.newest_unix) < folders::JT_MIN_AGE_SECS;
        let g = &mut groups[if auto {
            1
        } else if young {
            0
        } else {
            2
        }];
        g.count += 1;
        g.size += f.size;
        g.partial |= f.partial;
        g.newest = g.newest.max(f.newest_unix);
    }
    caches.sort_by_key(|f| std::cmp::Reverse(f.size));
    for f in caches.iter().take(LISTED) {
        let gone = f.cwd.as_ref().is_some_and(|c| !c.exists());
        let belongs = if folders::guard(f, ctx).is_err() {
            format!("{} \u{B7} in use", f.owner)
        } else if gone {
            format!("{} \u{B7} worktree removed", f.owner)
        } else {
            f.owner.clone()
        };
        v.lines.push(Line {
            name: shown_path(&f.path, &ctx.temp),
            count: 1,
            size: f.size,
            partial: f.partial,
            newest: f.newest_unix,
            belongs,
        });
    }
    let rest = &caches[caches.len().min(LISTED)..];
    if !rest.is_empty() {
        v.lines.push(Line {
            name: "Smaller jest caches".into(),
            count: rest.len(),
            size: rest.iter().map(|f| f.size).sum(),
            partial: rest.iter().any(|f| f.partial),
            newest: rest.iter().map(|f| f.newest_unix).max().unwrap_or(0),
            belongs: String::new(),
        });
    }
    v.lines.extend(groups.into_iter().filter(|g| g.count > 0));
    v
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

/// Deletes `todo` (when given), then measures everything again, on a background thread. Ignored while one runs.
fn spawn(st: &State, shared: &Shared, history: &Arc<History>, todo: Option<Vec<Folder>>) {
    {
        let mut i = lock(&st.inner);
        if i.busy {
            return;
        }
        i.busy = true;
    }
    let (inner, shared, history) = (Arc::clone(&st.inner), shared.clone(), Arc::clone(history));
    let temp = st.temp.clone().unwrap_or_else(std::env::temp_dir);
    std::thread::spawn(move || {
        let jobs = history.job_paths();
        let note = todo.map(|todo| {
            let out = folders::with_ctx(&shared, &temp, &jobs, |_, ctx| {
                folders::clean(&todo.iter().collect::<Vec<_>>(), ctx)
            });
            let kept = out.failed.first().map_or(String::new(), |(_, why)| {
                format!("; {} kept or failed ({why})", out.failed.len())
            });
            format!(
                "Freed {} from {} folder(s){kept}.",
                fmt_bytes(out.freed),
                out.removed.len()
            )
        });
        let found = folders::scan(&shared, &temp, &jobs);
        let view = folders::with_ctx(&shared, &temp, &jobs, |_, ctx| view(&found, ctx));
        let mut i = lock(&inner);
        (i.view, i.scanned_at, i.busy) = (Arc::new(view), Some(Instant::now()), false);
        if let Some(n) = note {
            i.note = n;
        }
    });
}

/// Draws the section. True when the owner asked for Settings.
pub(crate) fn show(
    ui: &mut egui::Ui,
    st: &mut State,
    snap: &Snapshot,
    shared: &Shared,
    history: &Arc<History>,
) -> bool {
    let due = {
        let i = lock(&st.inner);
        !i.busy && i.scanned_at.is_none_or(|t| t.elapsed() >= RESCAN)
    };
    if due {
        spawn(st, shared, history, None);
    }
    let (view, busy, scanned_at, note) = {
        let i = lock(&st.inner);
        (i.view.clone(), i.busy, i.scanned_at, i.note.clone())
    };
    super::wake_for_scan(ui, busy, scanned_at, RESCAN);
    let cfg = &snap.config;
    let mut settings = false;
    section(ui, theme::card(), |ui| {
        heading(ui, "Jest folders", |ui| {
            let can = !busy && st.confirm.is_none();
            let bytes: u64 = view.todo.iter().map(|f| f.size).sum();
            let label = if view.todo.is_empty() {
                "Clean up".to_string()
            } else {
                format!("Clean up {}", fmt_bytes(bytes))
            };
            if ui
                .add_enabled(can && !view.todo.is_empty(), egui::Button::new(label))
                .clicked()
            {
                st.confirm = Some(view.todo.clone());
            }
            if ui.add_enabled(can, egui::Button::new("Refresh")).clicked() {
                spawn(st, shared, history, None);
                // A key press gives no frame of its own to see the scan start.
                ui.ctx().request_repaint();
            }
        });
        usage(ui, &view, cfg.disk_limit_gb, scanned_at.is_some(), busy);
        if !note.is_empty() {
            ui.label(&note);
        }
        confirm_box(ui, st, shared, history);
        if view.lines.is_empty() {
            if scanned_at.is_some() {
                ui.separator();
                muted(ui, "No jest folders found.");
            }
        } else {
            table_head(
                ui,
                &COLUMNS,
                &["Folder", "Folders", "Size", "Last write", "Belongs to"],
            );
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        for l in &view.lines {
            cells(ui, &COLUMNS, |ui, i| match i {
                0 => long(ui, theme::mono(&l.name), &l.name),
                1 => {
                    ui.label(theme::mono(l.count.to_string()));
                }
                2 => {
                    let plus = if l.partial { "+" } else { "" };
                    ui.label(theme::mono(format!("{}{plus}", fmt_bytes(l.size))));
                }
                3 => {
                    ui.label(ago(l.newest, now));
                }
                _ => long(
                    ui,
                    RichText::new(&l.belongs).color(theme::TEXT2),
                    &l.belongs,
                ),
            });
        }
        settings = rules(ui, snap);
    });
    settings
}

/// The total against the limit, and the two-part bar with its legend.
fn usage(ui: &mut egui::Ui, view: &View, limit_gb: f32, measured: bool, busy: bool) {
    let total = view.caches + view.runs;
    let limit = (f64::from(limit_gb.max(0.0)) * GB as f64) as u64;
    let more = if view.partial { " or more," } else { "" };
    let line = match measured {
        false => "Measuring for the first time.".to_string(),
        true => format!(
            "{}{more} of the {:.0} GB limit{}",
            fmt_bytes(total),
            limit_gb,
            if busy { " \u{B7} measuring" } else { "" }
        ),
    };
    let color = if total > limit {
        theme::AMBER
    } else {
        theme::TEXT
    };
    ui.label(RichText::new(line).strong().color(color));
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 10.0), egui::Sense::hover());
    let whole = limit.max(total).max(1) as f32;
    let both = Some(total as f32 / whole);
    theme::paint_bar(ui, rect, both, theme::LANES, theme::TRACK);
    let caches = Some(view.caches as f32 / whole);
    theme::paint_bar(ui, rect, caches, theme::CACHES, egui::Color32::TRANSPARENT);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        ui.label(
            RichText::new(format!("jest caches {}", fmt_bytes(view.caches))).color(theme::CACHES),
        );
        ui.label(format!("jt-* run folders {}", fmt_bytes(view.runs)));
        muted(
            ui,
            "Clean up removes only folders no running or queued job uses.",
        );
    });
}

/// The two automatic rules. True when the owner asked for Settings.
fn rules(ui: &mut egui::Ui, snap: &Snapshot) -> bool {
    let cfg = &snap.config;
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        let rule = |on: bool| if on { "Automatic" } else { "Off" };
        let last = match snap.jt_cleaned {
            _ if !cfg.disk_auto_clean_jt => String::new(),
            Some((m, n, bytes)) => format!(
                " Last run {}: {n} folders, {}.",
                super::hhmm(m),
                fmt_bytes(bytes)
            ),
            None => " No run yet: the first is 30 minutes after Testdeck starts.".into(),
        };
        muted(
            ui,
            format!(
                "{}: jt-* folders older than 1 day are removed every 30 min.{last}",
                rule(cfg.disk_auto_clean_jt)
            ),
        );
        muted(
            ui,
            format!(
                "{}: keep jest caches under {:.0} GB, oldest unused first.",
                rule(cfg.disk_cache_cap_enabled),
                cfg.disk_cache_cap_gb
            ),
        );
        ui.link("Change in Settings").clicked()
    })
    .inner
}

/// The Confirm / Cancel list with the sizes; Confirm deletes on a background thread.
fn confirm_box(ui: &mut egui::Ui, st: &mut State, shared: &Shared, history: &Arc<History>) {
    let Some(list) = &st.confirm else { return };
    let mut decision = None;
    theme::card().show(ui, |ui| {
        let total: u64 = list.iter().map(|f| f.size).sum();
        ui.label(
            RichText::new(format!(
                "Delete {} folder(s), about {}?",
                list.len(),
                fmt_bytes(total)
            ))
            .strong(),
        );
        egui::ScrollArea::vertical()
            .id_salt("disk-confirm")
            .max_height(160.0)
            .show(ui, |ui| {
                for f in list {
                    ui.monospace(format!("{}  {}", fmt_bytes(f.size), f.path.display()));
                }
            });
        ui.horizontal(|ui| {
            if ui.button("Confirm").clicked() {
                decision = Some(true);
            }
            if ui.button("Cancel").clicked() {
                decision = Some(false);
            }
        });
    });
    match decision {
        Some(true) => {
            let todo = st.confirm.take();
            spawn(st, shared, history, todo);
            // A key press gives no frame of its own to see the scan start.
            ui.ctx().request_repaint();
        }
        Some(false) => st.confirm = None,
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_says_whether_it_is_in_use_or_its_worktree_is_gone() {
        let root = std::env::temp_dir().join(format!("testdeck-disk-view-{}", std::process::id()));
        let _scratch_root = crate::mirror::Scratch(root.clone());
        let temp = root.join("temp");
        let cache = temp.join("caches").join("wb461");
        std::fs::create_dir_all(&cache).unwrap();
        let src = folders::Sources {
            temp,
            jobs: vec![folders::JobPath {
                cwd: root.join("gone").display().to_string(),
                requester: "wB461".into(),
                command: format!("--cacheDirectory \"{}\"", cache.display()),
            }],
        };
        let alive = |_| false;
        let belongs = |busy: folders::Busy| {
            let ctx = src.ctx(busy, &alive);
            let v = view(&src.discover(&ctx), &ctx);
            assert_eq!(v.lines[0].name, "%TEMP%\\caches\\wb461");
            (v.lines[0].belongs.clone(), v.todo.len())
        };
        assert_eq!(
            belongs(Default::default()),
            ("wB461 \u{B7} worktree removed".into(), 1)
        );
        let busy = folders::Busy {
            cache_dirs: vec![cache.clone()],
            ..Default::default()
        };
        assert_eq!(belongs(busy), ("wB461 \u{B7} in use".into(), 0));
        let _ = std::fs::remove_dir_all(&root);
    }
}
