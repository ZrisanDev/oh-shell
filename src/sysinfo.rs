//! F17 T12 S16: the user card's real data — distro, compositor, uptime
//! and the `~/.face` avatar.
//!
//! Every reader is bounded and honest: a missing file or an unparsable
//! value surfaces as `None` and the dashboard draws its dash, never an
//! invented figure. Nothing here writes; the readers run off the UI
//! thread only where a real file decode is involved (the avatar), and
//! the tiny text files (`/etc/os-release`, `/proc/uptime`) are read on
//! the dashboard tick like the clock's own strings — one syscall each.

/// The distro's human name: `/etc/os-release`'s `PRETTY_NAME`, falling
/// back to `NAME`. A file without either (or absent) is `None`.
pub fn distro_name(os_release: &str) -> Option<String> {
    let value = |key: &str| -> Option<String> {
        os_release.lines().find_map(|line| {
            let (name, rest) = line.split_once('=')?;
            let name = name.trim();
            if name != key {
                return None;
            }
            Some(unquote(rest))
        })
    };
    value("PRETTY_NAME").or_else(|| value("NAME")).filter(|name| !name.is_empty())
}

/// Drops one layer of matching quotes (os-release values are quoted).
fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    let quoted = bytes.len() >= 2
        && (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"'
            || bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'');
    if quoted {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// The compositor's display name, by the same environment rule the IPC
/// backends use (F17 T1): `SWAYSOCK` set means sway, `NIRI_SOCKET` set
/// means niri. Both set (an odd but legal nesting) prefers sway — the
/// socket the shell would actually talk to. Neither: "Sesión" (session),
/// the honest unknown.
pub fn compositor_name(swaysock: Option<&str>, niri_socket: Option<&str>) -> String {
    let sway = swaysock.is_some_and(|value| !value.is_empty());
    let niri = niri_socket.is_some_and(|value| !value.is_empty());
    if sway {
        "sway".to_string()
    } else if niri {
        "niri".to_string()
    } else {
        "Sesión".to_string()
    }
}

/// Formats an uptime the way the reference card reads it — "up 1 hour,
/// 23 minutes", "up 2 days, 3 hours" — compacting to the two most
/// significant nonzero units, with the honest singular/plural forms.
pub fn format_uptime(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let plural = |count: u64, unit: &str| {
        format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
    };
    let parts: Vec<String> = if days > 0 {
        vec![plural(days, "day"), plural(hours, "hour")]
    } else if hours > 0 {
        vec![plural(hours, "hour"), plural(minutes, "minute")]
    } else if minutes > 0 {
        vec![plural(minutes, "minute")]
    } else {
        vec!["up just now".to_string()]
    };
    let joined = parts.join(", ");
    if parts.len() == 1 && parts[0] == "up just now" {
        joined
    } else {
        format!("up {joined}")
    }
}

/// Reads `/proc/uptime`'s first field (whole seconds).
pub fn read_uptime() -> Option<u64> {
    let contents = std::fs::read_to_string("/proc/uptime").ok()?;
    uptime_from_proc(&contents)
}

/// Parses `/proc/uptime` (or any "SECONDS.frac ..." text) into whole
/// seconds. The fractional part truncates: the card shows minutes, so a
/// partial minute adds nothing.
pub fn uptime_from_proc(contents: &str) -> Option<u64> {
    let first = contents.split_whitespace().next()?;
    let seconds: f64 = first.parse().ok()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Some(seconds as u64)
}

/// The avatar bytes are bounded (8 MB) and the decode rides the
/// repository's existing bounded PNG/JPEG facility — a giant `.face`
/// costs a failed check, not a memory spike.
const AVATAR_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Loads `~/.face` into a pixmap, `None` when it is missing, unreadable,
/// oversized or not a PNG/JPEG (the caller keeps its placeholder).
pub fn load_avatar(home: &std::path::Path, read_bounded: impl Fn(&std::path::Path) -> Option<Vec<u8>>) -> Option<tiny_skia::Pixmap> {
    let path = home.join(".face");
    let bytes = read_bounded(&path)?;
    crate::artwork::decode_artwork(&bytes).ok()
}

/// The production reader: up to [`AVATAR_MAX_BYTES`] of the file, `None`
/// on any IO error. `+1` past the cap detects an oversized file without
/// allocating past the bound (the artwork loader's own trick).
pub fn read_file_bounded(path: &std::path::Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut bounded = file.take(AVATAR_MAX_BYTES + 1);
    use std::io::Read;
    let mut bytes = Vec::new();
    bounded.read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > AVATAR_MAX_BYTES {
        return None;
    }
    Some(bytes)
}

/// Spawns the ONE avatar load on its own short-lived thread (no file IO
/// on the UI thread, the artwork loader's rule): reads `~/.face`
/// bounded, decodes it through the artwork facility and reports the
/// pixmap — `None` when it is missing, oversized or undecodable. The
/// caller retries at most once per dashboard open (the sync sees a
/// `None` cache and asks again only when the drawer reopens).
pub fn spawn_avatar_load(
    home: std::path::PathBuf,
    events: calloop::channel::Sender<Option<tiny_skia::Pixmap>>,
) {
    let _ = std::thread::Builder::new()
        .name("oh-shell-avatar".into())
        .spawn(move || {
            let pixmap = load_avatar(&home, read_file_bounded);
            let _ = events.send(pixmap);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_distro_name_prefers_pretty_name_and_unquotes() {
        let cachy = "NAME=\"CachyOS Linux\"\nPRETTY_NAME=\"CachyOS Linux\"\nID=cachyos\n";
        assert_eq!(distro_name(cachy).as_deref(), Some("CachyOS Linux"));
        // No PRETTY_NAME → NAME.
        assert_eq!(
            distro_name("NAME=Arch\ngoofy=1\n").as_deref(),
            Some("Arch")
        );
        // Unquoted values pass through; single quotes unquote.
        assert_eq!(distro_name("PRETTY_NAME=Fedora Linux\n").as_deref(), Some("Fedora Linux"));
        assert_eq!(distro_name("PRETTY_NAME='NixOS'\n").as_deref(), Some("NixOS"));
        // Neither key: None, never an invented name.
        assert_eq!(distro_name("ID=debian\nHOME_URL=\"x\"\n"), None);
        assert_eq!(distro_name(""), None);
        // An empty value is not a name.
        assert_eq!(distro_name("PRETTY_NAME=\"\"\n"), None);
    }

    #[test]
    fn the_compositor_follows_the_ipc_environment_rule() {
        assert_eq!(compositor_name(Some("/run/sway.sock"), None), "sway");
        assert_eq!(compositor_name(None, Some("/run/niri.sock")), "niri");
        // Both set: sway's socket is the one the backend picks.
        assert_eq!(compositor_name(Some("/run/sway.sock"), Some("/run/niri.sock")), "sway");
        // Empty values are unset.
        assert_eq!(compositor_name(Some(""), Some("")), "Sesión");
        assert_eq!(compositor_name(None, None), "Sesión");
    }

    #[test]
    fn the_uptime_reads_like_the_reference_card() {
        // "up 1 hour, 23 minutes" — the reference's own example shape.
        assert_eq!(format_uptime(3600 + 23 * 60), "up 1 hour, 23 minutes");
        assert_eq!(format_uptime(2 * 86_400 + 3 * 3_600), "up 2 days, 3 hours");
        // Singulars never pluralize.
        assert_eq!(format_uptime(86_400), "up 1 day, 0 hours");
        assert_eq!(format_uptime(60), "up 1 minute");
        // Below a minute the card says just now — never "0 minutes".
        assert_eq!(format_uptime(59), "up just now");
        assert_eq!(format_uptime(0), "up just now");
        // Minutes only.
        assert_eq!(format_uptime(45 * 60), "up 45 minutes");
    }

    #[test]
    fn proc_uptime_parses_and_rejects_garbage() {
        assert_eq!(uptime_from_proc("585968.59 2298697.44\n"), Some(585968));
        // A fractional part truncates (the card shows minutes).
        assert_eq!(uptime_from_proc("90.99\n"), Some(90));
        assert_eq!(uptime_from_proc(""), None);
        assert_eq!(uptime_from_proc("abc def\n"), None);
        assert_eq!(uptime_from_proc("-5.0\n"), None);
    }

    #[test]
    fn the_avatar_loader_delegates_decode_and_keeps_missing_faces_none() {
        // No .face in the temp home → None.
        let home = std::env::temp_dir();
        let none = load_avatar(&home, |_| None);
        assert!(none.is_none(), "a missing face is None");
        // A bogus payload is a decode failure → None, never a panic.
        let bogus = load_avatar(&home, |_| Some(vec![1, 2, 3]));
        assert!(bogus.is_none());
    }
}
