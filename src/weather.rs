//! F17 T12 S16-S17: the dashboard's weather card — Open-Meteo, no key,
//! no IP geolocation.
//!
//! **What leaves the machine** (documented for the user, per the task):
//! the configured city NAME goes to `geocoding-api.open-meteo.com` as a
//! query parameter, and the coordinates Open-Meteo itself returned go to
//! `api.open-meteo.com` for the current conditions. Nothing else is
//! sent: no coordinates derived from IP, no identifiers beyond the
//! `User-Agent` header, no cookies, no ambient proxy (the agent pins
//! `proxy(None)` and reads no environment), HTTPS only, redirects never
//! followed (both hosts are fixed), every request bounded in time and
//! body size.
//!
//! **When the network is touched**: only when a Dashboard tab becomes
//! visible (any open path lands in the same sync point as the stats
//! sampler) AND the in-memory cache is older than [`CACHE_TTL`] (~30
//! min) AND no fetch is already in flight. The lookup runs on its own
//! short-lived thread — never the UI thread — and one at a time.
//! Disabling `[dashboard] weather` makes the module inert: no thread,
//! no request, no DNS, nothing.
//!
//! **Degradation**: an offline machine, a rate-limited API or a city
//! Open-Meteo cannot geocode all land on the same honest placeholder
//! (the card draws "—" and "Sin datos"); the last good snapshot keeps
//! showing until its TTL expires, and a fresh open past the TTL retries.
//!
//! The city default (S17) is the system timezone's city: `America/Lima`
//! → "Lima" — read from `/etc/localtime`'s symlink, exactly what the
//! CachyOS installer sets. No IP geolocation ever runs, by construction.
//!
//! Tests inject a fake [`Fetcher`]; nothing here ever opens a real
//! socket under test.

use serde_json::Value;

/// How long a fetched snapshot stays fresh. A dashboard opened within
/// the TTL reuses the cache without touching the network.
pub const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Per-request time budget (connect through body): the two sequential
/// requests land in at most ~2× this, still far under any "the drawer
/// feels stuck" threshold.
const FETCH_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);

/// Body size cap: a current-conditions reply is ~1 KiB; 64 KiB leaves
/// orders of magnitude of slack while bounding a hostile reply.
const MAX_BODY_BYTES: usize = 64 * 1024;

const USER_AGENT: &str = "oh-shell";
const GEOCODING_HOST: &str = "geocoding-api.open-meteo.com";
const FORECAST_HOST: &str = "api.open-meteo.com";

/// One weather observation, ready to draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    /// °C, Open-Meteo's `current.temperature_2m`.
    pub temp_c: Option<f32>,
    /// WMO weather code, Open-Meteo's `current.weather_code`.
    pub code: Option<u16>,
}

impl Snapshot {
    pub fn description(&self) -> &'static str {
        self.code.map_or("Sin datos", describe)
    }

    pub fn icon(&self) -> Icon {
        self.code.map_or(Icon::Unknown, icon_for)
    }
}

/// The card's hand-drawn glyph set (the rail's deterministic-glyph
/// convention: no theme icon lookups, the same pixels in every test).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Clear,
    PartlyCloudy,
    Cloudy,
    Fog,
    Drizzle,
    Rain,
    Snow,
    Thunder,
    /// No observation (placeholder).
    Unknown,
}

/// WMO 4677 weather-code groups, the table Open-Meteo documents.
pub fn describe(code: u16) -> &'static str {
    match code {
        0 => "Despejado",
        1 | 2 => "Parcialmente nublado",
        3 => "Nublado",
        45 | 48 => "Niebla",
        51 | 53 | 55 | 56 | 57 => "Llovizna",
        61 | 63 | 65 | 66 | 68 | 80 | 81 | 82 => "Lluvia",
        71 | 73 | 75 | 77 | 85 | 86 => "Nieve",
        95 | 96 | 99 => "Tormenta",
        _ => "Sin datos",
    }
}

pub fn icon_for(code: u16) -> Icon {
    match code {
        0 => Icon::Clear,
        1 | 2 => Icon::PartlyCloudy,
        3 => Icon::Cloudy,
        45 | 48 => Icon::Fog,
        51 | 53 | 55 | 56 | 57 => Icon::Drizzle,
        61..=68 | 80..=82 => Icon::Rain,
        71..=77 | 85 | 86 => Icon::Snow,
        95..=99 => Icon::Thunder,
        _ => Icon::Unknown,
    }
}

/// The city of an IANA timezone: its last path segment, underscores
/// spelled out ("New_York" → "New York"). "UTC"/"GMT" are not cities;
/// geocoding them would fail honestly, so they pass through and the
/// failure surfaces as the placeholder.
pub fn city_from_timezone(timezone: &str) -> Option<String> {
    let city = timezone.rsplit('/').next()?.trim();
    if city.is_empty() {
        return None;
    }
    Some(city.replace('_', " "))
}

/// The system timezone from `/etc/localtime`'s symlink target
/// (`.../zoneinfo/America/Lima` → `America/Lima`).
pub fn read_localtime_timezone() -> Option<String> {
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let text = target.to_string_lossy();
    let marker = "/zoneinfo/";
    let at = text.find(marker)?;
    let tz = &text[at + marker.len()..];
    if tz.is_empty() {
        return None;
    }
    Some(tz.to_string())
}

/// The default city (S17): the system timezone's city, `None` when the
/// machine carries no IANA timezone (then the card waits for an explicit
/// `weather_city` — honest, never guessed from IP).
pub fn default_city() -> Option<String> {
    read_localtime_timezone().and_then(|tz| city_from_timezone(&tz))
}

/// Percent-encodes everything a URL query must not carry raw.
pub fn url_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `https://geocoding-api.open-meteo.com/v1/search?name=CITY&count=1&
/// language=es&format=json` — one hit is all the card needs.
pub fn geocoding_url(city: &str) -> String {
    format!(
        "https://{GEOCODING_HOST}/v1/search?name={}&count=1&language=es&format=json",
        url_encode(city)
    )
}

/// The current-conditions request for coordinates Open-Meteo itself
/// produced. `timezone=auto` returns the location's own tz so the
/// "current" hour is the location's.
pub fn forecast_url(latitude: f64, longitude: f64) -> String {
    format!(
        "https://{FORECAST_HOST}/v1/forecast?latitude={latitude}&longitude={longitude}\
         &current=temperature_2m,weather_code&timezone=auto"
    )
}

/// One geocoding hit: the coordinates + the resolved name (the card's
/// honest "which city did the API pick" fallback).
#[derive(Clone, Debug, PartialEq)]
pub struct GeocodeHit {
    pub latitude: f64,
    pub longitude: f64,
    pub name: String,
}

/// Parses the geocoding reply: `results[0].latitude/longitude/name`.
pub fn parse_geocoding(body: &str) -> Option<GeocodeHit> {
    let value: Value = serde_json::from_str(body).ok()?;
    let hit = value.get("results")?.as_array()?.first()?.clone();
    let latitude = hit.get("latitude")?.as_f64()?;
    let longitude = hit.get("longitude")?.as_f64()?;
    let name = hit.get("name")?.as_str()?.to_string();
    Some(GeocodeHit { latitude, longitude, name })
}

/// Parses the forecast reply's `current` block.
pub fn parse_forecast(body: &str) -> Option<Snapshot> {
    let value: Value = serde_json::from_str(body).ok()?;
    let current = value.get("current")?;
    Some(Snapshot {
        temp_c: current.get("temperature_2m").and_then(Value::as_f64).map(|v| v as f32),
        code: current.get("weather_code").and_then(Value::as_u64).map(|v| v as u16),
    })
}

/// Why a lookup failed — the reason string reaches the log, the card
/// only ever shows the placeholder.
#[derive(Clone, Debug, PartialEq)]
pub enum LookupError {
    /// No city configured and none derivable from the timezone.
    NoCity,
    /// The geocoder answered without a hit for the city.
    CityNotFound,
    /// A request failed (offline, timeout, non-200, oversized body).
    Fetch(String),
    /// A reply this module cannot parse.
    BadReply(&'static str),
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCity => write!(f, "no weather city configured"),
            Self::CityNotFound => write!(f, "the geocoder found no city"),
            Self::Fetch(reason) => write!(f, "fetch failed: {reason}"),
            Self::BadReply(stage) => write!(f, "unparsable reply ({stage})"),
        }
    }
}

/// The transport seam: production uses [`UreqFetcher`], tests inject a
/// canned reply. `Ok(String)` is a bounded 200 body, `Err` its reason.
pub trait Fetcher {
    fn fetch(&self, url: &str) -> Result<String, String>;
}

/// One full lookup: geocode the city, then read the current weather for
/// the returned coordinates. Pure — the fetcher carries every IO.
pub fn lookup(city: &str, fetcher: &dyn Fetcher) -> Result<Snapshot, LookupError> {
    if city.trim().is_empty() {
        return Err(LookupError::NoCity);
    }
    let geo_body =
        fetcher.fetch(&geocoding_url(city)).map_err(LookupError::Fetch)?;
    let hit = parse_geocoding(&geo_body).ok_or(LookupError::BadReply("geocoding"))?;
    let forecast_body =
        fetcher.fetch(&forecast_url(hit.latitude, hit.longitude)).map_err(LookupError::Fetch)?;
    parse_forecast(&forecast_body).ok_or(LookupError::BadReply("forecast"))
}

/// What the worker thread reports back.
#[derive(Clone, Debug, PartialEq)]
pub enum WeatherEvent {
    Loaded(Snapshot),
    Failed(String),
}

/// Spawns the ONE bounded lookup on its own thread. `inflight` is
/// cleared on every exit path (success, failure, spawn failure) so a
/// failed fetch can be retried by the next TTL-expired open.
pub fn spawn_lookup(
    events: calloop::channel::Sender<WeatherEvent>,
    city: String,
    inflight: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let worker_inflight = std::sync::Arc::clone(&inflight);
    let spawned = std::thread::Builder::new()
        .name("oh-shell-weather".into())
        .spawn(move || {
            let outcome = lookup(&city, &UreqFetcher);
            worker_inflight.store(false, std::sync::atomic::Ordering::Relaxed);
            let event = match outcome {
                Ok(snapshot) => WeatherEvent::Loaded(snapshot),
                Err(err) => WeatherEvent::Failed(err.to_string()),
            };
            let _ = events.send(event);
        });
    if spawned.is_err() {
        // Thread spawn failure: clear the gate here — the worker that
        // would clear it never ran.
        inflight.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The production transport: ureq pinned like the artwork loader's —
/// HTTPS only, no proxy, no redirects, bounded time and body.
struct UreqFetcher;

impl Fetcher for UreqFetcher {
    fn fetch(&self, url: &str) -> Result<String, String> {
        let config = ureq::config::Config::builder()
            .proxy(None)
            .https_only(true)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(FETCH_BUDGET))
            .timeout_recv_body(Some(FETCH_BUDGET))
            .user_agent(USER_AGENT)
            .build();
        let agent = ureq::Agent::new_with_config(config);
        let mut response = agent.get(url).call().map_err(|err| err.to_string())?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES as u64)
            .read_to_string()
            .map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The canned fetcher: one URL → one reply, everything else fails.
    struct Fake {
        replies: Vec<(&'static str, &'static str)>, // (url substring, body)
    }

    impl Fetcher for Fake {
        fn fetch(&self, url: &str) -> Result<String, String> {
            for (marker, body) in &self.replies {
                if url.contains(marker) {
                    return Ok(body.to_string());
                }
            }
            Err(format!("no canned reply for {url}"))
        }
    }

    const GEO_LIMA: &str = r#"{"results":[{"id":1,"name":"Lima","latitude":-12.046374,"longitude":-77.042793,"country":"Peru"}]}"#;
    const FORECAST: &str =
        r#"{"current":{"time":"2026-12-29T21:00","temperature_2m":15.4,"weather_code":0}}"#;

    #[test]
    fn the_timezone_city_is_the_last_segment_with_underscores_spelled() {
        assert_eq!(city_from_timezone("America/Lima").as_deref(), Some("Lima"));
        assert_eq!(city_from_timezone("America/New_York").as_deref(), Some("New York"));
        assert_eq!(city_from_timezone("Europe/Madrid").as_deref(), Some("Madrid"));
        // Non-city zones still pass (the geocoder will answer honestly).
        assert_eq!(city_from_timezone("UTC").as_deref(), Some("UTC"));
        assert_eq!(city_from_timezone(""), None);
        assert_eq!(city_from_timezone("posix/"), None);
    }

    #[test]
    fn urls_are_fixed_hosts_with_encoded_queries() {
        let url = geocoding_url("Lima");
        assert!(url.starts_with("https://geocoding-api.open-meteo.com/v1/search?name=Lima"));
        assert!(url.contains("count=1"), "one hit is enough");
        // A city with a space percent-encodes (never a raw break).
        let url = geocoding_url("San Martin");
        assert!(url.contains("San%20Martin"), "{url}");
        // Ampersands cannot inject extra query parameters.
        let url = geocoding_url("a&b=c");
        assert!(url.contains("a%26b%3Dc"), "{url}");
        let url = forecast_url(-12.046374, -77.042793);
        assert!(url.starts_with("https://api.open-meteo.com/v1/forecast?latitude=-12.046374"));
        assert!(url.contains("current=temperature_2m,weather_code"), "{url}");
    }

    #[test]
    fn replies_parse_into_a_snapshot() {
        let hit = parse_geocoding(GEO_LIMA).expect("parses");
        assert!((hit.latitude - -12.046374).abs() < 1e-9);
        assert!((hit.longitude - -77.042793).abs() < 1e-9);
        assert_eq!(hit.name, "Lima");
        // Empty results, wrong shapes: None, never a guess.
        assert_eq!(parse_geocoding(r#"{"results":[]}"#), None);
        assert_eq!(parse_geocoding("not json"), None);
        assert_eq!(parse_geocoding("{}"), None);
        let snapshot = parse_forecast(FORECAST).expect("parses");
        assert!((snapshot.temp_c.unwrap() - 15.4).abs() < 1e-4);
        assert_eq!(snapshot.code, Some(0));
        assert_eq!(snapshot.description(), "Despejado");
        assert_eq!(snapshot.icon(), Icon::Clear);
        assert_eq!(parse_forecast("{}"), None);
    }

    #[test]
    fn the_wmo_table_covers_every_documented_group() {
        assert_eq!(describe(0), "Despejado");
        assert_eq!(describe(2), "Parcialmente nublado");
        assert_eq!(describe(3), "Nublado");
        assert_eq!(describe(45), "Niebla");
        assert_eq!(describe(53), "Llovizna");
        assert_eq!(describe(63), "Lluvia");
        assert_eq!(describe(81), "Lluvia");
        assert_eq!(describe(73), "Nieve");
        assert_eq!(describe(95), "Tormenta");
        assert_eq!(describe(99), "Tormenta");
        // Outside the documented set: the honest placeholder.
        assert_eq!(describe(42), "Sin datos");
        assert_eq!(icon_for(65), Icon::Rain);
        assert_eq!(icon_for(86), Icon::Snow);
        assert_eq!(icon_for(96), Icon::Thunder);
        assert_eq!(icon_for(42), Icon::Unknown);
    }

    #[test]
    fn a_lookup_geocodes_then_forecasts_with_the_returned_coordinates() {
        let fetcher = Fake {
            replies: vec![("/v1/search", GEO_LIMA), ("/v1/forecast", FORECAST)],
        };
        let snapshot = lookup("Lima", &fetcher).expect("looks up");
        assert_eq!(snapshot.code, Some(0));
        assert!((snapshot.temp_c.unwrap() - 15.4).abs() < 1e-4);
    }

    #[test]
    fn failures_are_honest_errors_never_invented_weather() {
        // A geocode miss.
        let fetcher = Fake {
            replies: vec![("/v1/search", r#"{"results":[]}"#), ("/v1/forecast", FORECAST)],
        };
        assert_eq!(lookup("Nowhereville", &fetcher), Err(LookupError::BadReply("geocoding")));
        // A city the geocoder cannot answer at all (offline-shaped).
        let fetcher = Fake { replies: vec![] };
        assert!(matches!(lookup("Lima", &fetcher), Err(LookupError::Fetch(_))));
        // A forecast that fails after a good geocode.
        let fetcher = Fake {
            replies: vec![("/v1/search", GEO_LIMA)],
        };
        assert!(matches!(lookup("Lima", &fetcher), Err(LookupError::Fetch(_))));
        // A broken forecast body.
        let fetcher = Fake {
            replies: vec![("/v1/search", GEO_LIMA), ("/v1/forecast", "{}")],
        };
        assert_eq!(lookup("Lima", &fetcher), Err(LookupError::BadReply("forecast")));
        // The empty-city guard.
        let fetcher = Fake { replies: vec![] };
        assert_eq!(lookup("  ", &fetcher), Err(LookupError::NoCity));
    }

    #[test]
    fn the_default_city_derives_from_the_timezone_only() {
        // Pure rule (no IO): Lima from Lima, spelled-out compounds.
        assert_eq!(
            default_city_for_timezone("America/Lima").as_deref(),
            Some("Lima")
        );
        assert_eq!(default_city_for_timezone("Etc/UTC").as_deref(), Some("UTC"));
        assert_eq!(default_city_for_timezone(""), None);
    }

    /// The injectable half of [`default_city`] — the IO (reading
    /// `/etc/localtime`) stays out of tests.
    fn default_city_for_timezone(tz: &str) -> Option<String> {
        city_from_timezone(tz)
    }
}
