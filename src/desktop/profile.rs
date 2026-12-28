//! The Caelestia Ink desktop preset (F15 T1).
//!
//! [`CAELESTIA_INK`] is a ready-to-load TOML document: the seven upstream
//! Ink token colors (plus the rest of the Ink palette), the default bar
//! composition restated in Ink, and the `[desktop]` table with the
//! reference geometry. Nothing here is special at runtime — it is an
//! ordinary config document loaded through the normal `OH_SHELL_CONFIG`
//! flow; this module only embeds it so tests and later desktop tasks share
//! one canonical copy.

use crate::config::{ConfigError, Document};

/// The embedded Caelestia Ink preset (`src/caelestia_ink.toml`).
#[allow(dead_code)] // consumed starting T2 (frame geometry tasks load the preset)
pub const CAELESTIA_INK: &str = include_str!("../caelestia_ink.toml");

/// Parses the preset into a document (same path as any config file).
#[allow(dead_code)] // consumed starting T2 (frame geometry tasks load the preset)
pub fn document() -> Result<Document, ConfigError> {
    Document::parse(CAELESTIA_INK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Expr, Lit};
    use crate::layout;
    use crate::render;
    use crate::theme;

    #[test]
    fn the_preset_carries_the_reference_desktop_profile() {
        let doc = document().expect("the Ink preset parses");
        let desktop = &doc.desktop;
        assert!(desktop.enabled, "the preset enables the desktop profile");
        assert!(desktop.hot_edges);
        assert_eq!(desktop.rail.width, 60);
        // F16: the reference's fixed slots (logo, status, power, empty
        // workspace dots) stay on; the dashboard button is off — the
        // clock block carries the calendar now — and the layout chip
        // stays off (the shell has no layout state to show). No date by
        // default (the reference clock's showDate = false).
        assert_eq!(desktop.rail.logo, "distributor-logo-symbolic");
        assert!(!desktop.rail.dashboard);
        assert_eq!(desktop.rail.layout_code, "");
        assert!(!desktop.rail.show_date);
        assert!(desktop.rail.status);
        assert!(desktop.rail.power);
        assert_eq!(desktop.rail.min_workspaces, 5);
        // The rail's groups restate the reference entries order: logo,
        // workspaces, spacer, active window, spacer, tray, clock,
        // statusIcons, power — the spacers are the gaps between groups,
        // the logo tops the first group and status/power join the last.
        assert_eq!(
            desktop
                .rail
                .groups
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            ["workspaces", "window", "system"]
        );
        assert_eq!(desktop.rail.groups[0].modules, vec!["workspaces".to_string()]);
        assert_eq!(desktop.rail.groups[1].modules, vec!["focused_app".to_string()]);
        assert_eq!(
            desktop.rail.groups[2].modules,
            vec!["tray".to_string(), "clock".to_string()]
        );
        // Media stays out of the rail (it lives in the dashboard) and so
        // does the bell (the corner is the notification center); the
        // modules themselves stay declared and slotted horizontally.
        let rail_modules: Vec<&String> =
            desktop.rail.groups.iter().flat_map(|group| group.modules.iter()).collect();
        assert!(!rail_modules.contains(&&"media".to_string()));
        assert!(!rail_modules.contains(&&"notifications".to_string()));
        assert!(doc.modules.contains_key("media"));
        assert!(doc.modules.contains_key("notifications"));
        // The focused_app module keeps hide_empty = true: the horizontal
        // bar's behavior is unchanged (the rail always shows "Desktop").
        assert!(doc.modules.contains_key("focused_app"));
        assert_eq!(
            desktop.frame,
            crate::desktop::FrameConfig { border: 6, screen_radius: 12, drawer_radius: 25 }
        );
        assert_eq!(
            desktop.motion,
            crate::desktop::MotionConfig { open_ms: 420, close_ms: 240, leave_ms: 220 }
        );
        assert_eq!(desktop.fonts.sans, "Rubik");
        assert_eq!(desktop.fonts.mono, "Cascadia Code");
        assert_eq!(desktop.fonts.fallback, "Noto Sans");
    }

    #[test]
    fn the_preset_carries_the_seven_ink_tokens_verbatim() {
        let doc = document().expect("the Ink preset parses");
        let token = |name: &str| -> String {
            // [tokens] strings starting with `#` are parsed as colors (the
            // frozen model's rule), so the verbatim hex comes back via
            // `to_hex()`; plain strings stay strings.
            match doc.tokens.get(name) {
                Some(Expr::Lit(Lit::Color(color))) => color.to_hex(),
                Some(Expr::Lit(Lit::Str(text))) => text.clone(),
                other => panic!("token {name} is not a plain color or string: {other:?}"),
            }
        };
        // The seven theme colors, verbatim from upstream theme.rs.
        assert_eq!(token("bg"), "#fcf5f3", "SURFACE");
        assert_eq!(token("fg"), "#251b1a", "INK");
        assert_eq!(token("accent"), "#8a4136", "ACCENT");
        assert_eq!(token("hover"), "#f1dcd8", "HOVER");
        assert_eq!(token("card"), "#f8e7e4", "CARD");
        assert_eq!(token("muted"), "#76625f", "MUTED");
        assert_eq!(token("on_accent"), "#fff8f6", "ON_ACCENT");
        // A few of the extra Ink colors the preset also declares.
        assert_eq!(token("blush"), "#f6cfc8", "BLUSH");
        assert_eq!(token("accent_deep"), "#5c3431", "ACCENT_DEEP");
        assert_eq!(token("font"), "Rubik");
    }

    #[test]
    fn the_preset_resolves_through_the_whole_config_pipeline() {
        // Startup and reload share this pipeline: parse, theme resolution
        // and module-set validation must all accept the preset as one
        // document. Rail groups compose declared modules only.
        let (doc, _) = theme::parse_source(CAELESTIA_INK).expect("theme source parses");
        render::BarConfig::new(doc.clone()).expect("the preset resolves into a bar theme");
        layout::ModuleSet::from_document(&doc)
            .expect("the preset declares a valid module set");
        crate::desktop::validate_module_refs(&doc.desktop, &doc.modules)
            .expect("every rail group names a declared module");
    }
}
