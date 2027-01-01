use std::{
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};

use smithay::{
    desktop::{Space, Window},
    output::Output,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::{SurfaceCachedState, ToplevelSurface, XdgToplevelSurfaceData},
    },
};
use winnerboard_core::{
    self as model, DisplayId, DisplayKind, Layout, Page, Scope, SeatId, Session, SessionId,
    WindowId, Workspace, WorkspaceId,
    components::{Entry, LayoutSlot},
};

use crate::{State, animation::Slide, protocol::decoration_height};
use winnerboard_session::{
    Request, SavedWindow,
    persistence::{DeskTemplate, WORKSPACES},
};
use xdg_toplevel::ResizeEdge;

mod snap;
use snap::{SnapGroup, SnapSuggestion};

const MAX_DESKS: usize = 16;

#[derive(Clone, Copy, Default, PartialEq)]
struct Mode {
    maximized: bool,
    fullscreen: bool,
    snapped: Option<bool>,
}

#[derive(Default)]
struct InitialMode {
    mode: Cell<Mode>,
    saved: RefCell<Option<SavedWindow>>,
}

impl From<&SavedWindow> for Mode {
    fn from(saved: &SavedWindow) -> Self {
        Self {
            maximized: saved.maximized,
            fullscreen: saved.fullscreen,
            snapped: saved.snapped,
        }
    }
}

fn widths(surface: &ToplevelSurface, height: i32) -> Option<std::ops::RangeInclusive<i32>> {
    with_states(surface.wl_surface(), |states| {
        let limits = *states.cached_state.get::<SurfaceCachedState>().current();
        let max = limits.max_size;
        ((limits.min_size != max || max.w == 0 || max.h == 0)
            && height >= limits.min_size.h
            && (max.h == 0 || height <= max.h))
            .then_some(limits.min_size.w..=if max.w == 0 { i32::MAX } else { max.w })
    })
}

fn fits(surface: &ToplevelSurface, size: Size<i32, Logical>) -> bool {
    widths(surface, size.h).is_some_and(|widths| widths.contains(&size.w))
}

fn min_resize_width(top: i32) -> i32 {
    if top > 0 { 180 } else { 96 }
}

pub(crate) fn tiled(surface: &ToplevelSurface) -> bool {
    let states = surface.current_state().states;
    states.contains(xdg_toplevel::State::Maximized)
        || states.contains(xdg_toplevel::State::Fullscreen)
        || states.contains(xdg_toplevel::State::TiledLeft)
}

#[derive(Clone, Copy)]
struct Resize {
    left: bool,
    top: bool,
    finished: Option<Serial>,
}

pub(crate) struct DragStart {
    mode: Mode,
    origin: Point<i32, Logical>,
    size: Option<Size<i32, Logical>>,
    group: Option<SnapGroup>,
}

impl Placement {
    pub(crate) fn layout_slot(&self) -> Option<LayoutSlot> {
        let mode = self.mode.get();
        self.slot_fit
            .get()
            .filter(|_| self.use_slot.get() && !mode.fullscreen && !mode.maximized)
            .map(|(slot, _)| slot)
    }
}

#[derive(Clone)]
pub struct Placement {
    pub(crate) entry: Cell<Option<crate::animation::Entry>>,
    pub(crate) visible: Cell<Option<Rectangle<i32, Logical>>>,
    pub(crate) direct: Cell<bool>,
    use_slot: Cell<bool>,
    slot_fit: Cell<Option<(LayoutSlot, bool)>>,
    mode: Cell<Mode>,
    pub id: WindowId,
    // Store the frame corner so decoration changes preserve the outer position.
    floating_origin: Cell<Point<i32, Logical>>,
    floating_size: Cell<Option<Size<i32, Logical>>>,
    restore_from: Cell<Option<Size<i32, Logical>>>,
    resize: Cell<Option<Resize>>,
    origin: Cell<Point<i32, Logical>>,
}

enum Undo {
    Layout(WorkspaceId, Layout, Vec<SnapGroup>),
    Move(WindowId, WorkspaceId, Option<SnapGroup>),
    Rename(WorkspaceId, String),
    Reorder(WorkspaceId, usize),
    Merge(RemovedDesk),
}

struct RemovedDesk {
    desk: (WorkspaceId, String),
    index: usize,
    layout: Layout,
    groups: Vec<SnapGroup>,
    first_column: usize,
    target: WorkspaceId,
    active: bool,
    focus: Option<WindowId>,
    windows: Vec<(Placement, bool)>,
}

struct TileRule {
    widths: std::ops::RangeInclusive<i32>,
    columns: u8,
    gap: u8,
    slots: Vec<LayoutSlot>,
}

fn slot_rect(slot: LayoutSlot, area: Size<i32, Logical>) -> Rectangle<i32, Logical> {
    let [x, y, w, h] = slot.rect;
    let edge = |length: i32, pos: u16| (i64::from(length) * i64::from(pos) / 10_000) as i32;
    let left = edge(area.w, x);
    let top = edge(area.h, y);
    Rectangle::new(
        (left, top).into(),
        (edge(area.w, x + w) - left, edge(area.h, y + h) - top).into(),
    )
}

fn slot_fits(surface: &ToplevelSurface, rect: Rectangle<i32, Logical>) -> bool {
    let size = rect.size;
    size.w >= 44
        && size.h > crate::frame::HEIGHT
        && fits(
            surface,
            (size.w, size.h - decoration_height(surface)).into(),
        )
}

struct Desk {
    first_column: usize,
    restore_column: Option<usize>,
    pending_ids: Vec<u32>,
    pending_groups: Vec<SnapGroup>,
    layout: Layout,
    groups: Vec<SnapGroup>,
    space: Space<Window>,
    minimized: Vec<Window>,
}

impl Desk {
    fn is_strip(&self) -> bool {
        matches!(self.layout, Layout::Columns | Layout::Rows)
    }

    fn new(layout: Layout) -> Self {
        Self {
            first_column: 0,
            restore_column: None,
            pending_ids: Vec::new(),
            pending_groups: Vec::new(),
            layout,
            groups: Vec::new(),
            space: Space::default(),
            minimized: Vec::new(),
        }
    }
}

pub struct WindowManager {
    pub scope: Scope,
    pub slide: Slide,
    pub changed: bool,
    viewport: Size<i32, Logical>,
    pub(crate) shelf_height: i32,
    auto_hide_shelf: bool,
    keyboard_height: i32,
    hub_width: i32,
    tile_rules: Vec<TileRule>,
    compact_override: Option<bool>,
    pub(crate) desks: Vec<(WorkspaceId, String)>,
    pub(crate) kind: DisplayKind,
    states: Vec<Desk>,
    next_desk: u32,
    undo: Option<Undo>,
    active: usize,
    next_window: u32,
    restoring_desk: Option<(WorkspaceId, Instant)>,
    suggestion: Option<SnapSuggestion>,
}

impl WindowManager {
    pub fn new(output: &Output, kind: DisplayKind) -> Self {
        let mut states = WORKSPACES
            .map(|_| Desk::new(Layout::Floating))
            .into_iter()
            .collect::<Vec<_>>();
        states[0].space.map_output(output, (0, 0));
        Self {
            scope: Scope {
                session: SessionId(std::process::id()),
                display: DisplayId(1),
                seat: SeatId(1),
            },
            slide: Slide::default(),
            changed: true,
            viewport: crate::occlusion::usable(output).size,
            shelf_height: 80,
            auto_hide_shelf: false,
            keyboard_height: 0,
            hub_width: 0,
            tile_rules: Vec::new(),
            compact_override: None,
            desks: WORKSPACES
                .into_iter()
                .map(|(id, name)| (id, name.into()))
                .collect(),
            kind,
            states,
            next_desk: WORKSPACES.len() as u32 + 1,
            undo: None,
            active: 0,
            next_window: 1,
            restoring_desk: None,
            suggestion: None,
        }
    }

    pub(crate) fn restore_desks(
        &mut self,
        desks: Vec<(WorkspaceId, String)>,
        layouts: Vec<Layout>,
    ) {
        if !(1..=MAX_DESKS).contains(&desks.len())
            || desks.iter().enumerate().any(|(i, (id, name))| {
                id.0 == 0
                    || name.trim().is_empty()
                    || name.contains('\0')
                    || desks[..i].iter().any(|(other, _)| other == id)
            })
        {
            return;
        }
        let initial = std::mem::take(self.space_mut());
        self.active = 0;
        self.states = (0..desks.len())
            .map(|i| Desk::new(layouts.get(i).copied().unwrap_or(Layout::Floating)))
            .collect();
        self.states[0].space = initial;
        self.next_desk = desks
            .iter()
            .map(|(id, _)| id.0)
            .max()
            .unwrap()
            .wrapping_add(1)
            .max(1);
        self.desks = desks;
        self.undo = None;
        self.suggestion = None;
        self.changed = true;
    }

    pub(crate) fn restore_columns(&mut self, offsets: Vec<(WorkspaceId, u16)>) {
        for (id, offset) in offsets {
            if let Some(index) = self.desk_index(id)
                && self.states[index].is_strip()
            {
                self.states[index].restore_column = Some(usize::from(offset));
                self.layout(index);
            }
        }
    }

    pub(crate) fn saved_columns(&self) -> Vec<(WorkspaceId, u16)> {
        self.desks
            .iter()
            .zip(&self.states)
            .filter(|(_, desk)| desk.is_strip())
            .map(|((id, _), desk)| {
                let first = desk.restore_column.unwrap_or(desk.first_column);
                (*id, u16::try_from(first).unwrap_or(u16::MAX))
            })
            .collect()
    }

    fn desk_index(&self, id: WorkspaceId) -> Option<usize> {
        self.desks.iter().position(|&(key, _)| key == id)
    }

    pub fn add_desk(&mut self, name: String) -> Option<WorkspaceId> {
        if self.desks.len() >= MAX_DESKS
            || name.chars().count() > 40
            || name.chars().any(char::is_control)
        {
            return None;
        }
        let id = loop {
            let id = WorkspaceId(self.next_desk);
            self.next_desk = id.0.wrapping_add(1).max(1);
            if self.desk_index(id).is_none() {
                break id;
            }
        };
        let name = name.trim();
        self.desks.push((
            id,
            if name.is_empty() {
                format!("Desk {}", id.0)
            } else {
                name.to_owned()
            },
        ));
        self.states.push(Desk::new(Layout::Floating));
        self.undo = None;
        self.changed = true;
        Some(id)
    }

    pub fn bind_desk(&mut self, id: WorkspaceId, output: Option<&Output>) {
        let Some(index) = self.desk_index(id) else {
            return;
        };
        if index == self.active {
            return;
        }
        let space = &mut self.states[index].space;
        let previous = space.outputs().next().cloned();
        if previous.as_ref() != output {
            self.suggestion.take_if(|suggestion| suggestion.desk == id);
            if let Some(previous) = previous {
                space.unmap_output(&previous);
                space.refresh();
            }
            if let Some(output) = output {
                space.map_output(output, (0, 0));
            }
        }
        self.layout(index);
        self.changed = true;
    }

    pub fn desk_space(&self, id: WorkspaceId) -> Option<&Space<Window>> {
        Some(&self.states[self.desk_index(id)?].space)
    }

    pub fn refresh_desks(&mut self) {
        for index in 0..self.states.len() {
            let space = &mut self.states[index].space;
            if space.outputs().next().is_some() {
                let count = space.elements().len();
                space.refresh();
                if space.elements().len() != count {
                    self.layout(index);
                    self.changed = true;
                }
            }
        }
    }

    fn viewport_at(&self, index: usize) -> Size<i32, Logical> {
        self.states[index]
            .space
            .outputs()
            .next()
            .map_or(self.viewport, |output| {
                crate::occlusion::usable(output).size
            })
    }

    fn on_primary(&self, index: usize) -> bool {
        index == self.active || self.states[index].space.outputs().next().is_none()
    }

    fn compact(&self, index: usize) -> bool {
        if self.on_primary(index)
            && let Some(compact) = self.compact_override
        {
            return compact || self.viewport_at(index).w < 2;
        }
        let size = self.viewport_at(index);
        size.w < 600 || size.h < 480
    }

    pub fn work_area(&self) -> Size<i32, Logical> {
        self.work_area_at(self.active)
    }

    fn work_area_at(&self, index: usize) -> Size<i32, Logical> {
        self.area_above(index, self.keyboard_height)
    }

    fn avoids_overlay(&self, index: usize) -> bool {
        (self.hub_width > 0 || self.keyboard_height > self.shelf_reserve())
            && self.on_primary(index)
    }

    fn shelf_reserve(&self) -> i32 {
        if self.auto_hide_shelf {
            3
        } else {
            self.shelf_height
        }
    }

    fn area_above(&self, index: usize, height: i32) -> Size<i32, Logical> {
        let mut size = self.viewport_at(index);
        if self.on_primary(index) {
            size.w = (size.w - self.hub_width).max(1);
            size.h = (size.h - self.shelf_reserve().max(height)).max(1);
        }
        size
    }

    fn allowed_mode(&self, index: usize, surface: &ToplevelSurface, mut mode: Mode) -> Mode {
        mode.fullscreen &= fits(surface, self.viewport_at(index));
        let mut size = self.area_above(index, 0);
        size.h = (size.h - decoration_height(surface)).max(1);
        mode.maximized &= fits(surface, size);
        mode.snapped = mode.snapped.filter(|&right| {
            let width = if right {
                size.w - size.w / 2
            } else {
                size.w / 2
            };
            fits(surface, (width, size.h).into())
        });
        mode
    }

    pub fn strip(&self) -> Option<(bool, i32, usize, usize)> {
        let desk = &self.states[self.active];
        if !desk.is_strip() || self.compact(self.active) {
            return None;
        }
        let mut windows = desk.space.elements();
        let max = windows.len().checked_sub(2)?;
        let front = windows.next_back()?;
        let mode = front.user_data().get::<Placement>().unwrap().mode.get();
        if mode.fullscreen || mode.maximized {
            return None;
        }
        let vertical = desk.layout == Layout::Rows;
        let area = self.work_area();
        let length = if vertical { area.h } else { area.w };
        Some((vertical, (length / 2).max(1), desk.first_column, max))
    }

    fn tile_rule(&self, index: usize) -> Option<&TileRule> {
        let width = self.viewport_at(index).w;
        self.tile_rules
            .iter()
            .find(|rule| rule.widths.contains(&width))
    }

    fn slots(&self, index: usize, count: usize) -> Option<&[LayoutSlot]> {
        if self.states[index].layout != Layout::Tiled || self.compact(index) {
            return None;
        }
        let slots = &self.tile_rule(index)?.slots;
        (slots.len() == count && count != 0).then_some(slots)
    }

    fn tile(
        &self,
        index: usize,
        column: usize,
        count: usize,
        mode: Mode,
    ) -> Option<Rectangle<i32, Logical>> {
        if mode.fullscreen {
            return Some(Rectangle::from_size(self.viewport_at(index)));
        }
        if self.compact(index) || mode.maximized {
            return Some(Rectangle::from_size(self.work_area_at(index)));
        }
        let Size { w, h, .. } = self.work_area_at(index);
        let (x, width) = match self.states[index].layout {
            Layout::Floating => match mode.snapped? {
                false => (0, w / 2),
                true => (w / 2, w - w / 2),
            },
            _ if count == 1 => (0, w),
            Layout::Split if column == 0 => (0, w / 2),
            Layout::Split => (w / 2, w - w / 2),
            Layout::Tiled => {
                let (columns, gap) = self.tile_rule(index).map_or_else(
                    || ((count - 1).isqrt() + 1, 0),
                    |rule| (usize::from(rule.columns), i32::from(rule.gap)),
                );
                let min_height = crate::frame::HEIGHT + 1;
                let max_rows = (h / min_height).max(1) as usize;
                let columns = columns
                    .max(count.div_ceil(max_rows))
                    .min(count)
                    .min(w as usize);
                let rows = count.div_ceil(columns);
                let row = column / columns;
                let cells = columns.min(count - row * columns);
                let span = |length: i32, minimum: i32, parts: usize, part: usize| {
                    let parts = parts as i32;
                    let part = part as i32;
                    let gap = gap.min((length - minimum * parts).max(0) / (parts - 1).max(1));
                    let available = i64::from(length - gap * (parts - 1));
                    let edge = |i| (available * i64::from(i) / i64::from(parts)) as i32;
                    (edge(part) + gap * part, edge(part + 1) - edge(part))
                };
                let (x, width) = span(w, 1, cells, column % columns);
                let (y, height) = span(h, min_height, rows, row);
                return Some(Rectangle::new((x, y).into(), (width, height).into()));
            }
            Layout::Columns | Layout::Rows => {
                let vertical = self.states[index].layout == Layout::Rows;
                let length = if vertical { h } else { w };
                let offset = column as i32 - self.states[index].first_column as i32;
                let start = (offset * length).div_euclid(2);
                let span = ((offset + 1) * length).div_euclid(2) - start;
                if vertical {
                    return Some(Rectangle::new((0, start).into(), (w, span).into()));
                }
                (start, span)
            }
        };
        Some(Rectangle::new((x, 0).into(), (width, h).into()))
    }

    fn configure(&self, surface: &ToplevelSurface) {
        let (index, mode, size) = with_states(surface.wl_surface(), |states| {
            let initial = states.data_map.get_or_insert(InitialMode::default);
            match initial.saved.borrow().as_ref() {
                Some(saved) => (
                    self.desk_index(saved.workspace).unwrap_or(self.active),
                    Mode::from(saved),
                    saved.size,
                ),
                None => (self.active, initial.mode.get(), None),
            }
        });
        let count = self.states[index].space.elements().len();
        let mode = self.allowed_mode(index, surface, mode);
        let tile = self
            .slots(index, count + 1)
            .filter(|_| !mode.fullscreen && !mode.maximized)
            .and_then(|slots| {
                let area = self.work_area_at(index);
                let target = slot_rect(slots[count], area);
                let mut ids = [0; 16];
                for (id, window) in ids.iter_mut().zip(self.states[index].space.elements()) {
                    *id = window.user_data().get::<Placement>().unwrap().id.0;
                }
                ids[..count].sort_unstable();
                (slot_fits(surface, target)
                    && self.states[index].space.elements().all(|window| {
                        let id = window.user_data().get::<Placement>().unwrap().id.0;
                        let column = ids[..count].binary_search(&id).unwrap();
                        slot_fits(window.toplevel().unwrap(), slot_rect(slots[column], area))
                    }))
                .then_some(target)
            })
            .or_else(|| self.tile(index, count, count + 1, mode));
        let floating = size.map(|[w, h]| {
            self.floating_size(
                index,
                surface,
                self.client_area(index, surface).size,
                Some((w, h).into()),
            )
        });
        self.configure_size(
            index,
            surface,
            tile.map(|rect| rect.size),
            floating,
            mode.fullscreen,
        );
        surface.send_configure();
    }

    fn configure_size(
        &self,
        index: usize,
        surface: &ToplevelSurface,
        tile: Option<Size<i32, Logical>>,
        floating: Option<Size<i32, Logical>>,
        fullscreen: bool,
    ) {
        let (bounds, top) = if fullscreen {
            (self.viewport_at(index), 0)
        } else {
            let area = self.client_area(index, surface);
            (area.size, area.loc.y)
        };
        let tile = tile
            .map(|size| Size::from((size.w, (size.h - top).max(1))))
            .filter(|size| fits(surface, *size));
        surface.with_pending_state(|state| {
            state.bounds = Some(bounds);
            if fullscreen && tile.is_some() {
                state.states.set(xdg_toplevel::State::Fullscreen);
            } else {
                state.states.unset(xdg_toplevel::State::Fullscreen);
            }
            state.states.unset(xdg_toplevel::State::Resizing);
            state.size = tile.or(floating);
            if !fullscreen && tile.is_some_and(|size| size == bounds) {
                state.states.set(xdg_toplevel::State::Maximized);
            } else {
                state.states.unset(xdg_toplevel::State::Maximized);
            }
            for edge in [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledRight,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
            ] {
                if tile.is_some_and(|size| size != bounds) {
                    state.states.set(edge);
                } else {
                    state.states.unset(edge);
                }
            }
        });
    }

    pub fn origin(&self, window: &Window) -> Point<i32, Logical> {
        window.user_data().get::<Placement>().unwrap().origin.get()
    }

    fn saved_window(&self, index: usize, window: &Window, app: String) -> SavedWindow {
        let placement = window.user_data().get::<Placement>().unwrap();
        let mode = placement.mode.get();
        let origin = placement.floating_origin.get();
        SavedWindow {
            app,
            workspace: self.desks[index].0,
            position: [origin.x, origin.y],
            size: placement.floating_size.get().map(|size| [size.w, size.h]),
            maximized: mode.maximized,
            fullscreen: mode.fullscreen,
            snapped: mode.snapped,
            minimized: self.states[index].minimized.contains(window),
        }
    }

    pub(crate) fn windows(&self, index: usize) -> impl Iterator<Item = &Window> {
        self.states[index]
            .space
            .elements()
            .rev()
            .chain(self.states[index].minimized.iter().rev())
    }

    pub(crate) fn locate(&self, id: WindowId) -> Option<(usize, Window)> {
        (0..self.states.len()).find_map(|index| {
            self.windows(index)
                .find(|w| w.user_data().get::<Placement>().unwrap().id == id)
                .map(|w| (index, w.clone()))
        })
    }

    fn ordered_ids(&self, index: usize) -> Vec<u32> {
        let mut ids: Vec<_> = self.states[index]
            .space
            .elements()
            .map(|w| w.user_data().get::<Placement>().unwrap().id.0)
            .collect();
        ids.sort_unstable();
        ids
    }

    fn client_area(&self, index: usize, surface: &ToplevelSurface) -> Rectangle<i32, Logical> {
        let area = self.work_area_at(index);
        let top = decoration_height(surface);
        Rectangle::new((0, top).into(), (area.w, (area.h - top).max(1)).into())
    }

    fn compact_origin(
        area: Rectangle<i32, Logical>,
        actual: Size<i32, Logical>,
    ) -> Point<i32, Logical> {
        (
            area.loc.x + (area.size.w - actual.w).max(0) / 2,
            area.loc.y + (area.size.h - actual.h).max(0) / 2,
        )
            .into()
    }

    fn floating_size(
        &self,
        index: usize,
        surface: &ToplevelSurface,
        mut area: Size<i32, Logical>,
        preferred: Option<Size<i32, Logical>>,
    ) -> Size<i32, Logical> {
        let limits = with_states(surface.wl_surface(), |states| {
            *states.cached_state.get::<SurfaceCachedState>().current()
        });
        if self.keyboard_height > self.shelf_reserve() && self.on_primary(index) {
            let normal = self.area_above(index, 0).h - decoration_height(surface);
            area.h = area.h.max(limits.min_size.h.min(normal));
        }
        let clamp = |value: i32, min: i32, max: i32, available: i32| {
            let cap = if max > 0 {
                available.min(max)
            } else {
                available
            };
            value.clamp(min.max(1).min(cap), cap)
        };
        let size = preferred.unwrap_or_else(|| (area.w * 3 / 4, area.h * 3 / 4).into());
        (
            clamp(size.w, limits.min_size.w, limits.max_size.w, area.w),
            clamp(size.h, limits.min_size.h, limits.max_size.h, area.h),
        )
            .into()
    }

    fn constrain(
        area: Rectangle<i32, Logical>,
        origin: Point<i32, Logical>,
        size: Size<i32, Logical>,
    ) -> Point<i32, Logical> {
        (
            origin.x.clamp(0, (area.size.w - size.w).max(0)),
            origin
                .y
                .clamp(area.loc.y, area.loc.y + (area.size.h - size.h).max(0)),
        )
            .into()
    }

    pub fn is_fullscreen(&self, window: &Window) -> bool {
        window
            .user_data()
            .get::<Placement>()
            .unwrap()
            .mode
            .get()
            .fullscreen
    }

    pub fn front_fullscreen(&self) -> bool {
        self.space()
            .elements()
            .next_back()
            .is_some_and(|w| self.is_fullscreen(w))
    }

    pub(crate) fn needs_raise(&self, window: &Window) -> bool {
        // An explicit focus also releases a restored strip's scroll anchor.
        !self.states.iter().any(|desk| {
            desk.restore_column.is_none() && desk.space.elements().next_back() == Some(window)
        })
    }

    fn mapped_index(&self, window: &Window) -> Option<usize> {
        self.states
            .iter()
            .position(|desk| desk.space.element_location(window).is_some())
    }

    pub fn snapped(&self, window: &Window) -> Option<bool> {
        let index = self.mapped_index(window)?;
        let mode = window.user_data().get::<Placement>().unwrap().mode.get();
        if self.compact(index)
            || self.states[index].layout != Layout::Floating
            || mode.maximized
            || mode.fullscreen
        {
            return None;
        }
        mode.snapped
    }

    pub fn can_maximize(&self, window: &Window) -> bool {
        self.mapped_index(window)
            .is_some_and(|index| self.can_maximize_at(index, window))
    }

    fn can_maximize_at(&self, index: usize, window: &Window) -> bool {
        let surface = window.toplevel().unwrap();
        !self.compact(index)
            && !self.is_fullscreen(window)
            && (self.states[index].layout == Layout::Floating
                || self.states[index].space.elements().len() > 1)
            && fits(surface, self.client_area(index, surface).size)
    }

    pub fn can_fullscreen(&self, window: &Window) -> bool {
        self.mapped_index(window)
            .is_some_and(|index| fits(window.toplevel().unwrap(), self.viewport_at(index)))
    }

    pub fn can_snap(&self, window: &Window, right: bool) -> bool {
        let Some(index) = self.mapped_index(window) else {
            return false;
        };
        if self.compact(index)
            || self.states[index].layout != Layout::Floating
            || self.is_fullscreen(window)
        {
            return false;
        }
        let surface = window.toplevel().unwrap();
        let size = self.client_area(index, surface).size;
        let width = if right {
            size.w - size.w / 2
        } else {
            size.w / 2
        };
        fits(surface, (width, size.h).into())
    }

    pub fn can_float(&self, window: &Window) -> bool {
        self.floating_index(window).is_some()
    }

    fn floating_index(&self, window: &Window) -> Option<usize> {
        let index = self.mapped_index(window)?;
        let mode = window.user_data().get::<Placement>().unwrap().mode.get();
        self.tile(index, 0, 1, mode).is_none().then_some(index)
    }

    pub fn can_resize(&self, window: &Window) -> bool {
        self.can_float(window) && fits(window.toplevel().unwrap(), window.geometry().size)
    }

    pub(crate) fn undo_drag(&mut self, window: Window, start: DragStart) {
        let Some(index) = self.floating_index(&window) else {
            return;
        };
        if self.states[index].space.elements().next_back() != Some(&window) {
            return;
        }
        let placement = window.user_data().get::<Placement>().unwrap();
        placement.mode.set(start.mode);
        placement.floating_origin.set(start.origin);
        placement.floating_size.set(start.size);
        if let Some(group) = start.group {
            self.states[index].restore_group(group);
        }
        self.mode_changed(index, window);
    }

    pub fn move_floating(&mut self, window: &Window, origin: Point<i32, Logical>) -> bool {
        let Some(index) = self.floating_index(window) else {
            return false;
        };
        if self.states[index].space.elements().next_back() != Some(window) {
            return false;
        }
        let placement = window.user_data().get::<Placement>().unwrap();
        let area = self.client_area(index, window.toplevel().unwrap());
        let size = if tiled(window.toplevel().unwrap()) {
            self.floating_size(
                index,
                window.toplevel().unwrap(),
                area.size,
                placement.floating_size.get(),
            )
        } else {
            window.geometry().size
        };
        let origin = Self::constrain(area, origin, size);
        placement.resize.set(None);
        placement.floating_origin.set(origin - area.loc);
        placement.direct.set(true);
        placement.origin.set(origin);
        self.changed = true;
        self.states[index]
            .space
            .map_element(window.clone(), origin, false);
        true
    }

    pub fn decoration_changed(&mut self, window: &Window) {
        if let Some(index) = self.mapped_index(window) {
            self.layout(index);
        }
    }

    pub fn resize_floating(
        &mut self,
        window: &Window,
        rect: Rectangle<i32, Logical>,
        edge: ResizeEdge,
        finished: bool,
    ) -> bool {
        let Some(index) = self.floating_index(window) else {
            return false;
        };
        if edge == ResizeEdge::None {
            return false;
        }
        let surface = window.toplevel().unwrap();
        let area = self.client_area(index, surface);
        let limits = with_states(surface.wl_surface(), |states| {
            *states.cached_state.get::<SurfaceCachedState>().current()
        });
        let left = matches!(
            edge,
            ResizeEdge::Left | ResizeEdge::TopLeft | ResizeEdge::BottomLeft
        );
        let top = matches!(
            edge,
            ResizeEdge::Top | ResizeEdge::TopLeft | ResizeEdge::TopRight
        );
        let right = rect.loc.x + rect.size.w;
        let bottom = rect.loc.y + rect.size.h;
        let clamp = |value: i32, min: i32, max: i32, available: i32| {
            let cap = if max > 0 {
                available.min(max)
            } else {
                available
            }
            .max(1);
            value.clamp(min.min(cap), cap)
        };
        let size = Size::from((
            clamp(
                rect.size.w,
                limits.min_size.w.max(min_resize_width(area.loc.y)),
                limits.max_size.w,
                if left {
                    right.min(area.size.w)
                } else {
                    area.size.w - rect.loc.x
                },
            ),
            clamp(
                rect.size.h,
                limits.min_size.h.max(64),
                limits.max_size.h,
                if top {
                    (bottom - area.loc.y).min(area.size.h)
                } else {
                    area.loc.y + area.size.h - rect.loc.y
                },
            ),
        ));
        let origin = Self::constrain(
            area,
            (
                if left { right - size.w } else { rect.loc.x },
                if top { bottom - size.h } else { rect.loc.y },
            )
                .into(),
            size,
        );
        let placement = window.user_data().get::<Placement>().unwrap();
        placement.floating_origin.set(origin - area.loc);
        placement.floating_size.set(Some(size));
        surface.with_pending_state(|state| {
            state.size = Some(size);
            if finished {
                state.states.unset(xdg_toplevel::State::Resizing);
            } else {
                state.states.set(xdg_toplevel::State::Resizing);
            }
        });
        let serial = if finished {
            Some(surface.send_configure())
        } else {
            surface.send_pending_configure();
            None
        };
        self.changed = true;
        placement.resize.set(Some(Resize {
            left,
            top,
            finished: serial,
        }));
        true
    }

    pub fn window_committed(&mut self, window: &Window) {
        let placement = window.user_data().get::<Placement>().unwrap();
        let Some(index) = self.mapped_index(window) else {
            return;
        };
        self.refresh_suggestion(index);
        if let Some(group) = self.states[index].group(placement.id) {
            return self.group_committed(index, window, group);
        }
        let surface = window.toplevel().unwrap();
        let mode = placement.mode.get();
        if !mode.fullscreen && self.compact(index) {
            let origin =
                Self::compact_origin(self.client_area(index, surface), window.geometry().size);
            if placement.origin.replace(origin) != origin {
                self.reposition(index, window, origin);
            }
            return;
        }
        if let Some((slot, previous)) = placement.slot_fit.get()
            && slot_fits(surface, slot_rect(slot, self.work_area_at(index))) != previous
        {
            self.layout(index);
            self.changed = true;
            return;
        }
        if self.tile(index, 0, 1, mode).is_some() || tiled(surface) {
            return;
        }
        let area = self.client_area(index, surface);
        let size = window.geometry().size;
        let previous_size = placement.floating_size.get();
        let mut origin = placement.floating_origin.get() + area.loc;
        if let Some(resize) = placement.resize.get() {
            placement.direct.set(true);
            let target = placement.floating_size.get().unwrap();
            if resize.left {
                origin.x += target.w - size.w;
            }
            if resize.top {
                origin.y += target.h - size.h;
            }
            if let Some(serial) = resize.finished
                && with_states(surface.wl_surface(), |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .current_serial
                        .is_some_and(|current| current >= serial)
                })
            {
                placement.resize.set(None);
                placement
                    .floating_origin
                    .set(Self::constrain(area, origin, size) - area.loc);
                placement.floating_size.set(Some(size));
            }
        } else {
            // A zero-size configure lets the client restore its own geometry first.
            let unchanged = placement
                .restore_from
                .take()
                .is_some_and(|old| size == old || size == area.size);
            let preferred = placement.floating_size.get();
            let target = self.floating_size(
                index,
                surface,
                area.size,
                preferred.or_else(|| (!unchanged).then_some(size)),
            );
            if unchanged || size.w > area.size.w || size.h > area.size.h {
                if unchanged && preferred.is_none() {
                    placement.floating_size.set(Some(target));
                }
                if size != target {
                    surface.with_pending_state(|state| state.size = Some(target));
                    surface.send_pending_configure();
                }
            } else if preferred.is_none()
                || (size != target
                    && !self.avoids_overlay(index)
                    && surface.current_state().size
                        == surface.with_pending_state(|state| state.size))
            {
                placement.floating_size.set(Some(size));
            }
        }
        let origin = Self::constrain(area, origin, size);
        self.changed |= previous_size != placement.floating_size.get();
        if placement.origin.replace(origin) != origin {
            self.reposition(index, window, origin);
        }
    }

    fn presented_origin(&self, index: usize, origin: Point<i32, Logical>) -> Point<i32, Logical> {
        if index == self.active {
            origin + self.slide.offset_presented()
        } else {
            origin
        }
    }

    fn reposition(&mut self, index: usize, window: &Window, origin: Point<i32, Logical>) {
        let origin = self.presented_origin(index, origin);
        // map_element raises the window; restore the windows above it.
        let space = &mut self.states[index].space;
        let above: Vec<_> = space
            .elements()
            .rev()
            .take_while(|w| *w != window)
            .cloned()
            .collect();
        space.map_element(window.clone(), origin, false);
        for other in above.into_iter().rev() {
            space.raise_element(&other, false);
        }
    }

    fn layout(&mut self, index: usize) {
        let mut windows: Vec<_> = self.states[index].space.elements().cloned().collect();
        let ids = self.ordered_ids(index);
        let area = self.work_area_at(index);
        let compact = self.compact(index);
        let desk = &mut self.states[index];
        if compact || desk.layout != Layout::Floating {
            desk.groups.clear();
            desk.pending_groups.clear();
        } else {
            desk.layout_groups(&mut windows, area);
        }
        if desk.is_strip() {
            let max = ids.len().saturating_sub(2);
            if let Some(first) = desk.restore_column {
                desk.first_column = first.min(max);
            } else if let Some(top) = windows.last() {
                let column = ids
                    .binary_search(&top.user_data().get::<Placement>().unwrap().id.0)
                    .unwrap();
                desk.first_column = desk
                    .first_column
                    .clamp(column.saturating_sub(1), column.min(max));
            } else {
                desk.first_column = 0;
            }
        }
        let slots = self.slots(index, ids.len());
        let mut use_slots = slots.is_some();
        for window in &windows {
            let placement = window.user_data().get::<Placement>().unwrap();
            placement.slot_fit.set(slots.map(|slots| {
                let slot = slots[ids.binary_search(&placement.id.0).unwrap()];
                let valid = slot_fits(window.toplevel().unwrap(), slot_rect(slot, area));
                use_slots &= valid;
                (slot, valid)
            }));
        }
        for window in windows {
            let placement = window.user_data().get::<Placement>().unwrap();
            placement.use_slot.set(use_slots);
            self.layout_window(index, window, &ids, false);
        }
        self.refresh_suggestion(index);
    }

    fn mode_changed(&mut self, index: usize, window: Window) {
        self.changed = true;
        let id = window.user_data().get::<Placement>().unwrap().id;
        if self.states[index].group(id).is_some() {
            self.layout(index);
        } else {
            let ids = self.ordered_ids(index);
            self.layout_window(index, window, &ids, true);
            self.refresh_suggestion(index);
        }
    }

    fn layout_window(&mut self, index: usize, window: Window, ids: &[u32], force_configure: bool) {
        let placement = window.user_data().get::<Placement>().unwrap();
        let column = ids.binary_search(&placement.id.0);
        let group = self.states[index].group(placement.id);
        if group.is_none() {
            placement.mode.set(self.allowed_mode(
                index,
                window.toplevel().unwrap(),
                placement.mode.get(),
            ));
        }
        let mode = placement.mode.get();
        let tile = group
            .map(|group| group.rect(placement.id, self.work_area_at(index).h))
            .or_else(|| {
                placement
                    .layout_slot()
                    .map(|slot| slot_rect(slot, self.work_area_at(index)))
            })
            .or_else(|| {
                self.tile(
                    index,
                    column.unwrap_or_else(|i| i),
                    ids.len() + usize::from(column.is_err()),
                    mode,
                )
            });
        let surface = window.toplevel().unwrap();
        let area = self.client_area(index, surface);
        let actual = window.geometry().size;
        let preferred = placement.floating_size.get();
        let floating = if tile.is_none() && preferred.is_none() && tiled(surface) {
            placement.restore_from.set(Some(actual));
            None
        } else {
            if tile.is_some() {
                placement.restore_from.set(None);
            }
            let size = self.floating_size(index, surface, area.size, preferred.or(Some(actual)));
            if tile.is_none() && preferred.is_none() && size != actual && self.avoids_overlay(index)
            {
                placement.floating_size.set(Some(actual));
            }
            (preferred.is_some() || size != actual).then_some(size)
        };
        let origin = if mode.fullscreen {
            (0, 0).into()
        } else if self.compact(index) {
            Self::compact_origin(area, actual)
        } else if let Some(rect) = tile {
            rect.loc + area.loc
        } else {
            Self::constrain(
                area,
                placement.floating_origin.get() + area.loc,
                floating.unwrap_or(actual),
            )
        };
        placement.origin.set(origin);
        placement.resize.set(None);
        self.configure_size(
            index,
            surface,
            tile.map(|rect| rect.size),
            floating,
            mode.fullscreen,
        );
        if force_configure {
            surface.send_configure();
        } else {
            surface.send_pending_configure();
        }
        if column.is_ok() {
            if force_configure {
                self.reposition(index, &window, origin);
            } else {
                let origin = self.presented_origin(index, origin);
                self.states[index].space.map_element(window, origin, false);
            }
        }
    }

    pub fn resize(&mut self, output: &Output, shell_height: Option<i32>) {
        let viewport = crate::occlusion::usable(output).size;
        let shelf_height = shell_height.map_or(80, |h| (80 * viewport.h + h - 1) / h);
        if self.viewport == viewport && self.shelf_height == shelf_height {
            return;
        }
        self.shelf_height = shelf_height;
        self.viewport = viewport;
        self.layout_primary();
    }

    pub fn set_keyboard_height(&mut self, height: i32) {
        let height = height.max(0);
        let previous = self.keyboard_height;
        self.keyboard_height = height;
        if previous.max(self.shelf_reserve()) != height.max(self.shelf_reserve()) {
            self.layout_primary();
        }
    }

    fn layout_primary(&mut self) {
        self.changed = true;
        for index in 0..self.states.len() {
            if self.on_primary(index) {
                self.layout(index);
            }
        }
    }

    pub fn active_id(&self) -> WorkspaceId {
        self.desks[self.active].0
    }

    pub fn space(&self) -> &Space<Window> {
        &self.states[self.active].space
    }

    pub fn space_mut(&mut self) -> &mut Space<Window> {
        &mut self.states[self.active].space
    }

    pub fn find(&self, surface: &WlSurface) -> Option<Window> {
        self.find_surface(surface).map(|(_, window)| window)
    }

    pub(crate) fn find_surface(&self, surface: &WlSurface) -> Option<(usize, Window)> {
        (0..self.states.len()).find_map(|index| {
            self.windows(index)
                .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
                .map(|window| (index, window.clone()))
        })
    }
}

impl State {
    pub(crate) fn visible_work_area(&self) -> Size<i32, Logical> {
        let mut work = self.wm.work_area();
        if !self.desktop.shelf_hidden && self.desktop.keyboard_height == 0 {
            work.h = work
                .h
                .min((self.wm.viewport.h - self.wm.shelf_height).max(1));
        }
        work
    }

    pub(crate) fn apply_policy(&mut self, compact: Option<bool>, hub_width: i32) {
        let rules = || {
            self.supported_components()
                .filter_map(|component| match &component.entry {
                    Entry::Layout {
                        columns,
                        gap,
                        slots,
                    } => Some((component.widths(), *columns, *gap, slots)),
                    _ => None,
                })
        };
        let grid_changed = self
            .wm
            .tile_rules
            .iter()
            .map(|rule| (rule.widths.clone(), rule.columns, rule.gap, &rule.slots))
            .ne(rules());
        if grid_changed {
            self.wm.tile_rules = rules()
                .map(|(widths, columns, gap, slots)| TileRule {
                    widths,
                    columns,
                    gap,
                    slots: slots.clone(),
                })
                .collect();
        }
        let primary_changed = self.wm.compact_override != compact
            || self.wm.hub_width != hub_width
            || self.wm.auto_hide_shelf != self.desktop.settings.auto_hide_shelf;
        self.wm.auto_hide_shelf = self.desktop.settings.auto_hide_shelf;
        self.wm.hub_width = hub_width;
        self.wm.compact_override = compact;
        if !grid_changed && !primary_changed {
            return;
        }
        for index in 0..self.wm.states.len() {
            if (grid_changed && self.wm.states[index].layout == Layout::Tiled)
                || (primary_changed && self.wm.on_primary(index))
            {
                self.wm.layout(index);
                self.wm.changed = true;
            }
        }
    }

    pub(crate) fn focused_window_id(&self) -> Option<WindowId> {
        self.seat
            .get_keyboard()
            .unwrap()
            .current_focus()
            .and_then(|surface| self.wm.find(&surface))
            .map(|window| window.user_data().get::<Placement>().unwrap().id)
    }

    fn desktop_id(&self, id: &str) -> Option<&str> {
        if id.is_empty() || id.len() > 255 {
            return None;
        }
        let apps = &self.catalog;
        if let Some(app) = apps
            .iter()
            .find(|app| app.id == id || app.id.strip_suffix(".desktop") == Some(id))
        {
            return Some(&app.id);
        }
        let mut matches = apps.iter().filter(|app| {
            app.id
                .strip_suffix(".desktop")
                .unwrap_or(&app.id)
                .eq_ignore_ascii_case(id)
                || app
                    .startup_class
                    .as_ref()
                    .is_some_and(|class| class.eq_ignore_ascii_case(id))
        });
        let app = matches.next()?;
        matches.next().is_none().then_some(&app.id)
    }

    fn window_app(&self, surface: &ToplevelSurface) -> Option<String> {
        with_states(surface.wl_surface(), |states| {
            let data = states
                .data_map
                .get::<XdgToplevelSurfaceData>()?
                .lock()
                .unwrap();
            self.desktop_id(data.app_id.as_deref()?).map(str::to_owned)
        })
    }

    pub(crate) fn sync_sessions(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        for index in 0..self.wm.desks.len() {
            for window in self.wm.windows(index) {
                self.sessions.update(
                    window.toplevel().unwrap().wl_surface(),
                    self.wm.saved_window(index, window, String::new()),
                );
            }
        }
    }

    fn saved_windows_on(&self, index: usize) -> impl Iterator<Item = (u32, SavedWindow)> + '_ {
        self.wm.windows(index).filter_map(move |window| {
            Some((
                window.user_data().get::<Placement>().unwrap().id.0,
                self.wm
                    .saved_window(index, window, self.window_app(window.toplevel()?)?),
            ))
        })
    }

    fn pending_login_windows(&self) -> impl Iterator<Item = &SavedWindow> {
        // A template launch that never maps must not be retried at login.
        self.restore_windows.iter().filter(|window| {
            self.wm
                .restoring_desk
                .is_none_or(|(id, _)| window.workspace != id)
        })
    }

    pub fn saved_windows(&self) -> Vec<SavedWindow> {
        (0..self.wm.desks.len())
            .flat_map(|index| {
                let desk = &self.wm.states[index];
                let mut windows: Vec<_> = self.saved_windows_on(index).collect();
                if desk.is_strip() {
                    windows.extend(
                        desk.pending_ids.iter().copied().zip(
                            self.pending_login_windows()
                                .filter(|saved| saved.workspace == self.wm.desks[index].0)
                                .cloned(),
                        ),
                    );
                    windows.sort_unstable_by_key(|(id, _)| *id);
                }
                windows.into_iter().map(|(_, saved)| saved)
            })
            .chain(
                self.pending_login_windows()
                    .filter(|window| {
                        self.wm.desk_index(window.workspace).is_some_and(|index| {
                            let desk = &self.wm.states[index];
                            !desk.is_strip() || desk.pending_ids.is_empty()
                        })
                    })
                    .cloned(),
            )
            .take(48)
            .collect()
    }

    pub fn session(&self) -> Session {
        let scope = self.wm.scope;
        let mut displays = vec![crate::outputs::model(
            &self.output,
            scope.display,
            self.wm.kind,
            self.wm.active_id(),
        )];
        displays.extend(self.extra.models());
        let focus = self.focused_window_id();
        let workspaces = self
            .wm
            .desks
            .iter()
            .enumerate()
            .map(|(index, &(id, ref name))| {
                let windows = self
                    .wm
                    .windows(index)
                    .map(|window| {
                        let placement = window.user_data().get::<Placement>().unwrap();
                        let id = placement.id;
                        let partner = self.snap_partner(id);
                        let can_maximize = self.wm.can_maximize_at(index, window);
                        let minimized = self.wm.states[index]
                            .space
                            .element_location(window)
                            .is_none();
                        let surface = window.toplevel().unwrap();
                        let geometry = (self.desktop.page == Page::Overview && !minimized)
                            .then(|| (window.geometry().size, decoration_height(surface)));
                        with_states(surface.wl_surface(), |states| {
                            let data = states
                                .data_map
                                .get::<XdgToplevelSurfaceData>()
                                .unwrap()
                                .lock()
                                .unwrap();
                            let title = data
                                .title
                                .as_ref()
                                .or(data.app_id.as_ref())
                                .map(|text| text.chars().take(80).collect())
                                .unwrap_or_else(|| format!("Window {}", id.0));
                            let app_id = data
                                .app_id
                                .as_ref()
                                .filter(|id| !id.is_empty() && id.len() <= 255)
                                .cloned();
                            let bounds = geometry.map(|(actual, top)| {
                                if placement.mode.get().fullscreen {
                                    return [0, 0, 10_000, 10_000];
                                }
                                let area = self.wm.work_area_at(index);
                                let origin = placement.origin.get();
                                let size = data
                                    .current_server_state()
                                    .size
                                    .filter(|size| Some(*size) != data.current.size)
                                    .unwrap_or(actual);
                                let unit = |value: i32, span: i32| {
                                    (i64::from(value) * 10_000 / i64::from(span.max(1))) as i32
                                };
                                [
                                    unit(origin.x, area.w),
                                    unit(origin.y - top, area.h),
                                    unit(size.w, area.w),
                                    unit(size.h + top, area.h),
                                ]
                            });
                            model::Window {
                                id,
                                identifier: String::new(),
                                title,
                                desktop_id: app_id
                                    .as_deref()
                                    .and_then(|id| self.desktop_id(id))
                                    .map(str::to_owned),
                                app_id,
                                maximized: placement.mode.get().maximized,
                                minimized,
                                fullscreen: placement.mode.get().fullscreen,
                                can_maximize,
                                partner,
                                bounds,
                            }
                        })
                    })
                    .collect();
                Workspace {
                    id,
                    name: name.clone(),
                    layout: (!self.wm.compact(index)).then_some(self.wm.states[index].layout),
                    windows,
                }
            })
            .collect();
        Session {
            id: scope.session,
            displays,
            seats: std::iter::once(model::Seat {
                id: scope.seat,
                display: scope.display,
                focus,
            })
            .chain(
                self.remote
                    .as_ref()
                    .filter(|_| !self.desktop.rdp_session)
                    .map(|r| r.model()),
            )
            .collect(),
            workspaces,
        }
    }

    fn desks_changed(&mut self) {
        self.wm.changed = true;
        self.redraw = true;
    }

    pub fn create_desk(&mut self, name: String) {
        if let Some(id) = self.wm.add_desk(name) {
            self.activate_workspace(id);
        }
    }

    fn saved_desks_changed(&mut self) {
        if let Some(writer) = &self.writer {
            writer.submit_data(&self.desktop.settings, &self.library);
        }
        self.desktop.message = None;
        self.wm.changed = true;
    }

    fn desk_error(&mut self, message: &str) {
        self.desktop.message = Some(message.into());
        self.wm.changed = true;
    }

    pub(crate) fn save_desk(&mut self) {
        if self.library.desks.len() >= 6 {
            return self.desk_error("Delete a saved desk first");
        }
        let index = self.wm.active;
        let mut windows: Vec<_> = self.saved_windows_on(index).take(13).collect();
        if windows.is_empty() {
            return self.desk_error("No supported apps on this desk");
        }
        if windows.len() > 12 {
            return self.desk_error("A saved desk can have up to 12 windows");
        }
        let layout = self.wm.states[index].layout;
        if layout != Layout::Floating {
            windows.sort_unstable_by_key(|(id, _)| *id);
        }
        self.library.desks.push(DeskTemplate {
            name: self.wm.desks[index].1.clone(),
            layout,
            groups: self.wm.states[index]
                .groups
                .iter()
                .filter_map(|g| g.saved(&windows))
                .collect(),
            windows: windows
                .into_iter()
                .map(|(_, mut window)| {
                    window.size = window
                        .size
                        .filter(|size| size.iter().all(|n| (1..=16_384).contains(n)));
                    window
                })
                .collect(),
        });
        self.saved_desks_changed();
    }

    pub(crate) fn delete_saved_desk(&mut self, index: usize) {
        if index >= self.library.desks.len() {
            return self.desk_error("Saved desk no longer available");
        }
        self.library.desks.remove(index);
        self.saved_desks_changed();
    }

    pub(crate) fn restore_desk(&mut self, index: usize) {
        let Some(template) = self.library.desks.get(index) else {
            return self.desk_error("Saved desk no longer available");
        };
        if self.wm.desks.len() >= MAX_DESKS {
            return self.desk_error("Close a desk before restoring another");
        }
        let Some(service) = self.service.as_ref().filter(|_| self.desktop.can_launch) else {
            return self.desk_error("Desktop service unavailable");
        };
        let mut windows: Vec<_> = template
            .windows
            .iter()
            .cloned()
            .enumerate()
            .filter(|(_, window)| self.catalog.iter().any(|app| app.id == window.app))
            .collect();
        if windows.is_empty() {
            return self.desk_error("None of the saved apps are available");
        }
        windows.retain(|(_, window)| {
            !self
                .pending_login_windows()
                .any(|login| login.app == window.app)
                && service
                    .try_send(Request::Launch {
                        id: window.app.clone(),
                        pen_only: self.desktop.settings.pen_only,
                    })
                    .is_ok()
        });
        if windows.is_empty() {
            return self.desk_error("Could not launch the saved apps");
        }
        let partial = windows.len() != template.windows.len();
        let Some(id) = self.wm.add_desk(template.name.clone()) else {
            return self.desk_error("Could not create a desk");
        };
        let index = self.wm.desks.len() - 1;
        let desk = &mut self.wm.states[index];
        desk.layout = template.layout;
        let start = self.wm.next_window;
        self.wm.next_window += windows.len() as u32;
        desk.pending_ids.extend(start..self.wm.next_window);
        if template.layout == Layout::Floating {
            // Floating windows are saved front to back, unlike tiled slots.
            desk.pending_ids.reverse();
        }
        for &(members, ratio) in &template.groups {
            let [Some(left), Some(right)] =
                members.map(|slot| windows.iter().position(|(i, _)| *i == slot))
            else {
                continue;
            };
            desk.pending_groups.push(SnapGroup::split(
                [left, right].map(|i| WindowId(desk.pending_ids[i])),
                i32::from(ratio),
                10_000,
            ));
        }
        self.activate(index);
        self.wm.restoring_desk = Some((id, Instant::now() + Duration::from_secs(5)));
        self.restore_windows
            .extend(windows.into_iter().map(|(_, mut window)| {
                window.workspace = id;
                window
            }));
        if partial {
            self.desk_error("Some saved apps could not be opened");
        }
    }

    fn cancel_desk_restore(&mut self) {
        if let Some((id, _)) = self.wm.restoring_desk.take() {
            self.restore_windows.retain(|window| window.workspace != id);
            self.wm.states[self.wm.active].pending_ids.clear();
            self.wm.states[self.wm.active].pending_groups.clear();
        }
    }

    pub fn rename_desk(&mut self, id: WorkspaceId, name: String) {
        let name = name.trim();
        if let Some(index) = self.wm.desk_index(id)
            && !name.is_empty()
            && name.chars().count() <= 40
            && !name.chars().any(char::is_control)
            && self.wm.desks[index].1 != name
        {
            let old = std::mem::replace(&mut self.wm.desks[index].1, name.to_owned());
            self.wm.undo = Some(Undo::Rename(id, old));
            self.desks_changed();
        }
    }

    pub fn reorder_desk(&mut self, id: WorkspaceId, index: usize) {
        let Some(old) = self.wm.desk_index(id) else {
            return;
        };
        if index >= self.wm.desks.len() || old == index {
            return;
        }
        self.cancel_touches();
        self.wm.reset_slide();
        self.wm.undo = Some(Undo::Reorder(id, old));
        let active = self.wm.active_id();
        let desk = self.wm.desks.remove(old);
        let state = self.wm.states.remove(old);
        self.wm.desks.insert(index, desk);
        self.wm.states.insert(index, state);
        self.wm.active = self.wm.desk_index(active).unwrap();
        self.desks_changed();
    }

    pub fn remove_desk(&mut self, id: WorkspaceId) {
        let Some(index) = self.wm.desk_index(id) else {
            return;
        };
        if self.extra.has_desk(id) {
            return;
        }
        let removing_active = index == self.wm.active;
        let target = if removing_active {
            let Some(&(target, _)) = self
                .wm
                .desks
                .iter()
                .enumerate()
                .filter(|(_, (key, _))| *key != id && !self.extra.has_desk(*key))
                .min_by_key(|(i, _)| i.abs_diff(index))
                .map(|(_, desk)| desk)
            else {
                return;
            };
            target
        } else {
            self.wm.active_id()
        };
        self.cancel_touches();
        self.wm.reset_slide();
        let focus = self.focused_window_id();
        if removing_active {
            self.leave_primary();
            self.wm.space_mut().unmap_output(&self.output);
            self.wm.space_mut().refresh();
        }
        let desk = self.wm.desks.remove(index);
        let mut removed = self.wm.states.remove(index);
        self.wm
            .suggestion
            .take_if(|suggestion| suggestion.desk == id);
        self.wm.active = self.wm.desk_index(target).unwrap();
        if removing_active {
            self.wm.space_mut().map_output(&self.output, (0, 0));
        }
        self.wm.undo = Some(Undo::Merge(RemovedDesk {
            desk,
            index,
            layout: removed.layout,
            groups: removed.groups,
            first_column: removed.first_column,
            target,
            active: removing_active,
            focus,
            windows: removed
                .space
                .elements()
                .map(|w| (w, false))
                .chain(removed.minimized.iter().map(|w| (w, true)))
                .map(|(w, minimized)| {
                    (w.user_data().get::<Placement>().unwrap().clone(), minimized)
                })
                .collect(),
        }));
        let windows: Vec<_> = removed.space.elements().cloned().collect();
        for window in windows {
            removed.space.unmap_elem(&window);
            let origin = self.wm.origin(&window);
            self.wm.space_mut().map_element(window, origin, false);
        }
        self.wm.states[self.wm.active]
            .minimized
            .append(&mut removed.minimized);
        self.wm.layout(self.wm.active);
        if self.windows_visible() {
            self.restore_desk_focus(focus);
        }
        self.sync_sessions();
        self.desks_changed();
    }

    fn restore_desk_focus(&mut self, focus: Option<WindowId>) {
        let window = focus
            .and_then(|id| self.wm.locate(id))
            .filter(|(i, w)| {
                self.is_local_desk(*i) && self.wm.states[*i].space.element_location(w).is_some()
            })
            .map(|(_, w)| w)
            .or_else(|| self.wm.space().elements().next_back().cloned());
        self.focus(window);
    }

    fn undo_merge(&mut self, removed: RemovedDesk) {
        let Some(target) = self.wm.desk_index(removed.target) else {
            return;
        };
        if self.wm.desks.len() >= MAX_DESKS
            || removed.index > self.wm.desks.len()
            || self.wm.desk_index(removed.desk.0).is_some()
            || self.extra.has_desk(removed.target)
            || self.extra.has_desk(removed.desk.0)
        {
            return;
        }
        self.cancel_touches();
        self.wm.reset_slide();
        let active = self.wm.active_id();
        let switch = removed.active && active == removed.target;
        if switch {
            self.leave_primary();
            self.wm.space_mut().unmap_output(&self.output);
            self.wm.space_mut().refresh();
        } else if self
            .focused_window_id()
            .is_some_and(|id| removed.windows.iter().any(|(p, _)| p.id == id))
        {
            self.focus(None);
        }
        let mut desk = Desk::new(removed.layout);
        desk.first_column = removed.first_column;
        desk.groups = removed.groups;
        for (saved, minimized) in removed.windows {
            let Some((_, window)) = self.wm.locate(saved.id).filter(|(i, _)| *i == target) else {
                continue;
            };
            let source = &mut self.wm.states[target];
            if let Some(pos) = source.minimized.iter().position(|w| w == &window) {
                source.minimized.remove(pos);
            } else {
                source.space.unmap_elem(&window);
            }
            let placement = window.user_data().get::<Placement>().unwrap();
            placement.mode.set(saved.mode.get());
            placement.floating_origin.set(saved.floating_origin.get());
            placement.floating_size.set(saved.floating_size.get());
            placement.restore_from.set(saved.restore_from.get());
            placement.origin.set(saved.origin.get());
            placement.resize.set(None);
            if minimized {
                desk.minimized.push(window);
            } else {
                desk.space.map_element(window, saved.origin.get(), false);
            }
        }
        self.wm.desks.insert(removed.index, removed.desk);
        self.wm.states.insert(removed.index, desk);
        if switch {
            self.wm.active = removed.index;
            self.wm.space_mut().map_output(&self.output, (0, 0));
        } else {
            self.wm.active = self.wm.desk_index(active).unwrap();
        }
        self.wm.layout(self.wm.desk_index(removed.target).unwrap());
        self.wm.layout(removed.index);
        if active == removed.target && self.windows_visible() {
            self.restore_desk_focus(removed.focus);
        }
        self.sync_sessions();
        self.desks_changed();
    }

    pub fn undo_layout(&mut self) {
        match self.wm.undo.take() {
            Some(Undo::Rename(id, name)) => {
                if let Some(index) = self.wm.desk_index(id) {
                    self.wm.desks[index].1 = name;
                    self.desks_changed();
                }
            }
            Some(Undo::Reorder(id, index)) => self.reorder_desk(id, index),
            Some(Undo::Merge(removed)) => self.undo_merge(removed),
            Some(Undo::Layout(id, layout, groups)) => {
                if let Some(index) = self.wm.desk_index(id) {
                    self.wm.states[index].groups = groups;
                    self.set_layout(id, layout);
                }
            }
            Some(Undo::Move(window, desk, group)) => {
                self.move_window(window, desk);
                if let Some(group) = group
                    && let Some(index) = self.wm.desk_index(desk)
                {
                    self.wm.states[index].restore_group(group);
                    self.wm.layout(index);
                }
            }
            None => return,
        }
        self.wm.undo = None;
    }

    pub fn activate_workspace(&mut self, id: WorkspaceId) {
        if let Some(index) = self.wm.desk_index(id) {
            self.activate(index);
        }
    }

    fn is_local_desk(&self, index: usize) -> bool {
        index == self.wm.active || self.extra.local_desk(self.wm.desks[index].0)
    }

    pub fn scroll_strip(&mut self, first: usize) -> bool {
        let Some((_, _, current, max)) = self.wm.strip() else {
            return false;
        };
        let first = first.min(max);
        if first == current || self.lock.active() || !self.windows_visible() {
            return false;
        }
        let index = self.wm.active;
        let target = self.wm.ordered_ids(index)[first + usize::from(first > current)];
        let window = self
            .wm
            .space()
            .elements()
            .find(|w| w.user_data().get::<Placement>().unwrap().id.0 == target)
            .unwrap()
            .clone();
        self.wm.states[index].first_column = first;
        self.focus(Some(window));
        true
    }

    pub fn focus_window(&mut self, id: WindowId) {
        if let Some((index, window)) = self.wm.locate(id) {
            let physical = self.extra.local_desk(self.wm.desks[index].0);
            let preview = self
                .transitions
                .overview(id)
                .filter(|_| !physical && self.transition_to_overview());
            let from_home = !physical && self.desktop.page == Page::Home;
            if physical {
                self.show_page(Page::Desktop);
            } else if self.extra.has_desk(self.wm.desks[index].0) {
                return;
            } else {
                self.activate(index);
            }
            let placement = window.user_data().get::<Placement>().unwrap();
            let minimized = self.wm.states[index]
                .minimized
                .iter()
                .position(|w| w == &window);
            if let Some(rect) = preview {
                placement
                    .entry
                    .set(Some(crate::animation::Entry::Preview(rect)));
            } else if from_home || minimized.is_some() {
                placement.entry.set(Some(crate::animation::Entry::Open(
                    self.transitions.shelf(id),
                )));
            }
            if let Some(pos) = minimized {
                self.wm.states[index].minimized.remove(pos);
                let origin = self.wm.origin(&window);
                self.wm.states[index]
                    .space
                    .map_element(window.clone(), origin, false);
                if !self.wm.states[index].is_strip() {
                    self.wm.layout(index);
                }
            }
            self.focus(Some(window));
        }
    }

    pub fn shelf_window(&mut self, id: WindowId) {
        if self.windows_visible()
            && self.focused_window_id() == Some(id)
            && let Some((index, window)) = self.wm.locate(id)
            && self.is_local_desk(index)
            && self.wm.states[index]
                .space
                .element_location(&window)
                .is_some()
        {
            self.cancel_touches();
            self.wm.states[index].space.unmap_elem(&window);
            window.set_activated(false);
            window
                .user_data()
                .get::<Placement>()
                .unwrap()
                .resize
                .set(None);
            let surface = window.toplevel().unwrap();
            surface.with_pending_state(|state| state.states.unset(xdg_toplevel::State::Resizing));
            surface.send_pending_configure();
            self.wm.states[index].minimized.push(window);
            self.wm.layout(index);
            let top = self.wm.states[index].space.elements().next_back().cloned();
            self.focus(top);
        } else {
            self.focus_window(id);
        }
    }

    pub fn cycle_window(&mut self, reverse: bool) {
        let index = self
            .seat
            .get_keyboard()
            .unwrap()
            .current_focus()
            .and_then(|surface| self.wm.find_surface(&surface))
            .map(|(index, _)| index)
            .filter(|&index| self.is_local_desk(index))
            .unwrap_or(self.wm.active);
        let mut ids: Vec<_> = self
            .wm
            .windows(index)
            .map(|w| w.user_data().get::<Placement>().unwrap().id.0)
            .collect();
        if ids.is_empty() {
            return;
        }
        ids.sort_unstable();
        let next = match self.wm.states[index].space.elements().next_back() {
            Some(top) => {
                let current = ids
                    .binary_search(&top.user_data().get::<Placement>().unwrap().id.0)
                    .unwrap();
                let step = if reverse { ids.len() - 1 } else { 1 };
                (current + step) % ids.len()
            }
            None if reverse => ids.len() - 1,
            None => 0,
        };
        self.focus_window(WindowId(ids[next]));
    }

    pub fn toggle_maximize(&mut self, id: WindowId) {
        if let Some((index, window)) = self.wm.locate(id)
            && self.wm.can_maximize_at(index, &window)
        {
            self.change_mode(index, window, |mode| mode.maximized = !mode.maximized);
        }
    }

    pub fn toggle_fullscreen(&mut self, id: WindowId) {
        if let Some((index, window)) = self.wm.locate(id) {
            self.change_mode(index, window, |mode| mode.fullscreen = !mode.fullscreen);
        }
    }

    pub fn snap_window(&mut self, id: WindowId, right: bool) {
        if self.windows_visible()
            && let Some((index, window)) = self.wm.locate(id)
            && self.is_local_desk(index)
            && (self.wm.snapped(&window) == Some(right) || self.wm.can_snap(&window, right))
        {
            self.change_mode(index, window, |mode| {
                mode.snapped = (mode.maximized || mode.snapped != Some(right)).then_some(right);
                mode.maximized = false;
            });
            self.wm.suggestion = self.wm.suggest(index, id);
            if self.wm.suggestion.is_some() {
                self.show_page(Page::Overview);
                if self.desktop.page != Page::Overview {
                    self.cancel_snap_suggestion();
                }
            }
        }
    }

    pub fn restore_drag(
        &mut self,
        window: &Window,
        at: Point<f64, Logical>,
        fraction: f64,
    ) -> bool {
        let Some(index) = self.wm.mapped_index(window) else {
            return false;
        };
        let placement = window.user_data().get::<Placement>().unwrap();
        let mode = placement.mode.get();
        if !self.is_local_desk(index)
            || self.wm.compact(index)
            || self.wm.states[index].layout != Layout::Floating
            || self.wm.states[index].space.elements().next_back() != Some(window)
            || mode.fullscreen
            || (!mode.maximized && mode.snapped.is_none())
        {
            return false;
        }
        let area = self.wm.client_area(index, window.toplevel().unwrap());
        let size = self.wm.floating_size(
            index,
            window.toplevel().unwrap(),
            area.size,
            placement.floating_size.get(),
        );
        if placement.floating_size.get().is_none() {
            placement.floating_size.set(Some(size));
        }
        placement.floating_origin.set(
            (
                (at.x - fraction.clamp(0.0, 1.0) * f64::from(size.w)).round() as i32,
                at.y.round() as i32 - area.loc.y / 2,
            )
                .into(),
        );
        placement.mode.set(Mode::default());
        self.wm.mode_changed(index, window.clone());
        self.redraw = true;
        true
    }

    pub fn set_fullscreen(&mut self, surface: &WlSurface, fullscreen: bool) {
        self.request_mode_change(surface, |mode| mode.fullscreen = fullscreen);
    }

    pub fn set_maximized(&mut self, surface: &WlSurface, maximized: bool) {
        self.request_mode_change(surface, |mode| mode.maximized = maximized);
    }

    fn request_mode_change(&mut self, surface: &WlSurface, change: impl FnOnce(&mut Mode)) {
        if let Some((index, window)) = self.wm.find_surface(surface) {
            self.change_mode(index, window, change);
        } else if let Some(toplevel) = self
            .xdg
            .toplevel_surfaces()
            .iter()
            .find(|t| t.wl_surface() == surface)
        {
            with_states(surface, |states| {
                let initial = states.data_map.get_or_insert(InitialMode::default);
                let mut mode = initial.mode.get();
                change(&mut mode);
                initial.mode.set(mode);
            });
            if toplevel.is_initial_configure_sent() {
                self.wm.configure(toplevel);
            }
        }
    }

    fn change_mode(&mut self, index: usize, window: Window, change: impl FnOnce(&mut Mode)) {
        let placement = window.user_data().get::<Placement>().unwrap();
        let mut mode = placement.mode.get();
        change(&mut mode);
        if mode != placement.mode.get() {
            mode = self
                .wm
                .allowed_mode(index, window.toplevel().unwrap(), mode);
        }
        if placement.mode.replace(mode) == mode {
            window.toplevel().unwrap().send_configure();
            return;
        }
        if self.is_local_desk(index)
            && self.wm.states[index].space.elements().next_back() == Some(&window)
        {
            self.cancel_touches();
        }
        self.wm.mode_changed(index, window);
        self.redraw = true;
    }

    pub fn close_window(&mut self, id: WindowId) {
        if let Some((_, window)) = self.wm.locate(id) {
            window.toplevel().unwrap().send_close();
        }
    }

    pub fn move_window(&mut self, id: WindowId, to: WorkspaceId) {
        let Some(target) = self.wm.desk_index(to) else {
            return;
        };
        let Some((source, window)) = self.wm.locate(id) else {
            return;
        };
        if target == source {
            return;
        }
        self.wm.undo = Some(Undo::Move(
            id,
            self.wm.desks[source].0,
            self.wm.states[source].group(id),
        ));
        if let Some(pos) = self.wm.states[source]
            .minimized
            .iter()
            .position(|w| w == &window)
        {
            self.wm.states[source].minimized.remove(pos);
            self.wm.states[target].minimized.push(window);
            self.wm.changed = true;
            self.redraw = true;
            return;
        }
        let focused = self.focused_window_id() == Some(id);
        let target_local = self.is_local_desk(target);
        if self.is_local_desk(source) || target_local {
            self.cancel_touches();
        }
        self.wm.states[source].space.unmap_elem(&window);
        window.set_activated(false);
        window.toplevel().unwrap().send_pending_configure();
        let origin = self.wm.origin(&window);
        let space = &mut self.wm.states[target].space;
        let top = space.elements().next_back().cloned();
        space.map_element(window, origin, false);
        if target_local && let Some(top) = top {
            space.raise_element(&top, false);
        }
        self.wm.layout(source);
        self.wm.layout(target);
        if focused && self.windows_visible() {
            let top = self.wm.states[source].space.elements().next_back().cloned();
            self.focus(top);
        } else {
            self.wm.changed = true;
            self.redraw = true;
        }
    }

    pub fn set_layout(&mut self, workspace: WorkspaceId, layout: Layout) {
        let Some(index) = self.wm.desk_index(workspace) else {
            return;
        };
        if self.wm.states[index].layout == layout {
            return;
        }
        self.cancel_touches();
        self.wm.undo = Some(Undo::Layout(
            workspace,
            self.wm.states[index].layout,
            self.wm.states[index].groups.clone(),
        ));
        self.wm.states[index].restore_column = None;
        self.wm.states[index].layout = layout;
        self.wm.layout(index);
        self.wm.changed = true;
        self.redraw = true;
    }

    pub fn toggle_split(&mut self) {
        if self.wm.compact(self.wm.active) {
            return;
        }
        let layout = if self.wm.states[self.wm.active].layout == Layout::Split {
            Layout::Floating
        } else {
            Layout::Split
        };
        self.set_layout(self.wm.active_id(), layout);
    }

    pub fn adjacent(&mut self, direction: i32) {
        let count = self.wm.desks.len() as i32;
        for step in 1..count {
            let index = (self.wm.active as i32 + step * direction).rem_euclid(count) as usize;
            if !self.extra.has_desk(self.wm.desks[index].0) {
                self.activate(index);
                break;
            }
        }
    }

    fn leave_primary(&mut self) {
        // Launch requests have no window token. Never match by app across a desk switch.
        self.cancel_desk_restore();
        if !self.desktop.rdp_session
            && self
                .remote
                .as_ref()
                .is_some_and(|r| r.display() == self.wm.scope.display)
        {
            self.stop_remote();
        }
        self.wm.reset_slide();
        self.focus(None);
    }

    fn activate(&mut self, index: usize) {
        if self.extra.has_desk(self.wm.desks[index].0) {
            return;
        }
        let overview = self.desktop.page == Page::Overview;
        self.show_page(Page::Desktop);
        if index == self.wm.active {
            return;
        }
        self.cancel_touches();
        let slide = if self.reduce_motion() || overview {
            Slide::default()
        } else {
            self.wm.slide.switch(
                self.wm.active_id(),
                self.wm.desks[index].0,
                index > self.wm.active,
                self.desktop.settings.vertical,
                self.usable_area().size,
            )
        };
        self.leave_primary();
        self.wm.space_mut().unmap_output(&self.output);
        self.wm.space_mut().refresh();
        self.wm.active = index;
        self.wm.space_mut().map_output(&self.output, (0, 0));
        self.wm.slide = slide;
        let desk = &self.wm.states[index];
        let top = if desk.restore_column.is_some() && !self.wm.compact(index) {
            let ids = self.wm.ordered_ids(index);
            desk.space
                .elements()
                .rev()
                .find(|window| {
                    let id = window.user_data().get::<Placement>().unwrap().id.0;
                    ids.iter()
                        .skip(desk.first_column)
                        .take(2)
                        .any(|&visible| visible == id)
                })
                .cloned()
        } else {
            desk.space.elements().next_back().cloned()
        };
        self.focus(top);
    }

    pub(crate) fn initial_window(&mut self, surface: &ToplevelSurface) {
        let saved = self.sessions.initial(surface.wl_surface());
        with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get_or_insert(InitialMode::default)
                .saved
                .replace(saved);
        });
        self.wm.configure(surface);
    }

    fn take_restore_id(&mut self, pos: usize, template: bool) -> Option<u32> {
        let workspace = self.restore_windows[pos].workspace;
        let index = self.wm.desk_index(workspace)?;
        let desk = &mut self.wm.states[index];
        let on_desk = |saved: &&SavedWindow| saved.workspace == workspace;
        if desk.pending_ids.is_empty() {
            if !desk.is_strip() {
                return None;
            }
            // Reserve IDs in launch order, not client commit order.
            let start = self.wm.next_window;
            self.wm.next_window += self.restore_windows.iter().filter(on_desk).count() as u32;
            desk.pending_ids.extend(start..self.wm.next_window);
        }
        let rank = self.restore_windows[..pos].iter().filter(on_desk).count();
        let id = desk.pending_ids.remove(rank);
        if template && desk.pending_ids.is_empty() {
            self.wm.restoring_desk = None;
        }
        (template || desk.is_strip()).then_some(id)
    }

    pub fn map(&mut self, surface: ToplevelSurface) {
        let (mut mode, named) = with_states(surface.wl_surface(), |states| {
            let initial = states.data_map.get_or_insert(InitialMode::default);
            (initial.mode.take(), initial.saved.take())
        });
        let app = self.window_app(&surface);
        if self.wm.restoring_desk.is_some_and(|(_, deadline)| {
            Instant::now() >= deadline || !self.desktop.can_launch || self.service.is_none()
        }) {
            self.cancel_desk_restore();
        }
        let restoring = self.wm.restoring_desk.map(|(id, _)| id);
        let pos = app.as_ref().and_then(|app| {
            self.restore_windows.iter().position(|saved| {
                &saved.app == app && (named.is_none() || Some(saved.workspace) != restoring)
            })
        });
        let template =
            pos.is_some_and(|pos| Some(self.restore_windows[pos].workspace) == restoring);
        let restored_id = pos.and_then(|pos| self.take_restore_id(pos, template));
        let saved = pos.map(|pos| self.restore_windows.remove(pos));
        let restored_id = restored_id.filter(|_| named.is_none());
        let saved = named.or(saved);
        if saved.is_none() {
            self.show_page(Page::Desktop);
        }
        let index = saved
            .as_ref()
            .and_then(|s| self.wm.desk_index(s.workspace))
            .unwrap_or(self.wm.active);
        let floating = !tiled(&surface);
        let window = Window::new_wayland_window(surface);
        window.on_commit();
        let offset = 24 * (self.wm.states[index].space.elements().len() % 5) as i32;
        let mut origin = (24 + offset, 24 + offset).into();
        let mut size = floating.then(|| window.geometry().size);
        if let Some(saved) = &saved {
            mode = self
                .wm
                .allowed_mode(index, window.toplevel().unwrap(), Mode::from(saved));
            let area = self.wm.area_above(index, 0);
            origin = (
                saved.position[0].clamp(0, self.wm.viewport_at(index).w),
                saved.position[1].clamp(0, area.h),
            )
                .into();
            size = saved.size.map(|[w, h]| (w, h).into());
        }
        window.user_data().insert_if_missing(|| Placement {
            entry: Cell::new(saved.is_none().then(|| {
                crate::animation::Entry::Open(self.transitions.take_launch(app.as_deref()))
            })),
            visible: Cell::new(None),
            direct: Cell::new(false),
            use_slot: Cell::new(false),
            slot_fit: Cell::new(None),
            id: WindowId(restored_id.unwrap_or_else(|| {
                let id = self.wm.next_window;
                self.wm.next_window += 1;
                id
            })),
            mode: Cell::new(mode),
            floating_origin: Cell::new(origin),
            floating_size: Cell::new(size),
            restore_from: Cell::new(None),
            resize: Cell::new(None),
            origin: Cell::new(origin),
        });
        if let Some(saved) = saved {
            let desk = &mut self.wm.states[index];
            if saved.minimized {
                desk.minimized.push(window);
            } else {
                let top = desk.space.elements().next_back().cloned();
                let above = restored_id
                    .filter(|_| template && desk.layout == Layout::Floating)
                    .map(|id| {
                        desk.space
                            .elements()
                            .filter(|w| w.user_data().get::<Placement>().unwrap().id.0 > id)
                            .cloned()
                            .collect::<Vec<_>>()
                    });
                desk.space.map_element(window, origin, false);
                if let Some(above) = above {
                    for other in above {
                        desk.space.raise_element(&other, false);
                    }
                } else if let Some(top) = &top {
                    desk.space.raise_element(top, false);
                }
                self.wm.layout(index);
                if template
                    && self.windows_visible()
                    && self.focused_window_id().is_none_or(|id| {
                        top.as_ref()
                            .is_some_and(|w| w.user_data().get::<Placement>().unwrap().id == id)
                    })
                {
                    let top = self.wm.space().elements().next_back().cloned();
                    self.focus(top);
                }
            }
            self.wm.changed = true;
            self.redraw = true;
        } else {
            self.wm
                .space_mut()
                .map_element(window.clone(), origin, true);
            if !self.wm.states[index].is_strip() {
                self.wm.layout(index);
            }
            self.focus(Some(window));
        }
    }

    fn clear_window_frame(&mut self, surface: &WlSurface) {
        if self
            .frame_input
            .pressed()
            .or_else(|| self.frame_input.hovered())
            .is_some_and(|hit| hit.window.toplevel().unwrap().wl_surface() == surface)
        {
            self.cancel_frame();
        }
    }

    pub fn unmap(&mut self, surface: &WlSurface) {
        self.clear_window_frame(surface);
        if let Some((index, window)) = self.wm.find_surface(surface) {
            if !self.sessions.is_empty() {
                self.sessions
                    .update(surface, self.wm.saved_window(index, &window, String::new()));
            }
            if self.wm.states[index].minimized.contains(&window) {
                self.wm.states[index].minimized.retain(|w| w != &window);
            } else {
                self.wm.states[index].space.unmap_elem(&window);
                self.wm.layout(index);
            }
            if self.seat.get_keyboard().unwrap().current_focus().as_ref() == Some(surface) {
                let top = self.wm.states[index].space.elements().next_back().cloned();
                self.focus(top);
            }
            self.wm.changed = true;
            self.redraw = true;
        }
    }

    pub fn focus(&mut self, window: Option<Window>) {
        if let (Some(target), Some(window)) = (self.input.switch_target, &window)
            && window.user_data().get::<Placement>().unwrap().id != target
        {
            return;
        }
        let index = match &window {
            Some(window) => {
                let Some(index) = self
                    .wm
                    .mapped_index(window)
                    .filter(|&i| self.is_local_desk(i))
                else {
                    return;
                };
                index
            }
            None => self.wm.active,
        };
        if self
            .menu
            .as_ref()
            .is_some_and(|menu| window.as_ref() != Some(&menu.window))
        {
            self.dismiss_window_menu();
        }
        if self.lock.active() {
            self.wm.changed = true;
            self.redraw = true;
            return;
        }
        let window = window.filter(|_| self.windows_visible());
        if window.is_some() && self.desktop.page == Page::Hub && self.desktop.hub_width > 0 {
            self.desktop.page = Page::Desktop;
        }
        if let Some(previous) = self.seat.get_keyboard().unwrap().current_focus()
            && window
                .as_ref()
                .is_none_or(|w| w.toplevel().unwrap().wl_surface() != &previous)
        {
            self.input.clear_menu_click();
            self.clear_window_frame(&previous);
        }
        if let Some(window) = &window {
            self.wm.states[index].restore_column = None;
            self.wm.states[index].raise(window);
            self.remember_window(window.user_data().get::<Placement>().unwrap().id);
            if self.wm.states[index].is_strip() {
                self.wm.layout(index);
            }
        }
        for current in self
            .wm
            .states
            .iter()
            .enumerate()
            .filter(|(i, _)| self.is_local_desk(*i))
            .flat_map(|(_, desk)| desk.space.elements())
        {
            current.set_activated(Some(current) == window.as_ref());
            current.toplevel().unwrap().send_pending_configure();
        }
        let surface = window.map(|w| w.toplevel().unwrap().wl_surface().clone());
        self.seat
            .get_keyboard()
            .unwrap()
            .set_focus(self, surface, SERIAL_COUNTER.next_serial());
        self.wm.changed = true;
        self.redraw = true;
    }
}
