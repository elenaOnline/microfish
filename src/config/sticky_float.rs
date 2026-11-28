//! Apps whose windows float until the float toggle is pressed again.
//!
//! The float toggle (`window manage`, Hyper+Space by default) used to float
//! one window for the life of that window entity only: a restart, a refresh
//! or the app's next window brought back tiling. Floating a window now also
//! records its app here; every window of that app then floats as it arrives,
//! across restarts, until the toggle tiles one of them again, which removes
//! the app.
//!
//! The set hangs off `Config` beside its swappable inner settings, so a
//! settings reload (which swaps only the inner part) keeps it and every clone
//! of the resource shares it. It is the user's own record, not settings: it is
//! read lazily from `floating-apps.json` next to the session file and written
//! back atomically on every change. Test builds never touch the file.

use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError, RwLock};

#[derive(Clone, Debug, Default)]
pub struct FloatedApps(Arc<RwLock<Option<BTreeSet<String>>>>);

impl FloatedApps {
    fn with<R>(&self, f: impl FnOnce(&mut BTreeSet<String>) -> R) -> R {
        let mut guard = self.0.write().unwrap_or_else(PoisonError::into_inner);
        f(guard.get_or_insert_with(load))
    }

    /// Whether windows of `bundle_id` float on arrival.
    pub fn contains(&self, bundle_id: &str) -> bool {
        !bundle_id.is_empty() && self.with(|apps| apps.contains(bundle_id))
    }

    /// Records (`true`) or forgets (`false`) `bundle_id`, saving when that
    /// changed something. Returns whether it did.
    pub fn set(&self, bundle_id: &str, floating: bool) -> bool {
        if bundle_id.is_empty() {
            return false;
        }
        self.with(|apps| {
            let changed = if floating {
                apps.insert(bundle_id.to_owned())
            } else {
                apps.remove(bundle_id)
            };
            if changed {
                save(apps);
            }
            changed
        })
    }
}

#[cfg(not(test))]
fn path() -> std::path::PathBuf {
    crate::ecs::state::PaneruState::default_state_file_path().with_file_name("floating-apps.json")
}

#[cfg(not(test))]
fn load() -> BTreeSet<String> {
    let Ok(data) = std::fs::read(path()) else {
        return BTreeSet::new();
    };
    serde_json::from_slice::<BTreeSet<String>>(&data).unwrap_or_else(|error| {
        tracing::warn!("Ignoring invalid floating-apps.json: {error}");
        BTreeSet::new()
    })
}

#[cfg(test)]
fn load() -> BTreeSet<String> {
    BTreeSet::new()
}

#[cfg(not(test))]
fn save(apps: &BTreeSet<String>) {
    let target = path();
    let result = (|| -> std::io::Result<()> {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = target.with_extension("tmp");
        std::fs::write(&temp, serde_json::to_vec_pretty(apps)?)?;
        std::fs::rename(temp, &target)
    })();
    if let Err(error) = result {
        tracing::warn!("Saving floating apps failed: {error}");
    }
}

#[cfg(test)]
fn save(_: &BTreeSet<String>) {}
