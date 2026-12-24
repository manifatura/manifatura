//! The colours: `default`, which matches Claude Code's, `dracula`, and your own, each a TOML file.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{LazyLock, PoisonError, RwLock, RwLockReadGuard};

use ratatui_core::style::{Color, Modifier, Style};
use serde::{Deserialize, Deserializer};
use syntect::highlighting::ThemeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Theme {
    pub(crate) syntax: SyntaxPalette,
    pub(crate) text: Color,
    pub(crate) bright: Color,
    pub(crate) dim: Color,
    pub(crate) accent: Color,
    pub(crate) ok: Color,
    pub(crate) warn: Color,
    pub(crate) error: Color,
    pub(crate) info: Color,
    pub(crate) agent: Color,
    pub(crate) band: Color,
    pub(crate) select: Color,
    pub(crate) added: Color,
    /// Behind the words that changed within an added line, and within a removed one.
    pub(crate) added_word: Color,
    pub(crate) removed: Color,
    pub(crate) removed_word: Color,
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
        let side = |accent, surface, word| DiffSide {
            code: fg(self.text).bg(surface),
            marker: fg(accent).bg(surface),
            changed: Style::new().bg(word),
        };
        DiffStyles {
            added: side(self.ok, self.added, self.added_word),
            removed: side(self.error, self.removed, self.removed_word),
            header: fg(self.dim),
        }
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
            (DEFAULT, include_str!("../../themes/default.toml")),
            ("dracula", include_str!("../../themes/dracula.toml")),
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
        if self.0.contains_key(name) {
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

    /// The names, with what each is, and which is in use.
    pub(crate) fn choices(&self) -> Vec<(String, String)> {
        let current = name();
        self.0
            .iter()
            .map(|(name, file)| {
                let now = if *name == current { " · now" } else { "" };
                (name.clone(), format!("{}{now}", file.description))
            })
            .collect()
    }

    pub(crate) fn resolve(&self, name: Option<&str>) -> Result<(Theme, String), String> {
        let name = name.unwrap_or(DEFAULT);
        let file = self.0.get(name).ok_or_else(|| {
            let names: Vec<&str> = self.0.keys().map(String::as_str).collect();
            format!("no theme {name}; there is {}", names.join(", "))
        })?;
        Ok((file.theme, name.to_owned()))
    }
}

/// The theme of a config that names none.
const DEFAULT: &str = "default";

static CURRENT: LazyLock<RwLock<(Theme, String)>> = LazyLock::new(|| {
    RwLock::new(
        Themes::default()
            .resolve(None)
            .expect("the default theme ships"),
    )
});

fn current() -> RwLockReadGuard<'static, (Theme, String)> {
    CURRENT.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn theme() -> Theme {
    current().0
}

pub(crate) fn name() -> String {
    current().1.clone()
}

pub(crate) fn set(theme: Theme, name: &str) {
    *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = (theme, name.to_owned());
}

/// The cursor of a field, a cell in the colours of its text swapped.
pub(crate) fn cursor() -> Style {
    text().add_modifier(Modifier::REVERSED)
}

pub(crate) fn fg(colour: Color) -> Style {
    Style::new().fg(colour)
}
pub(crate) fn dim() -> Style {
    fg(theme().dim)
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
            // What the terminal's own colours are on a dark one.
            let or = |color, own| if color == Color::Reset { own } else { color };
            let check = |ink, background, least| {
                let a = luminance(or(ink, Color::Rgb(0xe6, 0xed, 0xf3)));
                let b = luminance(or(background, Color::Rgb(0x0d, 0x11, 0x17)));
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(
                    ratio >= least,
                    "{name} {ink} on {background} has contrast {ratio:.2}"
                );
            };
            let surfaces = [t.answer, t.band, t.block, t.waiting];
            for surface in surfaces.into_iter().chain([t.select, t.added, t.removed]) {
                for ink in [t.text, t.bright, t.dim] {
                    check(ink, surface, 4.5);
                }
            }
            for surface in surfaces {
                for ink in [t.accent, t.code, t.info, t.agent, t.warn, t.error, t.ok] {
                    check(ink, surface, 3.5);
                }
            }
            let SyntaxPalette::Tokens(s) = t.syntax else {
                panic!("check preset syntax colours for {name}");
            };
            for surface in [t.added, t.added_word, t.removed, t.removed_word] {
                check(t.text, surface, 4.5);
                for ink in [s.keyword, s.string, s.literal, s.ty, s.function, s.support] {
                    check(ink, surface, 3.0);
                }
            }
            check(t.ok, t.added, 4.5);
            check(t.error, t.removed, 3.5);
        }
    }

    #[test]
    fn personal_files_join_the_registry_without_overriding_shipped_themes() {
        let dir = std::env::temp_dir().join(format!("rho-themes-{}", manifatura::new_id()));
        fs::create_dir(&dir).unwrap();
        let source = include_str!("../../themes/dracula.toml");
        for name in ["mine", "default", "dracula"] {
            fs::write(dir.join(format!("{name}.toml")), source).unwrap();
        }
        fs::write(dir.join("partial.toml"), "[theme]\nbase = 'dracula'").unwrap();
        let mut notices = Vec::new();
        let themes = Themes::load(&dir, &mut notices);
        assert_eq!(notices.len(), 3);
        assert_eq!(themes.resolve(None).unwrap().1, "default");
        assert_eq!(
            themes.resolve(Some("mine")).unwrap().0,
            themes.resolve(Some("dracula")).unwrap().0
        );
        assert_ne!(
            themes.resolve(Some("mine")).unwrap().0,
            themes.resolve(None).unwrap().0
        );
        assert!(themes.choices().iter().any(|(name, _)| name == "mine"));
        assert!(themes.resolve(Some("partial")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
