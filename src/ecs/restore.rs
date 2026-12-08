//! Session restore: puts windows back into the strips, columns, tab groups,
//! stacks and rows they had when the session was saved.
//!
//! Window ids and pids survive an engine restart but not an app relaunch or a
//! reboot, and titles drift (a page counter, an unsaved marker, a loading
//! title). Windows are therefore matched in tiers, always within one app
//! (bundle id), never across apps:
//!
//! 1. exact: same window id, pid and bundle;
//! 2. title: same bundle and the same title;
//! 3. normalized title: same bundle and the same title once volatile parts are
//!    taken out ([`crate::ecs::title_norm`]);
//! 4. order: what is left of one app, paired in order, but only when the
//!    number of saved and present windows of that app agree.
//!
//! A tier pairs a group of equal keys only when both sides have the same count;
//! otherwise the group waits (more windows may still arrive). After login,
//! apps reopen their windows over tens of seconds, so the saved session stays a
//! pending plan ([`SessionRestore`]) until every saved window is placed or the
//! restore window (`restore.startup_grace_ms`, two minutes by default) ends.
//! The first pass rebuilds the saved rows from what is there; each later
//! window goes into its saved slot as it appears, next to its saved
//! neighbours, so the windows already placed (and anything the user moved)
//! are not shuffled again.
//!
//! While the plan is pending, saving the session writes the plan back (with
//! the placed windows' new ids), never the half-restored live layout; see
//! [`crate::ecs::state`] for the last-good copy that a poor restore never
//! replaces.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::Has;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Local, Query, Res, ResMut};
use bevy::time::{Time, Timer, TimerMode, Virtual};
use objc2_core_graphics::CGDirectDisplayID;
use tracing::{Level, debug, info, instrument, warn};

use crate::config::MissingWindowBehavior;
use crate::ecs::layout::{LayoutStrip, PARKED_STRIP_SLIVER};
use crate::ecs::params::{WindowCtx, Windows};
use crate::ecs::state::{
    PaneruState, RestoreHealth, SaveSoon, SavedColumn, SavedStackItem, SavedWindow, SessionSource,
};
use crate::ecs::title_norm::normalize_title;
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, RestoreWindowState, SpawnCommandsExt, Unmanaged,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window};
use crate::platform::{Pid, WinID, WorkspaceId};

/// Marks a window that session restore placed, so the arrival path does not
/// apply app float rules or insertion rules to it afterwards.
#[derive(Component, Debug)]
pub(crate) struct RestoredBySession;

/// How a saved window was recognised.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MatchTier {
    Exact,
    Title,
    NormalizedTitle,
    Order,
}

impl MatchTier {
    const ALL: [Self; 4] = [Self::Exact, Self::Title, Self::NormalizedTitle, Self::Order];

    fn index(self) -> usize {
        match self {
            Self::Exact => 0,
            Self::Title => 1,
            Self::NormalizedTitle => 2,
            Self::Order => 3,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Title => "title",
            Self::NormalizedTitle => "normalized title",
            Self::Order => "order",
        }
    }
}

/// The kind of saved column a window sat in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotColumn {
    Single,
    Fullscreen,
    Tabs,
    Stack,
    TabbedStack,
}

/// One saved window and where it sat.
#[derive(Clone, Debug)]
pub(crate) struct SavedSlot {
    pub window: SavedWindow,
    pub workspace_id: WorkspaceId,
    pub display_id: Option<CGDirectDisplayID>,
    pub virtual_index: u32,
    pub column: usize,
    pub item: usize,
    pub column_kind: SlotColumn,
    /// The window was one of a tab group (a `Tabs` column, or a tab group
    /// inside a stack item).
    pub in_tabs: bool,
}

/// Every saved window in layout order (workspace, row, column, stack item,
/// tab). [`for_each_saved_window_mut`] and [`plan_from_assignment`] walk the
/// same order, so a slot's index names the same window in all three.
pub(crate) fn saved_slots(state: &PaneruState) -> Vec<SavedSlot> {
    let mut slots = Vec::new();
    for workspace in &state.workspaces {
        for strip in &workspace.strips {
            for (column_index, column) in strip.columns.iter().enumerate() {
                let mut push = |window: &SavedWindow, item, kind, in_tabs| {
                    slots.push(SavedSlot {
                        window: window.clone(),
                        workspace_id: workspace.workspace_id,
                        display_id: workspace.display_id,
                        virtual_index: strip.virtual_index,
                        column: column_index,
                        item,
                        column_kind: kind,
                        in_tabs,
                    });
                };
                match column {
                    SavedColumn::Single(window) => push(window, 0, SlotColumn::Single, false),
                    SavedColumn::Fullscreen(window) => {
                        push(window, 0, SlotColumn::Fullscreen, false);
                    }
                    SavedColumn::Tabs(tabs) => {
                        for window in tabs {
                            push(window, 0, SlotColumn::Tabs, true);
                        }
                    }
                    SavedColumn::Stack(items) | SavedColumn::TabbedStack(items) => {
                        let kind = if matches!(column, SavedColumn::TabbedStack(_)) {
                            SlotColumn::TabbedStack
                        } else {
                            SlotColumn::Stack
                        };
                        for (item_index, item) in items.iter().enumerate() {
                            match item {
                                SavedStackItem::Single(window) => {
                                    push(window, item_index, kind, false);
                                }
                                SavedStackItem::Tabs(tabs) => {
                                    for window in tabs {
                                        push(window, item_index, kind, true);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    slots
}

/// Calls `f` with each saved window and its slot index, in [`saved_slots`]
/// order.
pub(crate) fn for_each_saved_window_mut(
    state: &mut PaneruState,
    mut f: impl FnMut(usize, &mut SavedWindow),
) {
    let mut index = 0;
    let mut visit = |window: &mut SavedWindow| {
        f(index, window);
        index += 1;
    };
    for workspace in &mut state.workspaces {
        for strip in &mut workspace.strips {
            for column in &mut strip.columns {
                match column {
                    SavedColumn::Single(window) | SavedColumn::Fullscreen(window) => visit(window),
                    SavedColumn::Tabs(tabs) => tabs.iter_mut().for_each(&mut visit),
                    SavedColumn::Stack(items) | SavedColumn::TabbedStack(items) => {
                        for item in items {
                            match item {
                                SavedStackItem::Single(window) => visit(window),
                                SavedStackItem::Tabs(tabs) => tabs.iter_mut().for_each(&mut visit),
                            }
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WindowHardMatchKey {
    window_id: WinID,
    pid: Pid,
    bundle_id: String,
}

impl WindowHardMatchKey {
    fn new(window_id: WinID, pid: Pid, bundle_id: String) -> Self {
        Self {
            window_id,
            pid,
            bundle_id,
        }
    }
}

impl SavedWindow {
    fn hard_key(&self) -> WindowHardMatchKey {
        WindowHardMatchKey::new(self.window_id, self.pid, self.bundle_id.clone())
    }

    /// Role and subrole, when both sides know them, must agree. Saves made
    /// while macOS shuts down read them back empty (the apps are already going
    /// away), so an empty value matches anything; the identifier is not
    /// compared at all, because apps regenerate it per launch.
    fn kind_compatible(&self, current: &CurrentWindowIdentity) -> bool {
        let agree = |saved: &str, now: &str| saved.is_empty() || now.is_empty() || saved == now;
        agree(&self.role, &current.role) && agree(&self.subrole, &current.subrole)
    }
}

/// A present window as restore sees it.
#[derive(Clone, Debug)]
pub(crate) struct CurrentWindowIdentity {
    pub entity: Entity,
    pub window_id: WinID,
    pub pid: Pid,
    pub bundle_id: String,
    pub title: String,
    pub role: String,
    pub subrole: String,
    /// Floating now (a float rule, or the user floated it). Such a window is
    /// put back in a tile only when recognised by id or title, never by
    /// order alone.
    pub floating: bool,
}

impl CurrentWindowIdentity {
    fn hard_key(&self) -> WindowHardMatchKey {
        WindowHardMatchKey::new(self.window_id, self.pid, self.bundle_id.clone())
    }

    #[cfg(test)]
    pub(crate) fn fallback_only(entity: Entity, bundle_id: &str, title: &str) -> Self {
        Self {
            entity,
            window_id: -1,
            pid: -1,
            bundle_id: bundle_id.to_string(),
            title: title.to_string(),
            role: "AXWindow".to_string(),
            subrole: "AXStandardWindow".to_string(),
            floating: false,
        }
    }
}

/// Turns a bundle id and a title into a matching key.
type KeyOf = fn(&str, &str) -> String;

/// One new pairing of a saved slot with a present window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotMatch {
    pub slot: usize,
    pub entity: Entity,
    pub tier: MatchTier,
}

/// Pairs saved slots not in `assigned` with present windows not already
/// assigned, tier by tier. Deterministic: slots in layout order, present
/// windows in window-id order.
#[allow(clippy::too_many_lines)]
pub(crate) fn match_windows(
    slots: &[SavedSlot],
    current: &[CurrentWindowIdentity],
    assigned: &HashMap<usize, Entity>,
) -> (Vec<SlotMatch>, usize) {
    let taken: HashSet<Entity> = assigned.values().copied().collect();
    let mut free_slots: Vec<usize> = (0..slots.len())
        .filter(|slot| !assigned.contains_key(slot))
        .collect();
    let mut free_current: Vec<&CurrentWindowIdentity> = current
        .iter()
        .filter(|window| !taken.contains(&window.entity))
        .collect();
    free_current.sort_by_key(|window| (window.window_id, window.entity));

    let mut matches = Vec::new();
    let mut take = |slot: usize,
                    entity: Entity,
                    tier: MatchTier,
                    free_slots: &mut Vec<usize>,
                    free_current: &mut Vec<&CurrentWindowIdentity>| {
        free_slots.retain(|s| *s != slot);
        free_current.retain(|window| window.entity != entity);
        matches.push(SlotMatch { slot, entity, tier });
    };

    // Tier 1: exact id, pid and bundle.
    for slot in free_slots.clone() {
        let saved = &slots[slot].window;
        if let Some(window) = free_current
            .iter()
            .find(|window| saved.hard_match(window.window_id, window.pid, &window.bundle_id))
        {
            let entity = window.entity;
            take(
                slot,
                entity,
                MatchTier::Exact,
                &mut free_slots,
                &mut free_current,
            );
        }
    }

    // A present window that is the exact match of some saved window belongs to
    // that slot alone (even one placed already); no softer tier may claim it.
    let saved_hard_keys: HashSet<WindowHardMatchKey> =
        slots.iter().map(|slot| slot.window.hard_key()).collect();
    free_current.retain(|window| !saved_hard_keys.contains(&window.hard_key()));

    // Slots that had candidates but could not be told apart.
    let mut ambiguous: HashSet<usize> = HashSet::new();
    let keyed: [(MatchTier, KeyOf); 2] = [
        (MatchTier::Title, |_, title| title.trim().to_owned()),
        (MatchTier::NormalizedTitle, normalize_title),
    ];
    for (tier, key_of) in keyed {
        let mut saved_groups: HashMap<(String, String), Vec<usize>> = HashMap::new();
        for &slot in &free_slots {
            let saved = &slots[slot].window;
            let key = key_of(&saved.bundle_id, &saved.title);
            if !saved.bundle_id.is_empty() && !key.is_empty() {
                saved_groups
                    .entry((saved.bundle_id.clone(), key))
                    .or_default()
                    .push(slot);
            }
        }
        let mut current_groups: HashMap<(String, String), Vec<usize>> = HashMap::new();
        for (index, window) in free_current.iter().enumerate() {
            let key = key_of(&window.bundle_id, &window.title);
            if !window.bundle_id.is_empty() && !key.is_empty() {
                current_groups
                    .entry((window.bundle_id.clone(), key))
                    .or_default()
                    .push(index);
            }
        }
        let mut pairs = Vec::new();
        let mut keys: Vec<_> = saved_groups.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let saved = &saved_groups[&key];
            let Some(present) = current_groups.get(&key) else {
                continue;
            };
            if saved.len() != present.len() {
                ambiguous.extend(saved.iter().copied());
                continue;
            }
            for (&slot, &index) in saved.iter().zip(present) {
                if slots[slot].window.kind_compatible(free_current[index]) {
                    pairs.push((slot, free_current[index].entity));
                }
            }
        }
        for (slot, entity) in pairs {
            take(slot, entity, tier, &mut free_slots, &mut free_current);
        }
    }

    // Tier 4: what is left of each app, in order, when the counts agree.
    let mut by_bundle: HashMap<&str, Vec<usize>> = HashMap::new();
    for &slot in &free_slots {
        let bundle = slots[slot].window.bundle_id.as_str();
        if !bundle.is_empty() {
            by_bundle.entry(bundle).or_default().push(slot);
        }
    }
    let mut bundles: Vec<&str> = by_bundle.keys().copied().collect();
    bundles.sort_unstable();
    let mut pairs = Vec::new();
    for bundle in bundles {
        let saved = &by_bundle[bundle];
        let present: Vec<&CurrentWindowIdentity> = free_current
            .iter()
            .copied()
            .filter(|window| window.bundle_id == bundle && !window.floating)
            .collect();
        if present.is_empty() {
            continue;
        }
        if saved.len() != present.len() {
            ambiguous.extend(saved.iter().copied());
            continue;
        }
        for (&slot, window) in saved.iter().zip(present) {
            if slots[slot].window.kind_compatible(window) {
                pairs.push((slot, window.entity));
            }
        }
    }
    for (slot, entity) in pairs {
        take(
            slot,
            entity,
            MatchTier::Order,
            &mut free_slots,
            &mut free_current,
        );
    }

    matches.sort_by_key(|found| found.slot);
    let ambiguous = ambiguous
        .iter()
        .filter(|slot| free_slots.contains(slot))
        .count();
    (matches, ambiguous)
}

/// Where the restore plan came from, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Resource)]
pub(crate) struct RestoreSource(pub SessionSource);

/// The saved session while it is still being restored.
#[derive(Debug, Resource)]
pub(crate) struct SessionRestore {
    state: PaneruState,
    slots: Vec<SavedSlot>,
    assigned: HashMap<usize, Entity>,
    tiers: [usize; 4],
    timer: Timer,
    saved_hard_keys: HashSet<WindowHardMatchKey>,
}

impl SessionRestore {
    fn new(state: PaneruState, window: Duration) -> Self {
        let slots = saved_slots(&state);
        let saved_hard_keys = slots.iter().map(|slot| slot.window.hard_key()).collect();
        Self {
            state,
            slots,
            assigned: HashMap::new(),
            tiers: [0; 4],
            timer: Timer::new(window, TimerMode::Once),
            saved_hard_keys,
        }
    }

    fn record(&mut self, found: &SlotMatch) {
        self.assigned.insert(found.slot, found.entity);
        self.tiers[found.tier.index()] += 1;
    }

    fn complete(&self) -> bool {
        self.assigned.len() == self.slots.len()
    }

    fn tier_summary(&self) -> String {
        MatchTier::ALL
            .iter()
            .map(|tier| format!("{} {}", self.tiers[tier.index()], tier.label()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The plan as it should be saved while it is pending: the saved layout,
    /// with each placed window's current identity (new id, pid, title) so the
    /// next start finds it by the exact tier. Windows not placed yet keep
    /// their saved identity and are looked for again.
    pub(crate) fn pending_state(
        &self,
        windows: &Windows,
        apps: &Query<&Application>,
    ) -> PaneruState {
        let mut state = self.state.clone();
        for_each_saved_window_mut(&mut state, |slot, saved| {
            if let Some(entity) = self.assigned.get(&slot)
                && let Some(fresh) = SavedWindow::from_entity(*entity, windows, apps)
            {
                *saved = fresh.merged_over(saved);
            }
        });
        state
    }

    pub(crate) fn saved_window_count(&self) -> usize {
        self.slots.len()
    }

    pub(crate) fn placed_count(&self) -> usize {
        self.assigned.len()
    }
}

/// Ends a restore: logs the outcome, records whether it was good enough to
/// become the last-good session, and asks for a save.
fn finish_restore(
    session: &SessionRestore,
    timed_out: bool,
    now: Duration,
    commands: &mut Commands,
) {
    let total = session.saved_window_count();
    let placed = session.placed_count();
    let health = RestoreHealth::after_restore(placed, total, now);
    let verdict = if health.is_degraded(now) {
        "fewer than half were found: the saved layout is kept as the last good session, and the next start restores it"
    } else if !health.trusted(now) {
        "the saved layout is kept as the last good session until this one has been in use for half an hour"
    } else {
        "the layout becomes the last good session"
    };
    if !health.trusted(now) && !session.state.degraded {
        // Make sure the copy holds the whole layout that was being restored
        // (it may be older, or missing on the first start after an upgrade).
        let plan = session.state.clone();
        commands.queue(move |world: &mut bevy::ecs::world::World| {
            if let Some(files) = world.get_resource::<crate::ecs::state::SessionFiles>()
                && let Err(error) = plan.save_to_file(&files.last_good)
            {
                warn!("Failed to keep the saved layout as the last good session: {error}");
            }
        });
    }
    if timed_out {
        info!(
            "Session restore finished: restore window ended with {placed} of {total} saved windows placed ({}); {verdict}",
            session.tier_summary()
        );
    } else {
        info!(
            "Session restore finished: all {total} saved windows placed ({})",
            session.tier_summary()
        );
    }
    commands.insert_resource(health);
    commands.insert_resource(SaveSoon);
    commands.queue(|world: &mut bevy::ecs::world::World| {
        if let Some(config) = world.get_resource::<crate::config::Config>() {
            config.sticky_float().set_restoring(false);
        }
    });
    commands.remove_resource::<SessionRestore>();
    commands.remove_resource::<PaneruState>();
}

/// Ends the restore when its window runs out, and looks again whenever a
/// window's title changes while it is pending (an app replacing its loading
/// title with the document's).
pub(super) fn tick_restore_grace(
    time: Res<Time<Virtual>>,
    mut session: Option<ResMut<SessionRestore>>,
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut commands: Commands,
) {
    let Some(session) = session.as_mut() else {
        messages.clear();
        return;
    };

    let mut retitled = false;
    for event in messages.read() {
        if let Event::WindowTitleChanged { window_id } = event
            && let Some((window, _)) = windows.find(*window_id)
        {
            // Read the new title now, whatever order the title systems run in.
            window.invalidate_title();
            retitled = true;
        }
    }

    session.timer.tick(time.delta());
    if session.timer.is_finished() {
        finish_restore(session, true, time.elapsed(), &mut commands);
    } else if retitled {
        commands.trigger(RestoreWindowState);
    }
}

pub(crate) fn matches_startup_restore_state(
    window: &Window,
    app: &Application,
    session: Option<&SessionRestore>,
    restoration: Option<&PaneruState>,
    restored: bool,
    config: &crate::config::Config,
) -> bool {
    if !config.restore_enabled() {
        return false;
    }
    if restored {
        return true;
    }

    let Ok(pid) = window.pid() else {
        return false;
    };
    let bundle_id = app.bundle_id().unwrap_or_default().clone();
    let key = WindowHardMatchKey::new(window.id(), pid, bundle_id.clone());

    if let Some(session) = session {
        return session.saved_hard_keys.contains(&key);
    }

    let Some(state) = restoration else {
        return false;
    };
    saved_slots(state)
        .iter()
        .any(|slot| slot.window.hard_match(window.id(), pid, &bundle_id))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlannedColumn {
    Single(Entity),
    Stack(Vec<PlannedStackItem>),
    TabbedStack(Vec<PlannedStackItem>),
    Tabs(Vec<Entity>),
    Fullscreen(Entity),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlannedStackItem {
    Single(Entity),
    Tabs(Vec<Entity>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlannedStrip {
    pub side_tabs: bool,
    pub workspace_id: WorkspaceId,
    pub display_id: Option<CGDirectDisplayID>,
    pub virtual_index: u32,
    pub columns: Vec<PlannedColumn>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RestorePlan {
    pub strips: Vec<PlannedStrip>,
    pub active_virtual_by_workspace: HashMap<WorkspaceId, u32>,
    pub consumed_entities: HashSet<Entity>,
    pub ignored_missing_windows: usize,
    pub skipped_ambiguous_matches: usize,
}

/// The saved rows rebuilt from the windows `assigned` names. Rows whose
/// windows are all missing drop out; rows saved empty stay (empty rows are
/// intentional capacity).
pub(crate) fn plan_from_assignment(
    state: &PaneruState,
    assigned: &HashMap<usize, Entity>,
) -> RestorePlan {
    let mut plan = RestorePlan::default();
    let mut index = 0;
    let mut next = |plan: &mut RestorePlan| {
        let found = assigned.get(&index).copied();
        index += 1;
        if let Some(entity) = found {
            plan.consumed_entities.insert(entity);
        } else {
            plan.ignored_missing_windows += 1;
        }
        found
    };

    for workspace in &state.workspaces {
        let mut surviving = Vec::new();
        for strip in &workspace.strips {
            let mut columns = Vec::new();
            for column in &strip.columns {
                let planned = match column {
                    SavedColumn::Single(_) => next(&mut plan).map(PlannedColumn::Single),
                    SavedColumn::Fullscreen(_) => next(&mut plan).map(PlannedColumn::Fullscreen),
                    SavedColumn::Tabs(tabs) => {
                        compact_entities(tabs.iter().filter_map(|_| next(&mut plan)).collect())
                    }
                    SavedColumn::Stack(items) | SavedColumn::TabbedStack(items) => {
                        let planned_items = items
                            .iter()
                            .filter_map(|item| match item {
                                SavedStackItem::Single(_) => {
                                    next(&mut plan).map(PlannedStackItem::Single)
                                }
                                SavedStackItem::Tabs(tabs) => compact_stack_tabs(
                                    tabs.iter().filter_map(|_| next(&mut plan)).collect(),
                                ),
                            })
                            .collect();
                        compact_stack_items(planned_items).map(|planned| match planned {
                            PlannedColumn::Stack(items)
                                if matches!(column, SavedColumn::TabbedStack(_)) =>
                            {
                                PlannedColumn::TabbedStack(items)
                            }
                            other => other,
                        })
                    }
                };
                columns.extend(planned);
            }
            if !columns.is_empty() || strip.columns.is_empty() {
                surviving.push(PlannedStrip {
                    side_tabs: strip.side_tabs,
                    workspace_id: workspace.workspace_id,
                    display_id: workspace.display_id,
                    virtual_index: strip.virtual_index,
                    columns,
                });
            }
        }
        record_active_virtual(
            workspace.workspace_id,
            workspace.active_virtual_index,
            &surviving,
            &mut plan,
        );
        plan.strips.extend(surviving);
    }
    plan
}

fn record_active_virtual(
    workspace_id: WorkspaceId,
    saved_active: Option<u32>,
    surviving_strips: &[PlannedStrip],
    plan: &mut RestorePlan,
) {
    let indexes = surviving_strips.iter().map(|strip| strip.virtual_index);
    let chosen = match saved_active {
        None => indexes.min(),
        Some(saved_active) => indexes
            .min_by_key(|virtual_index| (virtual_index.abs_diff(saved_active), *virtual_index)),
    };
    if let Some(chosen) = chosen {
        plan.active_virtual_by_workspace
            .insert(workspace_id, chosen);
    }
}

/// Plans a restore of `state` against `current` in one go (no pending
/// windows): the first-pass planner, kept as one call for tests.
#[cfg(test)]
pub(crate) struct RestorePlanner<'a> {
    state: &'a PaneruState,
}

#[cfg(test)]
impl<'a> RestorePlanner<'a> {
    pub(crate) fn new(state: &'a PaneruState) -> Self {
        Self { state }
    }

    pub(crate) fn plan(&self, current: &[CurrentWindowIdentity]) -> RestorePlan {
        let slots = saved_slots(self.state);
        let (matches, ambiguous) = match_windows(&slots, current, &HashMap::new());
        let assigned = matches
            .iter()
            .map(|found| (found.slot, found.entity))
            .collect();
        let mut plan = plan_from_assignment(self.state, &assigned);
        plan.skipped_ambiguous_matches = ambiguous;
        plan.ignored_missing_windows -= ambiguous;
        plan
    }
}

type StripQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        Option<&'static ChildOf>,
        Has<ActiveWorkspaceMarker>,
    ),
>;

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn restore_window_state(
    _: On<RestoreWindowState>,
    mut workspaces: StripQuery,
    displays: Query<(Entity, &Display, Has<ActiveDisplayMarker>)>,
    apps: Query<&Application>,
    mut session: Option<ResMut<SessionRestore>>,
    restoration: Option<Res<PaneruState>>,
    source: Option<Res<RestoreSource>>,
    time: Res<Time<Virtual>>,
    mut kinds: Local<KindCache>,
    mut ctx: WindowCtx,
) {
    if let Some(session) = session.as_mut() {
        place_late_windows(
            session,
            &mut workspaces,
            &displays,
            &apps,
            &time,
            &mut kinds,
            &mut ctx,
        );
        return;
    }

    let Some(restoration) = restoration.as_deref() else {
        return;
    };
    if !ctx.config.restore_enabled() {
        info!("Session restore disabled by configuration");
        ctx.commands.remove_resource::<PaneruState>();
        return;
    }
    match ctx.config.restore_missing_windows() {
        MissingWindowBehavior::Ignore => {}
    }

    let mut session = SessionRestore::new(restoration.clone(), ctx.config.restore_startup_grace());
    let current = current_window_identities(&ctx.windows, &apps, &mut kinds);
    let (matches, ambiguous) = match_windows(&session.slots, &current, &session.assigned);
    for found in &matches {
        session.record(found);
    }
    let mut plan = plan_from_assignment(&session.state, &session.assigned);
    plan.skipped_ambiguous_matches = ambiguous;
    plan.ignored_missing_windows -= ambiguous;

    info!(
        "Session restore started: plan from {} saved at {} with {} windows in {} rows; {} windows present",
        source
            .map_or(SessionSource::Saved, |source| source.0)
            .label(),
        session.state.timestamp,
        session.slots.len(),
        session
            .state
            .workspaces
            .iter()
            .map(|workspace| workspace.strips.len())
            .sum::<usize>(),
        current.len()
    );

    let restored_strips = apply_first_pass(&plan, &mut workspaces, &displays, &mut ctx);

    info!(
        "Session restore first pass: placed {} of {} in {} rows ({}); {} still to come, waiting up to {}s",
        session.assigned.len(),
        session.slots.len(),
        restored_strips,
        session.tier_summary(),
        session.slots.len() - session.assigned.len(),
        ctx.config.restore_startup_grace().as_secs()
    );

    if session.complete() {
        finish_restore(&session, false, time.elapsed(), &mut ctx.commands);
    } else {
        ctx.config.sticky_float().set_restoring(true);
        ctx.commands.insert_resource(session);
    }
}

/// Builds the saved rows from the windows the first pass found.
#[allow(clippy::too_many_lines)]
fn apply_first_pass(
    plan: &RestorePlan,
    workspaces: &mut StripQuery,
    displays: &Query<(Entity, &Display, Has<ActiveDisplayMarker>)>,
    ctx: &mut WindowCtx,
) -> usize {
    if plan.strips.is_empty() {
        return 0;
    }

    let mut existing_workspace_parents = HashMap::new();
    let mut active_workspace_ids = HashSet::new();
    let mut emptied_existing_strips = HashSet::new();
    for (entity, mut strip, child, active) in workspaces.iter_mut() {
        if active {
            active_workspace_ids.insert(strip.id());
        }
        if let Some(child) = child {
            existing_workspace_parents
                .entry(strip.id())
                .or_insert_with(|| child.parent());
        }

        let had_consumed_window = plan
            .consumed_entities
            .iter()
            .any(|entity| strip.contains(*entity));
        for entity in &plan.consumed_entities {
            strip.remove(*entity);
        }

        // Row 0 is the row every space is created with. Emptying it is normal
        // (its windows move onto the restored rows), but despawning it leaves
        // the space numbered from "2" with no row that any later switch or
        // reap path recreates, so it is kept and reused instead.
        if had_consumed_window && strip.all_windows().is_empty() && strip.virtual_index > 0 {
            emptied_existing_strips.insert(entity);
        }
    }

    for entity in &emptied_existing_strips {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(*entity) {
            entity_commands.try_despawn();
        }
    }

    for entity in &plan.consumed_entities {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(*entity) {
            entity_commands.try_remove::<Unmanaged>();
            entity_commands.try_insert(RestoredBySession);
        }
    }

    let mut restored_strips = 0;
    for planned in &plan.strips {
        let Some((display_entity, display)) = select_display(
            planned.workspace_id,
            planned.display_id,
            &existing_workspace_parents,
            displays,
        ) else {
            warn!(
                "Skipping restore for workspace {} virtual {} because no display exists",
                planned.workspace_id, planned.virtual_index
            );
            continue;
        };

        let mut strip = layout_strip_from_plan(planned);
        // Keep unmatched startup windows on the same normal row. Fullscreen
        // strips must remain single-column, so leave those rows separate.
        if !strip.is_fullscreen()
            && let Some((entity, mut existing, _, _)) =
                workspaces.iter_mut().find(|(entity, existing, _, _)| {
                    !emptied_existing_strips.contains(entity)
                        && existing.id() == planned.workspace_id
                        && existing.virtual_index == planned.virtual_index
                        && !existing.is_fullscreen()
                })
        {
            strip.append_strip(&mut existing);
            emptied_existing_strips.insert(entity);
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
        }

        let is_active = plan
            .active_virtual_by_workspace
            .get(&planned.workspace_id)
            .is_some_and(|active| *active == planned.virtual_index);
        let is_global_active = is_active && active_workspace_ids.contains(&planned.workspace_id);
        if is_active {
            for (entity, strip, _, _) in workspaces.iter_mut() {
                if strip.id() == planned.workspace_id
                    && !emptied_existing_strips.contains(&entity)
                    && is_global_active
                    && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
                {
                    entity_commands.try_remove::<ActiveWorkspaceMarker>();
                }
            }
        }

        spawn_restored_strip(strip, display_entity, display, is_global_active, ctx);
        restored_strips += 1;
    }
    restored_strips
}

fn spawn_restored_strip(
    strip: LayoutStrip,
    display_entity: Entity,
    display: &Display,
    is_global_active: bool,
    ctx: &mut WindowCtx,
) {
    let origin = if is_global_active {
        display.bounds().min
    } else {
        display.bounds().max - PARKED_STRIP_SLIVER
    };
    let previous = PreviousStripPosition {
        origin: display.bounds().min,
        focus: strip.all_windows().first().copied(),
    };
    let mut spawned =
        ctx.commands
            .spawn_layout_strip(strip, origin, display_entity, is_global_active);
    if !is_global_active {
        spawned.insert(previous);
    }
}

/// A later pass: finds saved windows that have appeared since, and puts each
/// into its saved slot.
fn place_late_windows(
    session: &mut SessionRestore,
    workspaces: &mut StripQuery,
    displays: &Query<(Entity, &Display, Has<ActiveDisplayMarker>)>,
    apps: &Query<&Application>,
    time: &Time<Virtual>,
    kinds: &mut KindCache,
    ctx: &mut WindowCtx,
) {
    let current = current_window_identities(&ctx.windows, apps, kinds);
    let (matches, _) = match_windows(&session.slots, &current, &session.assigned);
    for found in &matches {
        session.record(found);
        let slot = session.slots[found.slot].clone();
        let window_id = current
            .iter()
            .find(|window| window.entity == found.entity)
            .map_or(0, |window| window.window_id);
        let placed = place_window_in_slot(
            &slot,
            found.slot,
            found.entity,
            session,
            workspaces,
            displays,
            ctx,
        );
        info!(
            "Session restore placed window {window_id} ({}) by {} {placed}; {} of {} placed",
            slot.window.bundle_id,
            found.tier.label(),
            session.assigned.len(),
            session.slots.len()
        );
    }
    if session.complete() {
        finish_restore(session, false, time.elapsed(), &mut ctx.commands);
    }
}

/// Moves `entity` into the saved slot `slot`: into its saved tab group or
/// stack when a saved sibling is already there, otherwise as a column next to
/// the nearest saved neighbour that is. Returns where it went, for the log.
#[allow(clippy::too_many_lines)]
fn place_window_in_slot(
    slot: &SavedSlot,
    slot_index: usize,
    entity: Entity,
    session: &SessionRestore,
    workspaces: &mut StripQuery,
    displays: &Query<(Entity, &Display, Has<ActiveDisplayMarker>)>,
    ctx: &mut WindowCtx,
) -> String {
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_remove::<Unmanaged>();
        entity_commands.try_insert(RestoredBySession);
    }
    if slot.column_kind == SlotColumn::Fullscreen {
        // A fullscreen row is the app's own native Space; it comes back when
        // the app makes it, and the engine adopts it there.
        return "(fullscreen: left to the app)".to_owned();
    }

    let target = workspaces
        .iter()
        .find(|(_, strip, _, _)| {
            strip.id() == slot.workspace_id
                && strip.virtual_index == slot.virtual_index
                && !strip.is_fullscreen()
        })
        .map(|(entity, _, _, _)| entity);

    // Take it out of wherever arrival put it.
    let mut emptied = Vec::new();
    for (strip_entity, mut strip, _, active) in workspaces.iter_mut() {
        if strip.contains(entity) {
            strip.remove(entity);
            if Some(strip_entity) != target
                && !active
                && strip.virtual_index > 0
                && strip.all_windows().is_empty()
            {
                emptied.push(strip_entity);
            }
        }
    }
    for strip_entity in emptied {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(strip_entity) {
            entity_commands.try_despawn();
        }
    }

    let Some(target) = target else {
        // The row is gone (it held only windows that had not come back yet):
        // make it again, parked, with this window.
        let existing_parents: HashMap<WorkspaceId, Entity> = workspaces
            .iter()
            .filter_map(|(_, strip, child, _)| child.map(|child| (strip.id(), child.parent())))
            .collect();
        let Some((display_entity, display)) = select_display(
            slot.workspace_id,
            slot.display_id,
            &existing_parents,
            displays,
        ) else {
            return "(no display: left where it was)".to_owned();
        };
        // It becomes the row on screen when it is the row that was on screen
        // when the session was saved, its space is the one showing, and
        // nothing restored is showing yet: after login every window can come
        // late, and the saved row must not appear parked out of sight.
        let saved_active = session
            .state
            .workspaces
            .iter()
            .find(|workspace| workspace.workspace_id == slot.workspace_id)
            .and_then(|workspace| {
                // As the first pass chooses: the saved row on screen, or the
                // saved row nearest to it.
                let rows = workspace.strips.iter().map(|strip| strip.virtual_index);
                match workspace.active_virtual_index {
                    None => rows.min(),
                    Some(active) => rows.min_by_key(|row| (row.abs_diff(active), *row)),
                }
            });
        let showing: Vec<Entity> = workspaces
            .iter()
            .filter(|(_, strip, _, active)| *active && strip.id() == slot.workspace_id)
            .map(|(strip_entity, _, _, _)| strip_entity)
            .collect();
        let restored_showing = workspaces.iter().any(|(_, strip, _, active)| {
            active
                && strip.id() == slot.workspace_id
                && strip
                    .all_windows()
                    .iter()
                    .any(|window| session.assigned.values().any(|placed| placed == window))
        });
        let make_active =
            saved_active == Some(slot.virtual_index) && !showing.is_empty() && !restored_showing;
        if make_active {
            for strip_entity in showing {
                if let Ok(mut entity_commands) = ctx.commands.get_entity(strip_entity) {
                    entity_commands.try_remove::<ActiveWorkspaceMarker>();
                }
            }
        }
        let mut strip = LayoutStrip::new(slot.workspace_id, slot.virtual_index);
        strip.append(entity);
        spawn_restored_strip(strip, display_entity, display, make_active, ctx);
        return format!(
            "into a new row {}{}",
            slot.virtual_index,
            if make_active { ", shown" } else { "" }
        );
    };

    let Ok((_, mut strip, _, _)) = workspaces.get_mut(target) else {
        return "(row unavailable)".to_owned();
    };

    // Decide against the row as it is, then change it.
    let (tab_leader, stack_members, after, before) = {
        let strip = &*strip;
        let placed_in_strip = |other: usize| -> Option<Entity> {
            session
                .assigned
                .get(&other)
                .copied()
                .filter(|placed| *placed != entity && strip.contains(*placed))
        };
        let same_row = |other: &SavedSlot| {
            other.workspace_id == slot.workspace_id && other.virtual_index == slot.virtual_index
        };
        let in_column = |column: usize| {
            session
                .slots
                .iter()
                .enumerate()
                .filter(move |(index, other)| {
                    *index != slot_index && same_row(other) && other.column == column
                })
        };
        let tab_leader = slot
            .in_tabs
            .then(|| {
                in_column(slot.column)
                    .filter(|(_, other)| other.in_tabs && other.item == slot.item)
                    .find_map(|(index, _)| placed_in_strip(index))
            })
            .flatten();
        // The column's members already here, with their slots, in saved order.
        let stack_members: Vec<(usize, Entity)> = if matches!(
            slot.column_kind,
            SlotColumn::Stack | SlotColumn::TabbedStack
        ) {
            in_column(slot.column)
                .filter_map(|(index, _)| placed_in_strip(index).map(|placed| (index, placed)))
                .collect()
        } else {
            Vec::new()
        };
        let column_anchor =
            |column: usize| in_column(column).find_map(|(index, _)| placed_in_strip(index));
        let after = (0..slot.column).rev().find_map(column_anchor);
        let last = session
            .slots
            .iter()
            .filter(|other| same_row(other))
            .map(|other| other.column)
            .max()
            .unwrap_or(0);
        let before = (slot.column + 1..=last).find_map(column_anchor);
        (tab_leader, stack_members, after, before)
    };

    // Its own tab group first.
    if let Some(leader) = tab_leader
        && strip.convert_to_tabs(leader, entity).is_ok()
    {
        return format!("into its tab group in row {}", slot.virtual_index);
    }

    // Then its stack, rebuilt in saved order with it in its place.
    if let Some(&(_, first)) = stack_members.first()
        && let Ok(index) = strip.index_of(first)
    {
        let mut members = stack_members;
        members.push((slot_index, entity));
        members.sort_by_key(|(index, _)| (session.slots[*index].item, *index));
        let mut items: Vec<Vec<Entity>> = Vec::new();
        let mut last_item = None;
        for (index, member) in &members {
            let item = session.slots[*index].item;
            if last_item == Some(item) {
                if let Some(group) = items.last_mut() {
                    group.push(*member);
                }
            } else {
                items.push(vec![*member]);
                last_item = Some(item);
            }
        }
        for (_, member) in &members {
            strip.remove(*member);
        }
        let index = index.min(strip.len());
        let tabbed = slot.column_kind == SlotColumn::TabbedStack;
        let leader = items[0][0];
        strip.insert_tab_group_at(index, &items[0]);
        for group in &items[1..] {
            strip.insert_tab_group_at(index + 1, group);
            _ = strip.stack_onto(group[0], leader, tabbed);
        }
        return format!("into its stack in row {}", slot.virtual_index);
    }

    // Otherwise a column of its own, after the nearest saved column to its
    // left that is here, or before the nearest to its right.
    if let Some(anchor) = after
        && let Ok(index) = strip.index_of(anchor)
    {
        strip.insert_at(index + 1, entity);
    } else if let Some(anchor) = before
        && let Ok(index) = strip.index_of(anchor)
    {
        strip.insert_at(index, entity);
    } else {
        strip.append(entity);
    }
    debug!("restore: strip after late placement {strip:?}");
    format!("into row {} column {}", slot.virtual_index, slot.column + 1)
}

/// Role and subrole per window, read once: they do not change, and each read
/// is a round trip to the app.
pub(crate) type KindCache = HashMap<Entity, (String, String)>;

/// Present windows with what restore compares: ids always, titles and roles
/// for the softer tiers.
fn current_window_identities(
    windows: &Windows,
    apps: &Query<&Application>,
    kinds: &mut KindCache,
) -> Vec<CurrentWindowIdentity> {
    let present: HashSet<Entity> = windows
        .restore_candidates_iter()
        .map(|(_, entity, _)| entity)
        .collect();
    kinds.retain(|entity, _| present.contains(entity));
    windows
        .restore_candidates_iter()
        .filter_map(|(window, entity, child)| {
            let app = apps.get(child.parent()).ok()?;
            let (role, subrole) = kinds
                .entry(entity)
                .or_insert_with(|| {
                    (
                        window.role().unwrap_or_default(),
                        window.subrole().unwrap_or_default(),
                    )
                })
                .clone();
            let floating = windows
                .get_managed(entity)
                .is_some_and(|(_, _, unmanaged)| unmanaged.is_some());
            Some(CurrentWindowIdentity {
                entity,
                window_id: window.id(),
                pid: window.pid().ok()?,
                bundle_id: app.bundle_id().unwrap_or_default().clone(),
                title: window.title().unwrap_or_default(),
                role,
                subrole,
                floating,
            })
        })
        .collect()
}

fn layout_strip_from_plan(planned: &PlannedStrip) -> LayoutStrip {
    if let [PlannedColumn::Fullscreen(entity)] = planned.columns.as_slice() {
        let mut strip = LayoutStrip::fullscreen(planned.workspace_id, *entity);
        strip.virtual_index = planned.virtual_index;
        return strip;
    }

    let mut strip = LayoutStrip::new(planned.workspace_id, planned.virtual_index);
    apply_planned_columns(&mut strip, &planned.columns);
    strip.restore_side_tabs(planned.side_tabs);
    strip
}

fn select_display<'a>(
    workspace_id: WorkspaceId,
    planned_display_id: Option<CGDirectDisplayID>,
    existing_workspace_parents: &HashMap<WorkspaceId, Entity>,
    displays: &'a Query<(Entity, &Display, Has<ActiveDisplayMarker>)>,
) -> Option<(Entity, &'a Display)> {
    if let Some(display_entity) = existing_workspace_parents.get(&workspace_id)
        && let Ok((entity, display, _)) = displays.get(*display_entity)
    {
        let current_display_id = display.id();
        if planned_display_id.is_some_and(|display_id| display_id != current_display_id) {
            info!(
                "Session restore remapping workspace {} from saved display {:?} to current display {}",
                workspace_id, planned_display_id, current_display_id
            );
            return Some((entity, display));
        }
    }

    if let Some(display_id) = planned_display_id {
        if let Some((entity, display, _)) = displays
            .iter()
            .find(|(_, display, _)| display.id() == display_id)
        {
            return Some((entity, display));
        }
        info!(
            "Session restore remapping workspace {} from missing display {}",
            workspace_id, display_id
        );
    }

    if let Some(display_entity) = existing_workspace_parents.get(&workspace_id)
        && let Ok((entity, display, _)) = displays.get(*display_entity)
    {
        return Some((entity, display));
    }

    displays
        .iter()
        .find(|(_, _, active)| *active)
        .or_else(|| displays.iter().min_by_key(|(_, display, _)| display.id()))
        .map(|(entity, display, _)| (entity, display))
}

fn apply_planned_columns(strip: &mut LayoutStrip, columns: &[PlannedColumn]) {
    for column in columns {
        match column {
            PlannedColumn::Single(entity) | PlannedColumn::Fullscreen(entity) => {
                strip.append(*entity);
            }
            PlannedColumn::Tabs(entities) => {
                append_tabs(strip, entities);
            }
            PlannedColumn::Stack(items) | PlannedColumn::TabbedStack(items) => {
                append_stack(strip, items);
                if matches!(column, PlannedColumn::TabbedStack(_))
                    && let Some(first) = items.first()
                {
                    let leader = match first {
                        PlannedStackItem::Single(entity) => Some(*entity),
                        PlannedStackItem::Tabs(entities) => entities.first().copied(),
                    };
                    if let Some(leader) = leader {
                        strip.toggle_tabbed_display(leader);
                    }
                }
            }
        }
    }
}

fn append_tabs(strip: &mut LayoutStrip, entities: &[Entity]) -> Option<Entity> {
    let leader = *entities.first()?;
    strip.append(leader);
    for follower in &entities[1..] {
        _ = strip.convert_to_tabs(leader, *follower);
    }
    Some(leader)
}

fn append_stack(strip: &mut LayoutStrip, items: &[PlannedStackItem]) {
    let mut first = true;
    for item in items {
        let Some(leader) = append_stack_item(strip, item) else {
            continue;
        };
        if first {
            first = false;
        } else {
            _ = strip.stack(leader);
        }
    }
}

fn append_stack_item(strip: &mut LayoutStrip, item: &PlannedStackItem) -> Option<Entity> {
    match item {
        PlannedStackItem::Single(entity) => {
            strip.append(*entity);
            Some(*entity)
        }
        PlannedStackItem::Tabs(entities) => append_tabs(strip, entities),
    }
}

fn compact_entities(entities: Vec<Entity>) -> Option<PlannedColumn> {
    match entities.as_slice() {
        [] => None,
        [entity] => Some(PlannedColumn::Single(*entity)),
        _ => Some(PlannedColumn::Tabs(entities)),
    }
}

fn compact_stack_tabs(entities: Vec<Entity>) -> Option<PlannedStackItem> {
    match entities.as_slice() {
        [] => None,
        [entity] => Some(PlannedStackItem::Single(*entity)),
        _ => Some(PlannedStackItem::Tabs(entities)),
    }
}

fn compact_stack_items(items: Vec<PlannedStackItem>) -> Option<PlannedColumn> {
    match items.as_slice() {
        [] => None,
        [PlannedStackItem::Single(entity)] => Some(PlannedColumn::Single(*entity)),
        [PlannedStackItem::Tabs(entities)] => Some(PlannedColumn::Tabs(entities.clone())),
        _ => Some(PlannedColumn::Stack(items)),
    }
}

#[cfg(test)]
mod presentation_tests {
    use super::*;
    #[test]
    fn restored_presentation_distinguishes_split_and_tabbed_stacks() {
        let mut world = bevy::prelude::World::new();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        let items = vec![PlannedStackItem::Single(a), PlannedStackItem::Single(b)];
        for tabbed in [false, true] {
            let mut strip = LayoutStrip::default();
            let col = if tabbed {
                PlannedColumn::TabbedStack(items.clone())
            } else {
                PlannedColumn::Stack(items.clone())
            };
            apply_planned_columns(&mut strip, &[col]);
            assert_eq!(strip.is_tabbed_display(a), tabbed);
            assert_eq!(strip.is_tabbed_display(b), tabbed);
            assert_eq!(
                strip
                    .columns()
                    .flat_map(|col| col.window_iter())
                    .collect::<Vec<_>>(),
                vec![a, b]
            );
        }
    }
}
