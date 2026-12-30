//! F17 L32 tripwire: the zero-size layer-surface commit class stays dead.
//!
//! A layer-surface commit whose pending width (height) is zero without
//! both left+right (top+bottom) anchors is a compositor protocol error
//! that kills the event loop. It killed F16 live sessions (fixed by
//! ac0f5fc's `layer_request` gate on the strip/banner/OSD paths) and it
//! killed the F17 live session's settings reopen — after the park's
//! unmap the compositor resets the surface's pending state to the
//! defaults (smithay's `got_unmapped` handler:
//! `*guard_layer.pending() = Default::default()`), and the reopen's
//! bare null commit rode those defaults: «width 0 requested without
//! setting left and right anchors» (/tmp/oh-f17/crash-bongo.log).
//!
//! The shell's rule now lives in `commit_checked` funnels: every
//! layer-surface commit passes through one, and a violating commit is
//! refused (logged) instead of crashing. One funnel per standalone
//! crate-root module — `desktop::window` (the binary), `osd::window`
//! (compiles alone for the `osd_view` harness) and the `oh-launcher`
//! bin (cannot see the main crate's modules).
//!
//! This test scans `src/**/*.rs` and fails the build when:
//! 1. a funnel goes missing;
//! 2. any `.commit()` appears OUTSIDE a funnel body (a raw layer
//!    commit sneaking past the gate);
//! 3. the funnels' rule expressions drift apart (the rule has one
//!    wording; a diverging copy is a bug).

use std::fs;
use std::path::{Path, PathBuf};

/// The rule expressions every funnel must carry verbatim (normalized):
/// the two axis checks and the refusal they feed.
const RULE_LINES: [&str; 3] = [
    "let width_ok = size.0 > 0 || anchor.contains(Anchor::LEFT | Anchor::RIGHT);",
    "let height_ok = size.1 > 0 || anchor.contains(Anchor::TOP | Anchor::BOTTOM);",
    "if !(width_ok && height_ok) {",
];

/// The files allowed to host a funnel, and the funnel's exact signature
/// prefix (so a renamed or hollowed-out funnel fails the tripwire).
const FUNNELS: [(&str, &str); 3] = [
    ("src/desktop/window.rs", "pub fn commit_checked(layer: &LayerSurface, anchor: Anchor, size: (u32, u32)) -> bool {"),
    ("src/osd/window.rs", "fn commit_checked(layer: &LayerSurface, anchor: Anchor, size: (u32, u32)) -> bool {"),
    ("src/bin/oh-launcher/window.rs", "fn commit_checked(layer: &LayerSurface, anchor: Anchor, size: (u32, u32)) -> bool {"),
];

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `.rs` file under src/, relative to the manifest directory.
fn src_rs_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(&root.join("src"), &mut out);
    out.sort();
    out
}

/// Blanks string literals, char literals and comments, PRESERVING the
/// byte length (every blanked char becomes the same number of spaces),
/// so brace matching and signature search never trip on `{}` inside the
/// funnels' log strings and every offset into the sanitized text is
/// also a valid offset into the original source.
fn sanitized(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut in_string = false;
    let mut in_char = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    // Pushes the same number of bytes as `c` occupies.
    let mut blank = |out: &mut String, c: char| {
        for _ in 0..c.len_utf8() {
            out.push(' ');
        }
    };
    while let Some(c) = chars.next() {
        if in_line_comment {
            if c == '\n' {
                in_line_comment = false;
                out.push(c);
            } else {
                blank(&mut out, c);
            }
            continue;
        }
        if in_block_comment {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block_comment = false;
                out.push_str("  ");
            } else {
                blank(&mut out, c);
            }
            continue;
        }
        if in_string {
            match c {
                '\\' => {
                    blank(&mut out, c);
                    if let Some(next) = chars.next() {
                        blank(&mut out, next);
                    }
                }
                '"' => {
                    in_string = false;
                    out.push('"');
                }
                _ => blank(&mut out, c),
            }
            continue;
        }
        if in_char {
            match c {
                '\\' => {
                    blank(&mut out, c);
                    if let Some(next) = chars.next() {
                        blank(&mut out, next);
                    }
                }
                '\'' => {
                    in_char = false;
                    out.push('\'');
                }
                _ => blank(&mut out, c),
            }
            continue;
        }
        if c == '\'' {
            // A `'` opens a char literal only when a closing `'` follows
            // within one (possibly escaped) character — otherwise it is
            // a lifetime like &'static, plain text for brace matching.
            let next = chars.peek().copied();
            let is_char_literal = match next {
                Some('\\') => true,
                Some(_) => {
                    let mut lookahead = chars.clone();
                    let first = lookahead.next();
                    let second = lookahead.next();
                    matches!((first, second), (Some(_), Some('\'')))
                }
                None => false,
            };
            if is_char_literal {
                in_char = true;
            }
            out.push(c);
            continue;
        }
        match c {
            '/' if chars.peek() == Some(&'/') => {
                chars.next();
                in_line_comment = true;
                out.push_str("  ");
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                in_block_comment = true;
                out.push_str("  ");
            }
            '"' => {
                in_string = true;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// The sanitized byte range of each `fn <name>(...)` body in `source`.
fn fn_bodies(sanitized_source: &str, signature: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut search_from = 0;
    while let Some(rel) = sanitized_source[search_from..].find(signature) {
        let start = search_from + rel;
        let Some(open_rel) = sanitized_source[start..].find('{') else {
            break;
        };
        let open = start + open_rel;
        let mut depth = 0usize;
        let end = sanitized_source[open..]
            .char_indices()
            .find(|(_, c)| {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        return depth == 0;
                    }
                    _ => {}
                }
                false
            })
            .map(|(i, c)| open + i + c.len_utf8());
        match end {
            Some(end) => {
                spans.push((start, end));
                search_from = end;
            }
            None => break,
        }
    }
    spans
}

#[test]
fn every_layer_surface_commit_sits_inside_a_funnel() {
    let root = manifest_dir();
    let funnel_paths: Vec<PathBuf> = FUNNELS
        .iter()
        .map(|(path, _)| root.join(path))
        .collect();

    // 1. The funnels exist with the exact signature the gate promises.
    let mut funnel_bodies: Vec<(PathBuf, String)> = Vec::new();
    for (path, signature) in FUNNELS.iter() {
        let source = fs::read_to_string(root.join(path))
            .unwrap_or_else(|err| panic!("cannot read {path}: {err}"));
        let clean = sanitized(&source);
        let spans = fn_bodies(&clean, signature);
        assert_eq!(
            spans.len(),
            1,
            "{path} must define exactly one commit_checked funnel"
        );
        let body = source[spans[0].0..spans[0].1].to_string();
        funnel_bodies.push((root.join(path), body));
    }

    // 2. The funnels carry the ONE rule, word for word (normalized).
    for (path, body) in &funnel_bodies {
        for rule in RULE_LINES.iter() {
            let normalized_rule: String = rule.split_whitespace().collect::<Vec<_>>().join(" ");
            let normalized_body = body
                .lines()
                .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                normalized_body.contains(&normalized_rule),
                "the funnel in {} no longer carries the one commit rule verbatim:\n  {rule}\n  body head: {:?}",
                path.display(),
                normalized_body.chars().take(400).collect::<String>()
            );
        }
    }

    // 3. No raw layer-surface commit outside a funnel body, anywhere.
    let mut offenders: Vec<String> = Vec::new();
    for file in src_rs_files(&root) {
        let source = match fs::read_to_string(&file) {
            Ok(source) => source,
            Err(err) => panic!("cannot read {}: {err}", file.display()),
        };
        let clean = sanitized(&source);
        // Funnel spans in THIS file (only the three known hosts have any).
        let mut allowed: Vec<(usize, usize)> = Vec::new();
        for (path, signature) in FUNNELS.iter() {
            if file == root.join(path) {
                allowed.extend(fn_bodies(&clean, signature));
            }
        }
        // Walk lines with their sanitized twins: a `.commit()` is only
        // legal inside a funnel span.
        let mut byte = 0usize;
        for raw in source.lines() {
            let line_len = raw.len() + 1;
            let in_funnel = allowed.iter().any(|(start, end)| byte >= *start && byte < *end);
            if !in_funnel && raw.contains(".commit()") {
                offenders.push(format!("{}: {raw}", file.display()));
            }
            byte += line_len;
        }
    }
    assert!(
        offenders.is_empty(),
        "raw layer-surface commit(s) outside a commit_checked funnel — they must be gated \
         against the zero-size-without-both-anchors protocol error (F16 ac0f5fc, F17 L32):\n  {}",
        offenders.join("\n  ")
    );
}
