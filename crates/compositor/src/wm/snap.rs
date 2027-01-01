use smithay::utils::IsAlive;

use super::*;

const DIVIDER: i32 = 8;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct SnapGroup {
    members: [WindowId; 2],
    left: i32,
    available: i32,
    min: [i32; 2],
    max: [i32; 2],
}

#[derive(PartialEq)]
pub(super) struct SnapSuggestion {
    pub(super) desk: WorkspaceId,
    anchor: WindowId,
    right: bool,
    choices: Vec<SnapGroup>,
}

impl SnapGroup {
    fn new(windows: [&Window; 2], area: Size<i32, Logical>, right: bool) -> Option<Self> {
        // Put the divider in the vacant half so the anchor need not resize twice.
        let left = area.w / 2 - if right { DIVIDER } else { 0 };
        Self::split(
            windows.map(|w| w.user_data().get::<Placement>().unwrap().id),
            left,
            area.w - DIVIDER,
        )
        .fit(windows, area, left)
    }

    pub(super) fn split(members: [WindowId; 2], left: i32, available: i32) -> Self {
        Self {
            members,
            left,
            available,
            min: [0; 2],
            max: [i32::MAX; 2],
        }
    }

    pub(super) fn saved(&self, windows: &[(u32, SavedWindow)]) -> Option<([usize; 2], u16)> {
        let [left, right] = self
            .members
            .map(|id| windows.iter().position(|(w, _)| *w == id.0));
        let width = i64::from(self.available);
        Some((
            [left?, right?],
            ((i64::from(self.left) * 10_000 + width / 2) / width) as u16,
        ))
    }

    fn fit(mut self, windows: [&Window; 2], area: Size<i32, Logical>, left: i32) -> Option<Self> {
        let range = |side: usize| {
            let surface = windows[side].toplevel()?;
            let top = decoration_height(surface);
            if area.h <= top {
                return None;
            }
            let limits = widths(surface, area.h - top)?;
            let min = (*limits.start())
                .max(min_resize_width(top))
                .max(self.min[side]);
            Some(min..=(*limits.end()).min(self.max[side]))
        };
        let available = area.w - DIVIDER;
        if available <= 0 || windows.iter().any(|w| !w.alive()) {
            return None;
        }
        let a = range(0)?;
        let b = range(1)?;
        let min = (*a.start()).max(available - b.end());
        let max = (*a.end()).min(available - b.start());
        if min > max {
            return None;
        }
        self.left = left.clamp(min, max);
        self.available = available;
        Some(self)
    }

    fn partner(self, id: WindowId) -> WindowId {
        self.members[usize::from(id == self.members[0])]
    }

    pub(super) fn rect(self, id: WindowId, height: i32) -> Rectangle<i32, Logical> {
        if self.members[0] == id {
            Rectangle::from_size((self.left, height).into())
        } else {
            Rectangle::new(
                (self.left + DIVIDER, 0).into(),
                (self.available - self.left, height).into(),
            )
        }
    }
}

impl Desk {
    pub(super) fn group(&self, id: WindowId) -> Option<SnapGroup> {
        self.groups
            .iter()
            .copied()
            .find(|g| g.members.contains(&id))
    }

    fn mapped(&self, id: WindowId) -> Option<&Window> {
        self.space
            .elements()
            .find(|w| w.user_data().get::<Placement>().unwrap().id == id)
    }

    pub(super) fn restore_group(&mut self, group: SnapGroup) {
        if group.members.iter().all(|&id| self.group(id).is_none()) {
            self.groups.push(group);
        }
    }

    pub(super) fn layout_groups(&mut self, windows: &mut Vec<Window>, area: Size<i32, Logical>) {
        for group in std::mem::take(&mut self.pending_groups) {
            if group
                .members
                .iter()
                .any(|id| self.pending_ids.contains(&id.0))
            {
                self.pending_groups.push(group);
            } else {
                self.restore_group(group);
            }
        }
        self.groups.retain_mut(|group| {
            let [Some(left), Some(right)] = group.members.map(|id| {
                windows
                    .iter()
                    .position(|w| w.user_data().get::<Placement>().unwrap().id == id)
            }) else {
                return false;
            };
            for (i, side) in [(left, false), (right, true)] {
                let mode = windows[i]
                    .user_data()
                    .get::<Placement>()
                    .unwrap()
                    .mode
                    .get();
                if mode.maximized || mode.fullscreen || mode.snapped != Some(side) {
                    return false;
                }
            }
            // Keep the split proportional when the work area changes.
            let target = (i64::from(group.left) * i64::from(area.w - DIVIDER)
                + i64::from(group.available / 2))
                / i64::from(group.available);
            let Some(next) = group.fit([&windows[left], &windows[right]], area, target as i32)
            else {
                return false;
            };
            *group = next;
            if left.abs_diff(right) > 1 {
                let lower = windows.remove(left.min(right));
                windows.insert(left.max(right) - 1, lower);
            }
            true
        });
    }

    pub(super) fn raise(&mut self, window: &Window) {
        let id = window.user_data().get::<Placement>().unwrap().id;
        if let Some(group) = self.group(id)
            && let Some(partner) = self.mapped(group.partner(id)).cloned()
        {
            self.space.raise_element(&partner, false);
        }
        self.space.raise_element(window, true);
    }
}

impl WindowManager {
    fn group(&self, id: WindowId) -> Option<(usize, SnapGroup)> {
        self.states
            .iter()
            .enumerate()
            .find_map(|(index, desk)| desk.group(id).map(|group| (index, group)))
    }

    pub(crate) fn drag_start(&self, window: &Window) -> DragStart {
        let placement = window.user_data().get::<Placement>().unwrap();
        DragStart {
            mode: placement.mode.get(),
            origin: placement.floating_origin.get(),
            size: placement.floating_size.get(),
            group: self.group(placement.id).map(|(_, group)| group),
        }
    }

    pub(crate) fn divider(&self, window: &Window) -> Option<Rectangle<i32, Logical>> {
        let (index, group) = self.group(window.user_data().get::<Placement>()?.id)?;
        let desk = &self.states[index];
        // Only the upper member owns the divider, including for client-side frames.
        let front = desk.space.elements().rev().find(|w| {
            group
                .members
                .contains(&w.user_data().get::<Placement>().unwrap().id)
        })?;
        (front == window).then(|| {
            Rectangle::new(
                (group.left, 0).into(),
                (DIVIDER, self.work_area_at(index).h).into(),
            )
        })
    }

    pub(crate) fn resize_group(&mut self, start: &DragStart, delta: i32, finished: bool) -> bool {
        let Some(before) = start.group else {
            return false;
        };
        let Some((index, current)) = self.group(before.members[0]) else {
            return false;
        };
        let desk = &self.states[index];
        if current.members != before.members || current.available != before.available {
            return false;
        }
        let [Some(left), Some(right)] = current.members.map(|id| desk.mapped(id).cloned()) else {
            return false;
        };
        let area = self.work_area_at(index);
        let Some(group) = current.fit([&left, &right], area, before.left + delta) else {
            self.layout(index);
            self.changed = true;
            return true;
        };
        if !finished && group == current {
            return false;
        }
        *self.states[index]
            .groups
            .iter_mut()
            .find(|g| **g == current)
            .unwrap() = group;
        for window in [left, right] {
            let placement = window.user_data().get::<Placement>().unwrap();
            let surface = window.toplevel().unwrap();
            let mut rect = group.rect(placement.id, area.h);
            let top = decoration_height(surface);
            rect.loc.y += top;
            rect.size.h -= top;
            placement.direct.set(true);
            if placement.origin.replace(rect.loc) != rect.loc {
                self.reposition(index, &window, rect.loc);
            }
            surface.with_pending_state(|state| {
                state.size = Some(rect.size);
                if finished {
                    state.states.unset(xdg_toplevel::State::Resizing);
                } else {
                    state.states.set(xdg_toplevel::State::Resizing);
                }
            });
            surface.send_pending_configure();
        }
        true
    }

    pub(super) fn group_committed(&mut self, index: usize, window: &Window, group: SnapGroup) {
        let placement = window.user_data().get::<Placement>().unwrap();
        let surface = window.toplevel().unwrap();
        let size = group
            .rect(placement.id, self.client_area(index, surface).size.h)
            .size;
        if fits(surface, size) {
            let state = surface.current_state();
            let resizing = state.states.contains(xdg_toplevel::State::Resizing);
            if resizing {
                placement.direct.set(true);
            }
            let actual = window.geometry().size;
            if state.size != Some(size) || actual.w.abs_diff(size.w) < DIVIDER as u32 {
                return;
            }
            // Learn unadvertised limits once per side, without chasing a client
            // that rounds every requested size. Apply them at the next drag step.
            let side = usize::from(placement.id == group.members[1]);
            let groups = &mut self.states[index].groups;
            let current = groups.iter_mut().find(|g| **g == group).unwrap();
            if actual.w < size.w && current.max[side] == i32::MAX {
                current.max[side] = actual.w;
            } else if actual.w > size.w && current.min[side] == 0 {
                current.min[side] = actual.w;
            } else if !resizing {
                groups.retain(|g| *g != group);
            }
            if resizing {
                return;
            }
        }
        self.layout(index);
        self.changed = true;
    }

    pub(super) fn suggest(&self, index: usize, anchor: WindowId) -> Option<SnapSuggestion> {
        let desk = &self.states[index];
        let window = desk.mapped(anchor)?;
        let right = self.snapped(window)?;
        if desk.group(anchor).is_some() {
            return None;
        }
        let area = self.work_area_at(index);
        let choices: Vec<_> = desk
            .space
            .elements()
            .rev()
            .filter_map(|other| {
                let id = other.user_data().get::<Placement>().unwrap().id;
                if id == anchor || desk.group(id).is_some() || self.is_fullscreen(other) {
                    return None;
                }
                let pair = if right {
                    [other, window]
                } else {
                    [window, other]
                };
                SnapGroup::new(pair, area, right)
            })
            .collect();
        (!choices.is_empty()).then_some(SnapSuggestion {
            desk: self.desks[index].0,
            anchor,
            right,
            choices,
        })
    }

    pub(super) fn refresh_suggestion(&mut self, index: usize) {
        if let Some(current) = &self.suggestion
            && current.desk == self.desks[index].0
        {
            let next = self.suggest(index, current.anchor);
            self.changed |= self.suggestion != next;
            self.suggestion = next;
        }
    }
}

impl State {
    pub(crate) fn snap_suggestion(&self) -> Option<(WindowId, bool, Vec<WindowId>)> {
        let suggestion = self.wm.suggestion.as_ref()?;
        if self.lock.active()
            || self.desktop.page != Page::Overview
            || !self.is_local_desk(self.wm.desk_index(suggestion.desk)?)
        {
            return None;
        }
        Some((
            suggestion.anchor,
            suggestion.right,
            suggestion
                .choices
                .iter()
                .map(|g| g.partner(suggestion.anchor))
                .collect(),
        ))
    }

    pub(crate) fn cancel_snap_suggestion(&mut self) {
        if self.wm.suggestion.take().is_some() {
            self.desks_changed();
        }
    }

    pub(crate) fn snap_partner(&self, id: WindowId) -> Option<WindowId> {
        self.wm.group(id).map(|(_, group)| group.partner(id))
    }

    pub(crate) fn pair_window(&mut self, id: WindowId) {
        let Some((index, window)) = self.wm.locate(id) else {
            return;
        };
        self.wm.refresh_suggestion(index);
        let Some(suggestion) = &self.wm.suggestion else {
            return;
        };
        if self.lock.active()
            || self.desktop.page != Page::Overview
            || !self.is_local_desk(index)
            || self.wm.desks[index].0 != suggestion.desk
        {
            return;
        }
        let Some(&group) = suggestion
            .choices
            .iter()
            .find(|g| g.partner(suggestion.anchor) == id)
        else {
            return;
        };
        window
            .user_data()
            .get::<Placement>()
            .unwrap()
            .mode
            .set(Mode {
                snapped: Some(!suggestion.right),
                ..Mode::default()
            });
        self.cancel_snap_suggestion();
        self.wm.states[index].groups.push(group);
        self.wm.states[index].space.raise_element(&window, false);
        self.wm.layout(index);
        self.focus_window(id);
    }

    pub(crate) fn ungroup_window(&mut self, id: WindowId) {
        if let Some((index, _)) = self.wm.locate(id)
            && (!self.extra.has_desk(self.wm.desks[index].0) || self.is_local_desk(index))
            && self.wm.states[index].group(id).is_some()
        {
            self.cancel_touches();
            self.wm.states[index]
                .groups
                .retain(|g| !g.members.contains(&id));
            self.wm.layout(index);
            self.desks_changed();
        }
    }
}
