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
use winnerboard_core::{Action, Display, DisplayId, DisplayKind, WorkspaceId};

use crate::{Result, State, display::Backend};

pub fn logical_size(output: &Output) -> Size<i32, Logical> {
    output
        .current_transform()
        .transform_size(output.current_mode().unwrap().size)
        .to_f64()
        .to_logical(output.current_scale().fractional_scale())
        .to_i32_round()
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
    if !crate::valid_size((w, h).into())
        || !(100..=300).contains(&scale)
        || !scale.is_multiple_of(25)
        || refresh.is_some_and(|r| !(24_000..=120_000).contains(&r))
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
    next_frame: Instant,
    pending: bool,
}

impl Virtual {
    fn new(output: &Output) -> Result<Self> {
        let mut renderer = PixmanRenderer::new()?;
        let size = output.current_mode().unwrap().size;
        Ok(Self {
            image: renderer.create_buffer(Fourcc::Xrgb8888, (size.w, size.h).into())?,
            damage: OutputDamageTracker::from_output(output),
            renderer,
            next_frame: Instant::now(),
            pending: false,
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
    pub pending: Option<Action>,
}

impl Extra {
    pub fn request_frames(&mut self, visible: bool) {
        for head in &mut self.heads {
            if let Some(target) = &mut head.target {
                target.pending = visible;
                if !visible {
                    crate::display::clear_scene::<PixmanRenderer>(&head.output);
                }
            }
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.heads
            .iter()
            .filter_map(|h| h.target.as_ref())
            .filter(|target| target.pending)
            .map(|target| target.next_frame)
            .min()
    }

    pub fn physical_refresh(&self) -> Option<i32> {
        self.heads
            .iter()
            .filter(|h| h.kind == DisplayKind::Physical)
            .filter_map(|h| h.output.current_mode().map(|m| m.refresh))
            .max()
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
            if head.kind != DisplayKind::Physical || self.lock.active() {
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

    pub(crate) fn clamp_pointer(&self, mut point: Point<f64, Logical>) -> Point<f64, Logical> {
        let mut desks = self.local_desks();
        let mut desk = desks.next().unwrap();
        for next in desks {
            let edge = f64::from(desk.origin.x + desk.viewport.w);
            if point.x < edge {
                break;
            }
            if point.x < f64::from(next.origin.x) {
                // A right-side cutout must not trap relative motion on either screen.
                if self.seat.get_pointer().unwrap().current_location().x >= f64::from(next.origin.x)
                {
                    break;
                }
                point.x += f64::from(next.origin.x) - edge;
            }
            desk = next;
        }
        point.x = point.x.clamp(
            f64::from(desk.origin.x),
            f64::from(desk.origin.x + desk.viewport.w).next_down(),
        );
        point.y = point.y.clamp(
            f64::from(desk.origin.y),
            f64::from(desk.origin.y + desk.viewport.h - 1),
        );
        point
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

    pub(crate) fn arrange_outputs(&mut self) {
        let mut x = self.output_size().w;
        // Keep the pointer's local desktop contiguous even when a virtual head was added first.
        self.extra
            .heads
            .sort_by_key(|head| head.kind == DisplayKind::Virtual);
        for (output, _) in self.extra.outputs() {
            if output.current_location().x != x {
                output.change_current_state(None, None, None, Some((x, 0).into()));
            }
            x += logical_size(output).w;
        }
        self.recheck_pointer();
    }

    fn attach_output(
        &mut self,
        desk: WorkspaceId,
        mode: Mode,
        kind: DisplayKind,
    ) -> Result<DisplayId> {
        if !self.available_desk(desk) || self.extra.heads.len() >= 7 {
            return Err("Select an unused desk for this display".into());
        }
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
        output.change_current_state(Some(mode), None, None, None);
        let target = (kind == DisplayKind::Virtual)
            .then(|| Virtual::new(&output))
            .transpose()?;
        let global = output.create_global::<State>(&self.handle);
        self.wm.bind_desk(desk, Some(&output));
        self.extra.heads.push(Head {
            id,
            kind,
            output,
            global,
            desk,
            target,
        });
        self.extra.next = id.0 + 1;
        self.arrange_outputs();
        self.redraw = true;
        Ok(id)
    }

    pub fn extend(
        &mut self,
        size: Size<i32, Physical>,
        desk: Option<WorkspaceId>,
    ) -> Result<DisplayId> {
        if !crate::valid_size(size) {
            return Err("Invalid virtual display size".into());
        }
        let desk = match desk {
            Some(id) => id,
            None => self.spare_desk()?,
        };
        self.attach_output(
            desk,
            Mode {
                size,
                refresh: 60_000,
            },
            DisplayKind::Virtual,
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
        let id = self.wm.add_desk(String::new()).ok_or("No unused desk")?;
        self.save_settings();
        Ok(id)
    }

    #[cfg(feature = "tty")]
    pub fn attach_physical(&mut self, mode: Mode) -> Option<DisplayId> {
        let desk = self.spare_desk().ok()?;
        self.attach_output(desk, mode, DisplayKind::Physical).ok()
    }

    #[cfg(feature = "tty")]
    pub fn detach_physical(&mut self, id: DisplayId) {
        self.remove_output(id, false);
    }

    fn unbind_desk(&mut self, desk: WorkspaceId) {
        if self.extra.physical_desk(desk) {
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
        self.capture.stop_for(&head.output);
        self.lock.remove_output(&head.output);
        self.handle.remove_global::<Self>(head.global);
        self.arrange_outputs();
        self.redraw = true;
    }

    pub fn display_action(&mut self, action: Action) {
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
            } => self.extend((w, h).into(), Some(workspace)).map(|_| ()),
            Action::RemoveDisplay(id) => {
                self.remove_output(id, true);
                Ok(())
            }
            Action::SetDisplay {
                id,
                size,
                scale,
                rotation,
                refresh,
            } => self.change_display(backend, id, size, scale, rotation, refresh),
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
        }
    }

    pub fn change_display(
        &mut self,
        backend: &mut Backend,
        id: DisplayId,
        size: [i32; 2],
        scale: u16,
        rotation: u16,
        refresh: Option<i32>,
    ) -> Result<()> {
        if self.lock.active() {
            return Err("Unsupported display mode".into());
        }
        let output = if id == self.wm.scope.display {
            &self.output
        } else {
            self.extra.output(id).ok_or("Unknown output")?
        };
        let (mode, transform, scale) = mode_config(output, size, scale, rotation, refresh)
            .ok_or("Unsupported display mode")?;
        let size = mode.size;
        if id == self.wm.scope.display {
            self.decide(false);
            if mode != self.output.current_mode().unwrap() {
                backend.resize_virtual(self, mode)?;
            }
            self.cancel_touches();
            self.discard_output(&self.output.clone());
            let previous = self.output.current_transform();
            self.output
                .change_current_state(None, Some(transform), Some(scale), None);
            if previous.transform_size(size) != transform.transform_size(size) {
                self.capture.resize_main(&self.output, size);
            }
            self.scale_changed();
            self.panel_clip = None;
            self.arrange_layers();
            self.wm.resize(&self.output, None);
        } else {
            let head = self
                .extra
                .heads
                .iter_mut()
                .find(|h| h.id == id)
                .ok_or("Unknown output")?;
            let previous = head.output.current_mode().unwrap();
            let previous_transform = head.output.current_transform();
            if mode != previous {
                let target = head.target.as_mut().ok_or("Not a virtual display")?;
                if size != previous.size {
                    target.image = target
                        .renderer
                        .create_buffer(Fourcc::Xrgb8888, (size.w, size.h).into())?;
                }
                target.next_frame = Instant::now();
                head.output.delete_mode(previous);
                head.output.set_preferred(mode);
            }
            head.output.change_current_state(
                (mode != previous).then_some(mode),
                Some(transform),
                Some(scale),
                None,
            );
            if size != previous.size
                || previous_transform.transform_size(size) != transform.transform_size(size)
            {
                self.capture.resize_for(&head.output, size);
            }
            self.lock.resize_extra(&head.output);
            self.wm.bind_desk(head.desk, Some(&head.output));
        }
        self.arrange_outputs();
        self.redraw = true;
        self.wm.changed = true;
        Ok(())
    }

    pub fn draw_extra(&mut self, now: Instant, time: Duration, refresh_limit: i32) -> Result<()> {
        if self.lock.active() {
            self.extra.request_frames(false);
            return Ok(());
        }
        for index in 0..self.extra.heads.len() {
            let head = &mut self.extra.heads[index];
            if let Some(mut target) = head
                .target
                .take_if(|target| target.pending && now >= target.next_frame)
            {
                let output = head.output.clone();
                let desk = head.desk;
                let mode = output.current_mode().unwrap();
                target.pending = false;
                target.next_frame = now
                    + Duration::from_secs_f64(1000.0 / f64::from(mode.refresh.min(refresh_limit)));
                let size = mode.size;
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
                target.pending = crate::animation::moving(&output);
                drop(buffer);
                self.extra.heads[index].target = Some(target);
            }
        }
        Ok(())
    }
}
