//! Builtin theme gallery (F4 T2, S5).
//!
//! The settings panel's theme grid renders a swatch for each preset and, on
//! selection, hands the preset's seven `[tokens]` colors to the config
//! writer (the four core colors plus the contrast trio). Both paths read
//! this single table, so a swatch can never disagree with the colors that
//! get applied.
//!
//! The palettes are plain data (std only): each entry is that project's
//! official dark palette, and the first preset reproduces the built-in
//! `src/default_config.toml` look exactly.

/// One builtin theme: the `[tokens]` colors the bar styles from.
///
/// `bg`, `fg`, `accent` and `hover` mirror the token names one-for-one; the
/// swatch renderer draws its preview chip from the same fields. The optional
/// contrast trio (`card`, `muted`, `on_accent`) carries a theme's raised
/// surface, secondary-ink and on-accent colors: `None` derives them from the
/// four core colors (card → hover, on_accent → fg, muted → the readable
/// fg-over-bg blend the bar's dim text has always used), so the original
/// dark presets keep rendering exactly as before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemePreset {
    pub name: &'static str,
    pub bg: &'static str,
    pub fg: &'static str,
    pub accent: &'static str,
    pub hover: &'static str,
    /// Raised chip/card surface. `None` = [`Self::hover`].
    pub card: Option<&'static str>,
    /// Secondary (dim) text ink. `None` = the fg/bg blend.
    pub muted: Option<&'static str>,
    /// Content drawn over an accent fill. `None` = [`Self::fg`].
    pub on_accent: Option<&'static str>,
}

/// The gallery, in display order. Tokyo Night first: it is the current
/// default and must match `src/default_config.toml`. Caelestia Ink last:
/// the light paper-and-ink palette, every value taken verbatim from the
/// upstream `desktops/caelestia-ink/src/theme.rs`.
pub const PRESETS: &[ThemePreset] = &[
    ThemePreset {
        name: "Tokyo Night",
        bg: "#1a1b26",
        fg: "#c0caf5",
        accent: "#7aa2f7",
        hover: "#2f334d",
        card: None,
        muted: None,
        on_accent: None,
    },
    ThemePreset {
        name: "Catppuccin Mocha",
        bg: "#1e1e2e",
        fg: "#cdd6f4",
        accent: "#89b4fa",
        hover: "#313244",
        card: None,
        muted: None,
        on_accent: None,
    },
    ThemePreset {
        name: "Gruvbox Dark",
        bg: "#282828",
        fg: "#ebdbb2",
        accent: "#83a598",
        hover: "#3c3836",
        card: None,
        muted: None,
        on_accent: None,
    },
    ThemePreset {
        name: "Nord",
        bg: "#2e3440",
        fg: "#d8dee9",
        accent: "#88c0d0",
        hover: "#3b4252",
        card: None,
        muted: None,
        on_accent: None,
    },
    ThemePreset {
        name: "Rosé Pine",
        bg: "#191724",
        fg: "#e0def4",
        accent: "#c4a7e7",
        hover: "#26233a",
        card: None,
        muted: None,
        on_accent: None,
    },
    ThemePreset {
        name: "Caelestia Ink",
        bg: "#fcf5f3",
        fg: "#251b1a",
        accent: "#8a4136",
        hover: "#f1dcd8",
        card: Some("#f8e7e4"),
        muted: Some("#76625f"),
        on_accent: Some("#fff8f6"),
    },
];

/// Look a preset up by its display name, e.g. from a config or a click.
pub fn preset_by_name(name: &str) -> Option<&'static ThemePreset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

/// The preset's colors as `[tokens]` key/value pairs, in table order.
///
/// Keys use the exact spelling of the `[tokens]` table, so a consumer can
/// write them straight back into the document. The four core colors come
/// straight from the preset; the contrast trio is either the declared hex
/// or the derived default, so applying ANY preset leaves no stale colors
/// behind (Ink → Tokyo Night must not keep a light card on a dark bar).
pub fn token_pairs(preset: &ThemePreset) -> Vec<(&'static str, String)> {
    vec![
        ("bg", preset.bg.to_string()),
        ("fg", preset.fg.to_string()),
        ("accent", preset.accent.to_string()),
        ("hover", preset.hover.to_string()),
        ("card", preset.card.unwrap_or(preset.hover).to_string()),
        (
            "muted",
            match preset.muted {
                Some(hex) => hex.to_string(),
                None => blend_hex(preset.fg, preset.bg),
            },
        ),
        ("on_accent", preset.on_accent.unwrap_or(preset.fg).to_string()),
    ]
}

/// The readable dim blend: 2/3 foreground over 1/3 background, the exact
/// formula the bar's OSD dim already uses, hex-encoded for `[tokens]`.
fn blend_hex(fg: &str, bg: &str) -> String {
    // `#rrggbb` -> three channels; the presets are unit-tested valid.
    let channels = |hex: &str| -> [u8; 3] {
        let digits = hex.strip_prefix('#').expect("preset color has a leading #");
        [
            u8::from_str_radix(&digits[0..2], 16).expect("preset color is hex"),
            u8::from_str_radix(&digits[2..4], 16).expect("preset color is hex"),
            u8::from_str_radix(&digits[4..6], 16).expect("preset color is hex"),
        ]
    };
    let (fg, bg) = (channels(fg), channels(bg));
    let mix = |i: usize| {
        (f32::from(fg[i]) * (2.0 / 3.0) + f32::from(bg[i]) * (1.0 / 3.0)).round() as u8
    };
    format!("#{:02x}{:02x}{:02x}", mix(0), mix(1), mix(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Color;

    /// The built-in config, embedded from the same file the binary ships.
    const DEFAULT_CONFIG: &str = include_str!("default_config.toml");

    /// Parse a `#rrggbb` string into its three channels, or `None`.
    fn parse_hex(value: &str) -> Option<[u8; 3]> {
        let digits = value.strip_prefix('#')?;
        if digits.len() != 6 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).ok();
        Some([channel(0)?, channel(2)?, channel(4)?])
    }

    /// The `[tokens]` table of the embedded default config as key/value pairs.
    ///
    /// Hand-rolled instead of pulling in a TOML parser: the test only needs the
    /// flat `key = "value"` lines of that one table.
    fn default_tokens() -> Vec<(String, String)> {
        let mut tokens = Vec::new();
        let mut in_tokens = false;
        for line in DEFAULT_CONFIG.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_tokens = line == "[tokens]";
                continue;
            }
            if !in_tokens || line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            if let Some(value) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
                tokens.push((key.trim().to_string(), value.to_string()));
            }
        }
        tokens
    }

    #[test]
    fn every_preset_color_is_valid_hex() {
        for preset in PRESETS {
            let declared = [
                ("bg", Some(preset.bg)),
                ("fg", Some(preset.fg)),
                ("accent", Some(preset.accent)),
                ("hover", Some(preset.hover)),
                ("card", preset.card),
                ("muted", preset.muted),
                ("on_accent", preset.on_accent),
            ];
            for (key, color) in declared.into_iter().filter_map(|(key, hex)| hex.map(|c| (key, c)))
            {
                let parsed = parse_hex(color);
                assert!(
                    parsed.is_some(),
                    "{} {key}: {:?} is not #rrggbb",
                    preset.name,
                    color
                );
            }
            // The derived trio must be valid hex too: apply_theme writes it.
            for (key, value) in token_pairs(preset) {
                assert!(parse_hex(&value).is_some(), "{} {key}: {value}", preset.name);
            }
        }
    }

    /// Resolves a preset's effective palette against a resolved Theme.
    fn theme_field(theme: &crate::theme::Theme, key: &str) -> Color {
        match key {
            "bg" => theme.bg,
            "fg" => theme.fg,
            "accent" => theme.accent,
            "hover" => theme.hover,
            "card" => theme.card,
            "muted" => theme.muted,
            "on_accent" => theme.on_accent,
            other => panic!("not a theme color key: {other}"),
        }
    }

    /// token_pairs → apply_theme → Theme::from_toml must resolve EVERY
    /// effective preset color exactly (write path and read path agree).
    fn assert_preset_resolves(text: &str, preset: &ThemePreset, label: &str) {
        let theme = crate::theme::Theme::from_toml(text).expect("round trip resolves");
        for (key, value) in token_pairs(preset) {
            let expected = Color::parse_hex(&value).expect("preset hex");
            assert_eq!(theme_field(&theme, key), expected, "{label} [{key}]");
        }
    }

    #[test]
    fn presets_round_trip_through_the_config_and_derive_independently() {
        let ink = preset_by_name("Caelestia Ink").expect("ink preset");

        // Ink → file → Theme: every color, including the trio, resolves to
        // exactly what the preset says.
        let text = crate::settings::apply_theme("[tokens]\nfont_size = 12\n", &token_pairs(ink))
            .expect("ink palette applies");
        assert_preset_resolves(&text, ink, "ink round trip");

        // Ink → dark: applying Tokyo Night OVER the ink config must leave
        // no ink residue in any resolved color.
        let tn = preset_by_name("Tokyo Night").expect("tokyo night preset");
        let dark = crate::settings::apply_theme(&text, &token_pairs(tn)).expect("dark applies");
        assert_preset_resolves(&dark, tn, "ink → dark round trip");

        // A config missing INDIVIDUAL trio lines derives exactly those from
        // the resolved colors; the declared ones stay verbatim. Ink minus
        // muted: the blend of ink fg over ink paper (#6d6362), readable.
        let partial: Vec<_> =
            token_pairs(ink).into_iter().filter(|(key, _)| *key != "muted").collect();
        let text = crate::settings::apply_theme("[tokens]\n", &partial).expect("partial applies");
        let theme = crate::theme::Theme::from_toml(&text).expect("resolves");
        let hex = |value: &str| Color::parse_hex(value).expect("test hex");
        assert_eq!(theme.muted, hex("#6d6462"), "omitted muted derives from resolved colors");
        assert_eq!(theme.card, hex("#f8e7e4"), "declared card stays");
        assert_eq!(theme.on_accent, hex("#fff8f6"), "declared on_accent stays");
    }

    #[test]
    fn caelestia_ink_preset_carries_the_verified_upstream_palette() {
        // Every value verbatim from crabshell's
        // desktops/caelestia-ink/src/theme.rs (F14 T1 verification).
        let ink = preset_by_name("Caelestia Ink").expect("ink preset in the gallery");
        assert_eq!(ink.bg, "#fcf5f3", "SURFACE");
        assert_eq!(ink.fg, "#251b1a", "INK");
        assert_eq!(ink.accent, "#8a4136", "ACCENT");
        assert_eq!(ink.hover, "#f1dcd8", "HOVER");
        assert_eq!(ink.card, Some("#f8e7e4"), "CARD");
        assert_eq!(ink.muted, Some("#76625f"), "MUTED");
        assert_eq!(ink.on_accent, Some("#fff8f6"), "ON_ACCENT");
    }

    #[test]
    fn token_pairs_cover_the_contrast_trio_with_derived_defaults() {
        // Ink declares all seven from upstream (four core + the trio).
        let ink = preset_by_name("Caelestia Ink").expect("ink preset");
        let value = |key: &str| {
            token_pairs(ink)
                .into_iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value)
                .expect("pair present")
        };
        assert_eq!(value("card"), "#f8e7e4");
        assert_eq!(value("muted"), "#76625f");
        assert_eq!(value("on_accent"), "#fff8f6");

        // A dark preset with no declared trio derives card from hover,
        // on_accent from fg and muted from the readable fg/bg blend — so
        // applying it can never leave a light surface on a dark bar.
        let tn = preset_by_name("Tokyo Night").expect("tokyo night preset");
        let value = |key: &str| {
            token_pairs(tn)
                .into_iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value)
                .expect("pair present")
        };
        assert_eq!(value("card"), tn.hover);
        assert_eq!(value("on_accent"), tn.fg);
        assert_eq!(value("muted"), "#8990b0", "2/3 fg + 1/3 bg, the OSD dim blend");
    }

    #[test]
    fn token_pairs_uses_the_token_keys() {
        for preset in PRESETS {
            let pairs = token_pairs(preset);
            let keys: Vec<&str> = pairs.iter().map(|(key, _)| *key).collect();
            assert_eq!(
                keys,
                ["bg", "fg", "accent", "hover", "card", "muted", "on_accent"],
                "{}",
                preset.name
            );
            assert_eq!(pairs[0].1, preset.bg);
            assert_eq!(pairs[1].1, preset.fg);
            assert_eq!(pairs[2].1, preset.accent);
            assert_eq!(pairs[3].1, preset.hover);
        }
    }

    #[test]
    fn tokyo_night_matches_the_default_config() {
        let preset = preset_by_name("Tokyo Night").expect("Tokyo Night preset");
        let configured = default_tokens();
        // The embedded file carries the four core colors only: the contrast
        // trio is derived (see token_pairs) and stays out of the file so the
        // Rust defaults remain the single source for it.
        for (key, value) in token_pairs(preset).into_iter().take(4) {
            let found = configured
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str());
            assert_eq!(found, Some(value.as_str()), "default_config.toml [{key}]");
        }
    }

    #[test]
    fn preset_by_name_round_trips_and_rejects_unknown_names() {
        for preset in PRESETS {
            let found = preset_by_name(preset.name).expect("preset by its own name");
            assert_eq!(found, preset);
        }
        assert!(preset_by_name("No Such Theme").is_none());
        assert!(preset_by_name("").is_none());
    }

    #[test]
    fn preset_names_are_unique() {
        for (i, a) in PRESETS.iter().enumerate() {
            for b in &PRESETS[i + 1..] {
                assert_ne!(a.name, b.name, "duplicate preset name");
            }
        }
    }
}
