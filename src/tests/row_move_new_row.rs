//! Hyper+Shift+Up/Down (`RowMove`, `RowColumnMove`) past the first or last row
//! makes a new row there and moves the window into it, as row navigation does,
//! instead of needing the row to exist first.

use crate::commands::{Direction, Operation};
use crate::events::Event;
use crate::platform::WinID;

use super::rows::{active_row, cmd, focus, production_config, rows, send};
use super::*;

/// One row holding windows 0, 1 and 2, focused on 1.
fn one_row() -> TestHarness {
    let mut h = TestHarness::new()
        .with_config(production_config())
        .with_windows(3);
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    focus(&mut h, 1);
    h
}

fn layout(h: &mut TestHarness) -> Vec<(u32, Vec<WinID>)> {
    rows(h)
        .into_iter()
        .map(|row| {
            let mut windows = row.windows;
            windows.sort_unstable();
            (row.index, windows)
        })
        .collect()
}

#[test]
fn moving_down_from_the_last_row_makes_a_row_below() {
    let mut h = one_row();
    send(&mut h, vec![cmd(Operation::RowMove(Direction::South))]);
    assert_eq!(layout(&mut h), vec![(0, vec![0, 2]), (1, vec![1])]);
    assert_eq!(active_row(&mut h), 1, "the view follows the window");
}

#[test]
fn moving_up_from_the_first_row_makes_a_row_above() {
    let mut h = one_row();
    send(&mut h, vec![cmd(Operation::RowMove(Direction::North))]);
    assert_eq!(layout(&mut h), vec![(0, vec![1]), (1, vec![0, 2])]);
    assert_eq!(active_row(&mut h), 0, "the view follows the window");

    // An existing row above is used, not a new one.
    focus(&mut h, 0);
    assert_eq!(active_row(&mut h), 1);
    send(&mut h, vec![cmd(Operation::RowMove(Direction::North))]);
    assert_eq!(layout(&mut h), vec![(0, vec![0, 1]), (1, vec![2])]);
}

#[test]
fn a_rows_only_window_makes_no_new_row() {
    let mut h = TestHarness::new()
        .with_config(production_config())
        .with_windows(1);
    send(&mut h, vec![Event::MenuOpened { window_id: 0 }]);
    for (name, direction) in [("south", Direction::South), ("north", Direction::North)] {
        send(&mut h, vec![cmd(Operation::RowMove(direction))]);
        assert_eq!(layout(&mut h), vec![(0, vec![0])], "{name}");
    }
}

#[test]
fn a_moved_column_keeps_its_stack_in_the_new_row() {
    let mut h = one_row();
    // Stack 1 onto 0: columns are {0, 1} and {2}.
    send(&mut h, vec![cmd(Operation::Stack(true))]);
    send(
        &mut h,
        vec![cmd(Operation::RowColumnMove(Direction::North))],
    );
    assert_eq!(layout(&mut h), vec![(0, vec![0, 1]), (1, vec![2])]);
    let world = h.world();
    let top = world
        .query::<&crate::ecs::layout::LayoutStrip>()
        .iter(world)
        .find(|strip| strip.virtual_index == 0)
        .expect("the new top row")
        .clone();
    assert_eq!(top.len(), 1, "one column, still stacked");
}
