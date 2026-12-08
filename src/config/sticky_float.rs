//! What the float toggle remembers.
//!
//! The float toggle (`window manage`, Hyper+Space by default) floats the
//! focused window. Floating it is remembered past that window's life so a
//! refresh or a restart does not undo it, but only for *that window*.
//!
//! # Why a window identity, not an app
//!
//! An earlier version (f96a245) recorded the window's whole app: one press on
//! a browser popup made every browser window float, on every launch, until a
//! press tiled one again, and nothing in the UI said such a rule existed. A
//! one-window gesture silently became a permanent app-wide rule. So the toggle
//! now records an identity: the bundle id plus the window's title with its
//! volatile parts removed ([`normalize_title`]). A window that arrives later
//! floats only when it has that identity; every other window of the app tiles.
//! Pressing the toggle on a floating window forgets its identity.
//!
//! Role and subrole are not part of the identity. The rule lookup that
//! consults this memory ([`crate::config::Config::find_window_properties`])
//! sees only a title and a bundle id, and the windows the engine takes on are
//! standard windows anyway; popups and panels never reach it.
//!
//! A window whose normalized title is empty cannot be told from its app's
//! other untitled windows, so nothing is remembered for it. It floats for the
//! life of its window entity (the toggle already did that) and comes back
//! tiled after a restart. That is the safe failure: tiled, not floating.
//!
//! The memory is bounded ([`MAX_WINDOWS`], oldest dropped), so it cannot grow
//! for ever. It lives in `floating-windows.json` beside the session file and
//! is written atomically on every change.
//!
//! # Only across a restart
//!
//! The memory exists so a restart does not undo a float. It is consulted only
//! while windows are coming back: for the first two minutes after the engine
//! starts, and for as long as a session restore is still pending. A window
//! the user opens later (an hour on, a new terminal that happens to share a
//! generic title with one floated last week) arrives tiled as usual. Tiling a
//! window forgets the identity it was floated under, even when its title has
//! changed since ([`FloatedAs`]).
//!
//! # App-wide floating comes only from explicit rules
//!
//! "All windows" for an app in Settings > Window Rules is the one place an
//! app floats as a whole; it is visible there and removable.
//!
//! # Legacy `floating-apps.json`
//!
//! Builds between f96a245 and this change wrote the app list to
//! `floating-apps.json`. Those entries are neither dropped nor hidden: they are
//! still honoured as app-wide floats, and Settings lists them in their own
//! group ("Floated with the float shortcut (whole app)") with a remove button.
//! The engine only ever reads that file and never writes it, so the helper can
//! rewrite it freely; the engine notices a changed file (at most once a second,
//! when a window is looked up) and drops removed apps without a restart. New
//! toggles never add to it.
//!
//! The memory hangs off `Config` beside its swappable inner settings, so a
//! settings reload keeps it and every clone of the resource shares it. Test
//! builds touch no file unless a test gives them a directory.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bevy::ecs::component::Component;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::ecs::title_norm::normalize_title;

/// The title a window was floated under (by the toggle, or on arrival by the
/// memory), so tiling it forgets that identity even after a title change.
#[derive(Component, Clone, Debug)]
pub struct FloatedAs(pub String);

/// How long after the engine starts the memory re-floats arriving windows.
const RESTART_WINDOW: Duration = Duration::from_mins(2);

/// Most remembered window identities; adding past it drops the oldest.
pub const MAX_WINDOWS: usize = 64;

const LEGACY_FILE: &str = "floating-apps.json";
const WINDOWS_FILE: &str = "floating-windows.json";

/// How often the legacy file is checked for edits made by the helper.
const LEGACY_RECHECK: Duration = Duration::from_secs(1);

/// One remembered window: its app and its normalized (never empty) title.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Identity {
    bundle_id: String,
    title: String,
}

#[derive(Default)]
struct Legacy {
    loaded: bool,
    checked: Option<Instant>,
    stamp: Option<(SystemTime, u64)>,
    apps: BTreeSet<String>,
}

struct Inner {
    /// Where the two files live; `None` in test builds unless a test sets it.
    dir: Option<PathBuf>,
    recheck: Duration,
    legacy: Mutex<Legacy>,
    windows: Mutex<Option<Vec<Identity>>>,
    started: Instant,
    restoring: AtomicBool,
}

#[derive(Clone)]
pub struct StickyFloat(Arc<Inner>);

impl std::fmt::Debug for StickyFloat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StickyFloat")
    }
}

impl Default for StickyFloat {
    fn default() -> Self {
        Self::new(default_dir(), LEGACY_RECHECK)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl StickyFloat {
    fn new(dir: Option<PathBuf>, recheck: Duration) -> Self {
        Self(Arc::new(Inner {
            dir,
            recheck,
            legacy: Mutex::new(Legacy::default()),
            windows: Mutex::new(None),
            started: Instant::now(),
            restoring: AtomicBool::new(false),
        }))
    }

    /// Session restore says whether it is still bringing windows back; the
    /// memory re-floats arriving windows only then (or right after start).
    pub fn set_restoring(&self, restoring: bool) {
        self.0.restoring.store(restoring, Ordering::Relaxed);
    }

    fn bringing_windows_back(&self) -> bool {
        self.0.started.elapsed() < RESTART_WINDOW || self.0.restoring.load(Ordering::Relaxed)
    }

    /// Whether the memory (not a legacy whole-app entry) floats this window
    /// as it arrives now.
    pub fn remembers(&self, bundle_id: &str, title: &str) -> bool {
        !bundle_id.is_empty()
            && self.bringing_windows_back()
            && self.window_remembered(bundle_id, title)
    }

    /// A memory persisted in `dir`, re-reading the legacy file on every look.
    #[cfg(test)]
    pub fn in_dir(dir: PathBuf) -> Self {
        Self::new(Some(dir), Duration::ZERO)
    }

    /// As [`Self::in_dir`], for an engine that started `ago`.
    #[cfg(test)]
    pub fn in_dir_started(dir: PathBuf, ago: Duration) -> Self {
        let mut memory = Self::new(Some(dir), Duration::ZERO);
        if let Some(inner) = Arc::get_mut(&mut memory.0) {
            inner.started = Instant::now().checked_sub(ago).unwrap_or(inner.started);
        }
        memory
    }

    /// Whether a window of `bundle_id` titled `title` floats on arrival: its
    /// app is a legacy whole-app entry, or it has a remembered identity.
    pub fn floats(&self, bundle_id: &str, title: &str) -> bool {
        if bundle_id.is_empty() {
            return false;
        }
        self.legacy_contains(bundle_id) || self.remembers(bundle_id, title)
    }

    /// Whether `bundle_id` is a legacy whole-app entry.
    pub fn legacy_contains(&self, bundle_id: &str) -> bool {
        let Some(path) = self.0.dir.as_ref().map(|dir| dir.join(LEGACY_FILE)) else {
            return false;
        };
        let mut legacy = lock(&self.0.legacy);
        if legacy.loaded
            && legacy
                .checked
                .is_some_and(|at| at.elapsed() < self.0.recheck)
        {
            return legacy.apps.contains(bundle_id);
        }
        legacy.checked = Some(Instant::now());
        let stamp = std::fs::metadata(&path)
            .ok()
            .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
        if !legacy.loaded || legacy.stamp != stamp {
            legacy.loaded = true;
            legacy.stamp = stamp;
            legacy.apps = read_legacy(&path);
        }
        legacy.apps.contains(bundle_id)
    }

    fn windows<R>(&self, f: impl FnOnce(&mut Vec<Identity>) -> R) -> R {
        let mut guard = lock(&self.0.windows);
        let list = guard.get_or_insert_with(|| {
            self.0
                .dir
                .as_ref()
                .map(|dir| read_windows(&dir.join(WINDOWS_FILE)))
                .unwrap_or_default()
        });
        f(list)
    }

    fn save_windows(&self, list: &[Identity]) {
        if let Some(dir) = &self.0.dir {
            save_atomically(&dir.join(WINDOWS_FILE), list);
        }
    }

    fn window_remembered(&self, bundle_id: &str, title: &str) -> bool {
        let title = normalize_title(bundle_id, title);
        !title.is_empty()
            && self.windows(|list| {
                list.iter()
                    .any(|id| id.bundle_id == bundle_id && id.title == title)
            })
    }

    /// Remembers this window so it floats again when it next arrives. Returns
    /// whether anything was recorded (`false` for a window that cannot be
    /// identified: no bundle id, or a title that is empty once normalized).
    pub fn remember_window(&self, bundle_id: &str, title: &str) -> bool {
        let title = normalize_title(bundle_id, title);
        if bundle_id.is_empty() || title.is_empty() {
            return false;
        }
        let identity = Identity {
            bundle_id: bundle_id.to_owned(),
            title,
        };
        self.windows(|list| {
            list.retain(|id| *id != identity);
            list.push(identity);
            if list.len() > MAX_WINDOWS {
                let excess = list.len() - MAX_WINDOWS;
                list.drain(..excess);
            }
            self.save_windows(list);
        });
        true
    }

    /// Forgets this window's identity (the toggle tiled it). Returns whether
    /// there was one.
    pub fn forget_window(&self, bundle_id: &str, title: &str) -> bool {
        let title = normalize_title(bundle_id, title);
        if title.is_empty() {
            return false;
        }
        self.windows(|list| {
            let before = list.len();
            list.retain(|id| !(id.bundle_id == bundle_id && id.title == title));
            let changed = list.len() != before;
            if changed {
                self.save_windows(list);
            }
            changed
        })
    }
}

#[cfg(not(test))]
fn default_dir() -> Option<PathBuf> {
    crate::ecs::state::PaneruState::default_state_file_path()
        .parent()
        .map(std::path::Path::to_path_buf)
}

#[cfg(test)]
fn default_dir() -> Option<PathBuf> {
    None
}

fn read_legacy(path: &std::path::Path) -> BTreeSet<String> {
    let Ok(data) = std::fs::read(path) else {
        return BTreeSet::new();
    };
    serde_json::from_slice::<BTreeSet<String>>(&data).unwrap_or_else(|error| {
        tracing::warn!("Ignoring invalid {LEGACY_FILE}: {error}");
        BTreeSet::new()
    })
}

fn read_windows(path: &std::path::Path) -> Vec<Identity> {
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    let mut list = serde_json::from_slice::<Vec<Identity>>(&data).unwrap_or_else(|error| {
        tracing::warn!("Ignoring invalid {WINDOWS_FILE}: {error}");
        Vec::new()
    });
    if list.len() > MAX_WINDOWS {
        let excess = list.len() - MAX_WINDOWS;
        list.drain(..excess);
    }
    list
}

fn save_atomically(target: &std::path::Path, list: &[Identity]) {
    let result = (|| -> std::io::Result<()> {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = target.with_extension("tmp");
        std::fs::write(&temp, serde_json::to_vec_pretty(list)?)?;
        std::fs::rename(temp, target)
    })();
    if let Err(error) = result {
        tracing::warn!("Saving {WINDOWS_FILE} failed: {error}");
    }
}
