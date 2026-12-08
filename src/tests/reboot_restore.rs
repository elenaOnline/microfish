//! Session restore across a reboot.
//!
//! A reboot changes every window id and pid, apps reopen their windows one by
//! one over tens of seconds and in no particular order, and titles drift (a
//! page counter, a loading title, an empty role saved while macOS shut down).
//! The fixture below models all of that with neutral apps and titles.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use bevy::ecs::system::RunSystemOnce;
use bevy::prelude::*;

use crate::config::{Config, MainOptions, WindowParams};
use crate::ecs::layout::{Column, LayoutStrip, StackItem};
use crate::ecs::restore::{SessionRestore, match_windows, saved_slots};
use crate::ecs::state::{
    PaneruState, RestoreHealth, SavedColumn, SavedStackItem, SavedStrip, SavedWindow,
    SavedWorkspace, SessionFiles, SessionSource,
};
use crate::ecs::{SpawnWindowTrigger, Unmanaged};
use crate::events::Event;
use crate::platform::{Pid, ProcessSerialNumber, WinID};

use super::*;

const EDITOR: (&str, Pid) = ("com.example.editor", 601);
const VIEWER: (&str, Pid) = ("com.example.viewer", 602);
const TERMINAL: (&str, Pid) = ("com.example.terminal", 603);
const CHAT: (&str, Pid) = ("com.example.chat", 604);
const VPN: (&str, Pid) = ("com.example.vpn", 605);

/// A saved window as the engine wrote it before the reboot.
fn saved(app: (&str, Pid), window_id: WinID, title: &str) -> SavedWindow {
    SavedWindow {
        window_id,
        // The old pid: a different process now.
        pid: app.1 - 100,
        psn: ProcessSerialNumber { high: 0, low: 1 },
        bundle_id: app.0.to_string(),
        title: title.to_string(),
        identifier: String::new(),
        // Saved while macOS shut down: the apps no longer answered.
        role: String::new(),
        subrole: String::new(),
    }
}

/// The pre-reboot session: one row of five columns, a tab group and a stack.
fn pre_reboot_session() -> PaneruState {
    PaneruState {
        version: 2,
        timestamp: 1_700_000_000,
        degraded: false,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: Vec::new(),
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                side_tabs: false,
                virtual_index: 0,
                columns: vec![
                    SavedColumn::Single(saved(EDITOR, 1001, "project-a — Editor")),
                    SavedColumn::Tabs(vec![
                        saved(VIEWER, 1002, "notes.pdf – Page 1 of 49"),
                        saved(VIEWER, 1003, "Final 2022.pdf – Page 3 of 9"),
                        saved(VIEWER, 1004, "Final 2024.pdf – Page 2 of 9"),
                    ]),
                    SavedColumn::Stack(vec![
                        SavedStackItem::Single(saved(TERMINAL, 1005, "build")),
                        SavedStackItem::Single(saved(TERMINAL, 1006, "server")),
                    ]),
                    SavedColumn::Single(saved(VIEWER, 1007, "notes.pdf – Page 1 of 259")),
                    SavedColumn::Single(saved(CHAT, 1008, "Chat")),
                ],
            }],
        }],
    }
}

/// A window after the reboot: new id, new pid, today's title.
struct Arrival {
    app: (&'static str, Pid),
    id: WinID,
    title: &'static str,
}

fn arrivals() -> Vec<Arrival> {
    vec![
        // Still loading: shows the app's name, not the document's.
        Arrival {
            app: EDITOR,
            id: 11,
            title: "Editor (Nightly)",
        },
        Arrival {
            app: VIEWER,
            id: 12,
            title: "notes.pdf – Page 31 of 49",
        },
        Arrival {
            app: VIEWER,
            id: 13,
            title: "Final 2022.pdf – Page 3 of 9",
        },
        Arrival {
            app: VIEWER,
            id: 14,
            title: "Final 2024.pdf – Page 7 of 9",
        },
        Arrival {
            app: TERMINAL,
            id: 15,
            title: "build",
        },
        Arrival {
            app: TERMINAL,
            id: 16,
            title: "server",
        },
        Arrival {
            app: VIEWER,
            id: 17,
            title: "notes.pdf – Page 44 of 259",
        },
        Arrival {
            app: CHAT,
            id: 18,
            title: "Chat",
        },
        // Not in the saved session at all.
        Arrival {
            app: VPN,
            id: 19,
            title: "Window",
        },
    ]
}

/// The layout the fixture must come back to, in post-reboot window ids.
fn expected_shape() -> Vec<Shape> {
    vec![
        Shape::Single(11),
        Shape::Tabs([12, 13, 14].into()),
        Shape::Stack(vec![[15].into(), [16].into()]),
        Shape::Single(17),
        Shape::Single(18),
    ]
}

#[derive(Debug, PartialEq, Eq)]
enum Shape {
    Single(WinID),
    Tabs(BTreeSet<WinID>),
    Stack(Vec<BTreeSet<WinID>>),
}

fn harness_with_apps() -> TestHarness {
    let mut harness = TestHarness::new();
    for (bundle, pid) in [EDITOR, VIEWER, TERMINAL, CHAT, VPN] {
        harness = harness.with_app(pid, bundle, bundle, |_| {});
    }
    harness
}

fn spawn(harness: &mut TestHarness, arrival: &Arrival) {
    let window = harness.mock_state.spawn_window(
        arrival.app.1,
        TEST_WORKSPACE_ID,
        arrival.id,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    let title = arrival.title.to_string();
    harness
        .mock_state
        .update_window(arrival.id, move |data| data.title = title);
    harness
        .app
        .world_mut()
        .trigger(SpawnWindowTrigger(vec![window]));
}

/// The shape of row `virtual_index`, with the windows that are not part of
/// the saved session (`extra`) left out.
fn row_shape(world: &mut World, virtual_index: u32, extra: &[WinID]) -> Vec<Shape> {
    let ids: std::collections::HashMap<Entity, WinID> = world
        .query::<(&crate::manager::Window, Entity)>()
        .iter(world)
        .map(|(window, entity)| (entity, window.id()))
        .collect();
    let id_of = |_: &World, entity: Entity| -> WinID { ids[&entity] };
    let mut strips = world.query::<&LayoutStrip>();
    let strip = strips
        .iter(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == virtual_index)
        .expect("restored row")
        .clone();
    strip
        .columns()
        .filter_map(|column| {
            let shape = match column {
                Column::Single(entity) | Column::Fullscren(entity) => {
                    Shape::Single(id_of(world, *entity))
                }
                Column::Tabs(tabs) => Shape::Tabs(tabs.iter().map(|e| id_of(world, *e)).collect()),
                Column::Stack(items) => Shape::Stack(
                    items
                        .iter()
                        .map(|item| match item {
                            StackItem::Single(e) => [id_of(world, *e)].into(),
                            StackItem::Tabs(tabs) => {
                                tabs.iter().map(|e| id_of(world, *e)).collect()
                            }
                        })
                        .collect(),
                ),
            };
            (!matches!(&shape, Shape::Single(id) if extra.contains(id))).then_some(shape)
        })
        .collect()
}

/// A fixed shuffle for `seed`, so every run tries the same orders.
fn shuffled(mut items: Vec<Arrival>, seed: u64) -> Vec<Arrival> {
    let mut state = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    for i in (1..items.len()).rev() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let j = usize::try_from(state >> 33).unwrap() % (i + 1);
        items.swap(i, j);
    }
    items
}

#[test]
fn reboot_restores_the_layout_whatever_order_windows_come_back_in() {
    for seed in 1..=8_u64 {
        let order = shuffled(arrivals(), seed);
        // Some windows are there when the engine starts; the rest come later.
        let at_start = usize::try_from(seed % 4).unwrap();

        let mut harness = harness_with_apps().with_state(pre_reboot_session());
        for arrival in &order[..at_start] {
            spawn(&mut harness, arrival);
        }
        harness.advance(Duration::from_millis(200));
        for arrival in &order[at_start..] {
            harness.advance(Duration::from_millis(700));
            spawn(&mut harness, arrival);
        }
        harness.advance(Duration::from_millis(500));

        let world = harness.world();
        assert!(
            !world.contains_resource::<SessionRestore>(),
            "seed {seed}: every saved window was placed, so the restore is over"
        );
        assert_eq!(
            row_shape(world, 0, &[19]),
            expected_shape(),
            "seed {seed}: order {:?}, {at_start} at start",
            order.iter().map(|a| a.id).collect::<Vec<_>>()
        );
        assert_eq!(
            world.resource::<RestoreHealth>(),
            &RestoreHealth::after_restore(8, 8, Duration::ZERO),
            "seed {seed}: a complete restore is healthy"
        );
    }
}

#[test]
fn a_window_whose_title_settles_late_is_still_placed() {
    // Two editor windows both still loading: by order they would pair, so the
    // counts agree and they are placed; check they land in the saved columns.
    let mut state = pre_reboot_session();
    state.workspaces[0].strips[0].columns = vec![
        SavedColumn::Single(saved(EDITOR, 1001, "a — Editor")),
        SavedColumn::Single(saved(CHAT, 1008, "Chat")),
        SavedColumn::Single(saved(EDITOR, 1009, "b — Editor")),
    ];
    let mut harness = harness_with_apps().with_state(state);
    spawn(
        &mut harness,
        &Arrival {
            app: CHAT,
            id: 18,
            title: "Chat",
        },
    );
    harness.advance(Duration::from_millis(200));
    spawn(
        &mut harness,
        &Arrival {
            app: EDITOR,
            id: 21,
            title: "Editor (Nightly)",
        },
    );
    harness.advance(Duration::from_millis(300));
    // One of two editor windows is here: the counts disagree, so it waits.
    assert!(harness.world().contains_resource::<SessionRestore>());
    // Its title settles: now it is recognised by title.
    harness
        .mock_state
        .update_window(21, |data| data.title = "b — Editor".to_string());
    harness
        .app
        .world_mut()
        .write_message(Event::WindowTitleChanged { window_id: 21 });
    harness.advance(Duration::from_millis(300));
    assert_eq!(
        row_shape(harness.world(), 0, &[]),
        vec![Shape::Single(18), Shape::Single(21)],
        "b goes after Chat, where it was saved"
    );
    spawn(
        &mut harness,
        &Arrival {
            app: EDITOR,
            id: 22,
            title: "a — Editor",
        },
    );
    harness.advance(Duration::from_millis(300));
    assert_eq!(
        row_shape(harness.world(), 0, &[]),
        vec![Shape::Single(22), Shape::Single(18), Shape::Single(21)]
    );
    assert!(!harness.world().contains_resource::<SessionRestore>());
}

#[test]
fn a_tiled_window_comes_back_tiled_over_an_app_float_rule() {
    // A rule floats every window of the chat app; the chat window was tiled
    // in the saved session, so it comes back tiled.
    let mut params = WindowParams::new(".*", Some(CHAT.0.to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut state = pre_reboot_session();
    state.workspaces[0].strips[0].columns = vec![
        SavedColumn::Single(saved(EDITOR, 1001, "a — Editor")),
        SavedColumn::Single(saved(CHAT, 1008, "Chat")),
    ];

    for late in [false, true] {
        let mut harness = harness_with_apps()
            .with_config(config.clone())
            .with_state(state.clone());
        spawn(
            &mut harness,
            &Arrival {
                app: EDITOR,
                id: 11,
                title: "a — Editor",
            },
        );
        let chat = Arrival {
            app: CHAT,
            id: 18,
            title: "Chat",
        };
        let other_chat = Arrival {
            app: CHAT,
            id: 28,
            title: "Another chat",
        };
        if !late {
            spawn(&mut harness, &chat);
        }
        harness.advance(Duration::from_millis(300));
        if late {
            spawn(&mut harness, &chat);
            harness.advance(Duration::from_millis(300));
        }
        // A second chat window, not in the session, still follows the rule.
        spawn(&mut harness, &other_chat);
        harness.advance(Duration::from_millis(300));

        let world = harness.world();
        let entity = find_window_entity(18, world);
        assert!(
            world.get::<Unmanaged>(entity).is_none(),
            "late={late}: the saved tiled window is managed"
        );
        assert_eq!(
            row_shape(world, 0, &[]),
            vec![Shape::Single(11), Shape::Single(18)],
            "late={late}"
        );
        let other = find_window_entity(28, world);
        assert!(
            matches!(world.get::<Unmanaged>(other), Some(Unmanaged::Floating)),
            "late={late}: a window the session never had follows the rule"
        );
    }
}

/// What the engine saves as it quits (the mock platform cannot run the rest
/// of the exit path).
fn quit(harness: &mut TestHarness) {
    harness
        .app
        .world_mut()
        .run_system_once(crate::ecs::state::save_on_exit)
        .unwrap();
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "microfish-restore-test-{}-{name}",
        std::process::id()
    ));
    _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn shape_of_saved(state: &PaneruState) -> Vec<(u32, usize, String, String)> {
    saved_slots(state)
        .into_iter()
        .map(|slot| {
            (
                slot.virtual_index,
                slot.column,
                format!("{:?}", slot.column_kind),
                slot.window.bundle_id,
            )
        })
        .collect()
}

#[test]
fn refresh_during_a_pending_restore_keeps_the_layout() {
    let dir = scratch_dir("refresh");
    let files = SessionFiles::in_dir(&dir);
    let session = pre_reboot_session();

    // First start after the reboot: only three windows are back yet.
    let mut harness = harness_with_apps().with_state(session.clone());
    harness.app.world_mut().insert_resource(files.clone());
    for arrival in arrivals().iter().filter(|a| [12, 15, 19].contains(&a.id)) {
        spawn(&mut harness, arrival);
    }
    harness.advance(Duration::from_millis(500));
    assert!(harness.world().contains_resource::<SessionRestore>());

    // Refresh: the engine quits (and saves) while the restore is pending.
    quit(&mut harness);

    assert!(
        !files.last_good.exists(),
        "nothing is promoted to last good while the restore is pending"
    );
    let (written, source) = files.load().expect("session saved on exit");
    assert_eq!(source, SessionSource::Saved);
    assert!(!written.degraded);
    assert_eq!(
        shape_of_saved(&written),
        shape_of_saved(&session),
        "the saved layout survives, every window in its slot"
    );
    let ids: BTreeSet<WinID> = saved_slots(&written)
        .iter()
        .map(|slot| slot.window.window_id)
        .collect();
    assert!(
        ids.contains(&12) && ids.contains(&15),
        "placed windows carry their new ids"
    );
    assert!(
        ids.contains(&1001),
        "windows not back yet keep their saved identity"
    );
    assert!(
        !ids.contains(&19),
        "a window the session never had is not added to it"
    );

    // The engine starts again (Refresh) with everything back.
    let mut harness = harness_with_apps().with_state(written);
    for arrival in arrivals() {
        spawn(&mut harness, &arrival);
    }
    harness.advance(Duration::from_millis(500));
    assert_eq!(row_shape(harness.world(), 0, &[19]), expected_shape());
    _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_poor_restore_never_replaces_the_last_good_session() {
    let dir = scratch_dir("degraded");
    let files = SessionFiles::in_dir(&dir);
    let good = pre_reboot_session();
    good.save_to_file(&files.state).unwrap();
    good.save_to_file(&files.last_good).unwrap();

    // Only the chat window comes back (1 of 8), and the restore window ends.
    let mut harness = harness_with_apps().with_state(good.clone());
    harness.app.world_mut().insert_resource(files.clone());
    spawn(
        &mut harness,
        &Arrival {
            app: CHAT,
            id: 18,
            title: "Chat",
        },
    );
    harness.advance(Duration::from_secs(125));
    assert!(!harness.world().contains_resource::<SessionRestore>());

    let saved = PaneruState::load_from_file(&files.state).unwrap();
    assert!(saved.degraded, "the save after a poor restore says so");
    assert_eq!(
        PaneruState::load_from_file(&files.last_good).unwrap(),
        good,
        "the last good session is untouched"
    );

    // Refresh or relaunch: the engine quits and saves again; still untouched.
    quit(&mut harness);
    assert_eq!(PaneruState::load_from_file(&files.last_good).unwrap(), good);

    // And the next start restores from the last good session.
    let (plan, source) = files.load().unwrap();
    assert_eq!(source, SessionSource::LastGood);
    assert_eq!(plan, good);
    _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_incomplete_restore_counts_as_the_layout_after_half_an_hour() {
    let now = Duration::from_secs(10);
    let poor = RestoreHealth::after_restore(1, 8, now);
    assert!(poor.is_degraded(now) && !poor.trusted(now));
    assert!(poor.is_degraded(now + Duration::from_mins(29)));
    assert!(!poor.is_degraded(now + Duration::from_mins(31)));
    assert!(poor.trusted(now + Duration::from_mins(31)));
    let partial = RestoreHealth::after_restore(7, 8, now);
    assert!(
        !partial.is_degraded(now),
        "a partial restore saves normally"
    );
    assert!(
        !partial.trusted(now),
        "but does not replace the last good copy yet"
    );
    assert!(partial.trusted(now + Duration::from_mins(31)));
    assert!(RestoreHealth::after_restore(8, 8, now).trusted(now));
    assert!(RestoreHealth::after_restore(0, 0, now).trusted(now));
}

#[test]
fn the_first_poor_restore_after_an_upgrade_keeps_the_layout() {
    // Upgrading from a build without a last-good copy: only state.json exists.
    let good = pre_reboot_session();
    for seeded_by_load in [true, false] {
        let dir = scratch_dir(&format!("upgrade-{seeded_by_load}"));
        let files = SessionFiles::in_dir(&dir);
        good.save_to_file(&files.state).unwrap();
        let plan = if seeded_by_load {
            files.load().unwrap().0
        } else {
            good.clone()
        };
        assert_eq!(files.last_good.exists(), seeded_by_load);

        let mut harness = harness_with_apps().with_state(plan);
        harness.app.world_mut().insert_resource(files.clone());
        spawn(
            &mut harness,
            &Arrival {
                app: CHAT,
                id: 18,
                title: "Chat",
            },
        );
        harness.advance(Duration::from_secs(125));
        quit(&mut harness);

        let (next, source) = files.load().unwrap();
        assert_eq!(
            source,
            SessionSource::LastGood,
            "seeded_by_load={seeded_by_load}"
        );
        assert_eq!(
            next, good,
            "seeded_by_load={seeded_by_load}: the saved layout survives"
        );
        _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn quitting_before_the_restore_starts_writes_the_loaded_session_back() {
    let dir = scratch_dir("early-quit");
    let files = SessionFiles::in_dir(&dir);
    let good = pre_reboot_session();
    let mut harness = harness_with_apps().with_state(good.clone());
    harness.app.world_mut().insert_resource(files.clone());
    // Quit before the first frame: no restore plan exists yet.
    quit(&mut harness);
    let written = PaneruState::load_from_file(&files.state).unwrap();
    assert_eq!(shape_of_saved(&written), shape_of_saved(&good));
    assert!(!files.last_good.exists());
    _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_partial_restore_saves_normally_but_keeps_the_full_layout_as_last_good() {
    let dir = scratch_dir("partial");
    let files = SessionFiles::in_dir(&dir);
    let good = pre_reboot_session();
    let mut harness = harness_with_apps().with_state(good.clone());
    harness.app.world_mut().insert_resource(files.clone());
    // Everything but the chat window comes back.
    for arrival in arrivals().iter().filter(|a| a.id != 18) {
        spawn(&mut harness, arrival);
    }
    harness.advance(Duration::from_secs(125));
    let saved = PaneruState::load_from_file(&files.state).unwrap();
    assert!(!saved.degraded);
    assert_eq!(
        saved_slots(&saved).len(),
        8,
        "7 restored windows and the new one"
    );
    assert_eq!(
        PaneruState::load_from_file(&files.last_good).unwrap(),
        good,
        "the last good copy still has the chat window's place"
    );
    assert_eq!(files.load().unwrap().1, SessionSource::Saved);
    _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_save_made_when_macos_powers_off_is_the_one_kept() {
    let dir = scratch_dir("poweroff");
    let files = SessionFiles::in_dir(&dir);
    let mut harness = harness_with_apps();
    harness.app.world_mut().insert_resource(files.clone());
    for arrival in arrivals().iter().take(4) {
        spawn(&mut harness, arrival);
    }
    harness.advance(Duration::from_millis(300));

    harness
        .app
        .world_mut()
        .write_message(Event::SystemWillPowerOff);
    harness.advance(Duration::from_millis(100));
    let at_power_off = PaneruState::load_from_file(&files.state).expect("saved at power off");
    assert_eq!(saved_slots(&at_power_off).len(), 4);
    assert!(files.last_good.exists(), "a power-off save is a good one");

    // Apps quit around the engine; whatever it would save now is not kept.
    for arrival in arrivals().iter().skip(4).take(2) {
        spawn(&mut harness, arrival);
    }
    harness.advance(Duration::from_millis(300));
    quit(&mut harness);
    assert_eq!(
        PaneruState::load_from_file(&files.state).unwrap(),
        at_power_off
    );
    _ = std::fs::remove_dir_all(&dir);
}

mod matching {
    use std::collections::HashMap;

    use super::*;
    use crate::ecs::restore::{CurrentWindowIdentity, MatchTier};

    fn present(
        world: &mut World,
        bundle: &str,
        window_id: WinID,
        title: &str,
    ) -> CurrentWindowIdentity {
        CurrentWindowIdentity {
            entity: world.spawn_empty().id(),
            window_id,
            pid: 900,
            bundle_id: bundle.to_string(),
            title: title.to_string(),
            role: "AXWindow".to_string(),
            subrole: "AXStandardWindow".to_string(),
            floating: false,
        }
    }

    fn one_row(windows: Vec<SavedWindow>) -> PaneruState {
        let mut state = pre_reboot_session();
        state.workspaces[0].strips[0].columns =
            windows.into_iter().map(SavedColumn::Single).collect();
        state
    }

    #[test]
    fn never_matches_across_apps() {
        let mut world = World::new();
        let state = one_row(vec![saved(EDITOR, 1, "Chat")]);
        let current = vec![present(&mut world, CHAT.0, 5, "Chat")];
        let (found, _) = match_windows(&saved_slots(&state), &current, &HashMap::new());
        assert!(found.is_empty());
    }

    #[test]
    fn tiers_in_order() {
        let mut world = World::new();
        let mut exact = saved(EDITOR, 7, "anything");
        exact.pid = 900;
        let state = one_row(vec![
            exact,
            saved(CHAT, 2, "Chat"),
            saved(VIEWER, 3, "doc.pdf – Page 1 of 3"),
            saved(TERMINAL, 4, "old title"),
        ]);
        let current = vec![
            present(&mut world, EDITOR.0, 7, "renamed"),
            present(&mut world, CHAT.0, 20, "Chat"),
            present(&mut world, VIEWER.0, 21, "doc.pdf – Page 3 of 3"),
            present(&mut world, TERMINAL.0, 22, "new title"),
        ];
        let (found, ambiguous) = match_windows(&saved_slots(&state), &current, &HashMap::new());
        let tiers: Vec<_> = found.iter().map(|f| (f.slot, f.tier)).collect();
        assert_eq!(
            tiers,
            vec![
                (0, MatchTier::Exact),
                (1, MatchTier::Title),
                (2, MatchTier::NormalizedTitle),
                (3, MatchTier::Order),
            ]
        );
        assert_eq!(ambiguous, 0);
    }

    #[test]
    fn unequal_counts_wait_instead_of_guessing() {
        let mut world = World::new();
        let state = one_row(vec![
            saved(EDITOR, 1, "Untitled"),
            saved(EDITOR, 2, "Untitled"),
        ]);
        let current = vec![present(&mut world, EDITOR.0, 5, "Untitled")];
        let (found, ambiguous) = match_windows(&saved_slots(&state), &current, &HashMap::new());
        assert!(found.is_empty());
        assert_eq!(ambiguous, 2);
    }

    #[test]
    fn a_window_that_is_another_slots_exact_match_is_not_taken_by_a_softer_tier() {
        let mut world = World::new();
        let mut first = saved(EDITOR, 5, "Doc");
        first.pid = 900;
        let state = one_row(vec![first, saved(EDITOR, 6, "Doc")]);
        // Slot 0 is already placed (with its exact window); slot 1 must not
        // take that window just because the titles agree.
        let current = vec![present(&mut world, EDITOR.0, 5, "Doc")];
        let assigned: HashMap<usize, Entity> = HashMap::from([(0, world.spawn_empty().id())]);
        let (found, _) = match_windows(&saved_slots(&state), &current, &assigned);
        assert!(found.is_empty());
    }

    #[test]
    fn a_floating_window_is_not_tiled_by_order_alone() {
        let mut world = World::new();
        let state = one_row(vec![saved(EDITOR, 1, "old title")]);
        let mut floated = present(&mut world, EDITOR.0, 5, "new title");
        floated.floating = true;
        let (found, _) = match_windows(&saved_slots(&state), &[floated.clone()], &HashMap::new());
        assert!(
            found.is_empty(),
            "floating and only matched by order: left floating"
        );
        floated.title = "old title".to_string();
        let (found, _) = match_windows(&saved_slots(&state), &[floated], &HashMap::new());
        assert_eq!(
            found.len(),
            1,
            "floating but recognised by title: back in its tile"
        );
    }

    #[test]
    fn kinds_must_agree_when_both_are_known() {
        let mut world = World::new();
        let mut dialog = saved(EDITOR, 1, "Find");
        dialog.role = "AXWindow".to_string();
        dialog.subrole = "AXDialog".to_string();
        let state = one_row(vec![dialog]);
        let current = vec![present(&mut world, EDITOR.0, 5, "Find")];
        let (found, _) = match_windows(&saved_slots(&state), &current, &HashMap::new());
        assert!(found.is_empty());
    }
}
