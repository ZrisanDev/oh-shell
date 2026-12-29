//! Theme tokens → concrete styles (F1 T3, S5).
//!
//! [`Theme::from_document`] resolves a parsed [`Document`] into the concrete
//! values the layout engine and renderer consume: Tokyo Night colors, chip and
//! island geometry, and the text metrics. Missing tokens fall back to the
//! built-in Tokyo Night defaults, while declared-but-wrong tokens are errors
//! (a color token must resolve to a color, a dimension to a number).
//!
//! The default look is not hardcoded only in Rust: [`DEFAULT_CONFIG`] embeds
//! `src/default_config.toml`, which is parsed by the same `config` code as any
//! user file. The Rust defaults exist so a partial user config still renders.

use std::fmt;

use crate::config::{ConfigError, Document, EvalError, TokenValue, Value};

/// The RGBA type shared with the config model. `render` draws with byte
/// arrays, so [`Rgba::to_hex`] and the channel fields convert losslessly.
pub use crate::config::Color as Rgba;

/// Opt-in notification-daemon settings from the document's `[notifications]`
/// table. Re-exported here so consumers keep using the theme entry point.
pub use crate::config::NotificationsConfig;

/// `[behavior]` switches from the same document (F6).
pub use crate::config::BehaviorConfig;

/// The built-in Tokyo Night config, embedded at compile time.
pub const DEFAULT_CONFIG: &str = include_str!("default_config.toml");

/// Chip geometry for workspace labels.
#[derive(Clone, Debug, PartialEq)]
pub struct ChipStyle {
    pub width: f32,
    pub height: f32,
    pub radius: f32,
    pub gap: f32,
}

/// Island (pill) geometry shared by every module.
#[derive(Clone, Debug, PartialEq)]
pub struct IslandStyle {
    pub y: f32,
    pub height: f32,
    pub radius: f32,
    /// Horizontal padding of the workspaces island (around the chip row).
    pub ws_padding: f32,
    /// Horizontal padding of a text island (each side).
    pub text_padding: f32,
}

/// Text metrics for the 12px bar labels.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    pub family: String,
    pub size: f32,
    pub line_height: f32,
}

/// Resolved theme: every value the bar needs to style itself.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub bg: Rgba,
    pub fg: Rgba,
    pub accent: Rgba,
    pub hover: Rgba,
    /// Urgency marker color (F7 S1: workspace attention dot).
    pub urgent: Rgba,
    /// Raised chip/card surface (F14): popup buttons, media transport
    /// chips. Defaults to [`hover`] so the classic dark look is unchanged.
    pub card: Rgba,
    /// Secondary (dim) text ink (F14): calendar weekday initials,
    /// notification timestamps and detail lines, the OSD's dim. Defaults
    /// to the readable 2/3-fg + 1/3-bg blend, never the hover fill (which
    /// vanishes on light surfaces like Caelestia Ink).
    pub muted: Rgba,
    /// Content drawn over an accent fill (F14): switch knobs in the on
    /// position. Defaults to [`fg`], exactly the pre-F14 drawing.
    pub on_accent: Rgba,
    pub chip: ChipStyle,
    pub island: IslandStyle,
    pub text: TextStyle,
    pub bar_height: u32,
    pub bar_gap: u32,
    /// `[notifications]` resolved from the same document.
    pub notifications: NotificationsConfig,
    /// `[behavior]` resolved from the same document.
    pub behavior: BehaviorConfig,
}

impl Default for Theme {
    fn default() -> Self {
        Self::tokyo_night()
    }
}

impl Theme {
    /// The F0 spike bar's exact values (Tokyo Night + quickshell geometry).
    ///
    /// The F14 contrast trio defaults reproduce the pre-F14 pixels exactly:
    /// `card` = hover fill, `on_accent` = fg, and `muted` = the 2/3 fg +
    /// 1/3 bg blend the OSD dim always used (#8990b0).
    pub fn tokyo_night() -> Self {
        Self {
            bg: Rgba::rgb(0x1a, 0x1b, 0x26),
            fg: Rgba::rgb(0xc0, 0xca, 0xf5),
            accent: Rgba::rgb(0x7a, 0xa2, 0xf7),
            hover: Rgba::rgb(0x2f, 0x33, 0x4d),
            urgent: Rgba::rgb(0xf7, 0x76, 0x8e),
            card: Rgba::rgb(0x2f, 0x33, 0x4d),
            muted: Rgba::rgb(0x89, 0x90, 0xb0),
            on_accent: Rgba::rgb(0xc0, 0xca, 0xf5),
            chip: ChipStyle { width: 26.0, height: 20.0, radius: 10.0, gap: 4.0 },
            island: IslandStyle {
                y: 5.0,
                height: 30.0,
                radius: 15.0,
                ws_padding: 10.0,
                text_padding: 14.0,
            },
            text: TextStyle {
                family: "Noto Sans".to_string(),
                size: 12.0,
                line_height: 16.0,
            },
            bar_height: 40,
            bar_gap: 10,
            notifications: NotificationsConfig::default(),
            behavior: BehaviorConfig::default(),
        }
    }

    /// Resolves the document's tokens over the built-in defaults.
    ///
    /// Token expressions are evaluated eagerly by [`Document::eval_context`],
    /// so a cycle or unknown reference is reported even when the token is not
    /// used by the theme. Absent contrast-trio members derive from the
    /// theme's OWN resolved colors (see [`blend`]), so a four-token custom
    /// theme gets its own card/dim/on-accent colors — never another
    /// theme's defaults.
    pub fn from_document(doc: &Document) -> Result<Self, ThemeError> {
        let ctx = doc.eval_context().map_err(ThemeError::Eval)?;
        let mut theme = Self::tokyo_night();
        theme.bar_height = doc.bar.height;
        theme.bar_gap = doc.bar.gap;
        theme.notifications = doc.notifications;
        theme.behavior = doc.behavior.clone();

        // The trio reads into locals first: derivation below needs the
        // FINAL resolved core colors, and each member derives only when
        // its token is absent.
        let mut card = None;
        let mut muted = None;
        let mut on_accent = None;
        if let Some(value) = ctx.token("bg") {
            theme.bg = color(value, "bg")?;
        }
        if let Some(value) = ctx.token("fg") {
            theme.fg = color(value, "fg")?;
        }
        if let Some(value) = ctx.token("accent") {
            theme.accent = color(value, "accent")?;
        }
        if let Some(value) = ctx.token("urgent") {
            theme.urgent = color(value, "urgent")?;
        }
        if let Some(value) = ctx.token("hover") {
            theme.hover = color(value, "hover")?;
        }
        if let Some(value) = ctx.token("card") {
            card = Some(color(value, "card")?);
        }
        if let Some(value) = ctx.token("muted") {
            muted = Some(color(value, "muted")?);
        }
        if let Some(value) = ctx.token("on_accent") {
            on_accent = Some(color(value, "on_accent")?);
        }
        theme.card = card.unwrap_or(theme.hover);
        theme.muted = muted.unwrap_or_else(|| blend(theme.fg, theme.bg));
        theme.on_accent = on_accent.unwrap_or(theme.fg);
        if let Some(value) = ctx.token("font") {
            theme.text.family = string(value, "font")?;
        }
        if let Some(value) = ctx.token("font_size") {
            theme.text.size = dimension(value, "font_size")?;
        }
        if let Some(value) = ctx.token("line_height") {
            theme.text.line_height = dimension(value, "line_height")?;
        }
        if let Some(value) = ctx.token("pill_radius") {
            theme.island.radius = dimension(value, "pill_radius")?;
        }
        if let Some(value) = ctx.token("chip_width") {
            theme.chip.width = dimension(value, "chip_width")?;
        }
        if let Some(value) = ctx.token("chip_height") {
            theme.chip.height = dimension(value, "chip_height")?;
        }
        if let Some(value) = ctx.token("chip_radius") {
            theme.chip.radius = dimension(value, "chip_radius")?;
        }
        if let Some(value) = ctx.token("chip_gap") {
            theme.chip.gap = dimension(value, "chip_gap")?;
        }
        if let Some(value) = ctx.token("island_y") {
            theme.island.y = dimension(value, "island_y")?;
        }
        if let Some(value) = ctx.token("island_height") {
            theme.island.height = dimension(value, "island_height")?;
        }
        if let Some(value) = ctx.token("ws_padding") {
            theme.island.ws_padding = dimension(value, "ws_padding")?;
        }
        if let Some(value) = ctx.token("text_padding") {
            theme.island.text_padding = dimension(value, "text_padding")?;
        }
        Ok(theme)
    }

    /// Convenience: parse TOML and resolve it.
    pub fn from_toml(src: &str) -> Result<Self, ThemeError> {
        let (doc, _) = parse_source(src)?;
        Self::from_document(&doc)
    }
}

/// Parses AND fully evaluates one config source: the document, the theme and
/// the module set must all agree, exactly like a live reload candidate. The one
/// validator every config writer uses, so a candidate that would be rejected on
/// reload can never replace the file in the first place.
pub fn evaluate_bar_config(source: &str) -> Result<crate::render::BarConfig, String> {
    let (document, notifications) =
        parse_source(source).map_err(|err| format!("invalid config: {err}"))?;
    let mut config =
        crate::render::BarConfig::new(document).map_err(|err| format!("invalid theme: {err}"))?;
    config.theme.notifications = notifications;
    if let Err(err) = crate::layout::ModuleSet::from_document(&config.document) {
        return Err(format!("invalid modules: {err}"));
    }
    Ok(config)
}

/// Parses a config source into the bar document plus its notification gate.
pub fn parse_source(source: &str) -> Result<(Document, NotificationsConfig), ThemeError> {
    let document = Document::parse(source).map_err(ThemeError::Config)?;
    let notifications = document.notifications;
    Ok((document, notifications))
}

/// Parses the embedded default config.
pub fn default_document() -> Result<Document, ThemeError> {
    Document::parse(DEFAULT_CONFIG).map_err(ThemeError::Config)
}

/// Resolves the embedded default config into a theme.
pub fn default_theme() -> Result<Theme, ThemeError> {
    Theme::from_document(&default_document()?)
}

/// The readable dim blend: 2/3 foreground over 1/3 background — the same
/// formula the bar's OSD dim has always used — forced opaque.
fn blend(fg: Rgba, bg: Rgba) -> Rgba {
    let mix = |a: u8, b: u8| (f32::from(a) * (2.0 / 3.0) + f32::from(b) * (1.0 / 3.0)).round() as u8;
    Rgba { r: mix(fg.r, bg.r), g: mix(fg.g, bg.g), b: mix(fg.b, bg.b), a: 0xff }
}

fn color(value: &TokenValue, token: &str) -> Result<Rgba, ThemeError> {
    value.as_color().ok_or_else(|| ThemeError::TypeMismatch {
        token: token.to_string(),
        expected: "color",
        found: value.type_name(),
    })
}

fn string(value: &TokenValue, token: &str) -> Result<String, ThemeError> {
    match value {
        Value::Str(text) => Ok(text.clone()),
        other => Err(ThemeError::TypeMismatch {
            token: token.to_string(),
            expected: "string",
            found: other.type_name(),
        }),
    }
}

fn number(value: &TokenValue, token: &str) -> Result<f64, ThemeError> {
    match value {
        Value::Num(number) if number.is_finite() => Ok(*number),
        Value::Num(_) => Err(ThemeError::Invalid {
            token: token.to_string(),
            problem: "must be a finite number".to_string(),
        }),
        other => Err(ThemeError::TypeMismatch {
            token: token.to_string(),
            expected: "number",
            found: other.type_name(),
        }),
    }
}

fn dimension(value: &TokenValue, token: &str) -> Result<f32, ThemeError> {
    let number = number(value, token)?;
    if number < 0.0 {
        return Err(ThemeError::Invalid {
            token: token.to_string(),
            problem: format!("must not be negative, found {number}"),
        });
    }
    Ok(number as f32)
}

/// A theme could not be resolved from a document.
#[derive(Clone, Debug, PartialEq)]
pub enum ThemeError {
    Config(ConfigError),
    Eval(EvalError),
    TypeMismatch { token: String, expected: &'static str, found: &'static str },
    Invalid { token: String, problem: String },
}

impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(err) => write!(f, "invalid config: {err}"),
            Self::Eval(err) => write!(f, "token evaluation failed: {err}"),
            Self::TypeMismatch { token, expected, found } => {
                write!(f, "token `{token}` must be a {expected}, found {found}")
            }
            Self::Invalid { token, problem } => write!(f, "token `{token}` {problem}"),
        }
    }
}

impl std::error::Error for ThemeError {}

impl From<ConfigError> for ThemeError {
    fn from(err: ConfigError) -> Self {
        Self::Config(err)
    }
}

impl From<EvalError> for ThemeError {
    fn from(err: EvalError) -> Self {
        Self::Eval(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModuleKind, Value};

    fn default_doc() -> Document {
        default_document().expect("embedded default config parses")
    }

    #[test]
    fn contrast_trio_defaults_preserve_the_tokyo_night_look() {
        // Card surfaces and on-accent content keep the EXACT colors the bar
        // drew before the trio existed (card == hover fill, on_accent == fg);
        // muted is the readable 2/3 fg + 1/3 bg blend the OSD already used —
        // pixel-for-pixel the OSD is unchanged.
        let t = Theme::tokyo_night();
        assert_eq!(t.card, t.hover);
        assert_eq!(t.on_accent, t.fg);
        assert_eq!(t.muted, Rgba::rgb(0x89, 0x90, 0xb0));
        assert_eq!(default_theme().expect("default theme").muted, t.muted);
    }

    #[test]
    fn contrast_trio_tokens_override_the_defaults() {
        let theme = Theme::from_toml(
            "[tokens]\ncard = \"#f8e7e4\"\nmuted = \"#76625f\"\non_accent = \"#fff8f6\"\n",
        )
        .expect("theme resolves");
        assert_eq!(theme.card, Rgba::rgb(0xf8, 0xe7, 0xe4));
        assert_eq!(theme.muted, Rgba::rgb(0x76, 0x62, 0x5f));
        assert_eq!(theme.on_accent, Rgba::rgb(0xff, 0xf8, 0xf6));
    }

    #[test]
    fn contrast_trio_wrong_type_is_an_error() {
        let err = Theme::from_toml("[tokens]\ncard = 3\n").expect_err("number is not a color");
        assert_eq!(
            err,
            ThemeError::TypeMismatch { token: "card".into(), expected: "color", found: "number" }
        );
        let err = Theme::from_toml("[tokens]\nmuted = 3\n").expect_err("number is not a color");
        assert_eq!(
            err,
            ThemeError::TypeMismatch { token: "muted".into(), expected: "color", found: "number" }
        );
        let err = Theme::from_toml("[tokens]\non_accent = true\n").expect_err("bool is not a color");
        assert_eq!(
            err,
            ThemeError::TypeMismatch { token: "on_accent".into(), expected: "color", found: "bool" }
        );
    }

    #[test]
    fn four_token_themes_derive_the_trio_from_their_own_colors() {
        // Verifier finding: from_document fell back to Tokyo Night's FIXED
        // trio, so a light four-token theme inherited dark chips and a dim
        // readable at only 2.92:1 on ink paper. Absent trio members derive
        // from the theme's OWN resolved colors.
        let theme = Theme::from_toml(
            "[tokens]\nbg = \"#fcf5f3\"\nfg = \"#251b1a\"\naccent = \"#8a4136\"\nhover = \"#f1dcd8\"\n",
        )
        .expect("ink core resolves");
        assert_eq!(theme.card, Rgba::rgb(0xf1, 0xdc, 0xd8), "card = this theme's hover");
        assert_eq!(theme.on_accent, Rgba::rgb(0x25, 0x1b, 0x1a), "on_accent = this theme's fg");
        assert_eq!(
            theme.muted,
            Rgba::rgb(0x6d, 0x64, 0x62),
            "muted = this theme's 2/3 fg + 1/3 bg blend"
        );

        // A DECLARED member never derives: only the omitted ones do, each
        // independently from the resolved colors.
        let partial = Theme::from_toml(
            "[tokens]\nbg = \"#fcf5f3\"\nfg = \"#251b1a\"\naccent = \"#8a4136\"\nhover = \"#f1dcd8\"\ncard = \"#f8e7e4\"\n",
        )
        .expect("partial trio resolves");
        assert_eq!(partial.card, Rgba::rgb(0xf8, 0xe7, 0xe4), "declared card stays");
        assert_eq!(partial.muted, Rgba::rgb(0x6d, 0x64, 0x62), "omitted muted derives");
        assert_eq!(partial.on_accent, Rgba::rgb(0x25, 0x1b, 0x1a), "omitted on_accent derives");
    }

    #[test]
    fn embedded_default_config_parses_with_tokyo_night_tokens() {
        let doc = default_doc();
        let ctx = doc.eval_context().expect("default tokens resolve");

        assert_eq!(ctx.token("bg"), Some(&Value::Color(Rgba::rgb(0x1a, 0x1b, 0x26))));
        assert_eq!(ctx.token("fg"), Some(&Value::Color(Rgba::rgb(0xc0, 0xca, 0xf5))));
        assert_eq!(ctx.token("accent"), Some(&Value::Color(Rgba::rgb(0x7a, 0xa2, 0xf7))));
        assert_eq!(ctx.token("hover"), Some(&Value::Color(Rgba::rgb(0x2f, 0x33, 0x4d))));
        assert_eq!(ctx.token("font"), Some(&Value::Str("Noto Sans".into())));
        assert_eq!(ctx.token("font_size"), Some(&Value::Num(12.0)));
        assert_eq!(ctx.token("chip_width"), Some(&Value::Num(26.0)));
        assert_eq!(ctx.token("chip_height"), Some(&Value::Num(20.0)));
        assert_eq!(ctx.token("pill_radius"), Some(&Value::Num(15.0)));

        assert_eq!(doc.bar.height, 40);
        assert_eq!(doc.bar.gap, 10);
    }

    #[test]
    fn embedded_default_config_declares_the_seven_bar_modules_and_slots() {
        let doc = default_doc();
        assert_eq!(doc.modules["workspaces"].kind, ModuleKind::Workspaces);
        assert_eq!(doc.modules["focused_app"].kind, ModuleKind::FocusedApp);
        assert_eq!(doc.modules["clock"].kind, ModuleKind::Clock);
        assert_eq!(doc.modules["notifications"].kind, ModuleKind::Notifications);
        // F10: the audio indicators join the right island by default, so
        // every new bar shows the two live chips without user setup.
        assert_eq!(doc.modules["audio"].kind, ModuleKind::Audio);
        // F11: the media island is slotted by default too — new bars show
        // the playing song without setup (S5's contract, applied to media).
        assert_eq!(doc.modules["media"].kind, ModuleKind::Media);
        assert!(doc.uses_kind(ModuleKind::Media), "slotted by default");
        assert_eq!(doc.modules["tray"].kind, ModuleKind::Tray);

        let slots: Vec<Vec<&str>> = doc
            .slots
            .iter()
            .map(|slot| slot.modules.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            slots,
            vec![
                vec!["workspaces"],
                vec!["focused_app"],
                vec!["media"],
                vec!["clock"],
                vec!["notifications", "audio", "tray"],
            ]
        );
    }

    #[test]
    fn default_theme_reproduces_the_current_bar_style() {
        let theme = default_theme().expect("default theme resolves");

        assert_eq!(theme.bg, Rgba::rgb(0x1a, 0x1b, 0x26));
        assert_eq!(theme.fg, Rgba::rgb(0xc0, 0xca, 0xf5));
        assert_eq!(theme.accent, Rgba::rgb(0x7a, 0xa2, 0xf7));
        assert_eq!(theme.hover, Rgba::rgb(0x2f, 0x33, 0x4d));

        assert_eq!(theme.chip.width, 26.0);
        assert_eq!(theme.chip.height, 20.0);
        assert_eq!(theme.chip.radius, 10.0);
        assert_eq!(theme.chip.gap, 4.0);
        assert_eq!(theme.island.y, 5.0);
        assert_eq!(theme.island.height, 30.0);
        assert_eq!(theme.island.radius, 15.0);
        assert_eq!(theme.island.ws_padding, 10.0);
        assert_eq!(theme.island.text_padding, 14.0);
        assert_eq!(theme.text.family, "Noto Sans");
        assert_eq!(theme.text.size, 12.0);
        assert_eq!(theme.bar_height, 40);
        assert_eq!(theme.bar_gap, 10);
    }

    #[test]
    fn tokens_override_defaults_and_bar_geometry_comes_from_the_document() {
        let theme = Theme::from_toml(
            "[tokens]\nbg = \"#000000\"\nchip_width = 30\nfont = \"Mono\"\n[bar]\nheight = 44\ngap = 6\n",
        )
        .expect("theme resolves");

        assert_eq!(theme.bg, Rgba::rgb(0, 0, 0));
        assert_eq!(theme.chip.width, 30.0);
        assert_eq!(theme.text.family, "Mono");
        assert_eq!(theme.bar_height, 44);
        assert_eq!(theme.bar_gap, 6);
        // Untouched tokens keep the Tokyo Night default.
        assert_eq!(theme.fg, Theme::tokyo_night().fg);
        assert_eq!(theme.chip.height, 20.0);
    }

    #[test]
    fn wrong_token_type_is_an_error() {
        let err = Theme::from_toml("[tokens]\nbg = 3\n").expect_err("number is not a color");
        assert_eq!(
            err,
            ThemeError::TypeMismatch {
                token: "bg".into(),
                expected: "color",
                found: "number"
            }
        );
        assert!(err.to_string().contains("token `bg`"), "{err}");

        let err = Theme::from_toml("[tokens]\nchip_width = \"wide\"\n")
            .expect_err("string is not a number");
        assert!(matches!(err, ThemeError::TypeMismatch { expected: "number", .. }));
    }

    #[test]
    fn negative_dimensions_are_rejected() {
        let err = Theme::from_toml("[tokens]\nchip_width = -1\n").expect_err("negative width");
        assert!(matches!(err, ThemeError::Invalid { .. }));
        assert!(err.to_string().contains("must not be negative"), "{err}");
    }

    #[test]
    fn notifications_are_off_by_default_and_true_is_accepted() {
        let default = Theme::from_toml("[tokens]\nbg = \"#000000\"\n").expect("theme");
        assert!(!default.notifications.enabled);

        let enabled = Theme::from_toml("[notifications]\nenabled = true\n").expect("theme");
        assert!(enabled.notifications.enabled);

        let disabled = Theme::from_toml("[notifications]\nenabled = false\n").expect("theme");
        assert!(!disabled.notifications.enabled);
    }

    #[test]
    fn embedded_default_config_keeps_notifications_off() {
        let theme = default_theme().expect("default theme");
        assert!(!theme.notifications.enabled);
        // The whole embedded document, including [notifications], parses.
        assert_eq!(theme.bar_height, 40);
    }

    #[test]
    fn full_document_with_notifications_parses_end_to_end() {
        let theme = Theme::from_toml(
            r##"
[tokens]
bg = "#000000"
font_size = 13

[module.clock]
type = "clock"
format = "%H:%M"

[bar]
height = 42

[[slot]]
modules = ["clock"]

[notifications]
enabled = true
"##,
        )
        .expect("full document parses without a notifications split");

        assert!(theme.notifications.enabled);
        assert_eq!(theme.bg, Rgba::rgb(0, 0, 0));
        assert_eq!(theme.text.size, 13.0);
        assert_eq!(theme.bar_height, 42);
    }

    #[test]
    fn invalid_notification_settings_are_errors() {
        let err = Theme::from_toml("[notifications]\nenabled = \"yes\"\n")
            .expect_err("string is not a bool");
        assert!(err.to_string().contains("notifications.enabled"), "{err}");

        let err = Theme::from_toml("[notifications]\nunknown = 1\n")
            .expect_err("unknown key");
        assert!(err.to_string().contains("unknown notifications key"), "{err}");

        let err = Theme::from_toml("notifications = 3\n").expect_err("not a table");
        assert!(err.to_string().contains("must be a table"), "{err}");
    }

    #[test]
    fn broken_token_expression_surfaces_the_eval_error() {
        let err = Theme::from_toml("[tokens]\nbg = \"${token.missing}\"\n")
            .expect_err("unknown token ref");
        assert!(matches!(err, ThemeError::Eval(EvalError::UnknownToken { .. })));
    }
}
