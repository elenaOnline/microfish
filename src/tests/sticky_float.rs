//! The float toggle floats the app until it is pressed again: the app's next
//! windows arrive floating, and tiling one of its windows forgets the app.

use std::time::Duration;

use bevy::prelude::*;

use crate::commands::Operation;
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{SpawnWindowTrigger, Unmanaged};
use crate::events::Event;
use crate::platform::WinID;

use super::rows::{cmd, focus, send};
use super::*;

fn floating(h: &mut TestHarness, id: WinID) -> bool {
    let world = h.world();
    let entity = find_window_entity(id, world);
    let tiled = world
        .query::<&LayoutStrip>()
        .iter(world)
        .any(|strip| strip.contains(entity));
    matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Floating)) && !tiled
}

fn floated(h: &mut TestHarness) -> bool {
    h.world()
        .resource::<Config>()
        .floated_apps()
        .contains("test")
}

fn new_window(h: &mut TestHarness, id: WinID) {
    let window = h.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        id,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    h.world().trigger(SpawnWindowTrigger(vec![window]));
    h.advance(Duration::from_millis(600));
}

fn rig() -> TestHarness {
    let mut h = TestHarness::new().with_windows(2);
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    focus(&mut h, 1);
    h
}

#[test]
fn floating_a_window_floats_the_apps_next_windows() {
    let mut h = rig();
    send(&mut h, vec![cmd(Operation::Manage)]);
    assert!(floating(&mut h, 1), "the toggle floats the focused window");
    assert!(floated(&mut h), "and records its app");
    assert!(
        !floating(&mut h, 0),
        "the app's other open windows stay as they are"
    );

    new_window(&mut h, 7);
    assert!(
        floating(&mut h, 7),
        "a new window of that app arrives floating"
    );
}

#[test]
fn tiling_a_floated_window_forgets_the_app() {
    let mut h = rig();
    send(&mut h, vec![cmd(Operation::Manage)]);
    assert!(floated(&mut h));

    send(&mut h, vec![cmd(Operation::Manage)]);
    assert!(!floating(&mut h, 1), "pressed again, the window tiles");
    assert!(!floated(&mut h), "and the app is forgotten");

    new_window(&mut h, 8);
    assert!(!floating(&mut h, 8), "the app's next window tiles");
}

#[test]
fn a_recorded_app_floats_from_the_start() {
    // As after a restart: the record exists before any of the app's windows.
    let mut h = TestHarness::new().with_windows(1);
    h.world()
        .resource::<Config>()
        .floated_apps()
        .set("test", true);
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    new_window(&mut h, 9);
    assert!(floating(&mut h, 9));
}
