//! Colours. Choose a built-in theme or define one under `[themes.<name>]` in the config,
//! overriding colours on a built-in base:
//!
//! ```toml
//! theme = "mine"
//!
//! [themes.mine]
//! base = "dark"
//! accent = "#7fb4ff"
//! ```
//!
//! Without `theme`, rho picks `dark` or `light` from the terminal's background when the terminal says
//! (`COLORFGBG`), else `dark`. `/theme` switches; lines already in the scrollback keep the colours they had.

use std::collections::BTreeMap;
use std::sync::RwLock;

use ratatui::style::{Color, Modifier, Style};

/// The colours of one theme. `None` for `dim` leaves secondary text in the body colour: rho never uses the
/// terminal's faint mode, which many terminals draw too pale to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Theme {
    pub(crate) syntax: SyntaxPalette,
    /// Body text, and the brightest text: the answer, your messages.
    pub(crate) text: Color,
    pub(crate) bright: Color,
    pub(crate) dim: Option<Color>,
    /// rho's own colour: the prompt, what is selected, what asks for you.
    pub(crate) accent: Color,
    pub(crate) ok: Color,
    pub(crate) warn: Color,
    pub(crate) error: Color,
    /// Reads and searches, skills.
    pub(crate) info: Color,
    /// Subagents and the plan.
    pub(crate) agent: Color,
    /// Behind your messages, the selected row, added and removed lines; rules between parts of the pane.
    pub(crate) band: Color,
    pub(crate) select: Color,
    pub(crate) added: Color,
    pub(crate) removed: Color,
    pub(crate) rule: Color,
    /// Behind a block in the transcript, the answer's block, and a block that waits for you.
    pub(crate) block: Color,
    pub(crate) answer: Color,
    pub(crate) waiting: Color,
    /// Code and paths in prose.
    pub(crate) code: Color,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyntaxPalette {
    TrueColor(&'static str),
    Dracula,
    Terminal,
}

impl SyntaxPalette {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::TrueColor(name) => name,
            Self::Terminal | Self::Dracula => "base16-ocean.dark",
        }
    }
}

/// Inks supplied by a preset, before they are assigned to UI roles.
struct Palette {
    foreground: Color,
    strong: Color,
    muted: Color,
    gold: Color,
    green: Color,
    amber: Color,
    red: Color,
    blue: Color,
    purple: Color,
    code: Color,
}

struct Surfaces {
    band: Color,
    select: Color,
    added: Color,
    removed: Color,
    rule: Color,
    block: Color,
    answer: Color,
    waiting: Color,
}

impl Palette {
    const fn roles(self, surfaces: Surfaces, syntax: SyntaxPalette) -> Theme {
        Theme {
            syntax,
            text: self.foreground,
            bright: self.strong,
            dim: Some(self.muted),
            accent: self.gold,
            ok: self.green,
            warn: self.amber,
            error: self.red,
            info: self.blue,
            agent: self.purple,
            code: self.code,
            band: surfaces.band,
            select: surfaces.select,
            added: surfaces.added,
            removed: surfaces.removed,
            rule: surfaces.rule,
            block: surfaces.block,
            answer: surfaces.answer,
            waiting: surfaces.waiting,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DiffSide {
    pub(crate) code: Style,
    pub(crate) marker: Style,
}

pub(crate) struct DiffStyles {
    pub(crate) added: DiffSide,
    pub(crate) removed: DiffSide,
    pub(crate) header: Style,
}

impl Theme {
    pub(crate) fn token_ink(self, color: syntect::highlighting::Color) -> Color {
        if let SyntaxPalette::TrueColor(_) = self.syntax {
            return Color::Rgb(color.r, color.g, color.b);
        }
        // Base16 Ocean assigns these swatches to token classes. Remap those classes
        // rather than approximating colours by RGB distance.
        let dracula = self.syntax == SyntaxPalette::Dracula;
        match [color.r, color.g, color.b] {
            [0xa3, 0xbe, 0x8c] if dracula => rgb(0xf1fa8c), // string
            [0xd0, 0x87, 0x70] if dracula => self.accent,   // numeric literal
            [0xeb, 0xcb, 0x8b] if dracula => self.info,     // type
            [0x8f, 0xa1, 0xb3] if dracula => self.ok,       // function
            [0xb4, 0x8e, 0xad] => self.agent,               // keyword
            [0xa3, 0xbe, 0x8c] => self.ok,                  // string
            [0xd0, 0x87, 0x70] | [0xeb, 0xcb, 0x8b] => self.warn, // literal or type
            [0x8f, 0xa1, 0xb3] | [0x96, 0xb5, 0xb4] => self.code, // function or support
            [0x65, 0x73, 0x7e] => self.dim.unwrap_or(self.text), // comment
            _ => self.text,
        }
    }

    pub(crate) fn diff(&self) -> DiffStyles {
        let side = |accent, surface| DiffSide {
            code: fg(self.text).bg(surface),
            marker: fg(accent).bg(surface),
        };
        DiffStyles {
            added: side(self.ok, self.added),
            removed: side(self.error, self.removed),
            header: fg(self.dim.unwrap_or(self.text)),
        }
    }
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const DARK: Theme = Palette {
    foreground: rgb(0xd4d5d1),
    strong: rgb(0xf2f2ee),
    muted: rgb(0x9a9da2),
    gold: rgb(0xd7b45a),
    green: rgb(0x8cc17c),
    amber: rgb(0xe5c07b),
    red: rgb(0xe0736b),
    blue: rgb(0x7aa6da),
    purple: rgb(0xc397d8),
    code: rgb(0xe2c08d),
}
.roles(
    Surfaces {
        band: rgb(0x222429),
        select: rgb(0x2a2b31),
        added: rgb(0x1b3022),
        removed: rgb(0x3a1f22),
        rule: rgb(0x34353a),
        block: rgb(0x1b1c20),
        answer: rgb(0x1e2024),
        waiting: rgb(0x221e14),
    },
    SyntaxPalette::TrueColor("base16-ocean.dark"),
);

const LIGHT: Theme = Palette {
    foreground: rgb(0x22211d),
    strong: rgb(0x000000),
    muted: rgb(0x66645d),
    gold: rgb(0x9c4124),
    green: rgb(0x2f7d3e),
    amber: rgb(0x9a5b00),
    red: rgb(0xb3362f),
    blue: rgb(0x2554c7),
    purple: rgb(0x6a45b8),
    code: rgb(0x8a4b00),
}
.roles(
    Surfaces {
        band: rgb(0xece8df),
        select: rgb(0xe2ddd1),
        added: rgb(0xe3f1e4),
        removed: rgb(0xf8e1df),
        rule: rgb(0xdcd7cb),
        block: rgb(0xf3f0e8),
        answer: rgb(0xf6f4ee),
        waiting: rgb(0xf7ead2),
    },
    SyntaxPalette::TrueColor("InspiredGitHub"),
);

const CHARCOAL: Theme = Theme {
    block: rgb(0x2c2e39),
    band: rgb(0x20212a),
    added: rgb(0x233821),
    removed: rgb(0x361f21),
    select: rgb(0x393c49),
    dim: Some(rgb(0xacadba)),
    syntax: SyntaxPalette::TrueColor("base16-mocha.dark"),
    ..DARK
};

const DRACULA: Theme = Palette {
    foreground: rgb(0xf8f8f2),
    strong: rgb(0xffffff),
    muted: rgb(0x919dc4),
    gold: rgb(0xbd93f9),
    green: rgb(0x50fa7b),
    amber: rgb(0xffb86c),
    red: rgb(0xff5555),
    blue: rgb(0x8be9fd),
    purple: rgb(0xff79c6),
    code: rgb(0x8be9fd),
}
.roles(
    Surfaces {
        band: rgb(0x21222c),
        select: rgb(0x44475a),
        added: rgb(0x24382f),
        removed: rgb(0x412b36),
        rule: rgb(0x6272a4),
        block: rgb(0x282a36),
        answer: rgb(0x252631),
        waiting: rgb(0x383043),
    },
    SyntaxPalette::Dracula,
);

const TERMINAL: Theme = Palette {
    foreground: Color::Reset,
    strong: Color::Reset,
    muted: Color::DarkGray,
    gold: Color::Yellow,
    green: Color::Green,
    amber: Color::Yellow,
    red: Color::Red,
    blue: Color::Blue,
    purple: Color::Magenta,
    code: Color::Cyan,
}
.roles(
    Surfaces {
        band: Color::Reset,
        select: Color::DarkGray,
        added: Color::Black,
        removed: Color::Black,
        rule: Color::DarkGray,
        block: Color::Reset,
        answer: Color::Reset,
        waiting: Color::Reset,
    },
    SyntaxPalette::Terminal,
);

/// The built-in themes, with what each is for.
pub(crate) const BUILT_IN: [(&str, &str); 5] = [
    ("charcoal", "charcoal file cards with muted diff tints"),
    ("dark", "warm greys on a dark terminal"),
    (
        "dracula",
        "violet accents and Dracula syntax on dark surfaces",
    ),
    ("light", "ink on a light terminal"),
    ("terminal", "your terminal's own sixteen colours"),
];

static CURRENT: RwLock<(Theme, String)> = RwLock::new((DARK, String::new()));

/// The theme in use.
pub(crate) fn theme() -> Theme {
    CURRENT.read().map_or(DARK, |current| current.0)
}

/// The name of the theme in use.
pub(crate) fn name() -> String {
    CURRENT
        .read()
        .map(|current| current.1.clone())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "dark".to_owned())
}

/// Whether the terminal says its background is light.
fn light_terminal() -> bool {
    let background = std::env::var("COLORFGBG").unwrap_or_default();
    matches!(background.rsplit(';').next(), Some("7" | "15"))
}

/// The terminal's own colours. Grey is its colour 8 on a dark background; on a light one, where colour 8 is
/// hard to read, secondary text keeps the body colour.
fn terminal() -> Theme {
    let mut theme = TERMINAL;
    if light_terminal() {
        theme.dim = None;
        theme.added = Color::Gray;
        theme.removed = Color::Gray;
    }
    theme
}

/// Your themes, from `[themes]`: a base and colours over it.
pub(crate) type Themes = BTreeMap<String, BTreeMap<String, String>>;

/// The theme called `name`, built in or yours; no name picks dark or light for the terminal.
pub(crate) fn resolve(name: Option<&str>, yours: &Themes) -> Result<(Theme, String), String> {
    let name = match name {
        Some(name) => name.to_owned(),
        None if light_terminal() => "light".to_owned(),
        None => "dark".to_owned(),
    };
    let builtin = |base: &str| match base {
        "charcoal" => Some(CHARCOAL),
        "dark" => Some(DARK),
        "dracula" => Some(DRACULA),
        "light" => Some(LIGHT),
        "terminal" => Some(terminal()),
        _ => None,
    };
    if let Some(theme) = builtin(&name) {
        return Ok((theme, name));
    }
    let Some(colours) = yours.get(&name) else {
        return Err(format!(
            "no theme {name}: use a built-in theme or one under [themes]"
        ));
    };
    let base = colours.get("base").map_or("dark", String::as_str);
    let mut theme = builtin(base)
        .ok_or_else(|| format!("theme {name}: base {base} is not a built-in theme"))?;
    for (key, value) in colours {
        if key == "base" {
            continue;
        }
        let colour = parse_colour(value).ok_or_else(|| {
            format!(
                "theme {name}: {key} = \"{value}\" is not a colour like \"#e3a857\" or \"yellow\""
            )
        })?;
        let slot = match key.as_str() {
            "text" => &mut theme.text,
            "bright" => &mut theme.bright,
            "dim" => {
                theme.dim = Some(colour);
                continue;
            }
            "accent" => &mut theme.accent,
            "ok" => &mut theme.ok,
            "warn" => &mut theme.warn,
            "error" => &mut theme.error,
            "info" => &mut theme.info,
            "agent" => &mut theme.agent,
            "band" => &mut theme.band,
            "select" => &mut theme.select,
            "added" => &mut theme.added,
            "removed" => &mut theme.removed,
            "rule" => &mut theme.rule,
            "block" => &mut theme.block,
            "answer" => &mut theme.answer,
            "waiting" => &mut theme.waiting,
            "code" => &mut theme.code,
            other => return Err(format!("theme {name}: no colour {other}")),
        };
        *slot = colour;
    }
    Ok((theme, name))
}

/// `#rrggbb`, or a terminal colour by name (`yellow`, `bright-blue`, `reset`).
fn parse_colour(text: &str) -> Option<Color> {
    if let Some(hex) = text.strip_prefix('#') {
        return (hex.len() == 6)
            .then(|| u32::from_str_radix(hex, 16).ok())
            .flatten()
            .map(rgb);
    }
    text.to_lowercase()
        .replace(['-', ' ', '_'], "")
        .parse()
        .ok()
}

/// Uses `theme`, named `name`, from now on.
pub(crate) fn set(theme: Theme, name: &str) {
    if let Ok(mut current) = CURRENT.write() {
        *current = (theme, name.to_owned());
    }
}

pub(crate) fn fg(colour: Color) -> Style {
    Style::new().fg(colour)
}

/// Text that matters less: counts, times, hints. A colour, never the terminal's faint mode.
pub(crate) fn dim() -> Style {
    match theme().dim {
        Some(colour) => fg(colour),
        None => fg(theme().text),
    }
}

pub(crate) fn accent() -> Style {
    fg(theme().accent).add_modifier(Modifier::BOLD)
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

    #[test]
    fn a_theme_of_yours_changes_colours_over_its_base() {
        let yours: Themes = BTreeMap::from([(
            "mine".to_string(),
            BTreeMap::from([
                ("base".to_string(), "light".to_string()),
                ("accent".to_string(), "#7fb4ff".to_string()),
                ("ok".to_string(), "bright-green".to_string()),
                ("added".to_string(), "#dcefe1".to_string()),
            ]),
        )]);
        let (theme, name) = resolve(Some("mine"), &yours).unwrap();
        assert_eq!(name, "mine");
        assert_eq!(theme.accent, Color::Rgb(0x7f, 0xb4, 0xff));
        assert_eq!(theme.ok, Color::LightGreen);
        assert_eq!(theme.text, LIGHT.text);
        let added = theme.diff().added;
        assert_eq!(added.code, fg(LIGHT.text).bg(rgb(0xdcefe1)));
        assert_eq!(added.marker, fg(Color::LightGreen).bg(rgb(0xdcefe1)));
        assert_eq!(
            resolve(Some("terminal"), &yours).unwrap().0.accent,
            TERMINAL.accent
        );
        assert!(resolve(Some("nope"), &yours).is_err());
        let wrong: Themes = BTreeMap::from([(
            "bad".to_string(),
            BTreeMap::from([("accent".to_string(), "#12".to_string())]),
        )]);
        assert!(resolve(Some("bad"), &wrong).unwrap_err().contains("accent"));
    }
}
