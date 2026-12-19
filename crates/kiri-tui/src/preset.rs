//! Named color presets and a serde-friendly [`ThemeConfig`], so an application
//! can expose picker colors in its own configuration file the way it exposes
//! the matcher or sort order.

use std::fmt;

use anyhow::{Result, bail};
use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{
    Theme,
    theme::{contrasting_text, relative_luminance},
};

/// A built-in color scheme. `ansi` (the default) and `plain` carry no palette:
/// they follow the terminal's own colors. The others are truecolor palettes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemePreset {
    /// [`Theme::default`]: the terminal's 16 ANSI colors.
    #[default]
    Ansi,
    /// [`Theme::plain`]: monochrome.
    Plain,
    CatppuccinMocha,
    CatppuccinLatte,
    Nord,
    Dracula,
    TokyoNight,
    OneHalfDark,
    SolarizedDark,
    SolarizedLight,
}

/// A `#rrggbb` color as written in a configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HexColor(pub u8, pub u8, pub u8);

impl HexColor {
    fn color(self) -> Color {
        Color::Rgb(self.0, self.1, self.2)
    }
}

impl fmt::Display for HexColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

impl std::str::FromStr for HexColor {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        let hex = value
            .strip_prefix('#')
            .filter(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| format!("expected a color like \"#1e1e2e\", got {value:?}"))?;
        let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).expect("validated hex");
        Ok(Self(channel(0), channel(2), channel(4)))
    }
}

impl Serialize for HexColor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for HexColor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// `[theme]`-style configuration: pick a [`ThemePreset`], then optionally
/// override single palette colors. Unset keys keep the preset's value.
///
/// ```toml
/// preset = "nord"
/// yellow = "#ffcc00"
/// ```
///
/// Overrides need a palette preset; combining them with `ansi` or `plain` is
/// an error (see [`ThemeConfig::theme_or`]).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    /// `None` means "the application's default preset".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<ThemePreset>,
    /// Background of the selected row and focused preview line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<HexColor>,
    /// Borders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay: Option<HexColor>,
    /// Status line, line numbers, unmarked boxes and other secondary text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<HexColor>,
    /// Titles and accent parts of result labels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blue: Option<HexColor>,
    /// The `[NORMAL]` tag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purple: Option<HexColor>,
    /// The `[INSERT]` tag and marked rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub green: Option<HexColor>,
    /// Characters that matched the query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yellow: Option<HexColor>,
    /// The status line when the search reports an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub red: Option<HexColor>,
    /// The `> ` cursor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pink: Option<HexColor>,
}

impl ThemeConfig {
    /// Resolve against kiri's own default preset (`ansi`).
    pub fn theme(&self) -> Result<Theme> {
        self.theme_or(ThemePreset::Ansi)
    }

    /// Resolve, using `default` when no preset is configured.
    pub fn theme_or(&self, default: ThemePreset) -> Result<Theme> {
        let preset = self.preset.unwrap_or(default);
        let Some(mut palette) = Palette::of(preset) else {
            if self.overrides().next().is_some() {
                let name = if preset == ThemePreset::Plain {
                    "plain"
                } else {
                    "ansi"
                };
                bail!(
                    "theme colors cannot override the {name} preset; \
                     pick a palette preset such as \"catppuccin-mocha\""
                );
            }
            return Ok(match preset {
                ThemePreset::Plain => Theme::plain(),
                _ => Theme::default(),
            });
        };
        let set = |slot: &mut HexColor, value: Option<HexColor>| {
            if let Some(value) = value {
                *slot = value;
            }
        };
        set(&mut palette.surface, self.surface);
        set(&mut palette.overlay, self.overlay);
        set(&mut palette.muted, self.muted);
        set(&mut palette.blue, self.blue);
        set(&mut palette.purple, self.purple);
        set(&mut palette.green, self.green);
        set(&mut palette.yellow, self.yellow);
        set(&mut palette.red, self.red);
        set(&mut palette.pink, self.pink);
        Ok(palette.theme())
    }

    fn overrides(&self) -> impl Iterator<Item = HexColor> {
        [
            self.surface,
            self.overlay,
            self.muted,
            self.blue,
            self.purple,
            self.green,
            self.yellow,
            self.red,
            self.pink,
        ]
        .into_iter()
        .flatten()
    }
}

struct Palette {
    surface: HexColor,
    overlay: HexColor,
    muted: HexColor,
    blue: HexColor,
    purple: HexColor,
    green: HexColor,
    yellow: HexColor,
    red: HexColor,
    pink: HexColor,
}

const fn hex(rgb: u32) -> HexColor {
    HexColor((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

impl Palette {
    fn of(preset: ThemePreset) -> Option<Self> {
        let [
            surface,
            overlay,
            muted,
            blue,
            purple,
            green,
            yellow,
            red,
            pink,
        ] = match preset {
            ThemePreset::Ansi | ThemePreset::Plain => return None,
            ThemePreset::CatppuccinMocha => [
                0x313244, 0x45475a, 0x6c7086, 0x89b4fa, 0xcba6f7, 0xa6e3a1, 0xf9e2af, 0xf38ba8,
                0xf5c2e7,
            ],
            ThemePreset::CatppuccinLatte => [
                0xccd0da, 0xbcc0cc, 0x9ca0b0, 0x1e66f5, 0x8839ef, 0x40a02b, 0xdf8e1d, 0xd20f39,
                0xea76cb,
            ],
            ThemePreset::Nord => [
                0x3b4252, 0x434c5e, 0x616e88, 0x81a1c1, 0xb48ead, 0xa3be8c, 0xebcb8b, 0xbf616a,
                0xd08770,
            ],
            ThemePreset::Dracula => [
                0x44475a, 0x6272a4, 0x6272a4, 0x8be9fd, 0xbd93f9, 0x50fa7b, 0xf1fa8c, 0xff5555,
                0xff79c6,
            ],
            ThemePreset::TokyoNight => [
                0x292e42, 0x3b4261, 0x565f89, 0x7aa2f7, 0xbb9af7, 0x9ece6a, 0xe0af68, 0xf7768e,
                0xff9e64,
            ],
            ThemePreset::OneHalfDark => [
                0x313640, 0x474e5d, 0x5c6370, 0x61afef, 0xc678dd, 0x98c379, 0xe5c07b, 0xe06c75,
                0x56b6c2,
            ],
            ThemePreset::SolarizedDark => [
                0x073642, 0x586e75, 0x657b83, 0x268bd2, 0x6c71c4, 0x859900, 0xb58900, 0xdc322f,
                0xd33682,
            ],
            ThemePreset::SolarizedLight => [
                0xeee8d5, 0x93a1a1, 0x839496, 0x268bd2, 0x6c71c4, 0x859900, 0xb58900, 0xdc322f,
                0xd33682,
            ],
        }
        .map(hex);
        Some(Self {
            surface,
            overlay,
            muted,
            blue,
            purple,
            green,
            yellow,
            red,
            pink,
        })
    }

    /// Text on the palette surface needs its own foreground; ordinary rows
    /// and query text still follow the terminal's colors.
    fn theme(&self) -> Theme {
        let fg = |color: HexColor| Style::default().fg(color.color());
        let bold = |color: HexColor| fg(color).add_modifier(Modifier::BOLD);
        let HexColor(r, g, b) = self.surface;
        let selected = Style::default()
            .fg(contrasting_text(relative_luminance(r, g, b)))
            .bg(self.surface.color())
            .add_modifier(Modifier::BOLD);
        Theme {
            border: fg(self.overlay),
            title: bold(self.blue),
            mode_insert: bold(self.green),
            mode_normal: bold(self.purple),
            query: Style::default(),
            item: Style::default(),
            selected,
            cursor: bold(self.pink),
            matched: bold(self.yellow),
            label_accent: fg(self.blue),
            label_muted: fg(self.muted),
            marked: bold(self.green),
            unmarked: fg(self.muted),
            status: fg(self.muted),
            preview_number: fg(self.muted),
            preview_focus: selected,
            preview_note: fg(self.muted),
            error: bold(self.red),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml: &str) -> Result<ThemeConfig, toml::de::Error> {
        toml::from_str(toml)
    }

    #[test]
    fn every_preset_name_parses_and_builds_a_theme() {
        for name in [
            "ansi",
            "plain",
            "catppuccin-mocha",
            "catppuccin-latte",
            "nord",
            "dracula",
            "tokyo-night",
            "one-half-dark",
            "solarized-dark",
            "solarized-light",
        ] {
            let parsed = config(&format!("preset = \"{name}\"")).unwrap();
            parsed.theme().unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn palette_presets_differ_and_overrides_win() {
        let accent = |toml: &str| config(toml).unwrap().theme().unwrap();
        let mocha = accent("preset = \"catppuccin-mocha\"");
        assert_eq!(mocha.matched.fg, Some(Color::Rgb(0xf9, 0xe2, 0xaf)));
        assert_eq!(mocha.selected.bg, Some(Color::Rgb(0x31, 0x32, 0x44)));
        assert_ne!(
            accent("preset = \"nord\"").matched.fg,
            mocha.matched.fg,
            "presets are distinct"
        );
        let tweaked = accent("preset = \"catppuccin-mocha\"\nyellow = \"#ff0000\"");
        assert_eq!(tweaked.matched.fg, Some(Color::Rgb(255, 0, 0)));
        assert_eq!(tweaked.title, mocha.title, "other colors keep the preset");
    }

    #[test]
    fn unset_preset_uses_the_callers_default() {
        let unset = config("green = \"#00ff00\"").unwrap();
        let theme = unset.theme_or(ThemePreset::Nord).unwrap();
        assert_eq!(theme.mode_insert.fg, Some(Color::Rgb(0, 255, 0)));
        assert_eq!(theme.title.fg, Some(Color::Rgb(0x81, 0xa1, 0xc1)));
        assert!(
            unset.theme().is_err(),
            "overrides on the ansi default are rejected"
        );
        let empty = ThemeConfig::default();
        assert_eq!(empty.theme().unwrap().title.fg, Theme::default().title.fg);
    }

    #[test]
    fn bad_input_is_rejected() {
        assert!(config("preset = \"neon\"").is_err());
        assert!(config("yellow = \"red\"").is_err());
        assert!(config("yellow = \"#fff\"").is_err());
        assert!(config("yellwo = \"#ffffff\"").is_err(), "typos are caught");
        let err = config("preset = \"plain\"\nyellow = \"#ffffff\"")
            .unwrap()
            .theme()
            .unwrap_err();
        assert!(err.to_string().contains("plain"), "{err}");
    }

    #[test]
    fn serializes_back_to_the_same_config() {
        let original = config("preset = \"dracula\"\npink = \"#ff00aa\"").unwrap();
        let text = toml::to_string(&original).unwrap();
        assert_eq!(config(&text).unwrap(), original);
    }

    #[test]
    fn palette_selection_stays_visible_without_colors() {
        let mut theme = config("preset = \"nord\"").unwrap().theme().unwrap();
        assert!(theme.selected.bg.is_some());
        theme.clear_colors();
        assert_eq!(theme.selected.bg, None);
        assert!(theme.selected.add_modifier.contains(Modifier::REVERSED));
        assert!(
            theme
                .preview_focus
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !theme.border.add_modifier.contains(Modifier::REVERSED),
            "only background highlights fall back to reverse video"
        );
    }

    #[test]
    fn red_colors_the_error_status_line() {
        let theme = config("preset = \"dracula\"\nred = \"#ff0000\"")
            .unwrap()
            .theme()
            .unwrap();
        assert_eq!(theme.error.fg, Some(Color::Rgb(255, 0, 0)));
    }
}
