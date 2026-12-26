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

/// Opt-in notification-daemon settings (`[notifications]`).
///
/// The table is not part of the bar document model, so [`split_notifications`]
/// removes it before `config::Document` parses the rest and hands it back
/// separately. Default is off: the banner daemon must never appear unasked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NotificationsConfig {
    pub enabled: bool,
}

/// Resolved theme: every value the bar needs to style itself.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub bg: Rgba,
    pub fg: Rgba,
    pub accent: Rgba,
    pub hover: Rgba,
    pub chip: ChipStyle,
    pub island: IslandStyle,
    pub text: TextStyle,
    pub bar_height: u32,
    pub bar_gap: u32,
    /// `[notifications]` from the same source; set by [`Theme::from_toml`] and
    /// by `main` after it splits a user config.
    pub notifications: NotificationsConfig,
}

impl Default for Theme {
    fn default() -> Self {
        Self::tokyo_night()
    }
}

impl Theme {
    /// The F0 spike bar's exact values (Tokyo Night + quickshell geometry).
    pub fn tokyo_night() -> Self {
        Self {
            bg: Rgba::rgb(0x1a, 0x1b, 0x26),
            fg: Rgba::rgb(0xc0, 0xca, 0xf5),
            accent: Rgba::rgb(0x7a, 0xa2, 0xf7),
            hover: Rgba::rgb(0x2f, 0x33, 0x4d),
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
        }
    }

    /// Resolves the document's tokens over the built-in defaults.
    ///
    /// Token expressions are evaluated eagerly by [`Document::eval_context`],
    /// so a cycle or unknown reference is reported even when the token is not
    /// used by the theme.
    pub fn from_document(doc: &Document) -> Result<Self, ThemeError> {
        let ctx = doc.eval_context().map_err(ThemeError::Eval)?;
        let mut theme = Self::tokyo_night();
        theme.bar_height = doc.bar.height;
        theme.bar_gap = doc.bar.gap;

        if let Some(value) = ctx.token("bg") {
            theme.bg = color(value, "bg")?;
        }
        if let Some(value) = ctx.token("fg") {
            theme.fg = color(value, "fg")?;
        }
        if let Some(value) = ctx.token("accent") {
            theme.accent = color(value, "accent")?;
        }
        if let Some(value) = ctx.token("hover") {
            theme.hover = color(value, "hover")?;
        }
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
        let (doc, notifications) = parse_source(src)?;
        let mut theme = Self::from_document(&doc)?;
        theme.notifications = notifications;
        Ok(theme)
    }
}

/// Splits the optional `[notifications]` table out of a config source.
///
/// `config::Document` only knows the bar tables and rejects unknown top-level
/// keys, so the notifications table is parsed here and the remainder is
/// re-serialized for the document parser. Sources without the table are
/// returned untouched, preserving the original error locations.
pub fn split_notifications(
    source: &str,
) -> Result<(NotificationsConfig, String), ThemeError> {
    if !source.contains("notifications") {
        return Ok((NotificationsConfig::default(), source.to_string()));
    }
    let mut table: toml::Table = source.parse().map_err(|err: toml::de::Error| {
        ThemeError::Config(ConfigError::new(format!("invalid TOML: {}", err.message())))
    })?;
    let Some(value) = table.remove("notifications") else {
        return Ok((NotificationsConfig::default(), source.to_string()));
    };
    let notifications = notifications_from_toml(&value)?;
    let rest = toml::to_string(&table).map_err(|err| {
        ThemeError::Config(ConfigError::new(format!(
            "cannot re-serialize config without [notifications]: {err}"
        )))
    })?;
    Ok((notifications, rest))
}

fn notifications_from_toml(value: &toml::Value) -> Result<NotificationsConfig, ThemeError> {
    let table = value.as_table().ok_or_else(|| {
        ThemeError::Config(
            ConfigError::new(format!(
                "`notifications` must be a table, found {}",
                value.type_str()
            ))
            .at_path("notifications"),
        )
    })?;
    let mut config = NotificationsConfig::default();
    for (key, value) in table {
        let path = format!("notifications.{key}");
        match key.as_str() {
            "enabled" => {
                config.enabled = value.as_bool().ok_or_else(|| {
                    ThemeError::Config(
                        ConfigError::new(format!(
                            "`enabled` must be a boolean, found {}",
                            value.type_str()
                        ))
                        .at_path(&path),
                    )
                })?;
            }
            other => {
                return Err(ThemeError::Config(
                    ConfigError::new(format!(
                        "unknown notifications key `{other}` (valid: enabled)"
                    ))
                    .at_path(path),
                ));
            }
        }
    }
    Ok(config)
}

/// Parses a config source into the bar document plus its notification gate.
pub fn parse_source(source: &str) -> Result<(Document, NotificationsConfig), ThemeError> {
    let (notifications, rest) = split_notifications(source)?;
    let document = Document::parse(&rest).map_err(ThemeError::Config)?;
    Ok((document, notifications))
}

/// Parses the embedded default config (the notification table is split off).
pub fn default_document() -> Result<Document, ThemeError> {
    Ok(parse_source(DEFAULT_CONFIG)?.0)
}

/// Resolves the embedded default config into a theme.
pub fn default_theme() -> Result<Theme, ThemeError> {
    let (document, notifications) = parse_source(DEFAULT_CONFIG)?;
    let mut theme = Theme::from_document(&document)?;
    theme.notifications = notifications;
    Ok(theme)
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
    fn embedded_default_config_declares_the_four_bar_modules_and_slots() {
        let doc = default_doc();
        assert_eq!(doc.modules["workspaces"].kind, ModuleKind::Workspaces);
        assert_eq!(doc.modules["focused_app"].kind, ModuleKind::FocusedApp);
        assert_eq!(doc.modules["clock"].kind, ModuleKind::Clock);
        assert_eq!(doc.modules["tray"].kind, ModuleKind::Tray);

        let slots: Vec<Vec<&str>> = doc
            .slots
            .iter()
            .map(|slot| slot.modules.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            slots,
            vec![vec!["workspaces"], vec!["focused_app"], vec!["clock"], vec!["tray"]]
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
        // The rest of the document still parses after splitting the table.
        assert_eq!(theme.bar_height, 40);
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
