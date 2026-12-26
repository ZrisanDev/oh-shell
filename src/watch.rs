//! Live config reload (F3, S2): inotify watching plus a pure reload helper.
//!
//! [`ConfigWatcher`] watches one config file and yields raw, undebounced
//! change events. The caller owns the debounce policy (a calloop timer, the
//! same shape as the gammastep brightness debounce) and then runs
//! [`try_reload`], which parses and evaluates a whole candidate document and
//! rejects it atomically: on any error the running config stays untouched.
//!
//! The watcher registers an inotify watch on the config file's PARENT
//! directory and filters events by file name instead of watching the file
//! inode directly. Editors commonly save by writing a temporary file and
//! renaming it over the target; a file watch would keep following the old
//! inode and go silent, while the directory watch still reports the rename
//! (`MOVED_TO`) for the target name.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;

use inotify::{EventMask, Inotify, WatchMask};

/// Everything that can touch the config file's directory entry: in-place
/// writes, truncation, creation and editor save-by-rename.
const WATCH_MASK: WatchMask = WatchMask::CREATE
    .union(WatchMask::MODIFY)
    .union(WatchMask::CLOSE_WRITE)
    .union(WatchMask::MOVED_TO)
    .union(WatchMask::MOVED_FROM)
    .union(WatchMask::DELETE);

/// One raw change reported by [`ConfigWatcher`], before debouncing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    /// The config file was written, created or renamed over.
    Changed,
    /// The config file disappeared.
    Removed,
    /// The watch itself failed or ended; no further events will follow.
    Error(String),
}

/// A failure while setting up or reading the config watch.
#[derive(Debug)]
pub enum WatchError {
    /// The config file does not exist.
    MissingFile(PathBuf),
    /// The path exists but is not a regular file.
    NotAFile(PathBuf),
    /// inotify could not be initialized or the directory watch failed.
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// Reading the next batch of events failed.
    Read(io::Error),
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingFile(path) => {
                write!(f, "config file `{}` does not exist", path.display())
            }
            Self::NotAFile(path) => {
                write!(f, "config path `{}` is not a regular file", path.display())
            }
            Self::Io { action, path, source } => {
                write!(f, "cannot {action} `{}`: {source}", path.display())
            }
            Self::Read(source) => write!(f, "cannot read config watch events: {source}"),
        }
    }
}

impl std::error::Error for WatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::Read(source) => Some(source),
            Self::MissingFile(_) | Self::NotAFile(_) => None,
        }
    }
}

/// An inotify-backed watcher for one config file.
#[derive(Debug)]
pub struct ConfigWatcher {
    inotify: Inotify,
    file_name: OsString,
}

impl ConfigWatcher {
    /// Starts watching `path`.
    ///
    /// Fails with [`WatchError::MissingFile`] when the file does not exist, so
    /// a bad path is an error instead of a silent, endless wait.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, WatchError> {
        let path = path.into();
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(WatchError::MissingFile(path));
            }
            Err(source) => {
                return Err(WatchError::Io { action: "inspect", path, source });
            }
        };
        if !metadata.is_file() {
            return Err(WatchError::NotAFile(path));
        }
        let dir = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let file_name = path
            .file_name()
            .ok_or_else(|| WatchError::NotAFile(path.clone()))?
            .to_os_string();

        let inotify = Inotify::init().map_err(|source| WatchError::Io {
            action: "initialize inotify for",
            path: dir.clone(),
            source,
        })?;
        inotify.watches().add(&dir, WATCH_MASK).map_err(|source| WatchError::Io {
            action: "watch",
            path: dir,
            source,
        })?;
        Ok(Self { inotify, file_name })
    }

    /// Blocks until the next relevant change to the watched file.
    pub fn next_event(&mut self) -> Result<WatchEvent, WatchError> {
        let mut buffer = [0u8; 4096];
        loop {
            let events = self
                .inotify
                .read_events_blocking(&mut buffer)
                .map_err(WatchError::Read)?;
            for event in events {
                if event.mask.contains(EventMask::Q_OVERFLOW) {
                    // The kernel queue overflowed and events were lost: assume
                    // the worst and let the caller re-read the config.
                    return Ok(WatchEvent::Changed);
                }
                if event.mask.contains(EventMask::IGNORED)
                    || event.mask.contains(EventMask::DELETE_SELF)
                    || event.mask.contains(EventMask::MOVE_SELF)
                {
                    return Ok(WatchEvent::Error(
                        "the config directory watch ended".to_string(),
                    ));
                }
                if event.name.as_deref() != Some(self.file_name.as_os_str()) {
                    continue;
                }
                if event
                    .mask
                    .intersects(EventMask::DELETE.union(EventMask::MOVED_FROM))
                {
                    return Ok(WatchEvent::Removed);
                }
                let changed = EventMask::MODIFY
                    .union(EventMask::CLOSE_WRITE)
                    .union(EventMask::CREATE)
                    .union(EventMask::MOVED_TO);
                if event.mask.intersects(changed) {
                    return Ok(WatchEvent::Changed);
                }
            }
        }
    }
}

/// Watches `path` on a background thread, forwarding raw events into `tx`
/// (a calloop channel, like the niri and tray feeds in `main.rs`).
///
/// The thread stops when the channel closes or the watch ends. A setup failure
/// is returned synchronously so the caller can log it and keep running without
/// a watcher.
pub fn spawn(
    path: impl Into<PathBuf>,
    tx: calloop::channel::Sender<WatchEvent>,
) -> Result<(), WatchError> {
    let mut watcher = ConfigWatcher::new(path)?;
    std::thread::spawn(move || loop {
        match watcher.next_event() {
            Ok(event) => {
                // A removed file keeps the watch alive: editors may delete and
                // recreate it, and the caller keeps the running config until a
                // valid replacement arrives.
                let terminal = matches!(event, WatchEvent::Error(_));
                if tx.send(event).is_err() || terminal {
                    break;
                }
            }
            Err(err) => {
                let _ = tx.send(WatchEvent::Error(err.to_string()));
                break;
            }
        }
    });
    Ok(())
}

/// A rejected reload candidate. The running config is never touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadError {
    message: String,
}

impl ReloadError {
    /// Builds a rejection from a parser/evaluator message.
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into() }
    }

    /// The parser's description of what made the candidate invalid.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ReloadError {}

/// Runs `parser` over a whole candidate document and returns its fully
/// evaluated result, or rejects the candidate.
///
/// `parser` must parse AND evaluate the document (the caller's pipeline), so
/// this helper stays decoupled from any concrete config type. It never keeps
/// partial state: either the complete candidate is returned or [`ReloadError`]
/// is, and the caller keeps the running config.
pub fn try_reload<T, E>(
    toml_str: &str,
    parser: impl FnOnce(&str) -> Result<T, E>,
) -> Result<T, ReloadError>
where
    E: fmt::Display,
{
    parser(toml_str).map_err(|err| ReloadError::new(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_table(src: &str) -> Result<toml::Table, toml::de::Error> {
        src.parse()
    }

    #[test]
    fn valid_toml_reload_returns_the_fully_evaluated_candidate() {
        let table =
            try_reload("[bar]\nheight = 44\n", parse_table).expect("valid TOML must reload");
        assert_eq!(table["bar"]["height"].as_integer(), Some(44));
    }

    #[test]
    fn invalid_toml_reload_is_rejected_with_a_descriptive_error() {
        let err = try_reload("[bar\nheight = 44\n", parse_table)
            .expect_err("invalid TOML must be rejected");
        let message = err.to_string();
        assert!(message.to_lowercase().contains("toml"), "unexpected error: {message}");
    }

    #[test]
    fn parser_errors_are_preserved_in_the_reload_error() {
        let err = try_reload("anything", |_| Err::<(), _>("bad theme value"))
            .expect_err("a parser error rejects the candidate");
        assert!(err.to_string().contains("bad theme value"), "{err}");
    }

    #[test]
    fn missing_config_file_is_an_error_not_a_panic() {
        let missing = format!("/nonexistent/oh-shell-{}.toml", std::process::id());
        let err = ConfigWatcher::new(&missing).expect_err("a missing file must be rejected");
        assert!(err.to_string().contains("does not exist"), "{err}");
    }
}
