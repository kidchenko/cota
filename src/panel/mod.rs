//! The readout panel: a borderless popup showing the numbers.
//!
//! The menu used to carry the numbers, as disabled items. That worked, but it
//! got the hierarchy exactly backwards: a disabled menu item renders grey, so
//! the data — the entire product — rendered dimmer than "Quit Cota". A menu can
//! only ever offer one text colour and one weight, and this app's whole job is
//! to make one number obvious at a glance.
//!
//! So the data moved here and the menu kept the commands. Left button opens the
//! panel, right button opens the menu.
//!
//! This module holds everything that does not care how pixels reach the screen:
//! the [`PanelModel`], the [`Layout`] arithmetic, the geometry constants, and
//! the dismiss-guard logic. The platform submodules own the window and the
//! drawing — GDI on Windows, AppKit on macOS, GTK and cairo on Linux — and all
//! are painted from the same layout, so the picture matches whoever draws it.

use crate::usage::Severity;

// Named `win32`, not `windows`: a module called `windows` would collide with the
// `windows` crate the moment this file's submodule does `use super::*`, which is
// an error only the Windows build sees.
#[cfg(windows)]
mod win32;
#[cfg(windows)]
pub use win32::{preview, render_to_rgba, report_failure, Panel};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{preview, render_to_rgba, report_failure, Panel};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{preview, render_to_rgba, report_failure, Panel};

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------
// Layout, in logical pixels at 96 DPI / 1x. Everything is scaled by the
// monitor's DPI (Windows) or backing scale (macOS) at show time.
//
// The vertical metrics are deliberately a small set of repeated values rather
// than a number per gap: the first version tuned each space by eye and the
// result had no rhythm — the bar crowded its label while the rows drifted far
// apart, so three limits read as three unrelated clusters instead of a list.
pub(crate) const WIDTH: i32 = 300;
pub(crate) const PAD: i32 = 18;
pub(crate) const MARK: i32 = 15;

// One card per harness: a header (mark, name, plan), then every limit that
// harness reports as the same compact row — label and reset time with the
// percentage on one line, a thin bar beneath. No limit is promoted to a big
// number and none is demoted to a line of grey text: an earlier design did
// both, and a scoped limit like Weekly (Fable) read as gone. Every harness and
// every limit is drawn the same way, so adding one is adding rows.
pub(crate) const HEADER_H: i32 = 18;
/// Header baseline to the top of the first row's line.
pub(crate) const ROWS_TOP: i32 = 6;
pub(crate) const ROW_LINE_H: i32 = 19;
pub(crate) const TIGHT: i32 = 6;
pub(crate) const ROW_BAR_H: i32 = 5;
pub(crate) const ROW_GAP: i32 = 10;
/// Between one card and the next. Space rather than a rule: the marks already
/// say where a new harness starts, and a stack of rules reads as a table.
pub(crate) const CARD_GAP: i32 = 22;

pub(crate) const RULE_GAP: i32 = 15;
pub(crate) const NOTE_H: i32 = 20;
pub(crate) const DOT: i32 = 5;

/// Corner radius, matching what DWM rounds a popup with on Windows and what the
/// macOS panel rounds itself to.
pub(crate) const CORNER: i32 = 8;

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------
// Written the natural 0xRRGGBB way; each platform converts to its own colour
// type (COLORREF on Windows, NSColor components on macOS).

#[derive(Clone, Copy)]
pub(crate) struct Rgb(pub u8, pub u8, pub u8);

pub(crate) struct Palette {
    pub bg: Rgb,
    pub border: Rgb,
    pub text: Rgb,
    pub secondary: Rgb,
    pub tertiary: Rgb,
    pub track: Rgb,
    pub rule: Rgb,
}

impl Palette {
    pub(crate) fn for_theme(dark: bool) -> Self {
        if dark {
            Self {
                bg: Rgb(0x20, 0x20, 0x20),
                border: Rgb(0x3a, 0x3a, 0x3a),
                text: Rgb(0xff, 0xff, 0xff),
                secondary: Rgb(0xc4, 0xc4, 0xc4),
                tertiary: Rgb(0x8a, 0x8a, 0x8a),
                track: Rgb(0x38, 0x38, 0x38),
                rule: Rgb(0x33, 0x33, 0x33),
            }
        } else {
            Self {
                bg: Rgb(0xfb, 0xfb, 0xfb),
                border: Rgb(0xdd, 0xdd, 0xdd),
                text: Rgb(0x1a, 0x1a, 0x1a),
                secondary: Rgb(0x3c, 0x3c, 0x3c),
                tertiary: Rgb(0x6c, 0x6c, 0x6c),
                track: Rgb(0xe6, 0xe6, 0xe6),
                rule: Rgb(0xea, 0xea, 0xea),
            }
        }
    }
}

pub(crate) fn severity_rgb(s: Severity) -> Rgb {
    match s {
        Severity::Normal => Rgb(0x3f, 0xb9, 0x50),
        Severity::Warning => Rgb(0xd2, 0x99, 0x22),
        Severity::Critical => Rgb(0xf8, 0x51, 0x49),
    }
}

// ---------------------------------------------------------------------------
// What the panel draws
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PanelRow {
    /// Drawn as given; the card's header already says which tool it is.
    pub label: String,
    pub percent: f64,
    pub severity: Severity,
    /// Already-formatted, e.g. "resets in 1h 23m".
    pub resets: String,
    /// The limit the server flags as currently binding.
    pub active: bool,
}

/// Whose mark a card's header carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Brand {
    Claude,
    Antigravity,
    Codex,
}

/// One harness's limits — Claude Code's, agy's — drawn as one card.
#[derive(Clone, Debug)]
pub struct PanelSection {
    /// `None` for a card that is not a tool — "polling is paused".
    pub brand: Option<Brand>,
    /// "Claude Code", "Antigravity".
    pub title: String,
    /// Beside the title, quieter: the plan, or the CLI's name.
    pub detail: String,
    pub rows: Vec<PanelRow>,
    /// Shown instead of the limits when this tool cannot be read right now.
    pub status: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PanelModel {
    pub sections: Vec<PanelSection>,
    /// Projection and attribution, below the last card.
    pub notes: Vec<String>,
}

/// Where every element goes, in scaled pixels.
///
/// Computed once and consumed by both the height calculation and the paint, so
/// the two cannot disagree. They did in an earlier version — the height was its
/// own arithmetic mirroring the drawing code, and every layout tweak had to be
/// made twice or the panel grew a band of dead space at the bottom.
pub(crate) struct Layout {
    pub cards: Vec<CardBox>,
    /// Horizontal rules, by y. Only above the notes: cards are separated by
    /// space, not lines.
    pub rules: Vec<i32>,
    /// Baselines for the note lines.
    pub notes: Vec<i32>,
    pub height: i32,
}

pub(crate) struct CardBox {
    /// Mark, title and detail.
    pub header_baseline: i32,
    /// One per limit, in the harness's own order. Empty on a status card.
    pub rows: Vec<RowBox>,
    pub status_baseline: Option<i32>,
}

pub(crate) struct RowBox {
    /// Label and reset time on the left, the percentage on the right.
    pub baseline: i32,
    pub bar_y: i32,
}

impl PanelSection {
    /// The fullest limit this harness reports. Computed rather than taken
    /// from `rows[0]`: `usage` sorts highest-first today, but that is an
    /// unwritten contract between two modules with a whole app between them.
    pub(crate) fn hero(&self) -> Option<&PanelRow> {
        self.rows
            .iter()
            .max_by(|a, b| a.percent.total_cmp(&b.percent))
    }

    /// Whether this card shows a status line instead of limits.
    pub(crate) fn shows_status(&self) -> bool {
        self.status.is_some() || self.rows.is_empty()
    }

    /// Lay this card out from `y`, returning its boxes and where it ends.
    fn layout(&self, y: i32, scale: &dyn Fn(i32) -> i32) -> (CardBox, i32) {
        let header_baseline = y + scale(HEADER_H);
        let mut b = CardBox {
            header_baseline,
            rows: Vec::new(),
            status_baseline: None,
        };

        if self.shows_status() {
            let baseline = header_baseline + scale(ROW_LINE_H) + scale(TIGHT);
            b.status_baseline = Some(baseline);
            return (b, baseline);
        }

        let mut end = header_baseline + scale(ROWS_TOP);
        for i in 0..self.rows.len() {
            if i > 0 {
                end += scale(ROW_GAP);
            }
            let baseline = end + scale(ROW_LINE_H);
            let bar_y = baseline + scale(TIGHT);
            b.rows.push(RowBox { baseline, bar_y });
            end = bar_y + scale(ROW_BAR_H);
        }
        (b, end)
    }
}

impl PanelModel {
    /// A panel with one thing to say and no limits: paused, or nothing to read.
    pub fn message(title: &str, text: String) -> Self {
        Self {
            sections: vec![PanelSection {
                brand: None,
                title: title.into(),
                detail: String::new(),
                rows: Vec::new(),
                status: Some(text),
            }],
            notes: Vec::new(),
        }
    }

    /// The fullest limit on the whole panel, whichever tool it belongs to. The
    /// notes' accent follows it, as the tray ring does.
    pub(crate) fn hero(&self) -> Option<&PanelRow> {
        self.sections
            .iter()
            .filter_map(|s| s.hero())
            .max_by(|a, b| a.percent.total_cmp(&b.percent))
    }

    pub(crate) fn layout(&self, scale: &dyn Fn(i32) -> i32) -> Layout {
        let mut y = scale(PAD);
        let mut l = Layout {
            cards: Vec::new(),
            rules: Vec::new(),
            notes: Vec::new(),
            height: 0,
        };

        for (i, section) in self.sections.iter().enumerate() {
            if i > 0 {
                y += scale(CARD_GAP);
            }
            let (b, end) = section.layout(y, scale);
            l.cards.push(b);
            y = end;
        }

        if !self.notes.is_empty() {
            y += scale(RULE_GAP);
            l.rules.push(y);
            y += scale(RULE_GAP) - scale(TIGHT);
            for _ in &self.notes {
                l.notes.push(y + scale(NOTE_H) - scale(TIGHT));
                y += scale(NOTE_H);
            }
            y -= scale(TIGHT);
        }

        // Descenders on the last line hang below its baseline.
        l.height = y + scale(PAD);
        l
    }

    /// Panel height for this content. Computed rather than fixed because the
    /// number of tools and limits is not ours to decide — a scoped per-model
    /// limit appears and disappears on its own, and so does a whole harness.
    pub(crate) fn height(&self) -> i32 {
        self.layout(&|v| v).height
    }
}

// ---------------------------------------------------------------------------
// Dismiss guard (shared by both platforms)
// ---------------------------------------------------------------------------

/// Long enough to cover the gap between the panel losing focus and the tray
/// click that caused it arriving, short enough that a deliberate second click
/// still opens the panel.
pub(crate) const REOPEN_GUARD: std::time::Duration = std::time::Duration::from_millis(400);

/// What a toggle should do. A three-way answer, because "not currently visible"
/// and "should therefore be shown" are not the same thing.
#[derive(PartialEq, Eq, Debug)]
pub(crate) enum Toggle {
    Close,
    Open,
    /// It was just dismissed by the very click being handled. Doing nothing is
    /// what makes the panel close rather than flicker.
    Ignore,
}

/// Clicking the tray icon while the panel is open takes the focus away from it,
/// so the platform hides it *before* the click event reaches us — at which point
/// a naive toggle sees a hidden panel and dutifully reopens the thing the user
/// was trying to dismiss. Neither side of that race can be removed, so instead
/// the panel remembers when it last went away and declines to come straight
/// back.
pub(crate) fn toggle_action(visible: bool, since_hidden: Option<std::time::Duration>) -> Toggle {
    if visible {
        Toggle::Close
    } else if since_hidden.is_some_and(|d| d < REOPEN_GUARD) {
        Toggle::Ignore
    } else {
        Toggle::Open
    }
}

/// The content the website and the preview both show. One definition, so the
/// picture on the page is the same thing `--preview-panel` puts on screen.
pub fn sample_model() -> PanelModel {
    let row = |label: &str, percent: f64, severity, resets: &str, active| PanelRow {
        label: label.into(),
        percent,
        severity,
        resets: resets.into(),
        active,
    };
    PanelModel {
        sections: vec![
            PanelSection {
                brand: Some(Brand::Claude),
                title: "Claude Code".into(),
                detail: "Max".into(),
                rows: vec![
                    row("Weekly", 88.0, Severity::Warning, "resets in 2d 17h", true),
                    row("Session", 46.0, Severity::Normal, "resets in 1h 23m", false),
                    row(
                        "Weekly (Fable)",
                        3.0,
                        Severity::Normal,
                        "resets in 2d 17h",
                        false,
                    ),
                ],
                status: None,
            },
            PanelSection {
                brand: Some(Brand::Antigravity),
                title: "Antigravity".into(),
                detail: "agy".into(),
                rows: vec![
                    row("Gemini", 34.0, Severity::Normal, "resets in 4h 04m", false),
                    row(
                        "Other models",
                        12.0,
                        Severity::Normal,
                        "resets in 5h 01m",
                        false,
                    ),
                ],
                status: None,
            },
            PanelSection {
                brand: Some(Brand::Codex),
                title: "Codex".into(),
                detail: "Plus".into(),
                rows: vec![
                    row("Session", 62.0, Severity::Normal, "resets in 2h 10m", false),
                    row("Weekly", 41.0, Severity::Normal, "resets in 6d 01h", false),
                ],
                status: None,
            },
        ],
        notes: vec![
            "At this rate: Weekly fills in 3h 20m".into(),
            "Mostly: dotnet-saas \u{00b7} 41% of 7d, est.".into(),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn row(percent: f64) -> PanelRow {
        PanelRow {
            label: "Session".into(),
            percent,
            severity: Severity::Normal,
            resets: "resets in 1h".into(),
            active: false,
        }
    }

    fn harness(rows: usize) -> PanelSection {
        PanelSection {
            brand: Some(Brand::Claude),
            title: "Claude Code".into(),
            detail: "Max".into(),
            rows: (0..rows).map(|i| row(i as f64 * 10.0)).collect(),
            status: None,
        }
    }

    fn model(harnesses: &[usize], notes: usize) -> PanelModel {
        PanelModel {
            sections: harnesses.iter().map(|&r| harness(r)).collect(),
            notes: (0..notes).map(|i| format!("note {i}")).collect(),
        }
    }

    fn lowest(l: &Layout) -> i32 {
        l.cards
            .iter()
            .flat_map(|c| {
                c.rows
                    .iter()
                    .map(|r| r.bar_y)
                    .chain(c.status_baseline)
                    .chain(std::iter::once(c.header_baseline))
            })
            .chain(l.notes.iter().copied())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn height_is_whatever_the_layout_ends_at() {
        // The property the Layout type exists to guarantee. Height used to be
        // its own arithmetic mirroring the drawing code, and the two drifted:
        // every tweak had to be made twice or the panel grew dead space.
        for harnesses in [&[1][..], &[3], &[0], &[3, 2], &[1, 1, 1], &[3, 2, 2, 2]] {
            for notes in 0..3 {
                let m = model(harnesses, notes);
                let lowest = lowest(&m.layout(&|v| v));
                assert!(
                    m.height() > lowest,
                    "{harnesses:?}/{notes}: height {} does not clear {lowest}",
                    m.height()
                );
                assert!(
                    m.height() - lowest <= PAD + NOTE_H,
                    "{harnesses:?}/{notes}: {} of dead space below the content",
                    m.height() - lowest
                );
            }
        }
    }

    #[test]
    fn every_limit_of_every_harness_gets_a_row() {
        // The bug this exists for: a scoped limit — Weekly (Fable) — was
        // folded into a line of grey text under its harness's fullest limit,
        // and read as gone. No limit is demoted, on any harness.
        let m = model(&[3, 2], 0);
        let l = m.layout(&|v| v);
        assert_eq!(l.cards[0].rows.len(), 3);
        assert_eq!(l.cards[1].rows.len(), 2);
    }

    #[test]
    fn harnesses_are_laid_out_alike() {
        // Same number of limits, same height, whichever harness it is.
        let one = model(&[2], 0).height();
        let mut agy = model(&[2], 0);
        agy.sections[0].brand = Some(Brand::Antigravity);
        assert_eq!(agy.height(), one);
        let two = model(&[2, 2], 0).height();
        assert_eq!(two - one, one - PAD * 2 + CARD_GAP);
    }

    #[test]
    fn five_harnesses_still_fit_on_a_small_laptop() {
        // Adding Codex or Gemini CLI later must not push the panel off a
        // 768px-tall screen.
        let m = model(&[3, 2, 2, 2, 2], 2);
        assert!(m.height() < 700, "five harnesses: {}px", m.height());
    }

    #[test]
    fn rows_run_top_to_bottom_without_overlap() {
        let l = model(&[3], 0).layout(&|v| v);
        let rows = &l.cards[0].rows;
        assert!(rows[0].baseline > l.cards[0].header_baseline);
        for pair in rows.windows(2) {
            assert!(pair[1].baseline > pair[0].bar_y + ROW_BAR_H);
        }
    }

    #[test]
    fn the_panel_wide_hero_is_the_fullest_of_every_harness() {
        // The notes' accent follows it, as the tray ring does — whatever
        // order the rows arrived in.
        let mut m = model(&[3, 2], 0);
        m.sections[1].rows = vec![row(46.0), row(97.0), row(3.0)];
        assert_eq!(m.hero().unwrap().percent, 97.0);
    }

    #[test]
    fn only_the_notes_get_a_rule() {
        assert!(model(&[3, 2], 0).layout(&|v| v).rules.is_empty());
        assert_eq!(model(&[3, 2], 2).layout(&|v| v).rules.len(), 1);
    }

    #[test]
    fn a_status_replaces_a_cards_limits() {
        let full = model(&[3, 2], 0);
        let mut lapsed = full.clone();
        lapsed.sections[1].status = Some("sign-in expired".into());
        let l = lapsed.layout(&|v| v);
        assert!(l.cards[1].rows.is_empty());
        assert!(l.cards[1].status_baseline.is_some());
        assert_eq!(l.cards[0].rows.len(), 3, "the other harness is unaffected");
        assert!(lapsed.height() <= full.height());
    }

    #[test]
    fn a_message_panel_is_one_status_and_nothing_else() {
        let m = PanelModel::message("Cota", "Polling is paused.".into());
        let l = m.layout(&|v| v);
        assert_eq!(l.cards.len(), 1);
        assert!(l.cards[0].status_baseline.is_some());
        assert!(l.rules.is_empty());
    }

    #[test]
    fn layout_scales_with_dpi() {
        let m = model(&[3, 2], 2);
        let at_100 = m.layout(&|v| v).height;
        let at_150 = m.layout(&|v| v * 3 / 2).height;
        // Allow for integer rounding across the many additions.
        assert!((at_150 as f64 / at_100 as f64 - 1.5).abs() < 0.02);
    }

    #[test]
    fn a_click_on_an_open_panel_closes_it() {
        assert_eq!(toggle_action(true, None), Toggle::Close);
        assert_eq!(
            toggle_action(true, Some(Duration::from_millis(10))),
            Toggle::Close
        );
    }

    #[test]
    fn a_click_that_already_dismissed_the_panel_does_not_reopen_it() {
        assert_eq!(
            toggle_action(false, Some(Duration::from_millis(30))),
            Toggle::Ignore
        );
    }

    #[test]
    fn a_deliberate_second_click_still_opens_it() {
        assert_eq!(toggle_action(false, None), Toggle::Open);
        assert_eq!(
            toggle_action(false, Some(Duration::from_secs(2))),
            Toggle::Open
        );
    }
}
