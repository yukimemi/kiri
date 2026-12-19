//! Picker colors. Every surface is a ratatui [`Style`], so an embedder can
//! match its own palette (truecolor `Color::Rgb` included).

use ratatui::style::{Color, Modifier, Style};

/// Styles for each part of the picker. [`Theme::default`] uses the terminal's
/// 16 ANSI colors so it follows the user's terminal scheme; [`Theme::plain`]
/// restores the monochrome look of kiri-tui 0.6.
#[derive(Debug, Clone)]
pub struct Theme {
    /// Box borders around the query, results and preview.
    pub border: Style,
    /// Block titles (`prompt`, `Results`, `Preview`).
    pub title: Style,
    /// The `[INSERT]` tag in the query title.
    pub mode_insert: Style,
    /// The `[NORMAL]` tag in the query title.
    pub mode_normal: Style,
    /// Query input text.
    pub query: Style,
    /// A result row that is not selected.
    pub item: Style,
    /// The selected result row (applied over the whole row).
    pub selected: Style,
    /// The `> ` cursor in front of the selected row.
    pub cursor: Style,
    /// Characters that matched the query. On selected rows, a low-contrast
    /// RGB foreground on an RGB background is replaced and underlined.
    pub matched: Style,
    /// An emphasized part of a configured result label.
    pub label_accent: Style,
    /// A secondary part of a configured result label.
    pub label_muted: Style,
    /// `[x]` checkbox of a marked row (with `multi`).
    pub marked: Style,
    /// `[ ]` checkbox of an unmarked row (with `multi`).
    pub unmarked: Style,
    /// The status line.
    pub status: Style,
    /// Line numbers in the preview.
    pub preview_number: Style,
    /// The focused line of the preview.
    pub preview_focus: Style,
    /// Notes in the preview (`[binary file]`, errors, `…`).
    pub preview_note: Style,
    /// The status line when the search reports an error.
    pub error: Style,
}

impl Default for Theme {
    fn default() -> Self {
        let bold = |color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        Self {
            border: Style::default(),
            title: bold(Color::Cyan),
            mode_insert: bold(Color::Green),
            mode_normal: bold(Color::Yellow),
            query: Style::default(),
            item: Style::default(),
            selected: Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            cursor: bold(Color::Magenta),
            matched: bold(Color::Yellow),
            label_accent: Style::default().fg(Color::Cyan),
            label_muted: Style::default().fg(Color::DarkGray),
            marked: bold(Color::Green),
            unmarked: Style::default(),
            status: Style::default(),
            preview_number: Style::default(),
            preview_focus: Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            preview_note: Style::default().add_modifier(Modifier::DIM),
            error: Style::default().add_modifier(Modifier::BOLD),
        }
    }
}

impl Theme {
    pub(super) fn selected_match(&self) -> Style {
        if let Some(background) = low_contrast_background(self.matched, self.selected) {
            self.matched
                .fg(contrasting_text(background))
                .add_modifier(Modifier::UNDERLINED)
        } else {
            self.matched
        }
    }

    pub(super) fn selected_label(&self, style: Style) -> Style {
        // A reversed foreground acts as a background, so keep one uniform
        // selection surface. Also inherit the row foreground if the RGB
        // label color would not be legible against the selection.
        if self.selected.add_modifier.contains(Modifier::REVERSED)
            || low_contrast_background(style, self.selected).is_some()
        {
            Style::default()
        } else {
            style
        }
    }

    pub(super) fn clear_colors(&mut self) {
        for style in [
            &mut self.border,
            &mut self.title,
            &mut self.mode_insert,
            &mut self.mode_normal,
            &mut self.query,
            &mut self.item,
            &mut self.selected,
            &mut self.cursor,
            &mut self.matched,
            &mut self.label_accent,
            &mut self.label_muted,
            &mut self.marked,
            &mut self.unmarked,
            &mut self.status,
            &mut self.preview_number,
            &mut self.preview_focus,
            &mut self.preview_note,
            &mut self.error,
        ] {
            // Without its background a surface highlight would vanish; keep it
            // visible with reverse video instead.
            if style.bg.is_some() {
                style.add_modifier |= Modifier::REVERSED;
            }
            style.fg = None;
            style.bg = None;
            style.underline_color = None;
        }
    }

    /// No colors besides the yellow match highlight and reverse-video
    /// selection, as in kiri-tui 0.6.
    pub fn plain() -> Self {
        Self {
            border: Style::default(),
            title: Style::default(),
            mode_insert: Style::default(),
            mode_normal: Style::default(),
            query: Style::default(),
            item: Style::default(),
            selected: Style::default().add_modifier(Modifier::REVERSED),
            cursor: Style::default(),
            matched: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            label_accent: Style::default(),
            label_muted: Style::default(),
            marked: Style::default(),
            unmarked: Style::default(),
            status: Style::default(),
            preview_number: Style::default().fg(Color::DarkGray),
            preview_focus: Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            preview_note: Style::default().add_modifier(Modifier::DIM),
            error: Style::default().add_modifier(Modifier::BOLD),
        }
    }
}

fn low_contrast_background(style: Style, row: Style) -> Option<f64> {
    let (Some(Color::Rgb(fr, fg, fb)), Some(Color::Rgb(br, bg, bb))) =
        (style.fg, style.bg.or(row.bg))
    else {
        return None;
    };
    let foreground = relative_luminance(fr, fg, fb);
    let background = relative_luminance(br, bg, bb);
    // WCAG AA minimum for ordinary text.
    (contrast_ratio(foreground, background) < 4.5).then_some(background)
}

pub(super) fn relative_luminance(r: u8, g: u8, b: u8) -> f64 {
    let linear = |channel: u8| {
        let srgb = f64::from(channel) / 255.0;
        if srgb <= 0.04045 {
            srgb / 12.92
        } else {
            ((srgb + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

fn contrast_ratio(a: f64, b: f64) -> f64 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub(super) fn contrasting_text(background: f64) -> Color {
    if contrast_ratio(0.0, background) >= contrast_ratio(1.0, background) {
        Color::Rgb(0, 0, 0)
    } else {
        Color::Rgb(255, 255, 255)
    }
}
