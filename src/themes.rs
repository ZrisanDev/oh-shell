//! Builtin theme gallery (F4 T2, S5).
//!
//! The settings panel's theme grid renders a swatch for each preset and, on
//! selection, hands the preset's four `[tokens]` colors to the config writer.
//! Both paths read this single table, so a swatch can never disagree with the
//! colors that get applied.
//!
//! The palettes are plain data (std only): each entry is that project's
//! official dark palette, and the first preset reproduces the built-in
//! `src/default_config.toml` look exactly.

/// One builtin theme: the four `[tokens]` colors the bar styles from.
///
/// `bg`, `fg`, `accent` and `hover` mirror the token names one-for-one; the
/// swatch renderer draws its preview chip from the same fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemePreset {
    pub name: &'static str,
    pub bg: &'static str,
    pub fg: &'static str,
    pub accent: &'static str,
    pub hover: &'static str,
}

/// The gallery, in display order. Tokyo Night first: it is the current
/// default and must match `src/default_config.toml`.
pub const PRESETS: &[ThemePreset] = &[
    ThemePreset {
        name: "Tokyo Night",
        bg: "#1a1b26",
        fg: "#c0caf5",
        accent: "#7aa2f7",
        hover: "#2f334d",
    },
    ThemePreset {
        name: "Catppuccin Mocha",
        bg: "#1e1e2e",
        fg: "#cdd6f4",
        accent: "#89b4fa",
        hover: "#313244",
    },
    ThemePreset {
        name: "Gruvbox Dark",
        bg: "#282828",
        fg: "#ebdbb2",
        accent: "#83a598",
        hover: "#3c3836",
    },
    ThemePreset {
        name: "Nord",
        bg: "#2e3440",
        fg: "#d8dee9",
        accent: "#88c0d0",
        hover: "#3b4252",
    },
    ThemePreset {
        name: "Rosé Pine",
        bg: "#191724",
        fg: "#e0def4",
        accent: "#c4a7e7",
        hover: "#26233a",
    },
];

/// Look a preset up by its display name, e.g. from a config or a click.
pub fn preset_by_name(name: &str) -> Option<&'static ThemePreset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

/// The preset's colors as `[tokens]` key/value pairs, in table order.
///
/// Keys use the exact spelling of the `[tokens]` table, so a consumer can
/// write them straight back into the document.
pub fn token_pairs(preset: &ThemePreset) -> [(&'static str, &'static str); 4] {
    [
        ("bg", preset.bg),
        ("fg", preset.fg),
        ("accent", preset.accent),
        ("hover", preset.hover),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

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
            for color in [preset.bg, preset.fg, preset.accent, preset.hover] {
                let parsed = parse_hex(color);
                assert!(
                    parsed.is_some(),
                    "{}: {:?} is not #rrggbb",
                    preset.name,
                    color
                );
            }
        }
    }

    #[test]
    fn token_pairs_uses_the_token_keys() {
        for preset in PRESETS {
            let pairs = token_pairs(preset);
            let keys: Vec<&str> = pairs.iter().map(|(key, _)| *key).collect();
            assert_eq!(keys, ["bg", "fg", "accent", "hover"], "{}", preset.name);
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
        for (key, value) in token_pairs(preset) {
            let found = configured
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str());
            assert_eq!(found, Some(value), "default_config.toml [{key}]");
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
