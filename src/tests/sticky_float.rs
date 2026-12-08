//! The float toggle floats one window, remembered by identity: a later window
//! floats only when it is that window again (same app, same normalized
//! title). App-wide floating never comes from the toggle; the legacy
//! `floating-apps.json` list still floats until it is edited.

use std::path::PathBuf;
use std::time::Duration;

use bevy::prelude::*;

use crate::commands::Operation;
use crate::config::Config;
use crate::config::sticky_float::{MAX_WINDOWS, StickyFloat};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{SpawnWindowTrigger, Unmanaged};
use crate::events::Event;
use crate::platform::WinID;

use super::rows::{cmd, focus, send};
use super::*;

/// A fresh directory for one test's memory files, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("microfish-sticky-{}-{name}", std::process::id()));
        _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        _ = std::fs::remove_dir_all(&self.0);
    }
}

fn floating(h: &mut TestHarness, id: WinID) -> bool {
    let world = h.world();
    let entity = find_window_entity(id, world);
    let tiled = world
        .query::<&LayoutStrip>()
        .iter(world)
        .any(|strip| strip.contains(entity));
    matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Floating)) && !tiled
}

fn new_window(h: &mut TestHarness, id: WinID, title: &str) {
    let window = h.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        id,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    h.mock_state
        .update_window(id, |w| w.title = title.to_owned());
    h.world().trigger(SpawnWindowTrigger(vec![window]));
    h.advance(Duration::from_millis(600));
}

/// A harness whose float memory lives in `dir`, with windows 0 and 1 titled
/// "Alpha" and "Beta"; window 1 is focused.
fn rig(dir: &Dir) -> TestHarness {
    let mut h = TestHarness::new();
    h.world()
        .resource_mut::<Config>()
        .set_sticky_float(StickyFloat::in_dir(dir.0.clone()));
    new_window(&mut h, 0, "Alpha");
    new_window(&mut h, 1, "Beta");
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    focus(&mut h, 1);
    h
}

fn toggle(h: &mut TestHarness) {
    send(h, vec![cmd(Operation::Manage)]);
}

#[test]
fn floating_one_window_floats_only_that_window() {
    let dir = Dir::new("one");
    let mut h = rig(&dir);
    toggle(&mut h);
    assert!(floating(&mut h, 1), "the toggle floats the focused window");
    assert!(!floating(&mut h, 0), "the app's other window stays tiled");

    new_window(&mut h, 7, "Gamma");
    assert!(
        !floating(&mut h, 7),
        "a second window of the same app arrives tiled"
    );
}

#[test]
fn the_toggle_never_writes_an_app_wide_rule() {
    let dir = Dir::new("noapp");
    let mut h = rig(&dir);
    toggle(&mut h);
    assert!(floating(&mut h, 1));
    assert!(
        !dir.0.join("floating-apps.json").exists(),
        "the legacy whole-app file is never written"
    );
    assert!(dir.0.join("floating-windows.json").exists());
}

#[test]
fn a_matching_window_floats_after_a_restart_and_another_tiles() {
    let dir = Dir::new("restart");
    {
        let mut h = rig(&dir);
        toggle(&mut h);
        assert!(floating(&mut h, 1));
    }

    // A new session: new window ids, new entities, the same files.
    let mut h = TestHarness::new();
    h.world()
        .resource_mut::<Config>()
        .set_sticky_float(StickyFloat::in_dir(dir.0.clone()));
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    new_window(&mut h, 20, "Alpha");
    new_window(&mut h, 21, "Beta");
    new_window(&mut h, 22, "Gamma");
    assert!(
        floating(&mut h, 21),
        "the window that was floated returns floating"
    );
    assert!(
        !floating(&mut h, 20),
        "the app's other window returns tiled"
    );
    assert!(!floating(&mut h, 22), "and so does a new one");
}

#[test]
fn a_title_that_differs_only_in_a_volatile_part_still_matches() {
    let dir = Dir::new("volatile");
    {
        let mut h = TestHarness::new();
        h.world()
            .resource_mut::<Config>()
            .set_sticky_float(StickyFloat::in_dir(dir.0.clone()));
        new_window(&mut h, 0, "Report.pdf - Page 3 of 9");
        send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
        focus(&mut h, 0);
        toggle(&mut h);
        assert!(floating(&mut h, 0));
    }
    let mut h = TestHarness::new();
    h.world()
        .resource_mut::<Config>()
        .set_sticky_float(StickyFloat::in_dir(dir.0.clone()));
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    new_window(&mut h, 5, "\u{2022} Report.pdf - Page 8 of 9");
    new_window(&mut h, 6, "Other.pdf - Page 8 of 9");
    assert!(floating(&mut h, 5), "page and dirty markers do not matter");
    assert!(!floating(&mut h, 6));
}

#[test]
fn tiling_with_the_toggle_forgets_the_identity() {
    let dir = Dir::new("forget");
    let mut h = rig(&dir);
    toggle(&mut h);
    assert!(floating(&mut h, 1));
    toggle(&mut h);
    assert!(!floating(&mut h, 1), "pressed again, the window tiles");

    new_window(&mut h, 8, "Beta");
    assert!(!floating(&mut h, 8), "a window with that title now tiles");
    let saved = std::fs::read_to_string(dir.0.join("floating-windows.json")).unwrap();
    assert!(!saved.contains("Beta"), "and the saved memory forgot it");
}

#[test]
fn an_untitled_window_is_floated_for_its_lifetime_only() {
    let dir = Dir::new("untitled");
    let mut h = TestHarness::new();
    h.world()
        .resource_mut::<Config>()
        .set_sticky_float(StickyFloat::in_dir(dir.0.clone()));
    new_window(&mut h, 0, "");
    new_window(&mut h, 1, "(3)");
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    focus(&mut h, 0);
    toggle(&mut h);
    assert!(floating(&mut h, 0), "it floats now");
    assert!(
        !dir.0.join("floating-windows.json").exists(),
        "but nothing identifies it, so nothing is remembered"
    );
    new_window(&mut h, 2, "");
    assert!(!floating(&mut h, 2), "the next untitled window tiles");
    assert!(!floating(&mut h, 1));
}

#[test]
fn legacy_app_entries_float_until_removed() {
    let dir = Dir::new("legacy");
    std::fs::write(dir.0.join("floating-apps.json"), r#"["test"]"#).unwrap();
    let mut h = TestHarness::new();
    h.world()
        .resource_mut::<Config>()
        .set_sticky_float(StickyFloat::in_dir(dir.0.clone()));
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    new_window(&mut h, 3, "Anything");
    assert!(floating(&mut h, 3), "a legacy entry still floats its app");

    // The helper removes the entry by rewriting the file.
    std::fs::write(dir.0.join("floating-apps.json"), "[]").unwrap();
    new_window(&mut h, 4, "Anything else");
    assert!(!floating(&mut h, 4), "removed, the app tiles again");
}

#[test]
fn a_legacy_entry_survives_tiling_one_window() {
    // The toggle no longer edits the legacy file: only Settings removes entries.
    let dir = Dir::new("legacy-keep");
    std::fs::write(dir.0.join("floating-apps.json"), r#"["test"]"#).unwrap();
    let mut h = TestHarness::new();
    h.world()
        .resource_mut::<Config>()
        .set_sticky_float(StickyFloat::in_dir(dir.0.clone()));
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    new_window(&mut h, 3, "One");
    focus(&mut h, 3);
    toggle(&mut h);
    assert!(!floating(&mut h, 3), "the toggle tiles this window");
    let kept = std::fs::read_to_string(dir.0.join("floating-apps.json")).unwrap();
    assert_eq!(kept, r#"["test"]"#, "and leaves the visible entry alone");
}

#[test]
fn the_memory_is_bounded() {
    let dir = Dir::new("cap");
    let memory = StickyFloat::in_dir(dir.0.clone());
    for n in 0..MAX_WINDOWS + 10 {
        assert!(memory.remember_window("com.example", &format!("Window {n}")));
    }
    assert!(
        !memory.floats("com.example", "Window 0"),
        "the oldest was dropped"
    );
    assert!(memory.floats("com.example", &format!("Window {}", MAX_WINDOWS + 9)));
    let reloaded = StickyFloat::in_dir(dir.0.clone());
    assert!(reloaded.floats("com.example", &format!("Window {}", MAX_WINDOWS + 9)));
    assert!(!reloaded.floats("com.other", &format!("Window {}", MAX_WINDOWS + 9)));
}

#[test]
fn the_memory_refloats_only_while_windows_are_coming_back() {
    let dir = Dir::new("restart-window");
    let fresh = StickyFloat::in_dir(dir.0.clone());
    assert!(fresh.remember_window("com.example.app", "Inspector"));
    assert!(
        fresh.floats("com.example.app", "Inspector"),
        "right after start"
    );

    // An hour later, a new window with that title is not floated...
    let later = StickyFloat::in_dir_started(dir.0.clone(), Duration::from_mins(60));
    assert!(!later.floats("com.example.app", "Inspector"));
    // ...unless a session restore is still bringing windows back.
    later.set_restoring(true);
    assert!(later.floats("com.example.app", "Inspector"));
    later.set_restoring(false);
    assert!(!later.floats("com.example.app", "Inspector"));
}
