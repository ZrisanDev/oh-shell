//! F17 T19 S24 measurement harness: two browser-like MPRIS players.
//!
//! NOT a behavior test — an `#[ignore]`d load generator the T19 headless
//! E2E run drives against a release binary on a virtual compositor. It
//! reproduces the live CPU scenario from the L38 baseline: **two MPRIS
//! players `Playing`, every drawer closed**, where a real browser emits a
//! `PropertiesChanged` roughly every second (the emitted metadata repeats;
//! the state the shell re-reads — `Position` via `GetAll` — advances).
//!
//! The players are REAL bus peers: the shell's media backend discovers them
//! (`org.mpris.MediaPlayer2.*` names), resolves their owners and calls
//! `GetAll` on the player interface — the fake serves every property the
//! backend parses (`PlaybackStatus`, `Metadata`, `Position`, `Can*`), so
//! discovery and every update take the production path.
//!
//! Modes (env):
//! - `OH_T19_SECONDS` — how long to serve (default 60).
//! - `OH_T19_RATE_MS` — `PropertiesChanged` period per player (default
//!   1000, the browser cadence; the second player ticks at half rate).
//! - `OH_T19_QUIET` — serve with NO emissions at all (true idle baseline).
//! - `OH_T19_EMIT_REAL_CHANGE` — include a per-emit metadata delta (a title
//!   suffix flips) so the emitted signal itself carries new data.
//!
//! Run: `cargo test --test mpris_load -- --ignored --nocapture serve_two_brave_like_players`

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const PLAYER_PATH: &str = "/org/mpris/MediaPlayer2";
const PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";

/// `Value` → `OwnedValue` for the metadata dict the backend parses.
fn ov(value: impl Into<Value<'static>>) -> OwnedValue {
    OwnedValue::try_from(value.into()).expect("static value conversion")
}

/// The Player interface the backend's `GetAll` reads. Position advances so
/// every signal produces a genuinely changed `PlayerState` (the browser
/// storm), while every DISPLAYED field stays identical (the invisible cost
/// T19 removes).
struct FakePlayer {
    position_us: Arc<AtomicI64>,
    title_suffix: Arc<AtomicI64>,
    emit_real_change: bool,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl FakePlayer {
    #[zbus(property)]
    fn playback_status(&self) -> String {
        "Playing".into()
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        "None".into()
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        0.7
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        self.position_us.load(Ordering::Relaxed)
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let mut map = HashMap::new();
        let suffix = if self.emit_real_change {
            format!(" {}", self.title_suffix.load(Ordering::Relaxed))
        } else {
            String::new()
        };
        let _ = map.insert(
            "mpris:trackid".into(),
            ov(format!(
                "/org/oh/t19/track{}",
                self.position_us.load(Ordering::Relaxed)
            )),
        );
        let _ = map.insert("mpris:length".into(), ov(200_000_000_i64));
        let _ = map.insert(
            "mpris:artUrl".into(),
            ov("file:///nonexistent/cover.jpg".to_string()),
        );
        let _ = map.insert("xesam:title".into(), ov(format!("Test Track{}", suffix)));
        let _ = map.insert(
            "xesam:artist".into(),
            ov(vec!["The T19 Band".to_string()]),
        );
        map
    }

    // No methods: the shell never acts on our players (measurement only).
}

/// The root interface discovery may probe.
struct FakeRoot {
    identity: String,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl FakeRoot {
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn fullscreenable(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn identity(&self) -> String {
        self.identity.clone()
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "oh-t19-fake".into()
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

fn env_us(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Serves two players on the session bus for `OH_T19_SECONDS`. The first
/// emits at the full rate, the second at half (the live pair's asymmetry:
/// a video tab and a quieter tab). Every emission moves `Position`, so the
/// shell's `GetAll` re-read yields a genuinely new `PlayerState` while the
/// displayed island text stays identical.
#[test]
#[ignore = "T19 harness: load generator for the headless E2E run (drives a shell on a private bus)"]
fn serve_two_brave_like_players() {
    let seconds = env_us("OH_T19_SECONDS", 60);
    let rate_ms = env_us("OH_T19_RATE_MS", 1000).max(50);
    let quiet = std::env::var("OH_T19_QUIET").is_ok();
    let emit_real_change = std::env::var("OH_T19_EMIT_REAL_CHANGE").is_ok();

    let mut players = Vec::new();
    for (name, rate_div) in [("oh.t19.Brave", 1u64), ("oh.t19.PlasmaBrowser", 2u64)] {
        let bus_name = format!("org.mpris.MediaPlayer2.{name}");
        let position = Arc::new(AtomicI64::new(0));
        let suffix = Arc::new(AtomicI64::new(0));
        let path = ObjectPath::from_static_str(PLAYER_PATH).expect("static path");
        let connection = ConnectionBuilder::session()
            .expect("connect the private session bus")
            .name(bus_name.clone())
            .expect("request the player name")
            .serve_at(
                path.clone(),
                FakePlayer {
                    position_us: position.clone(),
                    title_suffix: suffix.clone(),
                    emit_real_change,
                },
            )
            .expect("serve the player interface")
            .serve_at(path.clone(), FakeRoot { identity: name.to_string() })
            .expect("serve the root interface")
            .build()
            .expect("build the player connection");
        players.push((connection, path, position, suffix, rate_div));
    }

    let started = Instant::now();
    let step_us = (rate_ms as i64) * 1_000;
    let mut ticks = 0u64;
    let mut emitted = 0u64;
    println!(
        "t19-fake-players: serving {} players for {}s rate={}ms quiet={}",
        players.len(),
        seconds,
        rate_ms,
        quiet
    );
    while started.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(rate_ms));
        ticks += 1;
        if quiet {
            continue;
        }
        for (connection, path, position, suffix, rate_div) in &players {
            // Only this player's own tick (the second runs at half rate).
            if ticks % rate_div != 0 {
                continue;
            }
            // The browser storm: time advances, displayed metadata repeats.
            position.fetch_add(step_us, Ordering::Relaxed);
            if emit_real_change {
                suffix.fetch_add(1, Ordering::Relaxed);
            }
            let mut changed: HashMap<String, Value> = HashMap::new();
            let _ = changed.insert(
                "Metadata".into(),
                Value::Value(Box::new(Value::Str("marker".into()))),
            );
            let _ = changed.insert(
                "PlaybackStatus".into(),
                Value::Value(Box::new(Value::Str("Playing".into()))),
            );
            // PropertiesChanged(s a{sv} as): the dict is a marker; the
            // backend re-reads GetAll, where Position moved.
            let body: (String, HashMap<String, Value>, Vec<String>) =
                (PLAYER_IFACE.into(), changed, Vec::new());
            connection
                .emit_signal(
                    None::<&str>,
                    path,
                    PROPERTIES_IFACE,
                    "PropertiesChanged",
                    &body,
                )
                .expect("emit PropertiesChanged");
            emitted += 1;
        }
    }
    println!("t19-fake-players: done, {ticks} ticks, {emitted} signals");
}
