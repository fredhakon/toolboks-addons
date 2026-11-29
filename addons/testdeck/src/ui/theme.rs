//! Testdeck's drawing helpers on the Toolboks look: every colour comes from `toolboks_shared::ui` (the host's fonts,
//! sizes and tokens are applied once by `style_once`), so the pages never carry a hex value of their own. The kind
//! colours are the host's data colours, without the accent (that one marks selection).
use egui::{Color32, Frame, Response, RichText, Sense, Stroke, Ui, Vec2};
use toolboks_shared::ui as tb;

pub(crate) use tb::{AMBER, BORDER, GREEN, RED, TEXT};
/// The card fill.
pub(crate) const PANEL: Color32 = tb::PANEL_BG;
/// Secondary text: the muted tone of Toolboks.
pub(crate) const TEXT2: Color32 = tb::MUTED;
/// Jest caches in the disk bar; the run folders beside them use `LANES`, the dim tone.
pub(crate) const CACHES: Color32 = tb::DATA_MEMORY;
/// The unfilled part of a bar.
pub(crate) const TRACK: Color32 = tb::BORDER;
/// Machine rail: all test jobs in the RAM split, the lanes' mysqld, and other programs.
pub(crate) const JOBS: Color32 = tb::DATA_DISK;
/// Dimmer than the muted tone, which "other" kinds and "other programs" use: the legend keeps them apart.
pub(crate) const LANES: Color32 = Color32::from_rgb(
    (tb::MUTED.r() as u16 * 2 / 3) as u8,
    (tb::MUTED.g() as u16 * 2 / 3) as u8,
    (tb::MUTED.b() as u16 * 2 / 3) as u8,
);
pub(crate) const OTHER: Color32 = tb::MUTED;

pub(crate) fn kind_color(kind: &str) -> Color32 {
    match kind {
        "jest" => tb::DATA_DISK,
        "build" => tb::DATA_NETWORK,
        "gate" => tb::DATA_MEMORY,
        "tsc" => tb::DATA_GPU,
        _ => tb::DATA_SECOND,
    }
}

/// Headings and names.
pub(crate) fn strong(text: impl Into<String>) -> RichText {
    RichText::new(text).strong().color(TEXT)
}

/// Monospace at the body size: tabular digits for every number that changes.
pub(crate) fn mono(text: impl Into<String>) -> RichText {
    RichText::new(text).monospace().size(tb::TEXT_BODY)
}

/// Section title.
pub(crate) fn title(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .size(tb::TEXT_SECTION)
            .strong()
            .color(TEXT),
    );
}

/// The Toolboks card frame (fill, border, radius, padding), for cards whose width follows the content.
pub(crate) fn card() -> Frame {
    Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(tb::CARD_RADIUS)
        .inner_margin(tb::CARD_PAD)
}

/// The smaller frame of a tile inside a card (one DB lane in the rail).
pub(crate) fn tile() -> Frame {
    card().fill(tb::WINDOW_BG).inner_margin(8.0)
}

/// Whether a button drawn on the live pages was clicked, read through a fixed id. Auto ids there shift when an earlier
/// widget comes or goes between frames, and a press and release on different ids is lost (seen on Kill).
pub(crate) fn clicked(ui: &Ui, r: &Response, id: impl egui::AsIdSalt) -> bool {
    r.enabled()
        && (r.clicked()
            || ui
                .interact(r.rect, egui::Id::NULL.with(id), Sense::click())
                .clicked())
}

/// A flat bar: `Some(fraction)` fills from the left, `None` is an empty track.
pub(crate) fn bar(ui: &mut Ui, frac: Option<f32>, color: Color32, height: f32) -> Response {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    paint_bar(ui, rect, frac, color, TRACK);
    resp
}

pub(crate) fn paint_bar(
    ui: &Ui,
    rect: egui::Rect,
    frac: Option<f32>,
    color: Color32,
    track: Color32,
) {
    let p = ui.painter();
    let r = (rect.height() / 2.0).floor();
    p.rect_filled(rect, r, track);
    if let Some(f) = frac {
        let mut fill = rect;
        fill.set_width((rect.width() * f.clamp(0.0, 1.0)).max(if f > 0.0 { r * 2.0 } else { 0.0 }));
        p.rect_filled(fill, r, color);
    }
}
