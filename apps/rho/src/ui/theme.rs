//! The terminal palette is always available. All other themes are standalone TOML files.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{LazyLock, RwLock};

use ratatui_core::style::{Color, Modifier, Style};
use serde::{Deserialize, Deserializer};
use syntect::highlighting::ThemeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Theme {
    pub(crate) syntax: SyntaxPalette,
    pub(crate) text: Color,
    pub(crate) bright: Color,
    pub(crate) dim: Option<Color>,
    pub(crate) accent: Color,
    pub(crate) ok: Color,
    pub(crate) warn: Color,
    pub(crate) error: Color,
    pub(crate) info: Color,
    pub(crate) agent: Color,
    pub(crate) band: Color,
    pub(crate) select: Color,
    pub(crate) added: Color,
    pub(crate) removed: Color,
    pub(crate) rule: Color,
    pub(crate) block: Color,
    pub(crate) answer: Color,
    pub(crate) waiting: Color,
    pub(crate) code: Color,
}

pub(crate) static SYNTAX_THEMES: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyntaxPalette {
    Preset(&'static str),
    Tokens(TokenColors),
}

impl<'de> Deserialize<'de> for SyntaxPalette {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Source {
            Preset(String),
            Tokens(TokenColors),
        }
        match Source::deserialize(d)? {
            Source::Tokens(tokens) => Ok(Self::Tokens(tokens)),
            Source::Preset(name) => SYNTAX_THEMES
                .themes
                .get_key_value(&name)
                .map(|(key, _)| Self::Preset(key.as_str()))
                .ok_or_else(|| serde::de::Error::custom(format!("unknown syntax theme {name}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TokenColors {
    keyword: Color,
    string: Color,
    literal: Color,
    #[serde(rename = "type")]
    ty: Color,
    function: Color,
    support: Color,
    comment: Color,
}

impl SyntaxPalette {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Preset(name) => name,
            Self::Tokens(_) => "base16-ocean.dark",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DiffSide {
    pub(crate) code: Style,
    pub(crate) marker: Style,
    /// Added to the words that changed within a line.
    pub(crate) changed: Style,
}

pub(crate) struct DiffStyles {
    pub(crate) added: DiffSide,
    pub(crate) removed: DiffSide,
    pub(crate) header: Style,
}

impl Theme {
    /// Default ink and surface for transcript rows, controls and empty space.
    pub(super) fn base(self) -> Style {
        fg(self.text).bg(self.answer)
    }

    pub(crate) fn token_ink(self, color: syntect::highlighting::Color) -> Color {
        let SyntaxPalette::Tokens(tokens) = self.syntax else {
            return Color::Rgb(color.r, color.g, color.b);
        };
        // Translate Base16 Ocean's token classes; the output inks belong to the theme.
        match [color.r, color.g, color.b] {
            [0xb4, 0x8e, 0xad] => tokens.keyword,
            [0xa3, 0xbe, 0x8c] => tokens.string,
            [0xd0, 0x87, 0x70] => tokens.literal,
            [0xeb, 0xcb, 0x8b] => tokens.ty,
            [0x8f, 0xa1, 0xb3] => tokens.function,
            [0x96, 0xb5, 0xb4] => tokens.support,
            [0x65, 0x73, 0x7e] => tokens.comment,
            _ => self.text,
        }
    }

    pub(crate) fn diff(&self) -> DiffStyles {
        let side = |accent, surface| DiffSide {
            code: fg(self.text).bg(surface),
            marker: fg(accent).bg(surface),
            changed: match (surface, accent) {
                (Color::Rgb(r, g, b), Color::Rgb(ar, ag, ab)) => {
                    // A quarter of the way from the line's band to its marker.
                    let mix = |from: u8, to: u8| ((u16::from(from) * 3 + u16::from(to)) / 4) as u8;
                    Style::new().bg(Color::Rgb(mix(r, ar), mix(g, ag), mix(b, ab)))
                }
                _ => Style::new().add_modifier(Modifier::BOLD),
            },
        };
        DiffStyles {
            added: side(self.ok, self.added),
            removed: side(self.error, self.removed),
            header: fg(self.dim.unwrap_or(self.text)),
        }
    }
}

fn terminal() -> Theme {
    let background = std::env::var("COLORFGBG").unwrap_or_default();
    let light = matches!(background.rsplit(';').next(), Some("7" | "15"));
    let surface = if light { Color::Gray } else { Color::Black };
    // ANSI dark grey can disappear on dark terminals. Let the terminal choose
    // the text colour and keep secondary information readable without faint mode.
    let accent = if light { Color::Blue } else { Color::Cyan };
    Theme {
        text: Color::Reset,
        bright: Color::Reset,
        dim: None,
        accent,
        ok: Color::Green,
        warn: Color::Yellow,
        error: Color::Red,
        info: accent,
        agent: Color::Magenta,
        code: accent,
        band: Color::Reset,
        select: if light { Color::Gray } else { Color::DarkGray },
        added: surface,
        removed: surface,
        rule: Color::DarkGray,
        block: Color::Reset,
        answer: Color::Reset,
        waiting: Color::Reset,
        syntax: SyntaxPalette::Tokens(TokenColors {
            keyword: Color::Magenta,
            string: Color::Green,
            literal: Color::Yellow,
            ty: Color::Yellow,
            function: Color::Cyan,
            support: Color::Cyan,
            comment: Color::Reset,
        }),
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFile {
    description: String,
    theme: Theme,
}

#[derive(Clone, Debug)]
pub(crate) struct Themes(BTreeMap<String, ThemeFile>);

impl Default for Themes {
    fn default() -> Self {
        let mut themes = Self(BTreeMap::new());
        for (name, text) in [
            ("charcoal", include_str!("../../themes/charcoal.toml")),
            ("dark", include_str!("../../themes/dark.toml")),
            ("dracula", include_str!("../../themes/dracula.toml")),
            ("light", include_str!("../../themes/light.toml")),
        ] {
            themes.insert(name, text).expect("valid bundled theme");
        }
        themes
    }
}

impl Themes {
    fn insert(&mut self, name: &str, text: &str) -> Result<(), String> {
        if name.is_empty() || name.trim() != name {
            return Err("invalid theme name".into());
        }
        if name == "terminal" || self.0.contains_key(name) {
            return Err(format!("theme name {name} is already in use"));
        }
        let file = toml::from_str(text).map_err(|e| e.to_string())?;
        self.0.insert(name.to_owned(), file);
        Ok(())
    }

    pub(crate) fn load(dir: &Path, notices: &mut Vec<String>) -> Self {
        let mut themes = Self::default();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    notices.push(format!("reading {}: {e}", dir.display()));
                }
                return themes;
            }
        };
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(e) => {
                    notices.push(format!("reading {}: {e}", dir.display()));
                    continue;
                }
            };
            if path.extension().is_none_or(|ext| ext != "toml") {
                continue;
            }
            let result = fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| {
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .ok_or("invalid theme filename")?;
                    themes.insert(name, &text)
                });
            if let Err(e) = result {
                notices.push(format!("{}: {e}", path.display()));
            }
        }
        themes
    }

    pub(crate) fn choices(&self) -> Vec<(String, String)> {
        std::iter::once((
            "terminal".into(),
            "your terminal's own sixteen colours".into(),
        ))
        .chain(
            self.0
                .iter()
                .map(|(name, file)| (name.clone(), file.description.clone())),
        )
        .collect()
    }

    pub(crate) fn resolve(&self, name: Option<&str>) -> Result<(Theme, String), String> {
        let name = name.unwrap_or("terminal");
        let theme = if name == "terminal" {
            terminal()
        } else {
            self.0
                .get(name)
                .ok_or_else(|| format!("no theme {name}: use /theme to list available themes"))?
                .theme
        };
        Ok((theme, name.to_owned()))
    }
}

static CURRENT: LazyLock<RwLock<(Theme, String)>> =
    LazyLock::new(|| RwLock::new((terminal(), "terminal".into())));

pub(crate) fn theme() -> Theme {
    CURRENT
        .read()
        .map_or_else(|_| terminal(), |current| current.0)
}

pub(crate) fn name() -> String {
    CURRENT
        .read()
        .map_or_else(|_| "terminal".into(), |current| current.1.clone())
}

pub(crate) fn set(theme: Theme, name: &str) {
    if let Ok(mut current) = CURRENT.write() {
        *current = (theme, name.to_owned());
    }
}

pub(crate) fn fg(colour: Color) -> Style {
    Style::new().fg(colour)
}
pub(crate) fn dim() -> Style {
    let theme = theme();
    fg(theme.dim.unwrap_or(theme.text))
}
pub(crate) fn accent() -> Style {
    fg(theme().accent).add_modifier(Modifier::BOLD)
}
pub(crate) fn text() -> Style {
    fg(theme().text)
}
pub(crate) fn info() -> Style {
    fg(theme().info)
}
pub(crate) fn bright() -> Style {
    fg(theme().bright)
}
pub(crate) fn ok() -> Style {
    fg(theme().ok)
}
pub(crate) fn warn() -> Style {
    fg(theme().warn)
}
pub(crate) fn error() -> Style {
    fg(theme().error)
}
pub(crate) fn agent() -> Style {
    fg(theme().agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Relative luminance of an sRGB colour. Terminal ANSI values depend on the user's emulator.
    fn luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("expected an RGB theme colour, got {color}");
        };
        let linear = |channel: u8| {
            let c = f64::from(channel) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    #[test]
    fn bundled_text_and_diff_colours_have_readable_contrast() {
        for (name, file) in Themes::default().0 {
            let t = file.theme;
            let check = |ink, background| {
                let a = luminance(ink);
                let b = luminance(background);
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(
                    ratio >= 4.5,
                    "{name} {ink} on {background} has contrast {ratio:.2}"
                );
            };
            let secondary = t.dim.unwrap_or(t.text);
            for surface in [t.answer, t.band, t.block, t.select, t.waiting] {
                for ink in [
                    t.text, t.bright, secondary, t.accent, t.code, t.info, t.agent, t.warn,
                    t.error, t.ok,
                ] {
                    check(ink, surface);
                }
            }
            let SyntaxPalette::Tokens(s) = t.syntax else {
                panic!("check preset syntax colours for {name}");
            };
            for surface in [t.band, t.added, t.removed] {
                for ink in [
                    t.text, secondary, s.keyword, s.string, s.literal, s.ty, s.function, s.support,
                    s.comment,
                ] {
                    check(ink, surface);
                }
            }
            check(t.ok, t.added);
            check(t.error, t.removed);
        }
    }

    #[test]
    fn personal_files_join_the_registry_without_overriding_shipped_themes() {
        let dir = std::env::temp_dir().join(format!("rho-themes-{}", manifatura::new_id()));
        fs::create_dir(&dir).unwrap();
        let source = include_str!("../../themes/dracula.toml");
        for name in ["mine", "terminal", "dark"] {
            fs::write(dir.join(format!("{name}.toml")), source).unwrap();
        }
        fs::write(dir.join("partial.toml"), "[theme]\nbase = 'dark'").unwrap();
        let mut notices = Vec::new();
        let themes = Themes::load(&dir, &mut notices);
        assert_eq!(notices.len(), 3);
        assert_eq!(themes.resolve(None).unwrap().1, "terminal");
        assert_eq!(
            themes.resolve(Some("mine")).unwrap().0,
            themes.resolve(Some("dracula")).unwrap().0
        );
        assert_ne!(
            themes.resolve(Some("mine")).unwrap().0,
            themes.resolve(Some("dark")).unwrap().0
        );
        assert!(themes.choices().iter().any(|(name, _)| name == "mine"));
        assert!(themes.resolve(Some("partial")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
