//! oh-launcher application catalog (F12 T1, S1–S2).
//!
//! Standalone, std-only module for the later `src/bin/oh-launcher/main.rs`
//! (the bar is untouched). It discovers installed desktop applications per
//! the XDG / Desktop Entry specs and answers relevance-ranked searches over
//! them. It never executes anything: launching (via `gio launch <desktop
//! path>`) is F12 T2, which only needs each entry's absolute `desktop_path`
//! and raw `icon` value, both kept verbatim here.
//!
//! Discovery rules pinned by the tests below:
//! - Data roots in precedence order: `$XDG_DATA_HOME/applications` (default
//!   `~/.local/share/applications`) then each dir of `$XDG_DATA_DIRS`
//!   (default `/usr/local/share`, `/usr/share`). The first root that owns a
//!   desktop file id keeps it — a user copy shadows the system one.
//! - Desktop file ids are the path below `applications/` minus `.desktop`,
//!   with `/` replaced by `-` (`org/foo/App.desktop` → `org-foo-App`).
//! - Visibility: only `Type=Application`, `Hidden`/`NoDisplay` false,
//!   `TryExec` resolvable to an executable on `PATH` (or as an absolute
//!   path), launchable (nonempty `Exec` or `DBusActivatable=true`),
//!   OnlyShowIn/NotShowIn consistent with `XDG_CURRENT_DESKTOP`, and a
//!   displayable name. Directory walks read `readdir` file types directly:
//!   symlinks are never followed, so symlink cycles cannot be entered and
//!   special files never qualify.
//! - Localized names follow the spec fallback
//!   `lang_COUNTRY@MODIFIER → lang_COUNTRY → lang@MODIFIER → lang → default`,
//!   with locale candidates taken from `$LANGUAGE` (`:`-list) first, then
//!   `LC_ALL` → `LC_MESSAGES` → `LANG` (`C`/`POSIX` disable localization).
//! - Search is deterministic: exact word > prefix > substring > fuzzy
//!   (subsequence), name weighted above id above generic above keywords,
//!   ties broken alphabetically by name then id.
//!
//! Checked standalone with:
//! `rustc --edition=2021 --test src/bin/oh-launcher/catalog.rs -o /tmp/oh-launcher-catalog-test`
//! against isolated fixtures built under `/tmp` (never the real config).
//! Keep each behavior next to the test that pins it.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// One installed application, exactly what F12 T2 needs to launch later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEntry {
    /// Desktop file id: `org-foo-App` for `applications/org/foo/App.desktop`.
    pub id: String,
    /// Localized display name (spec `Name=`): what the UI shows and ranks.
    pub name: String,
    /// Raw `Icon=` value (icon name or path); the theme/`gio` resolves it.
    pub icon: String,
    /// Absolute path of the winning desktop file, for `gio launch`.
    pub desktop_path: PathBuf,
    /// Localized `GenericName=`, search-only extra context.
    pub generic: Option<String>,
    /// Localized `Keywords=`, search-only extra context.
    pub keywords: Vec<String>,
}

/// A locale tag stripped of its encoding: `es_PE.UTF-8@latin` → lang `es`,
/// country `PE`, modifier `latin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocaleTag {
    pub lang: String,
    pub country: Option<String>,
    pub modifier: Option<String>,
}

impl LocaleTag {
    /// Parse an env-style locale; `None` for empties and `C`/`POSIX`,
    /// which mean "no localization" in the spec's lookup.
    pub fn parse(raw: &str) -> Option<LocaleTag> {
        // Drop the modifier first: `lang_COUNTRY.ENCODING@MODIFIER` carries
        // the `@MODIFIER` after the encoding.
        let (base, modifier) = match raw.split_once('@') {
            Some((base, modifier)) => (base, Some(modifier.to_string())),
            None => (raw, None),
        };
        let base = base.split('.').next().unwrap_or("");
        let (lang, country) = match base.split_once('_') {
            Some((lang, country)) if !lang.is_empty() => (lang, Some(country)),
            _ => (base, None),
        };
        if lang.is_empty() || lang.eq_ignore_ascii_case("c") || lang.eq_ignore_ascii_case("posix") {
            return None;
        }
        Some(LocaleTag {
            lang: lang.to_ascii_lowercase(),
            country: country.map(|c| c.to_ascii_uppercase()),
            modifier,
        })
    }
}

/// Spec locale order: `$LANGUAGE` (a `:`-list) first, then the first
/// meaningful value among `LC_ALL`, `LC_MESSAGES`, `LANG`. `C`/`POSIX`
/// stop the fallback with no tags.
pub fn locales_from_vars(
    language: Option<&str>,
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
) -> Vec<LocaleTag> {
    fn meaningful(value: Option<&str>) -> Option<&str> {
        value.filter(|v| !v.trim().is_empty())
    }
    if let Some(list) = meaningful(language) {
        return list
            .split(':')
            .filter_map(|raw| LocaleTag::parse(raw.trim()))
            .collect();
    }
    meaningful(lc_all)
        .or_else(|| meaningful(lc_messages))
        .or_else(|| meaningful(lang))
        .and_then(LocaleTag::parse)
        .into_iter()
        .collect()
}

/// Same, wired to the real environment.
pub fn locales_from_env() -> Vec<LocaleTag> {
    locales_from_vars(
        env_str("LANGUAGE").as_deref(),
        env_str("LC_ALL").as_deref(),
        env_str("LC_MESSAGES").as_deref(),
        env_str("LANG").as_deref(),
    )
}

/// Split an XDG `:`-list, dropping empties, order preserved.
fn split_dirs(spec: &str) -> Vec<PathBuf> {
    spec.split(':')
        .filter(|part| !part.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|value| !value.as_os_str().is_empty())
}

fn env_str(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

/// The discovered set plus relevance search over it.
#[derive(Clone, Debug)]
pub struct Catalog {
    /// Deterministic base order: name (case-insensitive), then id.
    pub entries: Vec<AppEntry>,
}

// Per-thread scoring scratch: reused lowercase buffers and the scored
// candidate list, so repeated searches (every keystroke) avoid per-entry
// allocations after a warm-up query (Σ fields re-allocate their buffer per
// search; a handful of small allocations per query remain). The launcher
// (and the tests) never search re-entrantly, so the cell is never
// double-borrowed.
thread_local! {
    static SCRATCH: std::cell::RefCell<Scratch> = std::cell::RefCell::new(Scratch::default());
}

/// Scores every entry against `tokens`, keeping matches in
/// `scratch.scored` (cleared first).
fn scored_matches(catalog: &Catalog, tokens: &[Cow<'_, str>], scratch: &mut Scratch) {
    scratch.scored.clear();
    for (index, entry) in catalog.entries.iter().enumerate() {
        if let Some(total) = relevance(entry, tokens, scratch) {
            scratch.scored.push((total, index));
        }
    }
}

impl Catalog {
    /// Discover using the process environment: `XDG_DATA_HOME`,
    /// `XDG_DATA_DIRS`, `PATH` and the locale vars. Thin glue over the pure
    /// [`discover`]/[`locales_from_vars`]/[`split_dirs`]; the tests pin the
    /// pure parts instead of mutating process env.
    pub fn from_env() -> Catalog {
        let data_home = env_path("XDG_DATA_HOME")
            .or_else(|| env_path("HOME").map(|home| home.join(".local/share")))
            // Placeholder the walk can never read (`applications` under it
            // does not exist), so a HOME-less process still gets a catalog.
            .unwrap_or_else(|| PathBuf::from("/dev/null"));
        let mut data_dirs = env_str("XDG_DATA_DIRS")
            .map(|spec| split_dirs(&spec))
            .unwrap_or_default();
        if data_dirs.is_empty() {
            data_dirs = vec![
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share"),
            ];
        }
        let path_dirs = env_str("PATH")
            .map(|spec| split_dirs(&spec))
            .unwrap_or_default();
        let current_desktops: Vec<String> = env_str("XDG_CURRENT_DESKTOP")
            .map(|spec| {
                spec.split(':')
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let desktop_refs: Vec<&str> = current_desktops.iter().map(String::as_str).collect();
        discover(
            &data_home,
            &data_dirs,
            &path_dirs,
            &locales_from_env(),
            &desktop_refs,
        )
    }

    /// Deterministic relevance search. A blank query lists every app
    /// alphabetically; otherwise every whitespace-separated token must
    /// match some searchable field (name, id, generic name, keywords),
    /// ranked exact word > prefix > substring > fuzzy subsequence, with
    /// name weighted above id above generic above keywords and ties broken
    /// alphabetically by name then id.
    // The binary itself searches through `search_indices_into`; `search` and
    // `search_indices` stay for the catalog tests and external harnesses.
    #[allow(dead_code)]
    pub fn search(&self, query: &str) -> Vec<&AppEntry> {
        self.search_indices(query)
            .into_iter()
            .map(|index| &self.entries[index])
            .collect()
    }

    /// Same ranking as [`search`], returning indices into [`Self::entries`]
    /// so callers can hold results without cloning entries.
    #[allow(dead_code)]
    pub fn search_indices(&self, query: &str) -> Vec<usize> {
        let mut out = Vec::new();
        self.search_indices_into(query, &mut out);
        out
    }

    /// [`search_indices`] writing into `out` (cleared first): a caller that
    /// reuses the same buffer across queries — the launcher view does per
    /// keystroke — pays no allocation in steady state.
    pub fn search_indices_into(&self, query: &str, out: &mut Vec<usize>) {
        out.clear();
        // Tokens are borrowed when a piece is already fully lowercase
        // (per-char lowercase maps are identity, so `to_lowercase` cannot
        // change it): the common typing case allocates nothing. Any other
        // piece is lowercased exactly as before.
        let mut tokens: Vec<Cow<'_, str>> = Vec::new();
        for piece in query.split_whitespace() {
            let identity = piece.chars().all(|c| {
                let mut lower = c.to_lowercase();
                lower.next() == Some(c) && lower.next().is_none()
            });
            tokens.push(if identity {
                Cow::Borrowed(piece)
            } else {
                Cow::Owned(piece.to_lowercase())
            });
        }
        // Scratch buffers lower each field exactly once per entry and live
        // for the thread, so scoring avoids per-entry allocations per query
        // once warm (Σ fields re-allocate; see `lower_into`).
        SCRATCH.with_borrow_mut(|scratch| {
            scored_matches(self, &tokens, scratch);
            // Score first (stable), then tie-break. Entries sit in base
            // order, which `discover` sorts by (lowercased name, id); while
            // that holds, ascending indices are exactly the alphabetical tie
            // order and the runs need no work at all. Catalogs built
            // literally (tests, fixtures) may be unsorted, so a run that
            // would otherwise depend on base order is sorted by the same key
            // the comparator used before — once per element instead of once
            // per comparison. Equal (key, index-stable) leftovers keep input
            // order either way.
            scratch.scored.sort_by(|a, b| b.0.cmp(&a.0));
            let mut base_sorted: Option<bool> = None;
            let mut start = 0;
            while start < scratch.scored.len() {
                let score = scratch.scored[start].0;
                let mut end = start + 1;
                while end < scratch.scored.len() && scratch.scored[end].0 == score {
                    end += 1;
                }
                if end - start > 1 {
                    let sorted = *base_sorted.get_or_insert_with(|| name_id_sorted(&self.entries));
                    if !sorted {
                        scratch.scored[start..end].sort_by_cached_key(|(_, index)| {
                            let entry = &self.entries[*index];
                            (entry.name.to_lowercase(), entry.id.clone())
                        });
                    }
                }
                start = end;
            }
            out.extend(scratch.scored.iter().map(|(_, index)| *index));
        });
    }
}

/// Discover applications under XDG data roots; the first root wins per id.
/// `current_desktops` is the parsed `XDG_CURRENT_DESKTOP` list, gating
/// OnlyShowIn/NotShowIn visibility.
pub fn discover(
    data_home: &Path,
    data_dirs: &[PathBuf],
    path_dirs: &[PathBuf],
    locales: &[LocaleTag],
    current_desktops: &[&str],
) -> Catalog {
    let mut seen: HashSet<String> = HashSet::new();
    let mut entries = Vec::new();
    for root in std::iter::once(data_home).chain(data_dirs.iter().map(|dir| dir.as_path())) {
        let apps_dir = root.join("applications");
        let mut files = Vec::new();
        collect_desktop_files(&apps_dir, &apps_dir, 0, &mut files);
        // `read_dir` order is OS-dependent; ids must not depend on it.
        files.sort();
        for (path, id) in files {
            // Precedence: the first root that owns an id keeps it, even if
            // that copy is unparsable or invisible — an override shadows.
            if !seen.insert(id.clone()) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Some(fields) = parse_desktop_entry(&text) else {
                continue;
            };
            if !entry_visible(&fields, path_dirs, current_desktops) {
                continue;
            }
            if let Some(entry) = build_entry(&path, &id, &fields, locales) {
                entries.push(entry);
            }
        }
    }
    entries.sort_by_cached_key(|entry| (entry.name.to_lowercase(), entry.id.clone()));
    Catalog { entries }
}

// ---------------------------------------------------------------------------
// Desktop Entry parsing and visibility.
// ---------------------------------------------------------------------------

/// Minimal Desktop Entry parser: only the `[Desktop Entry]` group, raw
/// values, last duplicate wins. Value escapes (`\s`, `\n`, …) are kept
/// verbatim; names in practice never carry them and the launcher renders
/// what it got.
fn parse_desktop_entry(text: &str) -> Option<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    let mut in_main = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if in_main {
            if let Some((key, value)) = line.split_once('=') {
                fields.insert(key.trim().to_string(), value.trim().to_string());
            }
        }
    }
    (!fields.is_empty()).then_some(fields)
}

/// Localized key candidates in spec order:
/// `key[lang_COUNTRY@MODIFIER]`, `key[lang_COUNTRY]`, `key[lang@MODIFIER]`,
/// `key[lang]`.
fn localized_keys(key: &str, tag: &LocaleTag) -> Vec<String> {
    let build = |out: &mut Vec<String>, country: Option<&str>, modifier: Option<&str>| {
        let mut candidate = format!("{key}[{}", tag.lang);
        if let Some(country) = country {
            candidate.push('_');
            candidate.push_str(country);
        }
        if let Some(modifier) = modifier {
            candidate.push('@');
            candidate.push_str(modifier);
        }
        candidate.push(']');
        out.push(candidate);
    };
    let mut candidates = Vec::new();
    if let Some(country) = tag.country.as_deref() {
        build(&mut candidates, Some(country), tag.modifier.as_deref());
        build(&mut candidates, Some(country), None);
    }
    if tag.modifier.is_some() {
        build(&mut candidates, None, tag.modifier.as_deref());
    }
    build(&mut candidates, None, None);
    candidates
}

/// Spec lookup: try each locale tag's candidates, then the unlocalized key.
fn localized_value<'a>(
    fields: &'a BTreeMap<String, String>,
    key: &str,
    locales: &[LocaleTag],
) -> Option<&'a String> {
    for tag in locales {
        for candidate in localized_keys(key, tag) {
            if let Some(value) = fields.get(&candidate) {
                return Some(value);
            }
        }
    }
    fields.get(key)
}

/// `TryExec` visibility: absolute paths must be executable files; bare
/// names must resolve to an executable file in one of `path_dirs`.
fn try_exec_ok(program: &str, path_dirs: &[PathBuf]) -> bool {
    if program.is_empty() {
        return true;
    }
    let path = Path::new(program);
    if path.is_absolute() {
        return is_executable(path);
    }
    path_dirs.iter().any(|dir| is_executable(&dir.join(path)))
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn is_true(value: Option<&String>) -> bool {
    value
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false)
}

/// Launchability per the Desktop Entry spec: a nonempty `Exec` or
/// `DBusActivatable=true`; otherwise there is nothing to run and the entry
/// is invisible.
fn is_launchable(fields: &BTreeMap<String, String>) -> bool {
    let exec_ok = fields
        .get("Exec")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    exec_ok || is_true(fields.get("DBusActivatable"))
}

/// OnlyShowIn/NotShowIn against the current desktop list (parsed
/// `XDG_CURRENT_DESKTOP`). A nonempty OnlyShowIn requires an intersection;
/// any NotShowIn intersection hides. With no desktop detected, OnlyShowIn
/// entries hide and NotShowIn entries show.
fn shows_in_current_desktop(fields: &BTreeMap<String, String>, current_desktops: &[&str]) -> bool {
    let listed = |key: &str| -> Option<Vec<&str>> {
        fields.get(key).map(|v| {
            v.split(';')
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .collect()
        })
    };
    if let Some(only) = listed("OnlyShowIn") {
        if !only.iter().any(|d| current_desktops.contains(d)) {
            return false;
        }
    }
    if let Some(not) = listed("NotShowIn") {
        if not.iter().any(|d| current_desktops.contains(d)) {
            return false;
        }
    }
    true
}

/// Desktop Entry visibility: apps only, not hidden, not excluded from
/// menus, `TryExec` satisfied, launchable (`Exec` or `DBusActivatable`),
/// matching the current desktop, and a name we can display. A missing or
/// non-`Application` `Type` is invisible (other types are links and dirs).
fn entry_visible(
    fields: &BTreeMap<String, String>,
    path_dirs: &[PathBuf],
    current_desktops: &[&str],
) -> bool {
    if fields.get("Type").map(String::as_str) != Some("Application") {
        return false;
    }
    if is_true(fields.get("Hidden")) || is_true(fields.get("NoDisplay")) {
        return false;
    }
    if let Some(program) = fields.get("TryExec") {
        if !try_exec_ok(program, path_dirs) {
            return false;
        }
    }
    is_launchable(fields) && shows_in_current_desktop(fields, current_desktops)
}

/// Build the public entry from parsed fields; `None` when there is no
/// displayable name (a `Name`-less app has nothing to show or rank).
fn build_entry(
    path: &Path,
    id: &str,
    fields: &BTreeMap<String, String>,
    locales: &[LocaleTag],
) -> Option<AppEntry> {
    let name = localized_value(fields, "Name", locales)?.clone();
    let generic = localized_value(fields, "GenericName", locales).cloned();
    let keywords = localized_value(fields, "Keywords", locales)
        .map(|value| {
            value
                .split(';')
                .map(str::trim)
                .filter(|word| !word.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some(AppEntry {
        id: id.to_string(),
        name,
        icon: fields.get("Icon").cloned().unwrap_or_default(),
        // Canonicalize best-effort: `gio launch` wants an absolute path.
        desktop_path: fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        generic,
        keywords,
    })
}

/// Collect `(path, id)` for `*.desktop` files below `dir`, recursing into
/// subdirectories (bounded depth) the way `applications/org/…` trees do.
fn collect_desktop_files(dir: &Path, root: &Path, depth: usize, out: &mut Vec<(PathBuf, String)>) {
    if depth > 8 {
        return;
    }
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        // `entry.file_type()` never follows symlinks: recursion enters real
        // directories only, so symlink cycles can never be walked, and only
        // regular files qualify — links and special files are skipped.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            collect_desktop_files(&path, root, depth + 1, out);
        } else if file_type.is_file()
            && path.extension().and_then(|ext| ext.to_str()) == Some("desktop")
        {
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let id = relative
                .with_extension("")
                .to_string_lossy()
                .replace('/', "-");
            out.push((path, id));
        }
    }
}

// ---------------------------------------------------------------------------
// Relevance scoring.
// ---------------------------------------------------------------------------

const W_NAME: u32 = 4;
const W_ID: u32 = 3;
const W_GENERIC: u32 = 2;
const W_KEYWORD: u32 = 1;
const Q_EXACT: u32 = 100;
const Q_PREFIX: u32 = 70;
const Q_SUBSTRING: u32 = 50;
const Q_FUZZY: u32 = 30;

/// Per-thread reusable lowercase buffers plus the scored candidate list:
/// reused across entries and queries so scoring avoids per-entry
/// allocations once warm.
#[derive(Default)]
struct Scratch {
    name: String,
    id: String,
    generic: String,
    keywords: Vec<String>,
    scored: Vec<(u32, usize)>,
}

/// Lowers `s` into `buf` (cleared first), reusing the buffer. Produces
/// bytes identical to `s.to_lowercase()` while keeping `buf`'s capacity:
/// ASCII lowers via `make_ascii_lowercase` (the mapping is per-byte there,
/// no context rules); strings containing Σ lower as a whole (word-final Σ
/// is the one context-dependent mapping, so the exact `to_lowercase` runs
/// once — no double work); everything else takes the per-char path, which
/// matches `str::to_lowercase` for Σ-free text.
fn lower_into(buf: &mut String, s: &str) {
    buf.clear();
    if s.is_ascii() {
        buf.push_str(s);
        buf.make_ascii_lowercase();
    } else if s.contains('Σ') {
        let lowered = s.to_lowercase();
        buf.push_str(&lowered);
    } else {
        buf.extend(s.chars().flat_map(char::to_lowercase));
    }
}

/// Are the entries already in (lowercased name, id) order — the tie-break
/// order? Zero-allocation check over consecutive pairs.
fn name_id_sorted(entries: &[AppEntry]) -> bool {
    let mut prev = String::new();
    let mut cur = String::new();
    for pair in entries.windows(2) {
        lower_into(&mut prev, &pair[0].name);
        lower_into(&mut cur, &pair[1].name);
        if prev.cmp(&cur).then_with(|| pair[0].id.cmp(&pair[1].id)) == Ordering::Greater {
            return false;
        }
    }
    true
}

/// `None` = the entry is out (some token matched nothing).
fn relevance(entry: &AppEntry, tokens: &[Cow<'_, str>], scratch: &mut Scratch) -> Option<u32> {
    lower_into(&mut scratch.name, &entry.name);
    lower_into(&mut scratch.id, &entry.id);
    match entry.generic.as_deref() {
        Some(generic) => lower_into(&mut scratch.generic, generic),
        None => scratch.generic.clear(),
    }
    // Lower the keywords once, reusing per-slot buffers across entries
    // (slots past this entry's count keep stale bytes but are never read).
    let keyword_count = entry.keywords.len();
    while scratch.keywords.len() < keyword_count {
        scratch.keywords.push(String::new());
    }
    for (buf, keyword) in scratch.keywords[..keyword_count]
        .iter_mut()
        .zip(&entry.keywords)
    {
        lower_into(buf, keyword);
    }
    let mut total = 0;
    for token in tokens {
        let token: &str = token;
        let best = field_score(&scratch.name, W_NAME, token)
            .max(field_score(&scratch.id, W_ID, token))
            .max(field_score(&scratch.generic, W_GENERIC, token))
            .max(
                scratch.keywords[..keyword_count]
                    .iter()
                    .map(|k| field_score(k, W_KEYWORD, token))
                    .max()
                    .unwrap_or(0),
            );
        if best == 0 {
            return None;
        }
        total += best;
    }
    Some(total)
}

fn field_score(field: &str, weight: u32, token: &str) -> u32 {
    let quality = if field.split_whitespace().any(|word| word == token) {
        Q_EXACT
    } else if field.split_whitespace().any(|word| word.starts_with(token)) {
        Q_PREFIX
    } else if field.contains(token) {
        Q_SUBSTRING
    } else if is_subsequence(token, field) {
        Q_FUZZY
    } else {
        0
    };
    weight * quality
}

/// Fuzzy match: every char of `needle` appears in order in `haystack`.
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|n| chars.any(|h| h == n))
}

// ---------------------------------------------------------------------------
// Tests: isolated fixtures under /tmp, one behavior per test.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Isolated fixture root under `/tmp`, removed on drop. Tests never
    /// touch the real user config; each test gets a unique directory.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = env::temp_dir().join(format!(
                "oh-launcher-catalog-{}-{}-{}",
                tag,
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(&root).expect("create fixture root");
            Fixture { root }
        }

        /// Write `root/rel` with parent directories.
        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let path = self.root.join(rel);
            fs::create_dir_all(path.parent().expect("rel has a parent")).expect("mkdir");
            fs::write(&path, content).expect("write fixture file");
            path
        }

        /// Write a desktop file below `applications/` of a data root
        /// (`"home"`, `"system"`), mirroring the real XDG layout.
        fn desktop(&self, root_rel: &str, file_rel: &str, body: &str) -> PathBuf {
            self.write(&format!("{root_rel}/applications/{file_rel}"), body)
        }

        /// Write an executable program into the fixture `bin` dir.
        fn exe(&self, name: &str) -> PathBuf {
            let path = self.write(&format!("bin/{name}"), "#!/bin/sh\nexit 0\n");
            let mut perm = fs::metadata(&path).expect("stat fixture exe").permissions();
            perm.set_mode(0o755);
            fs::set_permissions(&path, perm).expect("chmod fixture exe");
            path
        }

        fn data_home(&self) -> PathBuf {
            self.root.join("home")
        }

        fn data_dirs(&self) -> Vec<PathBuf> {
            vec![self.root.join("system")]
        }

        fn path_dirs(&self) -> Vec<PathBuf> {
            vec![self.root.join("bin")]
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Confined to the unique fixture root created above.
            fs::remove_dir_all(&self.root).ok();
        }
    }

    fn desktop_text(kind: &str, name: &str, extra: &[&str]) -> String {
        // Valid fixtures carry a nonempty `Exec`: discovery only lists
        // launchable entries (Exec or DBusActivatable).
        let mut text = format!("[Desktop Entry]\nType={kind}\nName={name}\nExec=true\n");
        for line in extra {
            text.push_str(line);
            text.push('\n');
        }
        text
    }

    #[test]
    fn user_data_overrides_system_and_ids_use_dashes() {
        let fx = Fixture::new("precedence");
        fx.desktop(
            "home",
            "demo.desktop",
            &desktop_text("Application", "User Demo", &["Icon=user-icon"]),
        );
        fx.desktop(
            "system",
            "demo.desktop",
            &desktop_text("Application", "System Demo", &["Icon=system-icon"]),
        );
        fx.desktop(
            "system",
            "org/foo/Nested.desktop",
            &desktop_text("Application", "Nested", &["Icon=nested"]),
        );

        let cat = discover(&fx.data_home(), &fx.data_dirs(), &fx.path_dirs(), &[], &[]);
        assert_eq!(cat.entries.len(), 2, "same id must collapse to one entry");

        let demo = &cat.entries[1];
        assert_eq!(demo.id, "demo");
        assert_eq!(demo.name, "User Demo", "user root wins over system root");
        assert_eq!(demo.icon, "user-icon");
        assert_eq!(
            demo.desktop_path,
            fs::canonicalize(fx.data_home().join("applications/demo.desktop")).unwrap(),
            "absolute path of the winning file, for gio launch"
        );

        let nested = &cat.entries[0];
        assert_eq!(nested.id, "org-foo-Nested", "subdir ids replace / with -");
        assert_eq!(nested.name, "Nested");

        // The id is searchable too.
        assert_eq!(cat.search("nested").len(), 1);
        assert_eq!(cat.search("nested")[0].id, "org-foo-Nested");
    }

    #[test]
    fn visibility_filters_hidden_link_and_tryexec() {
        let fx = Fixture::new("visibility");
        fx.desktop(
            "home",
            "ok.desktop",
            &desktop_text("Application", "Visible", &[]),
        );
        fx.desktop(
            "home",
            "nodisplay.desktop",
            &desktop_text("Application", "Ghost", &["NoDisplay=true"]),
        );
        fx.desktop(
            "home",
            "hidden.desktop",
            &desktop_text("Application", "Hidden", &["Hidden=true"]),
        );
        fx.desktop(
            "home",
            "link.desktop",
            &desktop_text("Link", "A Link", &["URL=https://example.com"]),
        );
        fx.desktop("home", "notype.desktop", &desktop_text("", "No Type", &[]));
        fx.desktop(
            "home",
            "needstool.desktop",
            &desktop_text("Application", "Needs Tool", &["TryExec=missing-tool-xyz"]),
        );
        fx.desktop(
            "home",
            "noname.desktop",
            "[Desktop Entry]\nType=Application\nExec=true\n",
        );
        let tool = fx.exe("fixture-tool");
        fx.desktop(
            "home",
            "hastool.desktop",
            &desktop_text("Application", "Has Tool", &["TryExec=fixture-tool"]),
        );
        fx.desktop(
            "home",
            "abstool.desktop",
            &desktop_text(
                "Application",
                "Abs Tool",
                &[&format!("TryExec={}", tool.display())],
            ),
        );

        let cat = discover(&fx.data_home(), &fx.data_dirs(), &fx.path_dirs(), &[], &[]);
        let names: Vec<&str> = cat.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Abs Tool", "Has Tool", "Visible"],
            "hidden, NoDisplay, non-Application, nameless and TryExec-less entries are out"
        );
        assert!(cat.entries.iter().all(|e| e.desktop_path.is_absolute()));
    }

    #[test]
    fn localized_names_follow_spec_fallback() {
        let fx = Fixture::new("locale");
        fx.desktop(
            "home",
            "loc.desktop",
            &desktop_text(
                "Application",
                "Plain Name",
                &[
                    "Name[es_PE]=Fuego Perú",
                    "Name[es]=Fuego",
                    "Name[de@formal]=Feuer Förmlich",
                ],
            ),
        );

        let read_name = |locales: &[LocaleTag]| -> String {
            discover(
                &fx.data_home(),
                &fx.data_dirs(),
                &fx.path_dirs(),
                locales,
                &[],
            )
            .entries
            .remove(0)
            .name
        };

        // lang_COUNTRY.ENCODING → lang_COUNTRY key.
        assert_eq!(
            read_name(&[LocaleTag::parse("es_PE.UTF-8").unwrap()]),
            "Fuego Perú"
        );
        // Falls back to bare lang.
        assert_eq!(read_name(&[LocaleTag::parse("es.UTF-8").unwrap()]), "Fuego");
        // lang_COUNTRY@MODIFIER misses, lang_COUNTRY misses, lang@MODIFIER hits.
        assert_eq!(
            read_name(&[LocaleTag::parse("de_DE.UTF-8@formal").unwrap()]),
            "Feuer Förmlich"
        );
        // Unknown language → unlocalized default.
        assert_eq!(
            read_name(&[LocaleTag::parse("fr_FR.UTF-8").unwrap()]),
            "Plain Name"
        );
        // Empty locale list → unlocalized default.
        assert_eq!(read_name(&[]), "Plain Name");
    }

    #[test]
    fn locale_env_precedence_language_lc_all_messages_lang() {
        // LANGUAGE wins as a colon-separated priority list.
        assert_eq!(
            locales_from_vars(Some("fr:es"), Some("de"), Some("it"), Some("en")),
            vec![
                LocaleTag::parse("fr").unwrap(),
                LocaleTag::parse("es").unwrap(),
            ]
        );
        // LC_ALL masks LC_MESSAGES and LANG.
        assert_eq!(
            locales_from_vars(
                None,
                Some("de_DE.UTF-8"),
                Some("it_IT.UTF-8"),
                Some("en_US.UTF-8")
            ),
            vec![LocaleTag::parse("de_DE.UTF-8").unwrap()]
        );
        // LANG alone.
        assert_eq!(
            locales_from_vars(None, None, None, Some("en_US.UTF-8")),
            vec![LocaleTag::parse("en_US.UTF-8").unwrap()]
        );
        // `C`/`POSIX` and empty values mean no localization.
        assert!(locales_from_vars(Some(""), Some("C"), Some("es"), Some("en")).is_empty());
        assert!(locales_from_vars(None, None, None, Some("POSIX")).is_empty());
    }

    #[test]
    fn search_ranks_exact_prefix_substring_fuzzy_then_alphabetical() {
        let fx = Fixture::new("search");
        fx.desktop(
            "home",
            "fire.desktop",
            &desktop_text("Application", "Fire", &[]),
        );
        fx.desktop(
            "home",
            "firefox.desktop",
            &desktop_text("Application", "Firefox", &[]),
        );
        fx.desktop(
            "home",
            "campfire.desktop",
            &desktop_text("Application", "Campfire Songs", &[]),
        );
        fx.desktop(
            "home",
            "editor.desktop",
            &desktop_text("Application", "Editor", &["Keywords=fire;text"]),
        );
        fx.desktop(
            "home",
            "chrome.desktop",
            &desktop_text("Application", "Google Chrome", &[]),
        );
        fx.desktop(
            "home",
            "noteb.desktop",
            &desktop_text("Application", "Note B", &[]),
        );
        fx.desktop(
            "home",
            "notea.desktop",
            &desktop_text("Application", "Note A", &[]),
        );

        let cat = discover(&fx.data_home(), &fx.data_dirs(), &fx.path_dirs(), &[], &[]);
        let names = |cat: &Catalog, query: &str| -> Vec<String> {
            cat.search(query).iter().map(|e| e.name.clone()).collect()
        };

        // Exact word > prefix > substring > keyword-only; Chrome drops out.
        assert_eq!(
            names(&cat, "fire"),
            vec!["Fire", "Firefox", "Campfire Songs", "Editor"]
        );
        // Fuzzy (subsequence) reaches what literal text cannot.
        assert_eq!(names(&cat, "ffx"), vec!["Firefox"]);
        // Equal scores break alphabetically.
        assert_eq!(names(&cat, "note"), vec!["Note A", "Note B"]);
        // Deterministic: identical queries, identical orderings.
        assert_eq!(names(&cat, "fire"), names(&cat, "fire"));
    }

    #[test]
    fn search_requires_every_token_and_blank_lists_all() {
        let fx = Fixture::new("tokens");
        fx.desktop(
            "home",
            "webbrowser.desktop",
            &desktop_text("Application", "Web Browser", &[]),
        );
        fx.desktop(
            "home",
            "webwheel.desktop",
            &desktop_text("Application", "Web Wheel", &[]),
        );
        fx.desktop(
            "home",
            "helper.desktop",
            &desktop_text("Application", "Browser Helper", &[]),
        );

        let cat = discover(&fx.data_home(), &fx.data_dirs(), &fx.path_dirs(), &[], &[]);
        let names = |query: &str| -> Vec<String> {
            cat.search(query).iter().map(|e| e.name.clone()).collect()
        };

        // Every token must match somewhere (AND), fuzzy alone is not enough
        // to rescue an entry that misses a token entirely.
        assert_eq!(names("web browser"), vec!["Web Browser"]);
        assert_eq!(names("web"), vec!["Web Browser", "Web Wheel"]);
        // Blank query lists everything in the deterministic base order.
        let blank: Vec<String> = cat.entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(names("   "), blank);
    }

    #[test]
    fn discovery_skips_symlinks_and_never_enters_cycles() {
        let fx = Fixture::new("symlinks");
        fx.desktop(
            "home",
            "real.desktop",
            &desktop_text("Application", "Real", &[]),
        );
        let apps = fx.data_home().join("applications");
        // Symlinked desktop file, symlinked directory and a self-referencing
        // loop: none may be followed (file ids must come from regular files
        // only, and recursion must never enter a cycle).
        symlink(&apps.join("real.desktop"), &apps.join("link.desktop")).expect("symlink file");
        symlink(&fx.root.join("elsewhere"), &apps.join("linked-dir")).expect("symlink dir");
        symlink(&apps, &apps.join("loop")).expect("symlink loop");
        fx.write(
            "elsewhere/hidden.desktop",
            &desktop_text("Application", "From Symlinked Dir", &[]),
        );

        let cat = discover(&fx.data_home(), &fx.data_dirs(), &fx.path_dirs(), &[], &[]);
        let names: Vec<&str> = cat.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Real"],
            "symlinked files and dirs are not followed"
        );
    }

    #[test]
    fn launchable_requires_exec_or_dbus_activatable() {
        let fx = Fixture::new("launchable");
        fx.desktop(
            "home",
            "withexec.desktop",
            &desktop_text("Application", "With Exec", &[]),
        );
        fx.desktop(
            "home",
            "emptyexec.desktop",
            "[Desktop Entry]\nType=Application\nName=Empty Exec\nExec=\n",
        );
        fx.desktop(
            "home",
            "noexec.desktop",
            "[Desktop Entry]\nType=Application\nName=No Exec\n",
        );
        fx.desktop(
            "home",
            "dbuslim.desktop",
            "[Desktop Entry]\nType=Application\nName=Dbus Only\nDBusActivatable=true\n",
        );

        let cat = discover(&fx.data_home(), &fx.data_dirs(), &fx.path_dirs(), &[], &[]);
        let names: Vec<&str> = cat.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Dbus Only", "With Exec"],
            "only a nonempty Exec or DBusActivatable=true is launchable"
        );
    }

    #[test]
    fn onlyshowin_and_notshowin_follow_current_desktop() {
        let fx = Fixture::new("showin");
        fx.desktop(
            "home",
            "gnomeonly.desktop",
            &desktop_text("Application", "Gnome Only", &["OnlyShowIn=GNOME;"]),
        );
        fx.desktop(
            "home",
            "nirionly.desktop",
            &desktop_text("Application", "Niri Only", &["OnlyShowIn=niri;"]),
        );
        fx.desktop(
            "home",
            "nognome.desktop",
            &desktop_text("Application", "No Gnome", &["NotShowIn=GNOME;"]),
        );
        fx.desktop(
            "home",
            "anywhere.desktop",
            &desktop_text("Application", "Anywhere", &[]),
        );
        let names = |desktops: &[&str]| -> Vec<String> {
            discover(
                &fx.data_home(),
                &fx.data_dirs(),
                &fx.path_dirs(),
                &[],
                desktops,
            )
            .entries
            .iter()
            .map(|e| e.name.clone())
            .collect()
        };

        assert_eq!(names(&["niri"]), vec!["Anywhere", "Niri Only", "No Gnome"]);
        assert_eq!(names(&["GNOME"]), vec!["Anywhere", "Gnome Only"]);
        assert_eq!(
            names(&["niri", "GNOME"]),
            vec!["Anywhere", "Gnome Only", "Niri Only"]
        );
        // No current desktop detected: OnlyShowIn entries hide, NotShowIn shows.
        assert_eq!(names(&[]), vec!["Anywhere", "No Gnome"]);
    }
}
