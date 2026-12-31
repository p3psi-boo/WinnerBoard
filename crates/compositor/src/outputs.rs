use std::time::{Duration, Instant};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, Offscreen, TextureMapping, damage::OutputDamageTracker,
            pixman::PixmanRenderer,
        },
    },
    desktop::{Space, Window},
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{pixman::Image, wayland_server::backend::GlobalId},
    utils::{Logical, Physical, Point, Rectangle, Size, Transform},
};
use winnerboard_core::{Action, Display, DisplayConfig, DisplayId, DisplayKind, WorkspaceId};

use winnerboard_session::{OutputKey, SavedOutput};

use crate::{Result, State, display::Backend};

pub(crate) fn frame_interval(output: &Output, limit: i32) -> Duration {
    Duration::from_secs_f64(1000.0 / f64::from(output.current_mode().unwrap().refresh.min(limit)))
}

pub fn logical_size(output: &Output) -> Size<i32, Logical> {
    logical_mode((
        output.current_mode().unwrap(),
        output.current_transform(),
        output.current_scale(),
    ))
}

fn logical_mode((mode, transform, scale): (Mode, Transform, Scale)) -> Size<i32, Logical> {
    transform
        .transform_size(mode.size)
        .to_f64()
        .to_logical(scale.fractional_scale())
        .to_i32_round()
}

// Follow shared edges outwards from the primary. A corner alone is not a crossing.
fn connected(
    rects: &[Rectangle<i32, Logical>],
    mask: u16,
    mut visit: impl FnMut(usize, usize),
) -> bool {
    let mut reached = 1u16;
    while reached != mask {
        let previous = reached;
        for (i, r) in rects.iter().enumerate().skip(1) {
            if mask & !reached & (1 << i) == 0 {
                continue;
            }
            if let Some((j, _)) = rects.iter().enumerate().find(|&(j, other)| {
                if reached & (1 << j) == 0 {
                    return false;
                }
                let w =
                    (r.loc.x + r.size.w).min(other.loc.x + other.size.w) - r.loc.x.max(other.loc.x);
                let h =
                    (r.loc.y + r.size.h).min(other.loc.y + other.size.h) - r.loc.y.max(other.loc.y);
                (w == 0 && h > 0) || (h == 0 && w > 0)
            }) {
                visit(j, i);
                reached |= 1 << i;
            }
        }
        if reached == previous {
            return false;
        }
    }
    true
}

fn keep_edges(previous: &[Rectangle<i32, Logical>], next: &mut [Rectangle<i32, Logical>]) {
    connected(previous, (1 << previous.len()) - 1, |parent, child| {
        let a = previous[parent];
        let b = previous[child];
        let from = next[parent];
        let to = next[child].size;
        let offset = |delta: i32, old: i32, other: i32, size: i32, target: i32| {
            if delta == old {
                size
            } else if delta == -other {
                -target
            } else if delta != 0 && delta + other == old {
                size - target
            } else {
                delta.clamp(1 - target, size - 1)
            }
        };
        next[child].loc = from.loc
            + Point::from((
                offset(b.loc.x - a.loc.x, a.size.w, b.size.w, from.size.w, to.w),
                offset(b.loc.y - a.loc.y, a.size.h, b.size.h, from.size.h, to.h),
            ));
    });
}

pub fn input_position(output: &Output, position: Point<f64, Logical>) -> Point<f64, Logical> {
    let mode = output.current_mode().unwrap();
    let size = logical_size(output);
    output
        .current_transform()
        .transform_point_in(position.to_physical(1.0), &mode.size.to_f64())
        .to_logical(output.current_scale().fractional_scale())
        .constrain(Rectangle::from_size(Size::from((size.w - 1, size.h - 1))).to_f64())
        + output.current_location().to_f64()
}

pub fn model(output: &Output, id: DisplayId, kind: DisplayKind, workspace: WorkspaceId) -> Display {
    let mode = output.current_mode().unwrap();
    let size = logical_size(output);
    let usable = crate::occlusion::usable(output);
    Display {
        id,
        kind,
        workspace,
        size: [mode.size.w, mode.size.h],
        logical: [size.w, size.h],
        position: [output.current_location().x, output.current_location().y],
        usable: [usable.loc.x, usable.loc.y, usable.size.w, usable.size.h],
        scale: (output.current_scale().fractional_scale() * 100.0).round() as u16,
        rotation: output.current_transform().degrees() as u16,
        refresh: mode.refresh,
    }
}

pub fn mode_config(
    output: &Output,
    [w, h]: [i32; 2],
    scale: u16,
    rotation: u16,
    refresh: Option<i32>,
) -> Option<(Mode, Transform, Scale)> {
    if (!crate::valid_size((w, h).into()) && output.current_mode()?.size != (w, h).into())
        || !(100..=300).contains(&scale)
        || !scale.is_multiple_of(25)
        || refresh.is_some_and(|r| {
            !(24_000..=120_000).contains(&r)
                && output.current_mode().is_none_or(|mode| mode.refresh != r)
        })
    {
        return None;
    }
    let transform = match rotation {
        0 => Transform::Normal,
        90 => Transform::_90,
        180 => Transform::_180,
        270 => Transform::_270,
        _ => return None,
    };
    let size = (w, h).into();
    let rotated = transform.transform_size(size);
    let scale = f64::from(scale) / 100.0;
    let refresh = refresh.unwrap_or(output.current_mode()?.refresh);
    (f64::from(rotated.w) >= 320. * scale
        && f64::from(rotated.h) >= 240. * scale
        && crate::occlusion::fits(output, size, transform, scale))
    .then_some((Mode { size, refresh }, transform, Scale::Fractional(scale)))
}

struct Virtual {
    renderer: PixmanRenderer,
    image: Image<'static, 'static>,
    damage: OutputDamageTracker,
}

impl Virtual {
    fn new(output: &Output) -> Result<Self> {
        let mut renderer = PixmanRenderer::new()?;
        let size = output.current_mode().unwrap().size;
        Ok(Self {
            image: renderer.create_buffer(Fourcc::Xrgb8888, (size.w, size.h).into())?,
            damage: OutputDamageTracker::from_output(output),
            renderer,
        })
    }
}

struct Head {
    id: DisplayId,
    kind: DisplayKind,
    output: Output,
    global: GlobalId,
    desk: WorkspaceId,
    target: Option<Virtual>,
    key: Option<OutputKey>,
    next_frame: Instant,
    pending: bool,
    due: bool,
}

pub(crate) struct LocalDesk<'a> {
    pub id: WorkspaceId,
    pub origin: Point<i32, Logical>,
    pub area: Size<i32, Logical>,
    pub space: &'a Space<Window>,
    pub viewport: Size<i32, Logical>,
}

#[derive(Default)]
pub struct Extra {
    heads: Vec<Head>,
    next: u32,
    pub login_monitors: u32,
    positioned: bool,
    pub saved: Vec<SavedOutput>,
    pub pending: Option<Action>,
}

impl Extra {
    pub fn request_desk_frame(&mut self, id: WorkspaceId) -> bool {
        let Some(head) = self.heads.iter_mut().find(|head| head.desk == id) else {
            return false;
        };
        head.pending = true;
        true
    }

    pub fn request_frames(&mut self, visible: bool) {
        for head in &mut self.heads {
            head.pending = visible || head.kind == DisplayKind::Physical;
            if !visible && head.target.is_some() {
                crate::display::clear_scene::<PixmanRenderer>(&head.output);
            }
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.heads
            .iter()
            .filter(|head| head.pending)
            .map(|head| head.next_frame)
            .min()
    }

    pub fn schedule_frames(&mut self, now: Instant, refresh_limit: i32) -> bool {
        let mut physical = false;
        for head in &mut self.heads {
            head.due = head.pending && now >= head.next_frame;
            if head.due {
                head.pending = false;
                head.next_frame = now + frame_interval(&head.output, refresh_limit);
                physical |= head.kind == DisplayKind::Physical;
            }
        }
        physical
    }

    #[cfg(feature = "tty")]
    pub fn scheduled(&self, id: DisplayId) -> bool {
        self.heads.iter().any(|head| head.id == id && head.due)
    }

    pub fn outputs(&self) -> impl Iterator<Item = (&Output, WorkspaceId)> {
        self.heads.iter().map(|head| (&head.output, head.desk))
    }

    pub fn has_desk(&self, id: WorkspaceId) -> bool {
        self.heads.iter().any(|head| head.desk == id)
    }

    pub fn physical_desk(&self, id: WorkspaceId) -> bool {
        self.heads
            .iter()
            .any(|head| head.desk == id && head.kind == DisplayKind::Physical)
    }

    fn local(&self, head: &Head) -> bool {
        head.kind == DisplayKind::Physical || head.id.0 <= self.login_monitors
    }

    pub fn local_desk(&self, id: WorkspaceId) -> bool {
        self.heads
            .iter()
            .any(|head| head.desk == id && self.local(head))
    }

    pub fn output(&self, id: DisplayId) -> Option<&Output> {
        self.heads
            .iter()
            .find(|head| head.id == id)
            .map(|head| &head.output)
    }

    pub fn desk(&self, id: DisplayId) -> Option<WorkspaceId> {
        self.heads
            .iter()
            .find(|head| head.id == id)
            .map(|head| head.desk)
    }

    pub fn models(&self) -> Vec<Display> {
        self.heads
            .iter()
            .map(|head| model(&head.output, head.id, head.kind, head.desk))
            .collect()
    }
}

impl State {
    pub fn output_size(&self) -> Size<i32, Logical> {
        logical_size(&self.output)
    }

    pub(crate) fn usable_area(&self) -> Rectangle<i32, Logical> {
        crate::occlusion::usable(&self.output)
    }

    fn local_desks(&self) -> impl Iterator<Item = LocalDesk<'_>> {
        let usable = if self.lock.active() {
            Rectangle::from_size(self.output_size())
        } else {
            self.usable_area()
        };
        std::iter::once(LocalDesk {
            id: self.wm.active_id(),
            origin: self.output.current_location() + usable.loc,
            area: self.wm.work_area(),
            space: self.wm.space(),
            viewport: usable.size,
        })
        .chain(self.extra.heads.iter().filter_map(|head| {
            if !self.extra.local(head) || self.lock.active() {
                return None;
            }
            let viewport = logical_size(&head.output);
            Some(LocalDesk {
                id: head.desk,
                origin: head.output.current_location(),
                area: viewport,
                space: self.wm.desk_space(head.desk)?,
                viewport,
            })
        }))
    }

    pub(crate) fn local_desk(&self, point: Point<f64, Logical>) -> Option<LocalDesk<'_>> {
        self.local_desks().find(|desk| {
            Rectangle::new(desk.origin, desk.viewport)
                .to_f64()
                .contains(point)
        })
    }

    pub(crate) fn window_desk(&self, window: &Window) -> Option<LocalDesk<'_>> {
        self.local_desks()
            .find(|desk| desk.space.element_location(window).is_some())
    }

    pub(crate) fn clamp_pointer(&self, point: Point<f64, Logical>) -> Point<f64, Logical> {
        // Only bridge a reserved strip when crossing between actual local heads.
        if !self.lock.active() && !self.extra.heads.is_empty() {
            let usable = self.usable_area().to_f64();
            let size = self.output_size().to_f64();
            if usable.size != size {
                let current = self.seat.get_pointer().unwrap().current_location();
                let end = usable.loc + usable.size.to_point();
                let crossing = |from: f64, to: f64, start: f64, end: f64, limit: f64| {
                    if from < 0.0 && to >= 0.0 {
                        to + start
                    } else if from >= limit && to < limit {
                        to - (limit - end)
                    } else if from >= start && to < start {
                        to - start
                    } else if from < end && to >= end {
                        to + limit - end
                    } else {
                        to
                    }
                };
                let across = Point::from((
                    crossing(current.x, point.x, usable.loc.x, end.x, size.w),
                    crossing(current.y, point.y, usable.loc.y, end.y, size.h),
                ));
                if across != point
                    && usable.contains(current) != usable.contains(across)
                    && self.local_desk(across).is_some()
                {
                    return across;
                }
            }
        }
        let mut best = point;
        let mut distance = f64::INFINITY;
        for desk in self.local_desks() {
            let origin = desk.origin.to_f64();
            let end = (desk.origin + desk.viewport.to_point()).to_f64();
            let x = point.x.clamp(origin.x, end.x.next_down());
            let y = point.y.clamp(origin.y, end.y.next_down());
            let cost = (x - point.x).powi(2) + (y - point.y).powi(2);
            if cost < distance {
                best = (x, y).into();
                distance = cost;
                if cost == 0.0 {
                    break;
                }
            }
        }
        best
    }

    pub fn remote_space(&self, id: DisplayId) -> Option<(&Space<Window>, &Output)> {
        if id == self.wm.scope.display {
            return self
                .windows_visible()
                .then_some((self.wm.space(), &self.output));
        }
        Some((
            self.wm.desk_space(self.extra.desk(id)?)?,
            self.extra.output(id)?,
        ))
    }

    pub(crate) fn virtual_output(&self, id: DisplayId) -> Option<&Output> {
        if id == self.wm.scope.display {
            return (self.wm.kind == DisplayKind::Virtual).then_some(&self.output);
        }
        self.extra
            .heads
            .iter()
            .find(|head| head.id == id && head.kind == DisplayKind::Virtual)
            .map(|head| &head.output)
    }

    fn available_desk(&self, id: WorkspaceId) -> bool {
        id != self.wm.active_id() && !self.extra.has_desk(id) && self.wm.desk_space(id).is_some()
    }

    fn rectangles(&self) -> Vec<Rectangle<i32, Logical>> {
        std::iter::once(&self.output)
            .chain(self.extra.outputs().map(|(o, _)| o))
            .map(|o| Rectangle::new(o.current_location(), logical_size(o)))
            .collect()
    }

    fn valid_placement(&self, rects: &[Rectangle<i32, Logical>]) -> bool {
        if rects.iter().enumerate().any(|(i, rect)| {
            rect.loc.x.unsigned_abs() > 32768
                || rect.loc.y.unsigned_abs() > 32768
                || rects[..i].iter().any(|other| other.overlaps(*rect))
        }) {
            return false;
        }
        // Local pointers must be able to reach every interactive head along shared edges.
        let local = self
            .extra
            .heads
            .iter()
            .enumerate()
            .fold(1u16, |mask, (i, h)| {
                mask | (u16::from(self.extra.local(h)) << (i + 1))
            });
        connected(rects, local, |_, _| {})
    }

    fn position_outputs(&self, rects: &[Rectangle<i32, Logical>]) {
        for (head, rect) in self.extra.heads.iter().zip(&rects[1..]) {
            if head.output.current_location() != rect.loc {
                head.output
                    .change_current_state(None, None, None, Some(rect.loc));
            }
        }
    }

    pub(crate) fn arrange_outputs(&mut self, previous_primary: Option<Size<i32, Logical>>) {
        self.extra
            .heads
            .sort_by_key(|head| head.kind == DisplayKind::Virtual);
        if self.extra.positioned {
            let mut rects = self.rectangles();
            if let Some(size) = previous_primary {
                let mut previous = rects.clone();
                previous[0].size = size;
                keep_edges(&previous, &mut rects);
            }
            self.extra.positioned = self.valid_placement(&rects);
            if self.extra.positioned && previous_primary.is_some() {
                self.position_outputs(&rects);
            }
        }
        if !self.extra.positioned {
            let mut x = self.output_size().w;
            for (output, _) in self.extra.outputs() {
                if output.current_location() != (x, 0).into() {
                    output.change_current_state(None, None, None, Some((x, 0).into()));
                }
                x += logical_size(output).w;
            }
        }
        self.recheck_pointer();
    }

    pub(crate) fn saved_outputs(&self) -> Vec<SavedOutput> {
        let snapshot = |key, output: &Output, workspace| {
            let mode = output.current_mode().unwrap();
            SavedOutput {
                key,
                workspace,
                size: [mode.size.w, mode.size.h],
                position: self.extra.positioned.then(|| {
                    let loc = output.current_location();
                    [loc.x, loc.y]
                }),
                scale: (output.current_scale().fractional_scale() * 100.).round() as u16,
                rotation: output.current_transform().degrees() as u16,
                refresh: mode.refresh,
            }
        };
        let mut saved = vec![snapshot(
            OutputKey::Primary(self.wm.kind),
            &self.output,
            self.wm.active_id(),
        )];
        saved.extend(
            self.extra
                .heads
                .iter()
                .filter_map(|h| Some(snapshot(h.key.clone()?, &h.output, h.desk))),
        );
        for prior in &self.extra.saved {
            if saved.len() >= 16 {
                break;
            }
            if !saved.iter().any(|s| s.key == prior.key)
                && self.wm.desk_space(prior.workspace).is_some()
            {
                saved.push(prior.clone());
            }
        }
        saved
    }

    pub(crate) fn restore_outputs(
        &mut self,
        backend: &mut Backend,
        extensions: Vec<Size<i32, Physical>>,
        explicit: [bool; 3],
        capture: bool,
    ) -> Result<()> {
        for (index, size) in extensions.into_iter().enumerate() {
            self.extend(size, None, Some(OutputKey::Extension(index as u8 + 1)))?;
        }
        if self.desktop.rdp_session || self.extra.saved.is_empty() {
            return Ok(());
        }
        // Restored virtual displays must not change the target of an explicit capture grant.
        if !capture && self.desktop.settings.restore_session {
            for saved in self.extra.saved.clone() {
                if matches!(saved.key, OutputKey::Virtual(_))
                    && self.available_desk(saved.workspace)
                    && let Err(error) = self.extend(
                        (saved.size[0], saved.size[1]).into(),
                        Some(saved.workspace),
                        Some(saved.key),
                    )
                {
                    eprintln!("Restoring virtual output: {error}");
                }
            }
        }
        let mut changes = Vec::new();
        let mut previous = Vec::new();
        let mut restored = Vec::new();
        for saved in &self.extra.saved {
            let (id, output, primary) = if saved.key == OutputKey::Primary(self.wm.kind) {
                (self.wm.scope.display, &self.output, true)
            } else if let Some(h) = self
                .extra
                .heads
                .iter()
                .find(|h| h.key.as_ref() == Some(&saved.key))
            {
                (h.id, &h.output, false)
            } else {
                continue;
            };
            let size = if primary && self.wm.kind == DisplayKind::Virtual && !explicit[0] {
                saved.size
            } else {
                let size = output.current_mode().unwrap().size;
                [size.w, size.h]
            };
            let scale = if primary && explicit[1] {
                (output.current_scale().fractional_scale() * 100.).round() as u16
            } else {
                saved.scale
            };
            let rotation = if primary && explicit[2] {
                output.current_transform().degrees() as u16
            } else {
                saved.rotation
            };
            let refresh = self.virtual_output(id).is_some().then_some(saved.refresh);
            if let Some(mode) = mode_config(output, size, scale, rotation, refresh) {
                if let Some([x, y]) = saved.position
                    && let Some(old) =
                        mode_config(output, saved.size, saved.scale, saved.rotation, None)
                {
                    previous.push(Rectangle::new((x, y).into(), logical_mode(old)));
                    restored.push(Rectangle::new((x, y).into(), logical_mode(mode)));
                }
                changes.push(DisplayConfig {
                    id,
                    size,
                    scale,
                    rotation,
                    refresh,
                    position: saved.position,
                });
            }
        }
        if !changes.is_empty() {
            // Explicit modes override saved sizes, not the edges between those displays.
            if changes[0].id == self.wm.scope.display && restored.len() == changes.len() {
                keep_edges(&previous, &mut restored);
                for (change, rect) in changes.iter_mut().zip(restored) {
                    change.position = Some([rect.loc.x, rect.loc.y]);
                }
            }
            if self.configure_displays(None, &changes).is_err() {
                for change in &mut changes {
                    change.position = None;
                }
            }
            if let Err(error) = self.configure_displays(Some(backend), &changes) {
                eprintln!("Restoring output layout: {error}");
            }
        }
        Ok(())
    }

    fn attach_output(
        &mut self,
        desk: Option<WorkspaceId>,
        mode: Mode,
        kind: DisplayKind,
        key: Option<OutputKey>,
    ) -> Result<DisplayId> {
        if self.extra.heads.len() >= 7 || desk.is_some_and(|id| !self.available_desk(id)) {
            return Err("Select an unused desk for this display".into());
        }
        let saved = self
            .extra
            .saved
            .iter()
            .find(|s| key.as_ref() == Some(&s.key))
            .cloned();
        let preferred = saved
            .as_ref()
            .map(|s| s.workspace)
            .filter(|id| self.available_desk(*id));
        let id = DisplayId(self.extra.next.max(2));
        let output = Output::new(
            format!("WB-{}", id.0),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "WinnerBoard".into(),
                model: format!("{kind:?}"),
            },
        );
        output.set_preferred(mode);
        let right = self
            .extra
            .outputs()
            .fold(self.output_size().w, |x, (o, _)| {
                x.max(o.current_location().x + logical_size(o).w)
            });
        output.change_current_state(Some(mode), None, None, Some((right, 0).into()));
        let target = (kind == DisplayKind::Virtual)
            .then(|| Virtual::new(&output))
            .transpose()?;
        let desk = match desk.or(preferred) {
            Some(id) => id,
            None => self.spare_desk()?,
        };
        if kind == DisplayKind::Physical
            && let Some(saved) = &saved
            && let Some((_, transform, scale)) = mode_config(
                &output,
                [mode.size.w, mode.size.h],
                saved.scale,
                saved.rotation,
                None,
            )
        {
            output.change_current_state(
                None,
                Some(transform),
                Some(scale),
                saved.position.map(|[x, y]| (x, y).into()),
            );
            self.extra.positioned |= saved.position.is_some();
        }
        let global = output.create_global::<State>(&self.handle);
        self.wm.bind_desk(desk, Some(&output));
        self.extra.heads.push(Head {
            id,
            kind,
            output,
            global,
            desk,
            target,
            key,
            next_frame: Instant::now(),
            pending: true,
            due: false,
        });
        self.extra.next = id.0 + 1;
        self.arrange_outputs(None);
        self.redraw = true;
        Ok(id)
    }

    pub fn extend(
        &mut self,
        size: Size<i32, Physical>,
        desk: Option<WorkspaceId>,
        key: Option<OutputKey>,
    ) -> Result<DisplayId> {
        if !crate::valid_size(size) {
            return Err("Invalid virtual display size".into());
        }
        self.attach_output(
            desk,
            Mode {
                size,
                refresh: 60_000,
            },
            DisplayKind::Virtual,
            key,
        )
    }

    fn spare_desk(&mut self) -> Result<WorkspaceId> {
        if let Some((id, _)) = self
            .wm
            .desks
            .iter()
            .find(|(id, _)| self.available_desk(*id))
        {
            return Ok(*id);
        }
        self.wm
            .add_desk(String::new())
            .ok_or_else(|| "No unused desk".into())
    }

    #[cfg(feature = "tty")]
    pub fn attach_physical(&mut self, mode: Mode, connector: String) -> Option<DisplayId> {
        self.attach_output(
            None,
            mode,
            DisplayKind::Physical,
            Some(OutputKey::Connector(connector)),
        )
        .ok()
    }

    #[cfg(feature = "tty")]
    pub fn detach_physical(&mut self, id: DisplayId) {
        self.extra.saved = self.saved_outputs();
        self.remove_output(id, false);
    }

    fn unbind_desk(&mut self, desk: WorkspaceId) {
        if self.extra.local_desk(desk) {
            self.cancel_touches();
            if self
                .focused_window_id()
                .and_then(|id| self.wm.locate(id))
                .is_some_and(|(index, _)| self.wm.desks[index].0 == desk)
            {
                let top = self.wm.space().elements().next_back().cloned();
                self.focus(top);
            }
        }
        self.wm.bind_desk(desk, None);
    }

    fn remove_output(&mut self, id: DisplayId, virtual_only: bool) {
        let Some(index) = self
            .extra
            .heads
            .iter()
            .position(|h| h.id == id && (h.kind == DisplayKind::Virtual) == virtual_only)
        else {
            return;
        };
        if self.remote.as_ref().is_some_and(|r| r.display() == id) {
            self.stop_remote();
        }
        self.unbind_desk(self.extra.heads[index].desk);
        let head = self.extra.heads.remove(index);
        if virtual_only {
            self.extra
                .saved
                .retain(|s| Some(&s.key) != head.key.as_ref());
        }
        self.capture.stop_for(&head.output);
        self.lock.remove_output(&head.output);
        self.handle.remove_global::<Self>(head.global);
        self.arrange_outputs(None);
        self.redraw = true;
    }

    pub fn display_action(&mut self, action: Action) {
        if self.extra.login_monitors > 0 {
            self.desktop.message = Some("Remote displays are managed by the RDP client".into());
            self.wm.changed = true;
            return;
        }
        self.extra.pending = Some(action);
    }

    pub fn apply_display_action(&mut self, backend: &mut Backend) {
        let Some(action) = self.extra.pending.take().filter(|_| !self.lock.active()) else {
            return;
        };
        let result = match action {
            Action::CreateDisplay {
                workspace,
                size: [w, h],
            } => {
                let key = (1..=7).map(OutputKey::Virtual).find(|k| {
                    !self.extra.heads.iter().any(|h| h.key.as_ref() == Some(k))
                        && !self.extra.saved.iter().any(|s| s.key == *k)
                });
                key.ok_or_else(|| "No free virtual output".into())
                    .and_then(|k| {
                        self.extend((w, h).into(), Some(workspace), Some(k))
                            .map(|_| ())
                    })
            }
            Action::RemoveDisplay(id) => {
                self.remove_output(id, true);
                Ok(())
            }
            Action::SetDisplay(change) => self.configure_displays(Some(backend), &[change]),
            Action::ConfigureDisplays(changes) => self.configure_displays(Some(backend), &changes),
            Action::AssignDisplay { id, workspace } if self.available_desk(workspace) => {
                let Some(output) = self.extra.output(id).cloned() else {
                    return;
                };
                if self.remote.as_ref().is_some_and(|r| r.display() == id)
                    || self.capture.active_for(&output)
                {
                    Err("Stop sharing before changing desks".into())
                } else {
                    self.unbind_desk(self.extra.desk(id).unwrap());
                    self.extra
                        .heads
                        .iter_mut()
                        .find(|h| h.id == id)
                        .unwrap()
                        .desk = workspace;
                    self.wm.bind_desk(workspace, Some(&output));
                    self.recheck_pointer();
                    self.redraw = true;
                    Ok(())
                }
            }
            _ => Err("Display or desk is unavailable".into()),
        };
        if let Err(error) = result {
            self.desktop.message = Some(error.to_string());
            self.wm.changed = true;
        } else {
            self.save_settings();
        }
    }

    pub(crate) fn configure_displays(
        &mut self,
        backend: Option<&mut Backend>,
        changes: &[DisplayConfig],
    ) -> Result<()> {
        if self.lock.active()
            || self.extra.login_monitors > 0
                && !self.remote.as_ref().is_some_and(|r| r.changing_monitors)
            || changes.is_empty()
            || changes.len() > self.extra.heads.len() + 1
        {
            return Err("Display configuration unavailable".into());
        }
        let mut rects = self.rectangles();
        let mut plan = Vec::with_capacity(changes.len());
        let mut moved = false;
        for (
            i,
            &DisplayConfig {
                id,
                size,
                scale,
                rotation,
                refresh,
                position,
            },
        ) in changes.iter().enumerate()
        {
            if changes[..i].iter().any(|other| other.id == id) {
                return Err("Duplicate output".into());
            }
            let (index, output) = if id == self.wm.scope.display {
                (0, &self.output)
            } else {
                let i = self
                    .extra
                    .heads
                    .iter()
                    .position(|h| h.id == id)
                    .ok_or("Unknown output")?;
                (i + 1, &self.extra.heads[i].output)
            };
            let (mode, transform, scale) = mode_config(output, size, scale, rotation, refresh)
                .ok_or("Unsupported display mode")?;
            let previous = output.current_mode().unwrap();
            if previous != mode && self.virtual_output(id).is_none() {
                return Err("Only virtual outputs support mode changes".into());
            }
            if let Some([x, y]) = position {
                if x.unsigned_abs() > 32768 || y.unsigned_abs() > 32768 {
                    return Err("Invalid display position".into());
                }
                moved |= rects[index].loc != (x, y).into();
                rects[index].loc = (x, y).into();
            }
            rects[index].size = logical_mode((mode, transform, scale));
            if mode != previous
                || transform != output.current_transform()
                || scale.fractional_scale() != output.current_scale().fractional_scale()
            {
                plan.push((index, output.clone(), mode, transform, scale));
            }
        }
        if !moved && self.extra.positioned && !plan.is_empty() && self.extra.login_monitors == 0 {
            keep_edges(&self.rectangles(), &mut rects);
            moved = true;
        }
        if moved || self.extra.login_monitors > 0 {
            let origin = rects[0].loc;
            for rect in &mut rects {
                rect.loc -= origin;
            }
            if !self.valid_placement(&rects) {
                return Err("Displays overlap or a local display is unreachable".into());
            }
        }
        let Some(backend) = backend else {
            return Ok(());
        };
        if !moved && plan.is_empty() {
            return Ok(());
        }
        // Stage all fallible allocations before publishing any mode, layout or capture change.
        let mut images = Vec::new();
        for &(index, ref output, mode, _, _) in &plan {
            if index != 0 && mode.size != output.current_mode().unwrap().size {
                let target = self.extra.heads[index - 1].target.as_mut().unwrap();
                images.push((
                    index,
                    target
                        .renderer
                        .create_buffer(Fourcc::Xrgb8888, (mode.size.w, mode.size.h).into())?,
                ));
            }
        }
        if let Some((_, _, mode, _, _)) = plan.iter().find(|(index, ..)| *index == 0)
            && mode.size != self.output.current_mode().unwrap().size
        {
            backend.resize_virtual(mode.size)?;
        }
        self.decide(false);
        self.cancel_touches();
        for (index, image) in images {
            self.extra.heads[index - 1].target.as_mut().unwrap().image = image;
        }
        if moved {
            self.extra.positioned = true;
            self.position_outputs(&rects);
        }
        for (index, output, mode, transform, scale) in plan {
            let previous = output.current_mode().unwrap();
            let rotated = output.current_transform().transform_size(previous.size);
            self.discard_output(&output);
            if mode != previous {
                output.delete_mode(previous);
                output.set_preferred(mode);
            }
            output.change_current_state(
                (mode != previous).then_some(mode),
                Some(transform),
                Some(scale),
                None,
            );
            if rotated != transform.transform_size(mode.size) {
                if index == 0 {
                    self.capture.resize_main(&output, mode.size);
                } else {
                    self.capture.resize_for(&output, mode.size);
                }
            }
            if index == 0 {
                self.lock.resize(self.output_size().to_physical(1));
                self.panel_clip = None;
                self.arrange_layers();
                self.wm.resize(&output, None);
            } else {
                let head = &mut self.extra.heads[index - 1];
                head.next_frame = Instant::now();
                if let Some(target) = &mut head.target {
                    target.damage = OutputDamageTracker::from_output(&output);
                }
                self.lock.resize_extra(&output);
                self.wm.bind_desk(head.desk, Some(&output));
            }
        }
        self.arrange_outputs(None);
        self.scale_changed();
        self.redraw = true;
        self.wm.changed = true;
        Ok(())
    }

    pub fn draw_extra(&mut self, time: Duration) -> Result<()> {
        if self.lock.active() {
            return Ok(());
        }
        for index in 0..self.extra.heads.len() {
            let head = &mut self.extra.heads[index];
            if !head.due {
                continue;
            }
            if let Some(mut target) = head.target.take() {
                let output = head.output.clone();
                let desk = head.desk;
                let size = output.current_mode().unwrap().size;
                let renderer = &mut target.renderer;
                let mut buffer = renderer.bind(&mut target.image)?;
                let result = crate::display::render_desk(
                    self,
                    desk,
                    &output,
                    renderer,
                    &mut buffer,
                    1,
                    &mut target.damage,
                )?;
                if self
                    .capture
                    .wants_frame_for(&output, result.damage.is_some())
                {
                    let mapping = renderer.copy_framebuffer(
                        &buffer,
                        Rectangle::from_size((size.w, size.h).into()),
                        Fourcc::Xrgb8888,
                    );
                    match mapping {
                        Ok(mapping) => self.capture.present_for(
                            &output,
                            size,
                            renderer.map_texture(&mapping).ok(),
                            mapping.flipped(),
                        ),
                        Err(_) => self.capture.present_for(&output, size, None, false),
                    }
                }
                self.virtual_frame(&output, &result.states, result.damage.is_some(), time);
                drop(buffer);
                self.extra.heads[index].target = Some(target);
            }
            let head = &mut self.extra.heads[index];
            head.pending |= crate::animation::moving(&head.output);
        }
        Ok(())
    }
}
