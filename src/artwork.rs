//! F11 T3 — standalone, on-demand cover-artwork loader for the media panel.
//!
//! The media backend (`media.rs`) retains every player's raw `mpris:artUrl`
//! (F11 L11 user decision: «Locales y HTTPS por defecto»). Those URLs are
//! UNTRUSTED player input: any MPRIS client on the session bus can point the
//! shell at an arbitrary string. This module owns the entire artwork path so
//! the panel (T4) only ever sees validated pixels:
//!
//! * **Source policy.** `file://` regular images plus `https://` PNG and
//!   JPEG are the only sources allowed by default; plain `http://` and every
//!   other scheme are rejected. URLs carrying credentials (`user:pass@host`)
//!   are rejected. JPEG covers (Spotify/YouTube) decode through zune-jpeg,
//!   with dimensions checked from the headers BEFORE any pixel buffer is
//!   allocated; PNG keeps the repository's existing tiny-skia path.
//! * **Destination screening.** Every resolved address is screened before any
//!   socket opens: loopback, private, link-local, CGNAT, ULA, multicast,
//!   documentation, benchmarking and reserved ranges are rejected, including
//!   the IPv4 families embedded in IPv6 (mapped, NAT64, 6to4, Teredo). The
//!   resolver is the seam ureq connects through, so screening and connecting
//!   share one address list — no DNS-rebinding window.
//! * **Redirect discipline.** Following is disabled inside ureq
//!   (`max_redirects(0)`); every hop is re-classified through the same gate,
//!   so a redirect can never launder a blocked scheme, host or destination —
//!   and never reach `file://`, whose scheme is not even parseable by the
//!   transport. Stale or cancelled work stops at the next hop boundary and
//!   never initiates another fetch.
//! * **Exact cumulative time.** Each hop is sent with only the time LEFT
//!   until the source's single deadline (per-request overrides of the
//!   agent's global/recv-body timeouts), so the whole redirect chain is
//!   capped by one budget, not by a per-hop budget.
//! * **No ambient configuration.** The HTTP agent is built with an explicit
//!   `proxy(None)` (never the environment), bundled webpki root certificates
//!   (never the system store) and no cookies or credentials.
//! * **Hard bounds.** URL length, transfer size, total fetch time, redirect
//!   count, decoded pixel dimensions and decoded memory are all capped.
//! * **Local opens never block.** Local files are opened with `O_NOFOLLOW`
//!   (no symlinked final component, no symlink-swap TOCTOU) and
//!   `O_NONBLOCK` (a hostile FIFO swap cannot block the open), and the
//!   regular-file check and size cap use the OPEN descriptor (fstat), so a
//!   path raced between check and read cannot change what is read.
//! * **Bounded concurrency.** One worker thread per loader serves a bounded
//!   pending queue (`PENDING_CAP`); when full, the oldest pending request is
//!   dropped and the newest enqueued — latest wins.
//! * **Never blocks the UI.** `request` classifies the URL (pure string
//!   work), queues the job (cheap mutex + condvar kick) and returns; results
//!   arrive on the parent's calloop channel like every other backend event.
//! * **Latest request only.** Every request takes a monotonically increasing
//!   generation. A new request or `cancel` invalidates all older ones:
//!   superseded pending jobs are skipped at dequeue without fetching, an
//!   in-flight job aborts at the next hop boundary, and the worker drops
//!   stale results before they are ever delivered — the consumer gets a
//!   second pure gate (`artwork_event_is_current`) as backup.
//!
//! The loader is standalone on purpose: nothing in `Shell` depends on it
//! yet. T4 calls `request` when the panel opens and applies the events it
//! already receives on its calloop stream.
//!
//! Decode support: PNG via the repository's existing facility
//! (`tiny_skia::Pixmap::decode_png`, the same path tray rasters use) and JPEG
//! via the minimal, dependency-free `zune-jpeg`. Other formats are reported
//! as unsupported.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use calloop::channel::Sender;
use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, PremultipliedColorU8, Transform};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{
    ArrayVec, DefaultResolver, ResolvedSocketAddrs, Resolver,
};
use ureq::unversioned::transport::{Connector, NextTimeout, RustlsConnector, TcpConnector};
use ureq::{Agent, Error as UreqError};
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::{DecoderOptions, JpegScale};
use zune_jpeg::JpegDecoder;

/// Untrusted URLs longer than this are rejected outright.
pub const MAX_URL_CHARS: usize = 2048;
/// Hard cap on bytes transferred or read from disk for one artwork source.
pub const MAX_BYTES: usize = 4 * 1024 * 1024;
/// Redirect hops the loader itself may drive (each one re-validated).
pub const MAX_REDIRECTS: usize = 3;
/// Total wall-clock budget for loading one artwork source.
pub const FETCH_BUDGET: Duration = Duration::from_secs(10);
/// Each decoded side may be at most this many pixels wide/tall.
pub const MAX_DIMENSION: u32 = 4096;
/// Decoded pixel budget: at most 4M pixels → at most 16 MiB of RGBA8.
pub const MAX_PIXELS: u64 = 4 * 1024 * 1024;
/// Bounded pending queue per loader: when full, the OLDEST pending request
/// is dropped and the newest enqueued (latest wins). Exactly one worker
/// thread serves the queue; no fetch ever runs twice concurrently.
pub const PENDING_CAP: usize = 4;

/// Everything that can go wrong while loading untrusted artwork.
///
/// Every textual payload is bounded (`bounded_reason`), because these
/// reasons end up in panel state and logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkError {
    /// Malformed URL (strict parser: no `url` crate, no lenient recovery).
    InvalidUrl(&'static str),
    /// Scheme outside the L11 default policy (local + HTTPS).
    SchemeBlocked(String),
    /// URL carried credentials (`user:pass@host`).
    CredentialsBlocked,
    /// Resolved destination hit a screened (private/special) address range.
    PrivateAddress,
    /// The host could not resolve to a screened address.
    ResolveFailed(String),
    /// Transport-level failure (bounded server reason attached).
    TransportFailed(String),
    /// Source exceeded `MAX_BYTES`.
    TooLarge,
    /// The fetch budget (`FETCH_BUDGET` or the injected test budget) ran out.
    TooSlow,
    /// More than `MAX_REDIRECTS` validated hops.
    TooManyRedirects,
    /// Bytes are not a supported image format (PNG and JPEG are).
    UnsupportedFormat,
    /// Declared image dimensions exceed the decode bounds.
    BadDimensions,
    /// Bytes passed the header check but failed to decode.
    DecodeFailed(&'static str),
    /// A local source is missing, unreadable or not a regular file.
    ReadFailed(String),
    /// The request was invalidated by a newer one (never delivered).
    Cancelled,
}

impl fmt::Display for ArtworkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            ArtworkError::InvalidUrl(what) => format!("invalid artwork URL: {what}"),
            ArtworkError::SchemeBlocked(scheme) => {
                format!("artwork scheme blocked by policy: {scheme}")
            }
            ArtworkError::CredentialsBlocked => "artwork URL carries credentials".to_string(),
            ArtworkError::PrivateAddress => {
                "artwork destination is a private or special address".to_string()
            }
            ArtworkError::ResolveFailed(reason) => format!("artwork resolve failed: {reason}"),
            ArtworkError::TransportFailed(reason) => format!("artwork fetch failed: {reason}"),
            ArtworkError::TooLarge => "artwork source exceeds the size cap".to_string(),
            ArtworkError::TooSlow => "artwork fetch exceeded its time budget".to_string(),
            ArtworkError::TooManyRedirects => "artwork redirect chain too long".to_string(),
            ArtworkError::UnsupportedFormat => {
                "artwork format not supported (PNG and JPEG are supported)".to_string()
            }
            ArtworkError::BadDimensions => "artwork dimensions exceed the decode bounds".to_string(),
            ArtworkError::DecodeFailed(what) => format!("artwork decode failed: {what}"),
            ArtworkError::ReadFailed(reason) => format!("artwork read failed: {reason}"),
            ArtworkError::Cancelled => "artwork request superseded".to_string(),
        };
        f.write_str(&bounded_reason(text))
    }
}

impl std::error::Error for ArtworkError {}

/// Reasons shown to the user or kept in panel state are bounded, char-safe
/// (the same limit and shape as `media`'s command-failure reasons).
const REASON_LIMIT: usize = 200;

fn bounded_reason(reason: String) -> String {
    if reason.chars().count() <= REASON_LIMIT {
        return reason;
    }
    format!("{}…", reason.chars().take(REASON_LIMIT).collect::<String>())
}

/// A source URL that passed the L11 policy gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkSource {
    /// `file://` — a path to a local regular image file.
    Local(PathBuf),
    /// `https://` — a remote host with a validated shape.
    Remote(RemoteArt),
}

/// The pieces of a validated HTTPS source that the transport needs.
///
/// `host` never carries userinfo, is a DNS name or a global-scope IP literal
/// (IP literals are screened immediately, before any DNS work), and `path`
/// always starts with `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteArt {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Classifies an untrusted `mpris:artUrl` against the L11 default policy.
///
/// Pure string work — safe to call on the UI thread, and the first line of
/// defense: everything that fails here never reaches DNS, sockets or disk.
pub fn classify_artwork_url(raw: &str) -> Result<ArtworkSource, ArtworkError> {
    if raw.is_empty() || raw.len() > MAX_URL_CHARS {
        return Err(ArtworkError::InvalidUrl("length"));
    }
    if raw.chars().any(|c| c.is_ascii_control()) {
        return Err(ArtworkError::InvalidUrl("control character"));
    }
    let Some(scheme_end) = raw.find("://") else {
        return Err(ArtworkError::InvalidUrl("scheme"));
    };
    let scheme = raw[..scheme_end].to_ascii_lowercase();
    let rest = &raw[scheme_end + 3..];
    match scheme.as_str() {
        "file" => classify_file_url(rest),
        "https" => classify_https_url(rest),
        other => Err(ArtworkError::SchemeBlocked(other.to_string())),
    }
}

/// `file://` — the authority must be empty or `localhost`, the path must be
/// absolute and free of query/fragment parts (those are percent-encoded in
/// real paths). Raw spaces are accepted; untrusted escapes go through the
/// strict percent-decoder.
fn classify_file_url(rest: &str) -> Result<ArtworkSource, ArtworkError> {
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority == "localhost" {
        if path.contains('?') || path.contains('#') {
            return Err(ArtworkError::InvalidUrl("query or fragment in file path"));
        }
        if path.is_empty() {
            return Err(ArtworkError::InvalidUrl("empty path"));
        }
        let path = percent_decode(path)?;
        if !path.starts_with('/') {
            return Err(ArtworkError::InvalidUrl("relative path"));
        }
        Ok(ArtworkSource::Local(PathBuf::from(path)))
    } else {
        Err(ArtworkError::InvalidUrl("file authority"))
    }
}

/// `https://` — no userinfo, DNS name or global IP literal, explicit port
/// (default 443), path starting with `/`. Bracketed IPv6 literals must
/// parse as IPs; IP literals are screened immediately, before any DNS work.
fn classify_https_url(rest: &str) -> Result<ArtworkSource, ArtworkError> {
    let (authority, path) = split_authority_path(rest)?;
    if authority.contains('@') {
        return Err(ArtworkError::CredentialsBlocked);
    }
    let (host, port, bracketed) = split_host_port(authority)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !ip_allowed(ip) {
            return Err(ArtworkError::PrivateAddress);
        }
        return Ok(ArtworkSource::Remote(RemoteArt { host, port, path: path.to_string() }));
    }
    if bracketed {
        // Brackets only wrap IP literals; anything else inside is malformed.
        return Err(ArtworkError::InvalidUrl("bracketed host"));
    }
    if !is_dns_name(&host) {
        return Err(ArtworkError::InvalidUrl("host"));
    }
    Ok(ArtworkSource::Remote(RemoteArt { host, port, path: path.to_string() }))
}

fn split_authority_path(rest: &str) -> Result<(&str, &str), ArtworkError> {
    let (authority, path) = match rest.find(|c| c == '/' || c == '?' || c == '#') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if !path.starts_with('/') {
        return Err(ArtworkError::InvalidUrl("path"));
    }
    Ok((authority, path))
}

fn split_host_port(authority: &str) -> Result<(String, u16, bool), ArtworkError> {
    if let Some(inner) = authority.strip_prefix('[') {
        let Some(bracket_end) = inner.find(']') else {
            return Err(ArtworkError::InvalidUrl("bracketed host"));
        };
        let host = &inner[..bracket_end];
        let port = parse_port(&inner[bracket_end + 1..])?;
        return Ok((host.to_string(), port, true));
    }
    match authority.rfind(':') {
        Some(idx) => {
            let port = parse_port(&authority[idx..])?;
            Ok((authority[..idx].to_string(), port, false))
        }
        None => Ok((authority.to_string(), 443, false)),
    }
}

/// `tail` is empty (default port) or `:digits` (1..=65535).
fn parse_port(tail: &str) -> Result<u16, ArtworkError> {
    if tail.is_empty() {
        return Ok(443);
    }
    let Some(digits) = tail.strip_prefix(':') else {
        return Err(ArtworkError::InvalidUrl("port"));
    };
    let port: u16 = digits.parse().map_err(|_| ArtworkError::InvalidUrl("port"))?;
    if port == 0 {
        return Err(ArtworkError::InvalidUrl("port"));
    }
    Ok(port)
}

/// Strict percent-decoding for `file://` paths: `%XX` escapes must be valid,
/// the decoded bytes must be UTF-8 without control characters or NUL.
fn percent_decode(raw: &str) -> Result<String, ArtworkError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let high = bytes.get(i + 1).copied().and_then(|c| (c as char).to_digit(16));
            let low = bytes.get(i + 2).copied().and_then(|c| (c as char).to_digit(16));
            let (Some(high), Some(low)) = (high, low) else {
                return Err(ArtworkError::InvalidUrl("percent escape"));
            };
            out.push(((high * 16) + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    if out.iter().any(|b| *b == 0 || *b < 0x20 || *b == 0x7f) {
        return Err(ArtworkError::InvalidUrl("control character in path"));
    }
    String::from_utf8(out).map_err(|_| ArtworkError::InvalidUrl("path is not UTF-8"))
}

/// True when `host` is a plain DNS name: ASCII alphanumerics, dots and
/// hyphens only, no empty labels, bounded length. IP literals are handled
/// by the caller (they must parse and pass the address screen).
fn is_dns_name(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') {
        return false;
    }
    if host.starts_with('.') || host.starts_with('-') || host.ends_with('.') {
        return false;
    }
    host.split('.').all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'))
}

/// True when the destination is allowed: a public, global-scope, unicast
/// address. Every special-purpose range is rejected (risk item: no private,
/// loopback or link-local destinations).
pub fn socket_addr_allowed(addr: SocketAddr) -> bool {
    ip_allowed(addr.ip())
}

fn ip_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_allowed(v4),
        IpAddr::V6(v6) => v6_allowed(v6),
    }
}

fn v4_allowed(v: Ipv4Addr) -> bool {
    let o = v.octets();
    !(o[0] == 0                                         // "this network" 0.0.0.0/8
        || o[0] == 10                                   // RFC 1918 private
        || o[0] == 127                                  // loopback
        || (o[0] == 169 && o[1] == 254)                 // link-local
        || (o[0] == 172 && (16..=31).contains(&o[1]))   // RFC 1918 private
        || (o[0] == 192 && o[1] == 168)                 // RFC 1918 private
        || (o[0] == 100 && (64..=127).contains(&o[1]))  // CGNAT 100.64/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 2)      // TEST-NET-1
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))  // benchmarking 198.18/15
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)   // TEST-NET-2
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)    // TEST-NET-3
        || o[0] >= 224)                                 // multicast + reserved + broadcast
}

fn v6_allowed(v: std::net::Ipv6Addr) -> bool {
    let s = v.segments();
    let o = v.octets();
    // Explicitly special single addresses.
    if v.is_unspecified() || v.is_loopback() {
        return false;
    }
    // IPv4 embedded families: screen the embedded IPv4 through the same v4
    // rules, so e.g. ::ffff:10.0.0.1 cannot sneak a private address past a
    // public-facing IPv6 literal.
    let embedded = |tail: &[u8]| -> bool {
        let [a, b, c, d] = [tail[0], tail[1], tail[2], tail[3]];
        v4_allowed(Ipv4Addr::new(a, b, c, d))
    };
    if s[..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
        return embedded(&o[12..16]); // ::ffff:0:0/96 mapped
    }
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        return embedded(&o[12..16]); // 64:ff9b::/96 NAT64
    }
    if s[0] == 0x2002 {
        return embedded(&o[2..6]); // 2002::/16 6to4
    }
    if s[0] == 0x2001 && s[1] == 0 {
        // 2001::/32 Teredo: server v4 is plain, client v4 is obfuscated
        // (bit-inverted). Both must be public.
        return embedded(&o[4..8]) && embedded(&o[12..16].iter().map(|b| !b).collect::<Vec<u8>>());
    }
    if s[..4] == [0, 0, 0, 0] {
        // Deprecated IPv4-compatible ::/96-style addresses: screen the
        // embedded tail (covers ::1-shaped leftovers through the v4 rules,
        // which reject them).
        return embedded(&o[12..16]);
    }
    // IPv6 special-purpose ranges.
    !(s[0] & 0xffc0 == 0xfe80            // link-local fe80::/10
        || s[0] & 0xfe00 == 0xfc00       // unique-local fc00::/7 (fc00–fdff)
        || s[0] & 0xffc0 == 0xfec0       // deprecated site-local fec0::/10 (RFC 3879)
        || s[0] >= 0xff00                // multicast ff00::/8
        || (s[0] == 0x2001 && s[1] == 0x0db8)) // documentation 2001:db8::/32
}

/// Screens one resolved address batch. Strict: if ANY resolved candidate is
/// disallowed, the whole batch is rejected — a CDN that answers with a
/// public and a private address is not distinguishable from a rebinding
/// attack, and only one of them needs to be connectable for it to win.
fn screen_addrs(addrs: &[SocketAddr]) -> Result<ResolvedSocketAddrs, ArtworkError> {
    // Strict pass first: one blocked candidate poisons the whole batch.
    if addrs.is_empty() || addrs.iter().any(|addr| !socket_addr_allowed(*addr)) {
        return Err(ArtworkError::PrivateAddress);
    }
    let mut screened: ResolvedSocketAddrs =
        ArrayVec::from_fn(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
    for addr in addrs {
        // Capacity overflow cannot happen for honest DNS results; a hostile
        // resolver answering with hundreds of addresses still connects only
        // to the first screened ones.
        if screened.try_push(*addr).is_err() {
            break;
        }
    }
    Ok(screened)
}

/// One validated HTTP(S) hop as the loader consumes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchReply {
    pub status: u16,
    /// Raw `Location` header on 3xx replies.
    pub location: Option<String>,
    /// Body bytes (bounded by the transport: never more than `MAX_BYTES`).
    pub body: Vec<u8>,
}

/// The fetch seam. Production is `UreqFetch` (ureq with the screened
/// resolver); tests inject fakes that never open sockets.
pub trait ArtworkFetch: Send + Sync + 'static {
    /// Performs ONE hop within `remaining` — the loader's cumulative budget
    /// left until the source's single deadline. Implementations must bound
    /// their own time (the production agent applies `remaining` as both the
    /// global and recv-body timeout of that request) and must not read more
    /// than `MAX_BYTES` of body.
    fn fetch(&self, target: &RemoteArt, remaining: Duration) -> Result<FetchReply, ArtworkError>;
}

/// Resolves one validated redirect `Location` against the hop it came from.
///
/// The loader drives redirects itself, so every hop re-passes the policy
/// gate: an absolute HTTPS URL is fully re-classified (host, destination,
/// credentials), `http://` hops are blocked outright (L11), scheme-relative
/// and path-relative locations keep the https scheme, and anything else is
/// rejected.
pub fn redirect_target(base: &RemoteArt, location: &str) -> Result<RemoteArt, ArtworkError> {
    let location = location.trim();
    if location.starts_with("http://") {
        return Err(ArtworkError::SchemeBlocked("http".to_string()));
    }
    // Absolute and scheme-relative locations go through the full gate again.
    let reclassified = |rest: String| -> Result<RemoteArt, ArtworkError> {
        match classify_artwork_url(&rest)? {
            ArtworkSource::Remote(target) => Ok(target),
            ArtworkSource::Local(_) => Err(ArtworkError::InvalidUrl("redirect target")),
        }
    };
    if let Some(rest) = location.strip_prefix("//") {
        return reclassified(format!("https://{rest}"));
    }
    if location.starts_with("https://") {
        return reclassified(location.to_string());
    }
    if location.starts_with('/') {
        // Path-relative: same validated host and port, new path.
        if location.len() > MAX_URL_CHARS {
            return Err(ArtworkError::InvalidUrl("redirect path"));
        }
        return Ok(RemoteArt {
            host: base.host.clone(),
            port: base.port,
            path: location.to_string(),
        });
    }
    // Bare relative references would need RFC 3986 base resolution — refused
    // rather than guessed.
    Err(ArtworkError::InvalidUrl("relative redirect"))
}

/// PNG magic bytes.
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

fn is_png(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..8] == PNG_MAGIC
}

/// Width and height as declared by the PNG IHDR chunk — read WITHOUT
/// decoding, so oversized images are rejected before any pixel buffer exists.
fn png_header_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !is_png(bytes) || bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

/// Bounded decode of untrusted image bytes.
///
/// Only PNG and JPEG are supported. The declared dimensions are checked
/// BEFORE decoding (PNG: manual IHDR read; JPEG: zune-jpeg's header-only
/// pass) so a hostile image can never allocate more than
/// `MAX_PIXELS * 4` bytes of pixel buffer. The returned pixmap holds
/// premultiplied pixels — the same representation the tray's raster icons
/// use, so T4 draws it through the usual path.
pub fn decode_artwork(bytes: &[u8]) -> Result<Pixmap, ArtworkError> {
    decode_image_bounded(bytes, MAX_DIMENSION, MAX_PIXELS, None)
}

/// The bounded decode with explicit bounds (the thumbnail path's looser
/// local caps; the cover path keeps [`MAX_DIMENSION`]/[`MAX_PIXELS`]).
///
/// `thumb_box` is the local-thumbnail decode's wish: when set, a JPEG may
/// decode through zune-jpeg's reduced-IDCT path at the coarsest n/8 ratio
/// whose output still covers that box (see [`thumbnail_jpeg_scale`]). PNG
/// has no reduced decode here: it always decodes full size within the
/// same caps and the caller refits it.
fn decode_image_bounded(
    bytes: &[u8],
    max_dimension: u32,
    max_pixels: u64,
    thumb_box: Option<u32>,
) -> Result<Pixmap, ArtworkError> {
    if is_png(bytes) {
        decode_png_bounded(bytes, max_dimension, max_pixels)
    } else if is_jpeg(bytes) {
        decode_jpeg_bounded(bytes, max_dimension, max_pixels, thumb_box)
    } else {
        Err(ArtworkError::UnsupportedFormat)
    }
}

/// Bounded PNG decode (the repository's existing tiny-skia facility).
fn decode_png(bytes: &[u8]) -> Result<Pixmap, ArtworkError> {
    decode_png_bounded(bytes, MAX_DIMENSION, MAX_PIXELS)
}

fn decode_png_bounded(
    bytes: &[u8],
    max_dimension: u32,
    max_pixels: u64,
) -> Result<Pixmap, ArtworkError> {
    let (width, height) = png_header_dimensions(bytes).ok_or(ArtworkError::DecodeFailed("header"))?;
    if width == 0
        || height == 0
        || width > max_dimension
        || height > max_dimension
        || (width as u64) * (height as u64) > max_pixels
    {
        return Err(ArtworkError::BadDimensions);
    }
    Pixmap::decode_png(bytes).map_err(|_| ArtworkError::DecodeFailed("png"))
}

/// JPEG magic: SOI followed by a marker byte.
const JPEG_MAGIC: [u8; 3] = [0xff, 0xd8, 0xff];

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[..3] == JPEG_MAGIC
}

/// The decoder's own dimension caps surface as `LargeDimensions` — the same
/// policy violation, so the same public error.
fn map_jpeg_header_error(err: zune_jpeg::errors::DecodeErrors) -> ArtworkError {
    match err {
        zune_jpeg::errors::DecodeErrors::LargeDimensions(_) => ArtworkError::BadDimensions,
        _ => ArtworkError::DecodeFailed("jpeg header"),
    }
}

/// Bounded JPEG decode through zune-jpeg (minimal dependency, zero deps of
/// its own).
///
/// Header-first: `decode_headers` reads the SOF dimensions without decoding
/// pixels; the bounds are enforced BEFORE `decode` may allocate. Output is
/// forced to RGB and converted to opaque premultiplied RGBA (covers are
/// opaque, so premultiplied == straight).
fn decode_jpeg(bytes: &[u8]) -> Result<Pixmap, ArtworkError> {
    decode_jpeg_bounded(bytes, MAX_DIMENSION, MAX_PIXELS, None)
}

/// The smallest zune-jpeg reduced-IDCT ratio (1/8, 1/4 or 1/2 of the coded
/// size, each dimension rounded up) whose output still covers a `min_box`
/// long side. The caller refits the decoded pixmap into the thumbnail box
/// afterwards, so a reduced decode carries no visible cost — but its decode
/// buffers shrink by the ratio's square: the 58 MP corpus JPEG lands as
/// 1218×750 instead of 9744×6000 (~4 MB of buffers instead of ~409 MB).
/// `None` = the coded size itself is the smallest ratio that still covers
/// the box (small images decode full size, exactly as before).
fn thumbnail_jpeg_scale(width: u32, height: u32, min_box: u32) -> Option<JpegScale> {
    const COARSEST_FIRST: [JpegScale; 3] =
        [JpegScale::Eighth, JpegScale::Quarter, JpegScale::Half];
    let long_side = width.max(height) as usize;
    COARSEST_FIRST.into_iter().find(|scale| {
        (long_side * scale.numerator()).div_ceil(scale.denominator()) >= min_box as usize
    })
}

/// Decodes packed RGB at the decoder's configured OUTPUT geometry — reduced
/// when a scale is set (`output_dimensions`), coded otherwise — and converts
/// it to opaque premultiplied RGBA (covers are opaque, so premultiplied ==
/// straight).
fn decode_jpeg_rgb(decoder: &mut JpegDecoder<ZCursor<&[u8]>>) -> Result<Pixmap, ArtworkError> {
    let Some((width, height)) = decoder.output_dimensions() else {
        return Err(ArtworkError::DecodeFailed("jpeg header"));
    };
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return Err(ArtworkError::BadDimensions);
    };
    if width == 0 || height == 0 {
        return Err(ArtworkError::BadDimensions);
    }
    let pixels = decoder.decode().map_err(|_| ArtworkError::DecodeFailed("jpeg"))?;
    let expected = width as usize * height as usize * 3; // forced RGB output
    if pixels.len() != expected {
        return Err(ArtworkError::DecodeFailed("jpeg size"));
    }
    let mut pixmap =
        Pixmap::new(width, height).ok_or(ArtworkError::DecodeFailed("jpeg alloc"))?;
    for (pixel, chunk) in pixmap.pixels_mut().iter_mut().zip(pixels.chunks_exact(3)) {
        // Covers are opaque; alpha 255 makes premultiplied == straight.
        *pixel = PremultipliedColorU8::from_rgba(chunk[0], chunk[1], chunk[2], 255)
            .ok_or(ArtworkError::DecodeFailed("jpeg"))?;
    }
    Ok(pixmap)
}

/// Bounded JPEG decode through zune-jpeg (minimal dependency, zero deps of
/// its own).
///
/// Header-first: `decode_headers` reads the SOF dimensions without decoding
/// pixels; the bounds are enforced BEFORE any pixel buffer can be allocated.
/// With `thumb_box` set and the coded size large enough, the pixel decode
/// runs through zune-jpeg's reduced-IDCT path at the ratio chosen by
/// [`thumbnail_jpeg_scale`] — chosen only AFTER the coded dims passed the
/// caps, and always ≤ coded, so the hostile-header policy is unchanged (the
/// second decoder parses the same bounded bytes; its coded dims are
/// re-asserted against the ones the caps were computed from).
fn decode_jpeg_bounded(
    bytes: &[u8],
    max_dimension: u32,
    max_pixels: u64,
    thumb_box: Option<u32>,
) -> Result<Pixmap, ArtworkError> {
    // No decoder-level dimension caps: the loader's header-first check
    // below is the single authority and runs before any decode allocation.
    let base_options = DecoderOptions::new_safe().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), base_options);
    // Header-first: SOF dimensions are read WITHOUT decoding pixels, so the
    // bounds are enforced before any pixel buffer can be allocated.
    decoder
        .decode_headers()
        .map_err(map_jpeg_header_error)?;
    let Some((width, height)) = decoder.dimensions() else {
        return Err(ArtworkError::DecodeFailed("jpeg header"));
    };
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return Err(ArtworkError::BadDimensions);
    };
    if width == 0
        || height == 0
        || width > max_dimension
        || height > max_dimension
        || (width as u64) * (height as u64) > max_pixels
    {
        return Err(ArtworkError::BadDimensions);
    }
    let Some(scale) = thumb_box.and_then(|box_| thumbnail_jpeg_scale(width, height, box_)) else {
        // Full-size decode on the headers-already-parsed decoder (covers,
        // small thumbnails): the pre-reduced-IDCT path, byte for byte.
        return decode_jpeg_rgb(&mut decoder);
    };
    let options = base_options.jpeg_set_scale(scale);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(map_jpeg_header_error)?;
    // The second parse saw the same bytes: its coded dims must agree with
    // the ones the caps above were computed from.
    if decoder.dimensions() != Some((width as usize, height as usize)) {
        return Err(ArtworkError::DecodeFailed("jpeg size"));
    }
    decode_jpeg_rgb(&mut decoder)
}

/// The panel's artwork square is 56 logical px (render.rs `MEDIA_ART`); at
/// the shell's max 4x scale that is 224 device pixels. A decoded cover is
/// shrunk to fit this box before it becomes a retained result: the panel
/// refits whatever it gets at draw time (`draw_icon`), so anything larger
/// is pure idle RAM. Pure result shaping — the decode bounds, security
/// checks and generation handling are untouched by this.
const PANEL_COVER_BOX: u32 = 224;

/// Bounds a decoded cover to fit the panel's 224×224 device-pixel box,
/// preserving the aspect ratio and premultiplied alpha. Covers that
/// already fit are returned untouched — no copy, no resample, no realloc.
/// Large covers shrink in two stages: 2×2 box-average halving (correct in
/// premultiplied space) until the remaining step stays at or above 0.5×,
/// then ONE bilinear refit — the same filter `draw_icon` applies at draw
/// time — to the exact fitted size (below 0.5×, point-sampled bilinear
/// would skip texels and alias photographic covers). Runs on the worker
/// thread, never the UI thread.
fn bound_cover_for_panel(pixmap: Pixmap) -> Pixmap {
    fit_pixmap_into(pixmap, PANEL_COVER_BOX)
}

/// Bounds a decoded image to fit a square `max_box` of device pixels,
/// preserving the aspect ratio and premultiplied alpha (the panel cover
/// rule generalized for T5's wallpaper thumbnails — the same two-stage
/// halve-then-bilinear refit, never an upscale). Images that already fit
/// are returned untouched.
pub(crate) fn fit_pixmap_into(pixmap: Pixmap, max_box: u32) -> Pixmap {
    let (mut width, mut height) = (pixmap.width(), pixmap.height());
    if width <= max_box && height <= max_box {
        return pixmap;
    }
    let mut pixmap = pixmap;
    while width.max(height) > 2 * max_box {
        pixmap = halve_pixmap(&pixmap);
        width = pixmap.width();
        height = pixmap.height();
    }
    let scale = max_box as f32 / width.max(height) as f32;
    let new_w = ((width as f32 * scale).floor() as u32).max(1);
    let new_h = ((height as f32 * scale).floor() as u32).max(1);
    if new_w == width && new_h == height {
        return pixmap;
    }
    let Some(mut fitted) = Pixmap::new(new_w, new_h) else {
        // Allocation refused: keeping the decoded cover beats failing a
        // load that already passed every security gate.
        return pixmap;
    };
    let paint = PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() };
    fitted.draw_pixmap(0, 0, pixmap.as_ref(), &paint, Transform::from_scale(scale, scale), None);
    fitted
}

/// One 2×2 box-average halving. Edge texels are edge-replicated so odd
/// sides lose nothing, and premultiplied channels average linearly — the
/// exact box filter in premultiplied space — so the result keeps the
/// invariant r,g,b ≤ a.
fn halve_pixmap(pixmap: &Pixmap) -> Pixmap {
    let (width, height) = (pixmap.width(), pixmap.height());
    let new_w = (width / 2).max(1);
    let new_h = (height / 2).max(1);
    let mut out = Pixmap::new(new_w, new_h).expect("halved cover alloc");
    let src = pixmap.data();
    let dst = out.data_mut();
    let (w, h) = (width as usize, height as usize);
    for y in 0..new_h as usize {
        let y0 = (2 * y).min(h - 1);
        let y1 = (y0 + 1).min(h - 1);
        for x in 0..new_w as usize {
            let x0 = (2 * x).min(w - 1);
            let x1 = (x0 + 1).min(w - 1);
            let d = (y * new_w as usize + x) * 4;
            for c in 0..4 {
                let sum = u16::from(src[(y0 * w + x0) * 4 + c])
                    + u16::from(src[(y0 * w + x1) * 4 + c])
                    + u16::from(src[(y1 * w + x0) * 4 + c])
                    + u16::from(src[(y1 * w + x1) * 4 + c]);
                dst[d + c] = (sum / 4) as u8;
            }
        }
    }
    out
}

/// Loads artwork from a local `file://` source.
///
/// The open is nonblocking and symlink-refusing, the regular-file check and
/// size cap use the OPEN descriptor, and the read is bounded by `take()` —
/// see `open_local_file`. Only files that DECODE as images are accepted;
/// raw bytes are never handed to anyone.
fn load_local_file(path: &Path) -> Result<Pixmap, ArtworkError> {
    load_local_file_bounded(path, MAX_BYTES, MAX_DIMENSION, MAX_PIXELS, None)
}

/// The same bounded pipeline with explicit bounds: the wallpaper
/// thumbnails decode through LOOSER caps than the network cover path
/// (F17 T11 S15 — the real ~/Pictures/Wallpapers holds 4K/8K PNGs and
/// multi-megabyte JPEGs the cover caps reject wholesale, which painted
/// the placeholder for most of the carousel). The bounds stay real: one
/// decode at a time on the worker thread, the pixel budget still caps
/// the transient decode buffer, and the thumbnail is refitted to
/// `THUMB_BOX` before anything is retained.
/// The thumbnail decode's byte cap: local files the user owns, but still
/// bounded (64 MiB covers any realistic wallpaper; a hostile swap-in
/// cannot allocate past it).
pub(crate) const THUMB_MAX_BYTES: usize = 64 * 1024 * 1024;
/// The thumbnail decode's pixel budget: up to 10K-class wallpapers fit
/// (the real corpus's largest is 9744x6000 = 58.5 MP). The budget caps
/// the CODED dims the way it always did; the decode buffers themselves
/// are far smaller now — JPEGs decode through zune-jpeg's reduced-IDCT
/// path at ≤1/2 linear size (the 58 MP file lands as 1218×750 ≈ 4 MB of
/// buffers), and PNG keeps its full RGBA decode (worst case within the
/// budget ≈ 234 MB transient; the real corpus's largest PNG is 4K ≈ 33
/// MB), worker-side, one decode at a time.
pub(crate) const THUMB_MAX_PIXELS: u64 = 64_000_000;
/// The thumbnail decode's per-side cap (12000 covers any realistic
/// wallpaper; the cover path's own 4096 cap stays untouched).
pub(crate) const THUMB_MAX_DIMENSION: u32 = 12000;

fn load_local_file_bounded(
    path: &Path,
    max_bytes: usize,
    max_dimension: u32,
    max_pixels: u64,
    thumb_box: Option<u32>,
) -> Result<Pixmap, ArtworkError> {
    let (file, len) = open_local_file_bounded(path, max_bytes)?;
    let mut bytes = Vec::with_capacity(len);
    // take() bounds the read even if the file grows behind the fstat.
    let mut bounded = file.take(max_bytes as u64 + 1);
    bounded
        .read_to_end(&mut bytes)
        .map_err(|err| ArtworkError::ReadFailed(bounded_reason(err.to_string())))?;
    if bytes.len() > max_bytes {
        return Err(ArtworkError::TooLarge);
    }
    decode_image_bounded(&bytes, max_dimension, max_pixels, thumb_box)
}

/// Reads and decodes a LOCAL image file by path through the same bounded
/// pipeline as [`load_local_file`] (T5's wallpaper thumbnails): the
/// nonblocking symlink-refusing open, the size cap off the open
/// descriptor, and PNG/JPEG-only bounded decoding. Raw bytes never leave
/// the function.
pub(crate) fn read_local_image(path: &Path) -> Result<Pixmap, ArtworkError> {
    load_local_file(path)
}

/// [`read_local_image`] for the wallpaper carousel's thumbnails: the same
/// looser local caps (`THUMB_*`) PLUS zune-jpeg's reduced-IDCT decode for
/// JPEGs — `thumb_box` is the long side the refitted thumbnail must still
/// cover (see [`thumbnail_jpeg_scale`]); PNGs have no reduced decode and
/// always take the full-size path within the same caps.
pub(crate) fn read_local_thumbnail(path: &Path, thumb_box: u32) -> Result<Pixmap, ArtworkError> {
    load_local_file_bounded(
        path,
        THUMB_MAX_BYTES,
        THUMB_MAX_DIMENSION,
        THUMB_MAX_PIXELS,
        Some(thumb_box),
    )
}

/// Opens a local source without blocking and without path re-resolution:
///
/// * `O_NOFOLLOW` — a symlinked final component is refused (and the classic
///   check-then-open symlink swap cannot happen).
/// * `O_NONBLOCK` — opening a FIFO swapped in by a hostile player returns
///   instantly instead of blocking the worker forever.
/// * The file type (must be a regular file) and size are read from the OPEN
///   descriptor via `fstat`, then the same descriptor is read — nothing
///   re-resolves the path in between.
///
/// Returns the file plus the fstat size (a capacity hint, not a trust
/// anchor — the read is bounded separately).
fn open_local_file(path: &Path) -> Result<(File, usize), ArtworkError> {
    open_local_file_bounded(path, MAX_BYTES)
}

fn open_local_file_bounded(path: &Path, max_bytes: usize) -> Result<(File, usize), ArtworkError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| ArtworkError::ReadFailed(bounded_reason(err.to_string())))?;
    // fstat the OPEN descriptor: file type and size are what will be read,
    // not what the path points at now.
    let meta = file
        .metadata()
        .map_err(|err| ArtworkError::ReadFailed(bounded_reason(err.to_string())))?;
    if !meta.is_file() {
        return Err(ArtworkError::ReadFailed("not a regular file".to_string()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(ArtworkError::TooLarge);
    }
    Ok((file, meta.len().min(max_bytes as u64) as usize))
}

/// The full load pipeline for one validated source.
///
/// Drives the (bounded) transport hop-by-hop, re-validating every redirect,
/// then decodes. Aborts the moment `current` no longer equals `generation`
/// — stale work is abandoned as early as possible and its result is never
/// delivered.
pub fn load_artwork(
    transport: &dyn ArtworkFetch,
    current: &AtomicU64,
    generation: u64,
    source: ArtworkSource,
    deadline: Instant,
) -> Result<Pixmap, ArtworkError> {
    if generation != current.load(Ordering::Acquire) {
        return Err(ArtworkError::Cancelled);
    }
    match source {
        ArtworkSource::Local(path) => load_local_file(&path).map(bound_cover_for_panel),
        ArtworkSource::Remote(mut target) => {
            for hop in 0..=MAX_REDIRECTS {
                if Instant::now() >= deadline {
                    return Err(ArtworkError::TooSlow);
                }
                if generation != current.load(Ordering::Acquire) {
                    return Err(ArtworkError::Cancelled);
                }
                // Exact cumulative cap: this hop gets only the time left
                // until the source's single deadline.
                let remaining = deadline.saturating_duration_since(Instant::now());
                let reply = transport.fetch(&target, remaining)?;
                if (300..400).contains(&reply.status) {
                    if hop == MAX_REDIRECTS {
                        return Err(ArtworkError::TooManyRedirects);
                    }
                    let location = reply
                        .location
                        .ok_or(ArtworkError::InvalidUrl("redirect without location"))?;
                    target = redirect_target(&target, &location)?;
                    continue;
                }
                if reply.status != 200 {
                    return Err(ArtworkError::TransportFailed(bounded_reason(format!(
                        "HTTP {}",
                        reply.status
                    ))));
                }
                if reply.body.len() > MAX_BYTES {
                    return Err(ArtworkError::TooLarge);
                }
                // The terminal hop can complete after the deadline (its
                // transport bound is per-hop); a source that overran its
                // budget must not decode and deliver late artwork.
                if Instant::now() >= deadline {
                    return Err(ArtworkError::TooSlow);
                }
                return decode_artwork(&reply.body).map(bound_cover_for_panel);
            }
            // Unreachable: every loop arm returns.
            Err(ArtworkError::TooManyRedirects)
        }
    }
}

/// One result event, tagged with the request generation by the channel tuple.
#[derive(Clone, PartialEq)]
pub enum ArtworkEvent {
    /// Artwork decoded and ready to draw.
    Loaded(Pixmap),
    /// Loading failed; the reason is bounded and display-safe.
    Failed(ArtworkError),
}

impl fmt::Debug for ArtworkEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // Never dump pixel bytes into logs.
            ArtworkEvent::Loaded(pixmap) => {
                write!(f, "Loaded(pixmap {}x{})", pixmap.width(), pixmap.height())
            }
            ArtworkEvent::Failed(err) => write!(f, "Failed({err})"),
        }
    }
}

/// Pure consumer gate: T4 keeps the generation `request` returned and drops
/// any event whose generation differs from the loader's current one. The
/// loader already drops stale results itself; this is the second lock on the
/// same door, so a consumer that races the channel can never render stale
/// artwork.
pub fn artwork_event_is_current(event_generation: u64, loader_current: u64) -> bool {
    event_generation == loader_current
}

/// Standalone on-demand artwork loader (T3; consumed by the panel in T4).
///
/// `new` wires the production transport (ureq + screened resolver). Every
/// `request` bumps a generation and queues a job for the loader's ONE
/// worker; results are pushed onto the parent's calloop channel as
/// `(generation, event)`.
pub struct ArtworkLoader {
    core: Arc<LoaderCore>,
}

/// State shared between the loader handle and its single worker thread.
struct LoaderCore {
    transport: Arc<dyn ArtworkFetch>,
    events: Sender<(u64, ArtworkEvent)>,
    state: Mutex<LoaderState>,
    signal: Condvar,
    current: AtomicU64,
    budget: Duration,
}

struct LoaderState {
    /// Pending jobs, oldest first. Bounded: see `PENDING_CAP`.
    queue: std::collections::VecDeque<Job>,
    /// The single worker is spawned lazily on the first request.
    worker_started: bool,
    /// Set by `ArtworkLoader::drop` — wakes and stops the worker.
    shutdown: bool,
}

/// One pending load: a validated source, its generation and the absolute
/// deadline for its whole (redirect-inclusive) fetch.
struct Job {
    generation: u64,
    source: ArtworkSource,
    deadline: Instant,
}

impl ArtworkLoader {
    /// Production constructor: ureq agent, explicit proxy(None), HTTPS-only,
    /// bundled webpki roots, no internal redirects (the loader drives them).
    pub fn new(events: Sender<(u64, ArtworkEvent)>) -> Self {
        Self::with_transport(events, Arc::new(UreqFetch::new()), FETCH_BUDGET)
    }

    fn with_transport(
        events: Sender<(u64, ArtworkEvent)>,
        transport: Arc<dyn ArtworkFetch>,
        budget: Duration,
    ) -> Self {
        Self {
            core: Arc::new(LoaderCore {
                transport,
                events,
                state: Mutex::new(LoaderState {
                    queue: std::collections::VecDeque::new(),
                    worker_started: false,
                    shutdown: false,
                }),
                signal: Condvar::new(),
                current: AtomicU64::new(0),
                budget,
            }),
        }
    }

    /// Requests artwork for `art_url` (the raw `mpris:artUrl` string).
    ///
    /// Fails fast with the classification error when the URL is outside the
    /// policy (nothing is queued, no generation is consumed). Otherwise
    /// queues the job for the single worker and returns the request
    /// generation; events arrive on the channel with that generation.
    ///
    /// Cheap and non-blocking: pure URL validation plus a bounded queue
    /// push and one condvar kick. When the queue is full, the oldest
    /// pending request is dropped — the latest always wins.
    pub fn request(&self, art_url: &str) -> Result<u64, ArtworkError> {
        let source = classify_artwork_url(art_url)?;
        let generation = self.core.current.fetch_add(1, Ordering::AcqRel) + 1;
        self.core.enqueue(Job {
            generation,
            source,
            deadline: Instant::now() + self.core.budget,
        });
        Ok(generation)
    }

    /// Invalidates every queued and in-flight request (panel closed, track
    /// changed). Pending jobs are skipped without fetching; the in-flight
    /// job aborts at its next hop boundary.
    ///
    /// T4 contract: when the displayed player's artwork disappears — a
    /// track change to a sourceless or invalid source, a cleared
    /// `mpris:artUrl`, or a failed source — the panel MUST call `cancel`
    /// (or issue a superseding request) so stale artwork is never shown.
    pub fn cancel(&self) {
        self.core.current.fetch_add(1, Ordering::AcqRel);
    }

    /// The generation the next `request` would produce; also the value the
    /// consumer gate compares against.
    pub fn current_generation(&self) -> u64 {
        self.core.current.load(Ordering::Acquire)
    }
}

impl LoaderCore {
    /// Queues one job — never blocks the caller. Bounded work: when the
    /// pending queue is full the OLDEST pending job is dropped (latest
    /// wins), and exactly one worker thread is ever spawned per loader,
    /// lazily on the first request.
    fn enqueue(self: &Arc<Self>, job: Job) {
        let mut state = self.state.lock().expect("loader state");
        if state.shutdown {
            return;
        }
        // Exactly one worker per loader, spawned lazily on the first
        // request — no unbounded thread creation under churn.
        if !state.worker_started {
            state.worker_started = true;
            let core = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("oh-shell-artwork".to_string())
                .spawn(move || run_worker(core));
            if let Err(err) = spawned {
                // Degradation mirrors media's feed-thread spawn failure:
                // report it on the channel instead of leaving the panel
                // waiting, and let the next request retry the spawn.
                state.worker_started = false;
                drop(state);
                let _ = self.events.send((
                    job.generation,
                    ArtworkEvent::Failed(ArtworkError::TransportFailed(bounded_reason(
                        err.to_string(),
                    ))),
                ));
                return;
            }
        }
        // Latest wins: a full queue drops its OLDEST pending job. The
        // in-flight job is not in the queue and is never dropped here.
        if state.queue.len() >= PENDING_CAP {
            state.queue.pop_front();
        }
        state.queue.push_back(job);
        drop(state);
        self.signal.notify_one();
    }
}

/// The ONE worker thread per loader. Serves jobs oldest-first; superseded
/// pending jobs are skipped at dequeue WITHOUT fetching, the in-flight job's
/// own generation checks (inside `load_artwork`) abort it at every hop
/// boundary, and stale results are never delivered.
fn run_worker(core: Arc<LoaderCore>) {
    loop {
        let job = {
            let mut state = core.state.lock().expect("loader state");
            loop {
                if state.shutdown {
                    return;
                }
                match state.queue.pop_front() {
                    Some(job) => break job,
                    None => state = core.signal.wait(state).expect("loader state"),
                }
            }
        };
        // Latest wins: a job superseded while queued is skipped WITHOUT
        // fetching — stale work never initiates a hop.
        if job.generation != core.current.load(Ordering::Acquire) {
            continue;
        }
        let result = load_artwork(
            core.transport.as_ref(),
            &core.current,
            job.generation,
            job.source,
            job.deadline,
        );
        let event = match result {
            Ok(pixmap) => ArtworkEvent::Loaded(pixmap),
            Err(err) => ArtworkEvent::Failed(err),
        };
        // Latest request only: a stale result is never delivered, even if
        // the transport finished after the request was invalidated.
        if job.generation == core.current.load(Ordering::Acquire) {
            let _ = core.events.send((job.generation, event));
        }
    }
}

impl Drop for ArtworkLoader {
    fn drop(&mut self) {
        // Destruction invalidates exactly like cancel(): the generation bump
        // stops the in-flight job at its next hop boundary and forbids any
        // result delivery that races the loader's teardown; the shutdown
        // flag then wakes and retires the worker thread.
        self.core.current.fetch_add(1, Ordering::AcqRel);
        let mut state = self.core.state.lock().expect("loader state");
        state.shutdown = true;
        self.core.signal.notify_all();
    }
}

/// DNS resolver seam: resolves with ureq's bounded default resolver, then
/// screens EVERY address before the connector may touch any of them. This
/// closes the DNS-rebinding window: resolution and connection share one
/// address list, and no private/special address ever reaches a socket.
#[derive(Debug)]
struct ScreenedResolver;

impl Resolver for ScreenedResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, UreqError> {
        let addrs = DefaultResolver::default().resolve(uri, config, timeout)?;
        screen_addrs(&addrs).map_err(|_| UreqError::HostNotFound)
    }
}

/// Production transport: ureq with every risky default nailed down.
struct UreqFetch {
    agent: Agent,
}

impl UreqFetch {
    fn new() -> Self {
        let config = Config::builder()
            // Never ambient proxies or credentials (risk item: no ambient
            // proxy/config — ureq's default config reads the environment).
            .proxy(None)
            .https_only(true)
            // The loader inspects statuses itself to drive redirects.
            .http_status_as_error(false)
            // Redirects are NEVER followed internally; every hop goes back
            // through `classify_artwork_url` / `redirect_target`.
            .max_redirects(0)
            // Total bounded time per hop: the call itself and the body read
            // each carry the budget (the loader budget bounds the rest).
            .timeout_global(Some(FETCH_BUDGET))
            .timeout_recv_body(Some(FETCH_BUDGET))
            .build();
        let connector = ().chain(TcpConnector::default()).chain(RustlsConnector::default());
        Self { agent: Agent::with_parts(config, connector, ScreenedResolver) }
    }
}

impl ArtworkFetch for UreqFetch {
    fn fetch(&self, target: &RemoteArt, remaining: Duration) -> Result<FetchReply, ArtworkError> {
        let uri = remote_uri(target);
        let mut response = self
            .agent
            .get(&uri)
            .config()
            // Per-request override: this hop gets only the time left until
            // the loader's deadline, so the whole redirect chain — call and
            // body reads alike — is capped by ONE cumulative budget.
            .timeout_global(Some(remaining))
            .timeout_recv_body(Some(remaining))
            .build()
            .call()
            .map_err(map_ureq_error)?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_BYTES as u64)
            .read_to_vec()
            .map_err(map_ureq_error)?;
        Ok(FetchReply { status, location, body })
    }
}

/// Builds the HTTPS URI for a validated target (IPv6 hosts re-bracketed).
fn remote_uri(target: &RemoteArt) -> String {
    let host = if target.host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{}]", target.host)
    } else {
        target.host.clone()
    };
    format!("https://{}:{}{}", host, target.port, target.path)
}

fn map_ureq_error(err: UreqError) -> ArtworkError {
    match err {
        UreqError::Timeout(_) => ArtworkError::TooSlow,
        UreqError::BodyExceedsLimit(_) => ArtworkError::TooLarge,
        other => ArtworkError::TransportFailed(bounded_reason(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::channel::{channel, Channel};
    use std::fs;
    use std::collections::VecDeque;
    use std::net::Ipv6Addr;
    use std::sync::Mutex;
    use tiny_skia::PremultipliedColorU8;

    const EVENT_TIMEOUT: Duration = Duration::from_secs(2);

    /// A small synthetic PNG fixture (never a real download; 100% in-process).
    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut pixmap = Pixmap::new(width, height).expect("test pixmap");
        for pixel in pixmap.pixels_mut() {
            *pixel = PremultipliedColorU8::from_rgba(200, 40, 20, 255).expect("opaque color");
        }
        pixmap.encode_png().expect("test png encode")
    }

    fn remote(host: &str, path: &str) -> RemoteArt {
        RemoteArt { host: host.to_string(), port: 443, path: path.to_string() }
    }

    fn png_reply(body: Vec<u8>) -> Result<FetchReply, ArtworkError> {
        Ok(FetchReply { status: 200, location: None, body })
    }

    fn redirect_reply(location: &str) -> Result<FetchReply, ArtworkError> {
        Ok(FetchReply { status: 302, location: Some(location.to_string()), body: Vec::new() })
    }

    fn status_reply(status: u16) -> Result<FetchReply, ArtworkError> {
        Ok(FetchReply { status, location: None, body: Vec::new() })
    }

    /// Blocks the call whose path matches the gate key until released; other
    /// calls run immediately. Keying on the URL (not call order) keeps the
    /// freshness tests deterministic regardless of worker-thread start order.
    #[derive(Default)]
    struct Gate {
        locked: Mutex<bool>,
        cv: std::sync::Condvar,
    }

    impl Gate {
        fn new_locked() -> Self {
            Self { locked: Mutex::new(true), cv: std::sync::Condvar::new() }
        }

        fn wait(&self) {
            let mut locked = self.locked.lock().expect("gate lock");
            while *locked {
                locked = self.cv.wait(locked).expect("gate wait");
            }
        }

        fn release(&self) {
            *self.locked.lock().expect("gate lock") = false;
            self.cv.notify_all();
        }
    }

    struct FakeFetch {
        script: Mutex<VecDeque<Result<FetchReply, ArtworkError>>>,
        calls: Mutex<Vec<RemoteArt>>,
        gate_path: Option<(String, Arc<Gate>)>,
    }

    impl FakeFetch {
        fn scripted(replies: Vec<Result<FetchReply, ArtworkError>>) -> Self {
            Self {
                script: Mutex::new(replies.into()),
                calls: Mutex::new(Vec::new()),
                gate_path: None,
            }
        }

        fn gated(path: &str, replies: Vec<Result<FetchReply, ArtworkError>>) -> Self {
            Self {
                gate_path: Some((path.to_string(), Arc::new(Gate::new_locked()))),
                ..Self::scripted(replies)
            }
        }

        fn recorded_calls(&self) -> Vec<RemoteArt> {
            self.calls.lock().expect("calls").clone()
        }

        /// Releases the parked call (freshness/cancel tests).
        fn release_gate(&self) {
            if let Some((_, gate)) = &self.gate_path {
                gate.release();
            }
        }
    }

    impl ArtworkFetch for FakeFetch {
        fn fetch(&self, target: &RemoteArt, _remaining: Duration) -> Result<FetchReply, ArtworkError> {
            self.calls.lock().expect("calls").push(target.clone());
            if let Some((path, gate)) = &self.gate_path {
                if target.path == *path {
                    gate.wait();
                }
            }
            loop {
                let next = self.script.lock().expect("script").pop_front();
                match next {
                    Some(Ok(reply)) => return Ok(reply),
                    Some(Err(err)) => return Err(err),
                    None => panic!("fake fetch script exhausted"),
                }
            }
        }
    }

    /// A script entry that just burns wall-clock time.
    enum TimedScript {
        Reply(Result<FetchReply, ArtworkError>),
        Sleep(Duration),
    }

    /// Burns wall-clock time and records the remaining budget the loader
    /// passes to each hop (the exact-cumulative-cap contract).
    struct TimedFake {
        script: Mutex<VecDeque<TimedScript>>,
        calls: Mutex<Vec<(RemoteArt, Duration)>>,
    }

    impl TimedFake {
        fn new(script: Vec<TimedScript>) -> Self {
            Self { script: Mutex::new(script.into()), calls: Mutex::new(Vec::new()) }
        }

        fn recorded_calls(&self) -> Vec<RemoteArt> {
            self.calls.lock().expect("calls").iter().map(|(target, _)| target.clone()).collect()
        }

        fn recorded_remaining(&self, hop: usize) -> Duration {
            self.calls.lock().expect("calls")[hop].1
        }
    }

    impl ArtworkFetch for TimedFake {
        fn fetch(&self, target: &RemoteArt, remaining: Duration) -> Result<FetchReply, ArtworkError> {
            self.calls.lock().expect("calls").push((target.clone(), remaining));
            loop {
                let next = self.script.lock().expect("script").pop_front();
                match next {
                    Some(TimedScript::Sleep(duration)) => std::thread::sleep(duration),
                    Some(TimedScript::Reply(reply)) => return reply,
                    None => panic!("timed fake script exhausted"),
                }
            }
        }
    }

    fn loader_with(
        transport: impl ArtworkFetch + 'static,
        budget: Duration,
    ) -> (ArtworkLoader, Channel<(u64, ArtworkEvent)>) {
        let (tx, rx) = channel();
        let loader =
            ArtworkLoader::with_transport(tx, Arc::new(transport), budget);
        (loader, rx)
    }

    /// Bounded wait for exactly `expected` events (test-only; the loader
    /// itself never polls).
    fn wait_events(
        rx: &Channel<(u64, ArtworkEvent)>,
        expected: usize,
        what: &str,
    ) -> Vec<(u64, ArtworkEvent)> {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        let mut events = Vec::new();
        while events.len() < expected {
            if Instant::now() >= deadline {
                panic!("{what}: only {} of {expected} events arrived", events.len());
            }
            match rx.try_recv() {
                Ok(msg) => events.push(msg),
                _ => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        events
    }

    /// Asserts nothing arrives inside `window` — used for stale-dropping.
    fn expect_no_event(rx: &Channel<(u64, ArtworkEvent)>, window: Duration, what: &str) {
        let deadline = Instant::now() + window;
        while Instant::now() < deadline {
            match rx.try_recv() {
                Ok(msg) => panic!("{what}: unexpected event {msg:?}"),
                _ => std::thread::sleep(Duration::from_millis(2)),
            }
        }
    }

    /// Test-only private fixture directory: created atomically (a single
    /// mkdir that fails on any pre-existing final component — symlinks are
    /// never followed), forced to mode 0700 regardless of ambient umask,
    /// uniquely named (pid + per-process counter), and removed on drop so
    /// tests never leave fixtures behind or touch pre-existing paths.
    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "oh-shell-artwork-{tag}-{}-{unique:04}",
                std::process::id()
            ));
            // Mode is applied AT creation (single atomic mkdir); the guard
            // retains its collision protections and asserts the result.
            create_private_dir(&dir).expect("atomic private temp dir");
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&dir).expect("probe own dir").permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "ambient umask stripped owner bits from the private fixture dir: {mode:o}");
            }
            Self { path: dir }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Creates one private directory with mode applied AT creation: a
    /// single atomic mkdir(2) with 0700 — no create-then-chmod window, so a
    /// permissive umask can never expose the directory for even an instant
    /// (a umask can only strip bits from 0700, never add group/other access).
    /// Collision protections are retained: non-recursive creation fails on
    /// ANY pre-existing final component, including a symlink.
    fn create_private_dir(dir: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }

    #[test]
    fn temp_dir_mode_is_0700_at_creation_under_permissive_umask() {
        if std::env::var("OH_SHELL_ARTWORK_UMASK_PROBE").is_ok() {
            // Isolated child branch: this fresh harness process sets a
            // permissive umask process-wide — legally, because no other
            // test shares this process. The parent never changes its umask.
            unsafe {
                libc::umask(0o000);
            }
            let guard = TempDirGuard::new("umask probe");
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(guard.path()).expect("probe dir").permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "dir was exposed at creation under umask 0000: {mode:o}");
            return;
        }
        // Parent branch: re-invoke THIS harness binary for the single probe
        // test with the probe env set. The umask change lives and dies in
        // the child — the threaded test process is never touched.
        let exe = std::env::current_exe().expect("test binary path");
        let output = std::process::Command::new(exe)
            .args([
                "artwork::tests::temp_dir_mode_is_0700_at_creation_under_permissive_umask",
                "--exact",
                "--nocapture",
            ])
            .env("OH_SHELL_ARTWORK_UMASK_PROBE", "1")
            .output()
            .expect("spawn isolated probe");
        assert!(
            output.status.success(),
            "isolated umask probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn creation_refuses_pre_existing_directories() {
        let dir = TempDirGuard::new("collision");
        let planted = dir.path().join("planted");
        fs::create_dir(&planted).expect("plant the target");
        assert!(
            create_private_dir(&planted).is_err(),
            "atomic creation must refuse pre-existing directories"
        );
    }

    #[test]
    fn temp_dir_guard_is_private_unique_and_cleaned_up() {
        let first = TempDirGuard::new("guard");
        let first_path = first.path().to_path_buf();
        let second = TempDirGuard::new("guard");
        let second_path = second.path().to_path_buf();
        // Private: owner-only, regardless of ambient umask.
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&first_path).expect("guard dir").permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "fixture dir must be private: {mode:o}");
        }
        // Unique: atomic creation never collides, reuses, or follows a
        // pre-existing path.
        assert_ne!(first_path, second_path);
        assert!(first_path.is_dir());
        // Cleanup guard: nothing is left behind.
        drop(first);
        assert!(!first_path.exists(), "guard must clean up on drop");
        drop(second);
        assert!(!second_path.exists(), "guard must clean up on drop");
    }

    /// Synthetic 7×5 solid-color JPEG (200,40,20), generated once offline
    /// and embedded — never a real download; 100% in-process.
    const JPEG_FIXTURE_7X5: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x02, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x02, 0x01, 0x01, 0x01, 0x02, 0x02, 0x02, 0x02, 0x02, 0x04, 0x03, 0x02, 0x02, 0x02,
        0x02, 0x05, 0x04, 0x04, 0x03, 0x04, 0x06, 0x05, 0x06, 0x06, 0x06, 0x05, 0x06, 0x06, 0x06,
        0x07, 0x09, 0x08, 0x06, 0x07, 0x09, 0x07, 0x06, 0x06, 0x08, 0x0b, 0x08, 0x09, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x06, 0x08, 0x0b, 0x0c, 0x0b, 0x0a, 0x0c, 0x09, 0x0a, 0x0a, 0x0a, 0xff,
        0xdb, 0x00, 0x43, 0x01, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x05, 0x03, 0x03, 0x05, 0x0a,
        0x07, 0x06, 0x07, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x05,
        0x00, 0x07, 0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xff, 0xc4, 0x00,
        0x1f, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b,
        0xff, 0xc4, 0x00, 0xb5, 0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05,
        0x04, 0x04, 0x00, 0x00, 0x01, 0x7d, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21,
        0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08,
        0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a,
        0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37,
        0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56,
        0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75,
        0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93,
        0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9,
        0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6,
        0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
        0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7,
        0xf8, 0xf9, 0xfa, 0xff, 0xc4, 0x00, 0x1f, 0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05,
        0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0xff, 0xc4, 0x00, 0xb5, 0x11, 0x00, 0x02, 0x01, 0x02,
        0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77, 0x00, 0x01, 0x02,
        0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22,
        0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15,
        0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
        0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47,
        0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66,
        0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84,
        0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a,
        0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7,
        0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4,
        0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea,
        0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xff, 0xda, 0x00, 0x0c, 0x03, 0x01,
        0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00, 0xf9, 0x5e, 0x8a, 0x28, 0xaf, 0xe6, 0xb3,
        0xfd, 0x48, 0x3f, 0xff, 0xd9
    ];

    // ---- URL gate -------------------------------------------------------

    #[test]
    fn https_url_classifies_to_remote() {
        let source = classify_artwork_url("https://cdn.example.com/art/cover.png?size=500").unwrap();
        assert_eq!(source, ArtworkSource::Remote(remote("cdn.example.com", "/art/cover.png?size=500")));
    }

    #[test]
    fn plain_http_is_blocked_by_default() {
        // L11: «Locales y HTTPS por defecto» — http is never allowed.
        let err = classify_artwork_url("http://cdn.example.com/cover.png").unwrap_err();
        assert!(matches!(err, ArtworkError::SchemeBlocked(scheme) if scheme == "http"));
    }

    #[test]
    fn other_schemes_are_blocked() {
        for raw in ["data:image/png;base64,AAAA", "ftp://host/cover.png", "cover.jpg", "//host/x"] {
            let err = classify_artwork_url(raw).unwrap_err();
            assert!(
                matches!(err, ArtworkError::SchemeBlocked(_) | ArtworkError::InvalidUrl(_)),
                "expected {raw} to be blocked, got {err}"
            );
        }
    }

    #[test]
    fn file_url_with_percent_escapes_classifies() {
        let source =
            classify_artwork_url("file:///home/user/Music/My%20Band/cover.png").unwrap();
        assert_eq!(
            source,
            ArtworkSource::Local(PathBuf::from("/home/user/Music/My Band/cover.png"))
        );
        let source = classify_artwork_url("file://localhost/tmp/cover.png").unwrap();
        assert_eq!(source, ArtworkSource::Local(PathBuf::from("/tmp/cover.png")));
    }

    #[test]
    fn file_url_with_remote_authority_is_rejected() {
        let err = classify_artwork_url("file://server/share/cover.png").unwrap_err();
        assert!(matches!(err, ArtworkError::InvalidUrl("file authority")));
    }

    #[test]
    fn credentials_in_urls_are_rejected() {
        let err = classify_artwork_url("https://user:pass@cdn.example.com/cover.png").unwrap_err();
        assert_eq!(err, ArtworkError::CredentialsBlocked);
        let err = classify_artwork_url("https://token@cdn.example.com/cover.png").unwrap_err();
        assert_eq!(err, ArtworkError::CredentialsBlocked);
    }

    #[test]
    fn ip_literals_are_screened_at_classify_time() {
        // No DNS needed to reject these.
        assert_eq!(
            classify_artwork_url("https://127.0.0.1/cover.png").unwrap_err(),
            ArtworkError::PrivateAddress
        );
        assert_eq!(
            classify_artwork_url("https://[::1]/cover.png").unwrap_err(),
            ArtworkError::PrivateAddress
        );
        assert_eq!(
            classify_artwork_url("https://192.168.1.10/cover.png").unwrap_err(),
            ArtworkError::PrivateAddress
        );
        // Global literals pass classification.
        let source = classify_artwork_url("https://1.1.1.1/cover.png").unwrap();
        assert_eq!(source, ArtworkSource::Remote(remote("1.1.1.1", "/cover.png")));
        let source = classify_artwork_url("https://[2606:4700::1111]/cover.png").unwrap();
        assert_eq!(source, ArtworkSource::Remote(remote("2606:4700::1111", "/cover.png")));
    }

    #[test]
    fn malformed_urls_are_rejected() {
        for raw in [
            "",
            "https://",
            "https://host",              // no path
            "https://host:0/cover.png",  // port 0
            "https://host:99999/cover.png",
            "https://host:65536/cover.png",
            "https://host:%zz/cover.png",
            "https://ho st/cover.png",   // space in host
            "https://[not-ip]/cover.png",
            "https://ho..st/cover.png",  // empty label
            "https://-host/cover.png",
            &format!("https://host/{}", "a".repeat(MAX_URL_CHARS)),
        ] {
            let err = classify_artwork_url(raw).unwrap_err();
            assert!(matches!(err, ArtworkError::InvalidUrl(_)), "expected {raw} rejected, got {err:?}");
        }
        // Control characters anywhere are rejected.
        assert!(classify_artwork_url("https://host/cover\n.png").is_err());
        // file paths with query or fragment are rejected.
        assert!(classify_artwork_url("file:///tmp/cover.png?x=1").is_err());
        assert!(classify_artwork_url("file:///tmp/cover.png#frag").is_err());
    }

    // ---- Address screening ---------------------------------------------

    #[test]
    fn v4_special_ranges_are_blocked() {
        let blocked = [
            "0.0.0.0", "0.1.2.3",          // this-network
            "10.0.0.1", "10.255.255.255",  // private
            "127.0.0.1", "127.255.0.1",    // loopback
            "169.254.1.1",                 // link-local
            "172.16.0.1", "172.31.255.255",// private
            "192.168.0.1",                 // private
            "100.64.0.1", "100.127.255.255", // CGNAT
            "192.0.2.1",                   // TEST-NET-1
            "198.18.0.1", "198.19.255.255",// benchmarking
            "198.51.100.7",                // TEST-NET-2
            "203.0.113.9",                 // TEST-NET-3
            "224.0.0.1",                   // multicast
            "240.0.0.1", "255.255.255.255",// reserved + broadcast
        ];
        for raw in blocked {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!socket_addr_allowed(SocketAddr::new(ip, 443)), "{raw} must be blocked");
        }
    }

    #[test]
    fn v6_special_and_embedded_families_are_blocked() {
        let blocked = [
            "::",                    // unspecified
            "::1",                   // loopback
            "fe80::1",               // link-local
            "fc00::1", "fd12:3456::1", // unique-local
            "ff02::1",               // multicast
            "2001:db8::1",           // documentation
            "::ffff:10.0.0.1",       // v4-mapped private
            "::ffff:127.0.0.1",      // v4-mapped loopback
            "64:ff9b::a00:1",        // NAT64 to 10.0.0.1
            "2002:a00:1::",          // 6to4 to 10.0.0.1
            "2001:0000:a00:1::1",    // Teredo server 10.0.0.1 — blocked
        ];
        for raw in blocked {
            let ip: Ipv6Addr = raw.parse().unwrap();
            assert!(!socket_addr_allowed(SocketAddr::new(IpAddr::V6(ip), 443)), "{raw} must be blocked");
        }
    }

    #[test]
    fn deprecated_site_local_fec0_is_blocked() {
        // fec0::/10 (RFC 3879-deprecated site-local) must be refused at the
        // edges and through the middle of the range: fec0–feff first byte.
        let blocked = [
            "fec0::",                                   // range start
            "fec0::1",
            "fec1::1",
            "fecf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "fed0:1234:5678::1",
            "fee0::1",
            "fef0::1",
            "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",  // range end
        ];
        for raw in blocked {
            let ip: Ipv6Addr = raw.parse().unwrap();
            assert!(!socket_addr_allowed(SocketAddr::new(IpAddr::V6(ip), 443)), "{raw} (deprecated site-local) must be blocked");
        }
        // The adjacent special ranges stay blocked too (fec0::/10 sits
        // between ULA fc00::/7 and multicast ff00::/8).
        assert!(!socket_addr_allowed(SocketAddr::new(
            IpAddr::V6("fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff".parse::<Ipv6Addr>().unwrap()),
            443
        )));
        assert!(!socket_addr_allowed(SocketAddr::new(
            IpAddr::V6("ff00::".parse::<Ipv6Addr>().unwrap()),
            443
        )));
    }

    #[test]
    fn public_addresses_are_allowed() {
        assert!(socket_addr_allowed(SocketAddr::new("93.184.216.34".parse::<IpAddr>().unwrap(), 443)));
        assert!(socket_addr_allowed(SocketAddr::new("1.1.1.1".parse::<IpAddr>().unwrap(), 443)));
        // Embedded PUBLIC IPv4 stays allowed.
        assert!(socket_addr_allowed(SocketAddr::new("::ffff:1.1.1.1".parse::<IpAddr>().unwrap(), 443)));
        assert!(socket_addr_allowed(SocketAddr::new("64:ff9b::808:808".parse::<IpAddr>().unwrap(), 443)));
        assert!(socket_addr_allowed(SocketAddr::new("2606:4700::1111".parse::<IpAddr>().unwrap(), 443)));
    }

    #[test]
    fn screen_addrs_reject_batches_with_any_blocked_candidate() {
        let public: SocketAddr = "1.1.1.1:443".parse().unwrap();
        let private: SocketAddr = "10.0.0.1:443".parse().unwrap();
        // Fully public batch passes.
        let screened = screen_addrs(&[public, "8.8.8.8:443".parse().unwrap()]).unwrap();
        assert_eq!(screened.len(), 2);
        // Any private candidate rejects the WHOLE batch (strict rebind guard).
        assert_eq!(screen_addrs(&[public, private]).unwrap_err(), ArtworkError::PrivateAddress);
        assert_eq!(screen_addrs(&[]).unwrap_err(), ArtworkError::PrivateAddress);
    }

    // ---- Redirect policy -------------------------------------------------

    #[test]
    fn absolute_https_redirects_are_reclassified() {
        let target = redirect_target(&remote("cdn.example.com", "/a.png"), "https://other.example.org/b.png").unwrap();
        assert_eq!(target, remote("other.example.org", "/b.png"));
    }

    #[test]
    fn http_redirects_are_blocked() {
        let err = redirect_target(&remote("cdn.example.com", "/a.png"), "http://other.example.org/b.png").unwrap_err();
        assert!(matches!(err, ArtworkError::SchemeBlocked(scheme) if scheme == "http"));
    }

    #[test]
    fn relative_redirects_stay_https_and_go_through_the_gate() {
        let base = remote("cdn.example.com", "/art/a.png");
        // Path-relative: same host/port, new path.
        let target = redirect_target(&base, "/art/b.png").unwrap();
        assert_eq!(target, remote("cdn.example.com", "/art/b.png"));
        // Scheme-relative: full classification again (could be any host).
        let target = redirect_target(&base, "//mirror.example.net:8443/c.png").unwrap();
        assert_eq!(target, RemoteArt { host: "mirror.example.net".into(), port: 8443, path: "/c.png".into() });
        // Scheme-relative to a loopback host is rejected by classification.
        assert_eq!(
            redirect_target(&base, "//127.0.0.1/steal.png").unwrap_err(),
            ArtworkError::PrivateAddress
        );
        // Bare relative references are rejected (no base-path resolution).
        assert!(matches!(
            redirect_target(&base, "b.png").unwrap_err(),
            ArtworkError::InvalidUrl(_)
        ));
        // Credentials smuggled through a redirect are rejected.
        assert_eq!(
            redirect_target(&base, "https://user@evil.example/x.png").unwrap_err(),
            ArtworkError::CredentialsBlocked
        );
    }

    // ---- Decode ----------------------------------------------------------

    #[test]
    fn png_roundtrips_through_the_bounded_decoder() {
        let bytes = png_bytes(7, 5);
        let pixmap = decode_artwork(&bytes).unwrap();
        assert_eq!((pixmap.width(), pixmap.height()), (7, 5));
        let pixel = pixmap.pixel(3, 2).unwrap();
        assert_eq!((pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()), (200, 40, 20, 255));
    }

    #[test]
    fn non_png_bytes_are_reported_unsupported() {
        // GIF magic — neither PNG nor JPEG (the supported pair).
        let gif = vec![b'G', b'I', b'F', b'8', b'9', b'a', 1, 0];
        assert_eq!(decode_artwork(&gif).unwrap_err(), ArtworkError::UnsupportedFormat);
        assert_eq!(decode_artwork(b"not an image").unwrap_err(), ArtworkError::UnsupportedFormat);
    }

    #[test]
    fn oversized_declared_dimensions_are_rejected_before_decode() {
        // 65536x65536 as declared by the header — nothing is allocated.
        let hostile = png_with_declared_dims(65_536, 65_536);
        assert_eq!(decode_artwork(&hostile).unwrap_err(), ArtworkError::BadDimensions);
        // Each side within MAX_DIMENSION but pixels over budget: 3000x3000 = 9M > 4M.
        let budget = png_with_declared_dims(3000, 3000);
        assert_eq!(decode_artwork(&budget).unwrap_err(), ArtworkError::BadDimensions);
    }

    #[test]
    fn truncated_png_fails_decode_not_format() {
        let bytes = png_bytes(4, 4);
        let truncated = &bytes[..bytes.len() / 2];
        assert!(matches!(decode_artwork(truncated).unwrap_err(), ArtworkError::DecodeFailed(_)));
    }

    // ---- JPEG decode (bounded, header-first) -----------------------------

    #[test]
    fn jpeg_roundtrips_through_the_bounded_decoder() {
        // Synthetic 7×5 fixture (generated once, embedded; no real download).
        let pixmap = decode_artwork(JPEG_FIXTURE_7X5).unwrap();
        assert_eq!((pixmap.width(), pixmap.height()), (7, 5));
        let pixel = pixmap.pixel(3, 2).unwrap();
        // JPEG is lossy: the encoder shifted 200 → 201 deterministically.
        assert_eq!((pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()), (201, 40, 20, 255));
    }

    #[test]
    fn oversized_jpeg_dimensions_are_rejected_before_decode() {
        // Patched headers: SOF0 declaring 3000×3000 (9M > 4M pixels). The
        // header parse succeeds, the bounds check rejects, and no pixel
        // buffer is ever allocated or decoded.
        let hostile = jpeg_with_patched_dims(3000, 3000);
        assert_eq!(decode_artwork(&hostile).unwrap_err(), ArtworkError::BadDimensions);
        // Each side over MAX_DIMENSION is rejected too.
        let wide = jpeg_with_patched_dims(6000, 10);
        assert_eq!(decode_artwork(&wide).unwrap_err(), ArtworkError::BadDimensions);
    }

    #[test]
    fn truncated_jpeg_fails_decode_not_format() {
        let truncated = &JPEG_FIXTURE_7X5[..JPEG_FIXTURE_7X5.len() / 2];
        assert!(matches!(decode_artwork(truncated).unwrap_err(), ArtworkError::DecodeFailed(_)));
    }

    // ---- JPEG thumbnail decode (reduced-IDCT, F17 memory task) ----------

    #[test]
    fn thumbnail_jpeg_scale_picks_the_coarsest_ratio_still_covering_the_box() {
        const BOX: u32 = 768;
        // The 58 MP corpus file: 1/8 keeps a 1218 long side (≥ 768).
        assert_eq!(thumbnail_jpeg_scale(9744, 6000, BOX), Some(JpegScale::Eighth));
        // 8K-class: 960 at 1/8.
        assert_eq!(thumbnail_jpeg_scale(7680, 4032, BOX), Some(JpegScale::Eighth));
        // 5K/4K-class: 1/8 dips under the box (625/480), 1/4 covers it.
        assert_eq!(thumbnail_jpeg_scale(5000, 3000, BOX), Some(JpegScale::Quarter));
        assert_eq!(thumbnail_jpeg_scale(3840, 2160, BOX), Some(JpegScale::Quarter));
        // Portrait: the LONG side decides (5796/8 = 725 < 768).
        assert_eq!(thumbnail_jpeg_scale(4096, 5796, BOX), Some(JpegScale::Quarter));
        // Just above 2×box: only 1/2 covers.
        assert_eq!(thumbnail_jpeg_scale(2000, 1200, BOX), Some(JpegScale::Half));
        assert_eq!(thumbnail_jpeg_scale(1536, 864, BOX), Some(JpegScale::Half));
        // Coded size itself is the smallest ratio covering the box: full.
        assert_eq!(thumbnail_jpeg_scale(1520, 900, BOX), None);
        assert_eq!(thumbnail_jpeg_scale(768, 432, BOX), None);
        assert_eq!(thumbnail_jpeg_scale(7, 5, BOX), None);
    }

    #[test]
    fn reduced_idct_decode_roundtrips_the_fixture_color() {
        // The scaled machinery end-to-end on the synthetic fixture: a 7×5
        // image decodes at 1/8 as ceil(7/8)×ceil(5/8) = 1×1 (the crate's
        // own rounding-up rule) and the solid color survives the reduced
        // IDCT within lossy-JPEG tolerance.
        let options = DecoderOptions::new_safe()
            .jpeg_set_out_colorspace(ColorSpace::RGB)
            .jpeg_set_scale(JpegScale::Eighth);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(JPEG_FIXTURE_7X5), options);
        decoder.decode_headers().unwrap();
        let pixmap = decode_jpeg_rgb(&mut decoder).unwrap();
        assert_eq!((pixmap.width(), pixmap.height()), (1, 1));
        let pixel = pixmap.pixel(0, 0).unwrap();
        let (r, g, b) = (pixel.red(), pixel.green(), pixel.blue());
        assert!((i32::from(r) - 201).abs() <= 6, "red {r}");
        assert!((i32::from(g) - 40).abs() <= 6, "green {g}");
        assert!((i32::from(b) - 20).abs() <= 6, "blue {b}");
        assert_eq!(pixel.alpha(), 255);
    }

    #[test]
    fn thumbnail_decode_still_rejects_huge_coded_jpegs_before_any_scaled_decode() {
        // The reduced-IDCT path must never loosen the coded-dims policy:
        // patched headers past the thumbnail budget are rejected before
        // any scaled decoder exists.
        let hostile = jpeg_with_patched_dims(12000, 12000);
        assert_eq!(
            decode_image_bounded(&hostile, THUMB_MAX_DIMENSION, THUMB_MAX_PIXELS, Some(768))
                .unwrap_err(),
            ArtworkError::BadDimensions
        );
        let wide = jpeg_with_patched_dims(13000, 10);
        assert_eq!(
            decode_image_bounded(&wide, THUMB_MAX_DIMENSION, THUMB_MAX_PIXELS, Some(768))
                .unwrap_err(),
            ArtworkError::BadDimensions
        );
        // Hostile dims WITHIN the caps pass the checks and reach the scaled
        // decode; zune-jpeg's tolerant mode synthesizes pixels for the lying
        // headers, and the output is the REDUCED geometry (1125×750), never
        // the coded 9000×6000 — the decode buffer stays bounded by the
        // ratio even for lying headers.
        let in_bounds = jpeg_with_patched_dims(9000, 6000);
        let pixmap =
            decode_image_bounded(&in_bounds, THUMB_MAX_DIMENSION, THUMB_MAX_PIXELS, Some(768))
                .expect("within-caps headers decode through the reduced path");
        assert_eq!((pixmap.width(), pixmap.height()), (1125, 750));
    }

    /// The real fixture with its SOF height/width patched to hostile values:
    /// headers stay internally consistent (tables, SOS, entropy), so the
    /// header parse succeeds and only the bounds check can reject — exactly
    /// the shape of a hostile server answering with huge declared dims.
    fn jpeg_with_patched_dims(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = JPEG_FIXTURE_7X5.to_vec();
        let sof = bytes
            .windows(2)
            .position(|window| window == [0xff, 0xc0])
            .expect("SOF0 in fixture");
        let dims = sof + 5; // marker(2) + segment length(2) + precision(1)
        bytes[dims..dims + 2].copy_from_slice(&(height as u16).to_be_bytes());
        bytes[dims + 2..dims + 4].copy_from_slice(&(width as u16).to_be_bytes());
        bytes
    }

    fn png_with_declared_dims(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes()); // IHDR data length
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]); // depth 8, RGBA, deflate...
        bytes.extend_from_slice(&[0, 0, 0, 0]); // CRC — never reached
        bytes
    }

    // ---- Local files -------------------------------------------------------

    #[test]
    fn local_regular_png_loads_end_to_end() {
        let dir = TempDirGuard::new("local ok"); // space in the name: %20 encoding
        let path = dir.path().join("cover art.png");
        fs::write(&path, png_bytes(7, 5)).expect("fixture");
        let encoded = path.display().to_string().replace(' ', "%20");
        let (loader, rx) = loader_with(FakeFetch::scripted(vec![]), FETCH_BUDGET);
        let generation = loader.request(&format!("file://{encoded}")).expect("request");
        assert_eq!(generation, 1);
        let events = wait_events(&rx, 1, "local load");
        assert_eq!(events.len(), 1);
        let (generation, ArtworkEvent::Loaded(pixmap)) = &events[0] else {
            panic!("expected Loaded, got {:?}", events[0]);
        };
        assert_eq!(*generation, 1);
        assert_eq!((pixmap.width(), pixmap.height()), (7, 5));
    }

    #[test]
    fn non_regular_file_targets_are_rejected() {
        let dir = TempDirGuard::new("local dir");
        let url = format!("file://{}", dir.path().display());
        let (loader, rx) = loader_with(FakeFetch::scripted(vec![]), FETCH_BUDGET);
        loader.request(&url).expect("request");
        let events = wait_events(&rx, 1, "directory rejection");
        assert!(matches!(&events[0].1, ArtworkEvent::Failed(ArtworkError::ReadFailed(_))));
    }

    #[test]
    fn missing_file_reports_read_failure() {
        let (loader, rx) = loader_with(FakeFetch::scripted(vec![]), FETCH_BUDGET);
        loader.request("file:///nonexistent/oh-shell/cover.png").expect("request");
        let events = wait_events(&rx, 1, "missing file");
        assert!(matches!(&events[0].1, ArtworkEvent::Failed(ArtworkError::ReadFailed(_))));
    }

    #[test]
    fn oversized_local_file_is_capped() {
        let dir = TempDirGuard::new("local big");
        let path = dir.path().join("huge.png");
        fs::write(&path, vec![0u8; MAX_BYTES + 1]).expect("fixture");
        let (loader, rx) = loader_with(FakeFetch::scripted(vec![]), FETCH_BUDGET);
        loader.request(&format!("file://{}", path.display())).expect("request");
        let events = wait_events(&rx, 1, "oversized file");
        assert_eq!(events[0].1, ArtworkEvent::Failed(ArtworkError::TooLarge));
    }

    // ---- Panel-size bounding of retained results (RAM) -------------------

    /// 56 logical px (render.rs `MEDIA_ART`, the panel's artwork square) at
    /// the shell's max 4x scale — the cover box in device pixels. Retained
    /// results must fit it: `draw_icon` refits at draw time regardless, so a
    /// larger retained pixmap is pure wasted RAM.
    const PANEL_COVER_BOX: u32 = 224;

    /// Calls the real public loader directly (no worker thread): the exact
    /// pixmap an `ArtworkEvent::Loaded` carries to the panel.
    fn load_now(
        transport: &dyn ArtworkFetch,
        source: ArtworkSource,
    ) -> Result<Pixmap, ArtworkError> {
        let current = AtomicU64::new(1);
        load_artwork(transport, &current, 1, source, Instant::now() + FETCH_BUDGET)
    }

    /// A solid-color PNG fixture with an explicit (possibly translucent)
    /// color. Translucent colors must already be premultiplied-valid.
    fn solid_png_bytes(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let [r, g, b, a] = color;
        let mut pixmap = Pixmap::new(width, height).expect("test pixmap");
        for pixel in pixmap.pixels_mut() {
            *pixel = PremultipliedColorU8::from_rgba(r, g, b, a).expect("premultiplied color");
        }
        pixmap.encode_png().expect("test png encode")
    }

    fn local_png_source(guard: &TempDirGuard, name: &str, bytes: &[u8]) -> ArtworkSource {
        let path = guard.path().join(name);
        fs::write(&path, bytes).expect("fixture");
        let encoded = path.display().to_string().replace(' ', "%20");
        classify_artwork_url(&format!("file://{encoded}")).expect("local fixture URL")
    }

    /// Convenience tolerance: two premultiplied stages (box average +
    /// bilinear refit) may each round by one unit.
    fn assert_pixel_close(
        pixel: PremultipliedColorU8,
        expected: PremultipliedColorU8,
        what: &str,
    ) {
        let got = [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()];
        let want = [expected.red(), expected.green(), expected.blue(), expected.alpha()];
        for (channel, (got, want)) in got.iter().zip(want.iter()).enumerate() {
            assert!(
                got.abs_diff(*want) <= 2,
                "{what}: channel {channel} drifted {got} vs {want}"
            );
        }
    }

    #[test]
    fn large_local_cover_results_are_shrunk_to_the_panel_box() {
        let dir = TempDirGuard::new("bound local");
        let source = local_png_source(&dir, "cover.png", &png_bytes(500, 300));
        let pixmap = load_now(&FakeFetch::scripted(vec![]), source).expect("local load");
        // 500×300 → fit 224 on the long side, aspect preserved (floor).
        assert_eq!((pixmap.width(), pixmap.height()), (224, 134));
        // Retained byte measurement: exactly the fitted buffer, far below
        // both the unbounded 500×300 and the worst-case square box.
        assert_eq!(pixmap.data().len(), 224 * 134 * 4);
        assert!(
            pixmap.data().len() <= (PANEL_COVER_BOX * PANEL_COVER_BOX * 4) as usize,
            "retained {} B exceeds the 224×224 box",
            pixmap.data().len()
        );
        assert!(
            pixmap.data().len() < 500 * 300 * 4,
            "retained {} B must be below the unbounded 600 000 B",
            pixmap.data().len()
        );
    }

    #[test]
    fn large_remote_cover_results_are_shrunk_to_the_panel_box() {
        // Same bound on the HTTPS path: one choke point serves both sources.
        let transport = FakeFetch::scripted(vec![png_reply(png_bytes(500, 500))]);
        let source = classify_artwork_url("https://cdn.example.com/cover.png").unwrap();
        let pixmap = load_now(&transport, source).expect("remote load");
        assert_eq!((pixmap.width(), pixmap.height()), (224, 224));
        assert_eq!(pixmap.data().len(), (PANEL_COVER_BOX * PANEL_COVER_BOX * 4) as usize);
    }

    #[test]
    fn non_square_covers_shrink_preserving_the_aspect_ratio() {
        let transport = FakeFetch::scripted(vec![png_reply(png_bytes(400, 200))]);
        let source = classify_artwork_url("https://cdn.example.com/cover.png").unwrap();
        let pixmap = load_now(&transport, source).expect("wide cover");
        // 400×200 → long side 224; 200 × 224/400 = 112 exactly.
        assert_eq!((pixmap.width(), pixmap.height()), (224, 112));
    }

    #[test]
    fn covers_that_already_fit_are_retained_untouched() {
        // Small: below the box, nothing may resample or reallocate.
        let dir = TempDirGuard::new("bound small");
        let source = local_png_source(&dir, "cover.png", &png_bytes(7, 5));
        let pixmap = load_now(&FakeFetch::scripted(vec![]), source).expect("small load");
        assert_eq!((pixmap.width(), pixmap.height()), (7, 5));
        assert_eq!(pixmap.data().len(), 7 * 5 * 4);
        let pixel = pixmap.pixel(3, 2).unwrap();
        assert_eq!((pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()), (200, 40, 20, 255));

        // Boundary: exactly the box, likewise untouched.
        let transport = FakeFetch::scripted(vec![png_reply(solid_png_bytes(224, 224, [200, 40, 20, 255]))]);
        let source = classify_artwork_url("https://cdn.example.com/cover.png").unwrap();
        let pixmap = load_now(&transport, source).expect("boundary load");
        assert_eq!((pixmap.width(), pixmap.height()), (224, 224));
        assert_eq!(pixmap.data().len(), (224 * 224 * 4) as usize);
        let pixel = pixmap.pixel(100, 100).unwrap();
        assert_eq!((pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()), (200, 40, 20, 255));
    }

    #[test]
    fn shrunk_covers_keep_pixel_fidelity_and_alpha() {
        // Opaque fidelity: after shrinking, a solid cover must still be that
        // solid color — measured against the decoded (pre-bound) pixels.
        let dir = TempDirGuard::new("bound fidelity");
        let bytes = solid_png_bytes(500, 300, [200, 40, 20, 255]);
        let decoded = decode_artwork(&bytes).expect("decode fixture");
        let expected = decoded.pixel(250, 150).unwrap();
        let pixmap =
            load_now(&FakeFetch::scripted(vec![]), local_png_source(&dir, "c.png", &bytes))
                .expect("shrink load");
        assert_pixel_close(pixmap.pixel(112, 67).unwrap(), expected, "opaque center");

        // Alpha: a translucent cover keeps its translucency (and stays
        // premultiplied — color channels never exceed alpha).
        let bytes = solid_png_bytes(500, 300, [100, 20, 10, 128]);
        let decoded = decode_artwork(&bytes).expect("decode translucent fixture");
        let expected = decoded.pixel(250, 150).unwrap();
        let dir = TempDirGuard::new("bound alpha");
        let pixmap =
            load_now(&FakeFetch::scripted(vec![]), local_png_source(&dir, "c.png", &bytes))
                .expect("alpha shrink load");
        let got = pixmap.pixel(112, 67).unwrap();
        assert_pixel_close(got, expected, "translucent center");
        assert!(
            got.red() <= got.alpha() && got.green() <= got.alpha() && got.blue() <= got.alpha(),
            "shrink must keep premultiplied invariants"
        );
    }

    #[test]
    fn extreme_aspect_and_multi_halving_covers_stay_bounded() {
        // A 1-wide needle: every halving clamps to ≥1 (edge replication),
        // and the result must land inside the box without panicking.
        let transport = FakeFetch::scripted(vec![png_reply(png_bytes(8, 2000))]);
        let source = classify_artwork_url("https://cdn.example.com/cover.png").unwrap();
        let pixmap = load_now(&transport, source).expect("needle load");
        assert_eq!((pixmap.width(), pixmap.height()), (1, 224));

        // 1000×1000 forces two halvings (1000→500→250) before the final
        // bilinear refit — still exactly the box.
        let transport = FakeFetch::scripted(vec![png_reply(png_bytes(1000, 1000))]);
        let source = classify_artwork_url("https://cdn.example.com/cover.png").unwrap();
        let pixmap = load_now(&transport, source).expect("large square load");
        assert_eq!((pixmap.width(), pixmap.height()), (224, 224));
        assert_eq!(pixmap.data().len(), (PANEL_COVER_BOX * PANEL_COVER_BOX * 4) as usize);
    }

    // ---- Loader: freshness, redirects, bounds -----------------------------

    #[test]
    fn request_rejects_invalid_urls_without_consuming_a_generation() {
        let (loader, rx) = loader_with(FakeFetch::scripted(vec![]), FETCH_BUDGET);
        let err = loader.request("http://cdn.example.com/cover.png").unwrap_err();
        assert!(matches!(err, ArtworkError::SchemeBlocked(_)));
        assert_eq!(loader.current_generation(), 0);
        expect_no_event(&rx, Duration::from_millis(200), "invalid URL");
    }

    #[test]
    fn loader_follows_only_validated_redirect_hops() {
        let transport = FakeFetch::scripted(vec![
            redirect_reply("/next/cover.png"),
            png_reply(png_bytes(3, 2)),
        ]);
        let transport = Arc::new(transport);
        let (loader, rx) = loader_with_arc(transport.clone(), FETCH_BUDGET);
        let generation =
            loader.request("https://cdn.example.com/art/cover.png").expect("request");
        assert_eq!(generation, 1);
        let events = wait_events(&rx, 1, "redirected load");
        let (generation, ArtworkEvent::Loaded(pixmap)) = &events[0] else {
            panic!("expected Loaded, got {:?}", events[0]);
        };
        assert_eq!(*generation, 1);
        assert_eq!((pixmap.width(), pixmap.height()), (3, 2));
        // The transport saw exactly the validated hops, nothing else.
        assert_eq!(
            transport.recorded_calls(),
            vec![
                remote("cdn.example.com", "/art/cover.png"),
                remote("cdn.example.com", "/next/cover.png"),
            ]
        );
    }

    /// Bounded wait until the fake has recorded `count` calls — used to pin
    /// a gated worker inside its parked fetch before invalidating it.
    fn wait_until_recorded(transport: &FakeFetch, count: usize, what: &str) {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        while transport.recorded_calls().len() < count {
            if Instant::now() >= deadline {
                panic!("{what}: only {} of {count} calls recorded", transport.recorded_calls().len());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn loader_with_arc(
        transport: Arc<dyn ArtworkFetch>,
        budget: Duration,
    ) -> (ArtworkLoader, Channel<(u64, ArtworkEvent)>) {
        let (tx, rx) = channel();
        let loader = ArtworkLoader::with_transport(tx, transport, budget);
        (loader, rx)
    }

    #[test]
    fn stale_requests_never_deliver_results() {
        // One worker, sequential: A parks in the gate keyed to ITS path while
        // B waits in the bounded queue. A must stay parked while CURRENT, so
        // its post-fetch staleness path is exercised (otherwise B's
        // generation bump would make the pre-fetch check abort A first).
        let transport = FakeFetch::gated(
            "/a.png",
            vec![png_reply(png_bytes(7, 5)), png_reply(png_bytes(3, 2))],
        );
        let transport = Arc::new(transport);
        let (loader, rx) = loader_with_arc(transport.clone(), FETCH_BUDGET);
        loader.request("https://cdn.example.com/a.png").expect("request A");
        wait_until_recorded(&transport, 1, "request A parked");
        let second = loader.request("https://cdn.example.com/b.png").expect("request B");
        assert_eq!(second, 2);
        // B is queued; nothing may deliver while A holds the worker.
        expect_no_event(&rx, Duration::from_millis(200), "queued request");
        // Release A: its stale result is dropped, then B runs and delivers.
        transport.release_gate();
        let events = wait_events(&rx, 1, "current request");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, 2);
        let (_, ArtworkEvent::Loaded(pixmap)) = &events[0] else {
            panic!("expected Loaded for the current request");
        };
        assert_eq!((pixmap.width(), pixmap.height()), (3, 2));
        // Both URLs were fetched, in order; nothing else.
        expect_no_event(&rx, Duration::from_millis(200), "stale request");
        assert_eq!(
            transport.recorded_calls(),
            vec![remote("cdn.example.com", "/a.png"), remote("cdn.example.com", "/b.png")]
        );
    }

    #[test]
    fn rapid_supersession_runs_only_the_latest_request() {
        // Churn probe: one request parks (gen 1), then SIX more arrive while
        // it is in flight. With PENDING_CAP = 4 the queue holds 3..6 (2 is
        // dropped oldest-first). Every superseded job must be skipped at
        // dequeue WITHOUT fetching; only gen 6 may fetch and deliver. One
        // worker thread total, one event total.
        let transport = FakeFetch::gated(
            "/1.png",
            vec![png_reply(png_bytes(7, 5)), png_reply(png_bytes(3, 2))],
        );
        let transport = Arc::new(transport);
        let (loader, rx) = loader_with_arc(transport.clone(), FETCH_BUDGET);
        loader.request("https://cdn.example.com/1.png").expect("request 1");
        wait_until_recorded(&transport, 1, "request 1 parked");
        for generation in 2..=6 {
            loader
                .request(&format!("https://cdn.example.com/{generation}.png"))
                .expect("churn request");
        }
        assert_eq!(loader.current_generation(), 6);
        expect_no_event(&rx, Duration::from_millis(200), "before release");
        transport.release_gate();
        let events = wait_events(&rx, 1, "latest wins");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, 6);
        let (_, ArtworkEvent::Loaded(pixmap)) = &events[0] else {
            panic!("expected Loaded for the latest request");
        };
        assert_eq!((pixmap.width(), pixmap.height()), (3, 2));
        // Only gen 1 (it started current) and gen 6 (the latest) ever hit
        // the transport; 2..5 were superseded and must not initiate hops.
        expect_no_event(&rx, Duration::from_millis(200), "after latest");
        assert_eq!(
            transport.recorded_calls(),
            vec![remote("cdn.example.com", "/1.png"), remote("cdn.example.com", "/6.png")]
        );
    }

    #[test]
    fn cancelled_work_stops_at_the_next_hop_boundary() {
        // A redirect chain: /a.png → /b.png (GATED) → /c.png. Cancel while
        // parked at hop 2; on release the worker must NOT fetch /c.png —
        // stale/cancelled work never initiates additional hops.
        let transport = FakeFetch::gated(
            "/b.png",
            vec![redirect_reply("/b.png"), redirect_reply("/c.png")],
        );
        let transport = Arc::new(transport);
        let (loader, rx) = loader_with_arc(transport.clone(), FETCH_BUDGET);
        loader.request("https://cdn.example.com/a.png").expect("request");
        wait_until_recorded(&transport, 2, "parked at hop 2");
        loader.cancel();
        assert_eq!(loader.current_generation(), 2);
        transport.release_gate();
        expect_no_event(&rx, Duration::from_millis(300), "cancelled redirect chain");
        assert_eq!(
            transport.recorded_calls(),
            vec![remote("cdn.example.com", "/a.png"), remote("cdn.example.com", "/b.png")]
        );
    }

    #[test]
    fn dropped_loader_invalidates_inflight_redirect_chains() {
        // Destruction must invalidate like cancel(): dropping the loader
        // while a redirect chain is parked mid-flight must stop the chain
        // at the next hop boundary (/c.png is never fetched) and must never
        // deliver anything afterwards.
        let transport = FakeFetch::gated(
            "/b.png",
            vec![
                redirect_reply("/b.png"),
                redirect_reply("/c.png"),
                png_reply(png_bytes(3, 2)),
            ],
        );
        let transport = Arc::new(transport);
        let (loader, rx) = loader_with_arc(transport.clone(), FETCH_BUDGET);
        loader.request("https://cdn.example.com/a.png").expect("request");
        wait_until_recorded(&transport, 2, "parked at hop 2");
        drop(loader); // panel closed — destruction invalidates in-flight work
        transport.release_gate();
        expect_no_event(&rx, Duration::from_millis(300), "drop during redirect");
        assert_eq!(
            transport.recorded_calls(),
            vec![remote("cdn.example.com", "/a.png"), remote("cdn.example.com", "/b.png")]
        );
    }

    #[test]
    fn slow_terminal_fetch_does_not_decode_or_deliver() {
        // The terminal (200) hop can complete after the deadline — its own
        // transport bound is per-hop. A source that overran its budget must
        // fail as TooSlow instead of decoding and delivering late artwork.
        let transport = Arc::new(TimedFake::new(vec![
            TimedScript::Sleep(Duration::from_millis(150)),
            TimedScript::Reply(png_reply(png_bytes(3, 2))),
        ]));
        let (loader, rx) = loader_with_arc(transport, Duration::from_millis(100));
        loader.request("https://cdn.example.com/cover.png").expect("request");
        let events = wait_events(&rx, 1, "terminal budget");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1, ArtworkEvent::Failed(ArtworkError::TooSlow));
        expect_no_event(&rx, Duration::from_millis(200), "late decode");
    }

    #[test]
    fn unsupported_format_message_names_supported_formats() {
        let text = ArtworkError::UnsupportedFormat.to_string();
        assert!(text.contains("PNG"), "message must keep PNG: {text}");
        assert!(text.contains("JPEG"), "obsolete PNG-only message: {text}");
    }

    #[test]
    fn cancel_drops_inflight_results() {
        let transport =
            FakeFetch::gated("/cover.png", vec![png_reply(png_bytes(7, 5))]);
        let transport = Arc::new(transport);
        let (loader, rx) = loader_with_arc(transport.clone(), FETCH_BUDGET);
        loader.request("https://cdn.example.com/cover.png").expect("request");
        // Park first so the cancel is seen by the parked fetch, not just by
        // a job that never left the queue.
        wait_until_recorded(&transport, 1, "parked");
        loader.cancel();
        assert_eq!(loader.current_generation(), 2);
        // Release AFTER the cancel: whenever the parked fetch resumes, its
        // post-fetch generation check must see the bumped generation and
        // drop the result — no event may ever arrive.
        transport.release_gate();
        expect_no_event(&rx, Duration::from_millis(300), "cancelled request");
    }

    #[test]
    fn fifo_open_is_refused_without_blocking() {
        // A hostile player can swap the cover path for a FIFO. O_NONBLOCK
        // makes the open instant and the fstat refuses non-regular files —
        // if this ever blocked, the test itself would hang.
        let dir = TempDirGuard::new("fifo");
        let path = dir.path().join("cover.fifo");
        let cpath = std::ffi::CString::new(path.to_str().expect("utf-8 temp path")).expect("cstring");
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0, "fixture mkfifo");
        let err = load_local_file(&path).unwrap_err();
        assert!(matches!(err, ArtworkError::ReadFailed(reason) if reason.contains("regular file")));
    }

    #[test]
    fn symlinked_covers_are_refused() {
        // O_NOFOLLOW: the final component must be a real file, so the
        // check-then-open symlink swap cannot happen either.
        let dir = TempDirGuard::new("symlink");
        let real = dir.path().join("real.png");
        fs::write(&real, png_bytes(2, 2)).expect("fixture");
        let link = dir.path().join("cover.png");
        std::os::unix::fs::symlink(&real, &link).expect("fixture symlink");
        let err = load_local_file(&link).unwrap_err();
        assert!(matches!(err, ArtworkError::ReadFailed(_)));
    }

    #[test]
    fn redirect_loops_hit_the_cap() {
        let transport = FakeFetch::scripted(vec![
            redirect_reply("/r1"),
            redirect_reply("/r2"),
            redirect_reply("/r3"),
            redirect_reply("/r4"),
        ]);
        let (loader, rx) = loader_with(transport, FETCH_BUDGET);
        loader.request("https://cdn.example.com/cover.png").expect("request");
        let events = wait_events(&rx, 1, "redirect cap");
        assert_eq!(events[0].1, ArtworkEvent::Failed(ArtworkError::TooManyRedirects));
    }

    #[test]
    fn bodies_over_the_byte_cap_are_rejected() {
        let oversized = vec![0u8; MAX_BYTES + 1];
        let transport = FakeFetch::scripted(vec![png_reply(oversized)]);
        let (loader, rx) = loader_with(transport, FETCH_BUDGET);
        loader.request("https://cdn.example.com/cover.png").expect("request");
        let events = wait_events(&rx, 1, "byte cap");
        assert_eq!(events[0].1, ArtworkEvent::Failed(ArtworkError::TooLarge));
    }

    #[test]
    fn slow_hops_respect_the_time_budget() {
        let budget = Duration::from_millis(100);
        let transport = Arc::new(TimedFake::new(vec![
            TimedScript::Sleep(Duration::from_millis(150)),
            TimedScript::Reply(redirect_reply("/next")),
            TimedScript::Reply(png_reply(png_bytes(3, 2))),
        ]));
        let (loader, rx) = loader_with_arc(transport.clone(), budget);
        loader.request("https://cdn.example.com/cover.png").expect("request");
        let events = wait_events(&rx, 1, "budget");
        assert_eq!(events[0].1, ArtworkEvent::Failed(ArtworkError::TooSlow));
        // Exact cumulative cap: the transport sees the loader's REMAINING
        // budget, never a fresh per-hop budget.
        let remaining = transport.recorded_remaining(0);
        assert!(remaining <= budget);
        assert!(remaining > Duration::from_millis(90));
    }

    #[test]
    fn failing_statuses_map_to_transport_errors() {
        let transport = FakeFetch::scripted(vec![status_reply(404)]);
        let (loader, rx) = loader_with(transport, FETCH_BUDGET);
        loader.request("https://cdn.example.com/cover.png").expect("request");
        let events = wait_events(&rx, 1, "status error");
        assert!(matches!(
            &events[0].1,
            ArtworkEvent::Failed(ArtworkError::TransportFailed(reason)) if reason.contains("404")
        ));
    }

    #[test]
    fn the_consumer_gate_rejects_stale_generations() {
        assert!(artwork_event_is_current(1, 1));
        assert!(!artwork_event_is_current(1, 2));
        assert!(!artwork_event_is_current(2, 1));
    }

    #[test]
    fn production_transport_builds_without_io() {
        // Constructing the agent performs no I/O; this only proves the
        // hardened configuration assembles (proxy(None), https-only,
        // max_redirects(0), timeouts, screened resolver chain).
        let _fetch = UreqFetch::new();
    }

    #[test]
    fn production_uri_building_re_brackets_ipv6() {
        assert_eq!(
            remote_uri(&remote("cdn.example.com", "/a.png")),
            "https://cdn.example.com:443/a.png"
        );
        assert_eq!(
            remote_uri(&remote("2606:4700::1111", "/a.png")),
            "https://[2606:4700::1111]:443/a.png"
        );
    }

    #[test]
    fn error_reasons_are_bounded() {
        let long = "x".repeat(REASON_LIMIT + 500);
        let err = ArtworkError::TransportFailed(long);
        let text = err.to_string();
        assert!(text.chars().count() <= REASON_LIMIT + "artwork fetch failed: ".len() + 1);
    }
}
