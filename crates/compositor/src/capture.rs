use crate::{Role, State};
use smithay::{
    backend::allocator::{Buffer, Fourcc},
    output::Output,
    reexports::{
        rustix::time::{ClockId, clock_gettime},
        wayland_protocols::ext::{
            image_capture_source::v1::server::{
                ext_foreign_toplevel_image_capture_source_manager_v1::{
                    self as toplevels, ExtForeignToplevelImageCaptureSourceManagerV1 as Toplevels,
                },
                ext_image_capture_source_v1::{self as source, ExtImageCaptureSourceV1 as Source},
                ext_output_image_capture_source_manager_v1::{
                    self as outputs, ExtOutputImageCaptureSourceManagerV1 as Outputs,
                },
            },
            image_copy_capture::v1::server::{
                ext_image_copy_capture_cursor_session_v1::{
                    self as cursor, ExtImageCopyCaptureCursorSessionV1 as Cursor,
                },
                ext_image_copy_capture_frame_v1::{
                    self as frame, ExtImageCopyCaptureFrameV1 as Frame, FailureReason,
                },
                ext_image_copy_capture_manager_v1::{
                    self as manager, ExtImageCopyCaptureManagerV1 as Manager,
                },
                ext_image_copy_capture_session_v1::{
                    self as session, ExtImageCopyCaptureSessionV1 as Session,
                },
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_output::Transform as WlTransform, wl_shm::Format},
        },
    },
    utils::{Physical, Rectangle, Size, Transform},
    wayland::{
        dmabuf::get_dmabuf, foreign_toplevel_list::ForeignToplevelHandle,
        shm::with_buffer_contents_mut,
    },
};
use std::sync::OnceLock;
use winnerboard_core::{DisplayId, DisplayKind, PREVIEW_SIZE, Page, WindowId};

type Rect = Rectangle<i32, Physical>;

pub struct Capture {
    streams: Vec<Stream>,
    enabled: bool,
}

enum Target {
    Output(Output),
    Window(ForeignToplevelHandle),
}

fn preview_size() -> Size<i32, Physical> {
    let [w, h] = PREVIEW_SIZE.map(|n| n as i32);
    (w, h).into()
}

struct Stream {
    extra: Option<Output>,
    preview: Option<(WindowId, ForeignToplevelHandle)>,
    session: Session,
    node: Option<u64>,
    stopped: bool,
    damage: Option<Rect>,
    frame: Option<Request>,
}

struct Request {
    frame: Frame,
    buffer: Option<WlBuffer>,
    repair: Option<Rect>,
    submitted: bool,
}

impl Stream {
    fn constraints(&self, size: Size<i32, Physical>) {
        self.session.buffer_size(size.w as u32, size.h as u32);
        self.session.shm_format(Format::Xrgb8888);
        if let Some(node) = self.node {
            self.session.dmabuf_device(node.to_ne_bytes().to_vec());
            self.session
                .dmabuf_format(Fourcc::Xrgb8888 as u32, 0u64.to_ne_bytes().to_vec());
        }
        self.session.done();
    }

    fn wants_frame(&self) -> bool {
        !self.stopped
            && self.damage.is_some()
            && self
                .frame
                .as_ref()
                .is_some_and(|r| r.submitted && r.buffer.is_some())
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Some((frame, _)) = self.pending() {
            frame.failed(FailureReason::Stopped);
        }
        if self.session.is_alive() {
            self.session.stopped();
        }
    }

    fn pending(&mut self) -> Option<(&Frame, WlBuffer)> {
        let request = self.frame.as_mut().filter(|r| r.submitted)?;
        Some((&request.frame, request.buffer.take()?))
    }

    fn ready(&mut self, size: Size<i32, Physical>, transformed: bool) {
        let frame = &self.frame.as_ref().unwrap().frame;
        let full = Rect::from_size(size);
        let damage = self
            .damage
            .take()
            .filter(|_| !transformed)
            .and_then(|d| d.intersection(full))
            .unwrap_or(full);
        let now = clock_gettime(ClockId::Monotonic);
        frame.transform(WlTransform::Normal);
        frame.damage(damage.loc.x, damage.loc.y, damage.size.w, damage.size.h);
        frame.presentation_time(
            (now.tv_sec >> 32) as u32,
            now.tv_sec as u32,
            now.tv_nsec as u32,
        );
        frame.ready();
    }
}

impl Capture {
    pub fn new(handle: &DisplayHandle, enabled: bool, previews: bool) -> Self {
        if enabled {
            handle.create_global::<State, Outputs, _>(1, ());
        }
        if previews {
            handle.create_global::<State, Toplevels, _>(1, ());
        }
        if enabled || previews {
            handle.create_global::<State, Manager, _>(1, Access { enabled, previews });
        }
        Self {
            streams: Vec::new(),
            enabled,
        }
    }

    pub fn active(&self) -> bool {
        self.streams
            .iter()
            .any(|stream| stream.preview.is_none() && !stream.stopped)
    }

    fn add(
        &mut self,
        session: Session,
        size: Option<Size<i32, Physical>>,
        extra: Option<Output>,
        preview: Option<(WindowId, ForeignToplevelHandle)>,
        node: Option<u64>,
    ) {
        let stream = Stream {
            extra,
            preview,
            session,
            node,
            stopped: size.is_none(),
            damage: size.map(Rect::from_size),
            frame: None,
        };
        if let Some(size) = size {
            stream.constraints(size);
        } else {
            stream.session.stopped();
        }
        self.streams.push(stream);
    }

    pub fn stop(&mut self) {
        self.enabled = false;
        for stream in self.streams.iter_mut().filter(|s| s.preview.is_none()) {
            stream.stop();
        }
    }

    pub fn stop_previews(&mut self) {
        for stream in self.streams.iter_mut().filter(|s| s.preview.is_some()) {
            stream.stop();
        }
    }

    pub fn pending_previews(&self) -> Vec<WindowId> {
        let mut ids = Vec::new();
        for stream in self.streams.iter().filter(|s| s.wants_frame()) {
            if let Some((id, _)) = &stream.preview
                && !ids.contains(id)
            {
                ids.push(*id);
            }
        }
        ids
    }

    pub fn active_for(&self, output: &Output) -> bool {
        self.streams
            .iter()
            .any(|s| !s.stopped && s.extra.as_ref() == Some(output))
    }

    pub fn stop_for(&mut self, output: &Output) {
        for stream in &mut self.streams {
            if stream.extra.as_ref() == Some(output) {
                stream.stop();
            }
        }
    }

    #[cfg(feature = "tty")]
    pub fn resize(&mut self, size: Size<i32, Physical>) {
        self.resize_target(None, size, Transform::Normal);
    }

    pub fn resize_main(&mut self, output: &Output, size: Size<i32, Physical>) {
        self.resize_target(None, size, output.current_transform());
    }

    pub fn resize_for(&mut self, output: &Output, size: Size<i32, Physical>) {
        self.resize_target(Some(output), size, output.current_transform());
    }

    fn resize_target(
        &mut self,
        extra: Option<&Output>,
        size: Size<i32, Physical>,
        transform: Transform,
    ) {
        for stream in self
            .streams
            .iter_mut()
            .filter(|s| s.preview.is_none() && s.extra.as_ref() == extra && !s.stopped)
        {
            if !crate::valid_size(size) {
                stream.stop();
                continue;
            }
            stream.damage = Some(Rect::from_size(transform.transform_size(size)));
            if transform != Transform::Normal {
                stream.node = None;
            }
            if stream.session.is_alive() {
                stream.constraints(transform.transform_size(size));
            }
            if let Some((frame, _)) = stream.pending() {
                frame.failed(FailureReason::BufferConstraints);
            }
        }
    }

    pub fn wants_frame(&mut self, damage: Option<&[Rect]>) -> bool {
        self.wants_target(None, damage)
    }

    pub fn wants_frame_for(&mut self, output: &Output, damage: Option<&[Rect]>) -> bool {
        self.wants_target(Some(output), damage)
    }

    fn wants_target(&mut self, extra: Option<&Output>, damage: Option<&[Rect]>) -> bool {
        let mut wanted = false;
        let damage = damage
            .unwrap_or_default()
            .iter()
            .copied()
            .reduce(Rect::merge);
        for stream in self
            .streams
            .iter_mut()
            .filter(|s| !s.stopped && s.preview.is_none() && s.extra.as_ref() == extra)
        {
            if let Some(rect) = damage {
                stream.damage = Some(stream.damage.map_or(rect, |old| old.merge(rect)));
            }
            wanted |= stream.wants_frame();
        }
        wanted
    }

    pub fn copy_region(&self, extra: Option<&Output>, size: Size<i32, Physical>) -> Rect {
        let full = Rect::from_size(size);
        self.streams
            .iter()
            .filter(|s| s.wants_frame() && s.extra.as_ref() == extra && s.preview.is_none())
            .flat_map(|s| {
                s.damage
                    .into_iter()
                    .chain(s.frame.as_ref().and_then(|r| r.repair))
            })
            .filter_map(|rect| rect.intersection(full))
            .reduce(Rect::merge)
            .unwrap_or(full)
    }

    pub fn present_dma(
        &mut self,
        buffers: &crate::buffers::Buffers,
        image: Option<&winnerboard_graphics::Image>,
    ) -> bool {
        let mut needs_pixels = false;
        for stream in self
            .streams
            .iter_mut()
            .filter(|s| s.wants_frame() && s.extra.is_none() && s.preview.is_none())
        {
            let buffer = stream
                .frame
                .as_ref()
                .and_then(|r| r.buffer.as_ref())
                .unwrap();
            if get_dmabuf(buffer).is_err() {
                needs_pixels = true;
                continue;
            }
            let (frame, buffer) = stream.pending().unwrap();
            if buffer.is_alive()
                && let Some(image) = image
                && buffers.slot(&buffer).is_some_and(|slot| slot.copy(image))
            {
                stream.ready((image.width() as i32, image.height() as i32).into(), false);
            } else {
                frame.failed(FailureReason::BufferConstraints);
                stream.node = None;
            }
        }
        needs_pixels
    }

    pub fn present_region(
        &mut self,
        extra: Option<&Output>,
        size: Size<i32, Physical>,
        area: Rect,
        pixels: &[u8],
    ) {
        self.present_target(
            extra,
            None,
            size,
            Transform::Normal,
            Some((pixels, area)),
            false,
        );
    }

    pub fn present(
        &mut self,
        size: Size<i32, Physical>,
        transform: Transform,
        pixels: Option<&[u8]>,
        flipped: bool,
    ) {
        self.present_target(
            None,
            None,
            size,
            transform,
            pixels.map(|p| (p, Rect::from_size(transform.transform_size(size)))),
            flipped,
        );
    }

    pub fn present_for(
        &mut self,
        output: &Output,
        size: Size<i32, Physical>,
        pixels: Option<&[u8]>,
        flipped: bool,
    ) {
        self.present_target(
            Some(output),
            None,
            size,
            output.current_transform(),
            pixels.map(|p| {
                (
                    p,
                    Rect::from_size(output.current_transform().transform_size(size)),
                )
            }),
            flipped,
        );
    }

    pub fn present_preview(&mut self, id: WindowId, pixels: Option<&[u8]>, flipped: bool) {
        self.present_target(
            None,
            Some(id),
            preview_size(),
            Transform::Normal,
            pixels.map(|p| (p, Rect::from_size(preview_size()))),
            flipped,
        );
    }

    fn present_target(
        &mut self,
        extra: Option<&Output>,
        id: Option<WindowId>,
        size: Size<i32, Physical>,
        transform: Transform,
        pixels: Option<(&[u8], Rect)>,
        flipped: bool,
    ) {
        let size = transform.transform_size(size);
        for stream in self.streams.iter_mut().filter(|s| {
            s.wants_frame() && s.extra.as_ref() == extra && s.preview.as_ref().map(|p| p.0) == id
        }) {
            let Some((frame, buffer)) = stream.pending() else {
                continue;
            };
            let Some(pixels) = pixels else {
                frame.failed(FailureReason::Unknown);
                continue;
            };
            if !copy(&buffer, size, Some(pixels), transform, flipped) {
                frame.failed(FailureReason::BufferConstraints);
                continue;
            }
            stream.ready(size, transform != Transform::Normal || flipped);
        }
    }
}

fn copy(
    buffer: &WlBuffer,
    size: Size<i32, Physical>,
    pixels: Option<(&[u8], Rect)>,
    transform: Transform,
    flipped: bool,
) -> bool {
    buffer.is_alive()
        && with_buffer_contents_mut(buffer, |ptr, len, data| {
            if data.format != Format::Xrgb8888 || (data.width, data.height) != (size.w, size.h) {
                return None;
            }
            let row = usize::try_from(size.w).ok()?.checked_mul(4)?;
            let height = usize::try_from(size.h).ok()?;
            let offset = usize::try_from(data.offset).ok()?;
            let stride = usize::try_from(data.stride).ok()?;
            if row == 0
                || stride < row
                || offset
                    .checked_add(stride.checked_mul(height.checked_sub(1)?)?)?
                    .checked_add(row)?
                    > len
            {
                return None;
            }
            if let Some((pixels, area)) = pixels {
                if !Rect::from_size(size).contains_rect(area) {
                    return None;
                }
                write_pixels(area.size, pixels, transform, flipped, |x, y, bytes| {
                    let x = x + area.loc.x as usize;
                    let y = y + area.loc.y as usize;
                    // SAFETY: Rotation stays within the validated rows; the compositor's
                    // private pixels cannot overlap the client mapping.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            bytes.as_ptr(),
                            ptr.add(offset + y * stride + x * 4),
                            bytes.len(),
                        )
                    }
                })?;
            }
            Some(())
        })
        .is_ok_and(|result| result.is_some())
}

pub(crate) fn annotation_frame(
    size: Size<i32, Physical>,
    pixels: &[u8],
    transform: Transform,
    flipped: bool,
) -> Option<(Size<i32, Physical>, Vec<u8>)> {
    let size = transform.transform_size(size);
    let stride = size.w as usize * 4;
    let mut frame = Vec::new();
    let len = stride * size.h as usize;
    frame.try_reserve_exact(len).ok()?;
    frame.resize(len, 0);
    write_pixels(size, pixels, transform, flipped, |x, y, bytes| {
        let start = y * stride + x * 4;
        frame[start..start + bytes.len()].copy_from_slice(bytes);
    })?;
    Some((size, frame))
}

fn write_pixels(
    size: Size<i32, Physical>,
    pixels: &[u8],
    transform: Transform,
    flipped: bool,
    mut write: impl FnMut(usize, usize, &[u8]),
) -> Option<()> {
    let row = usize::try_from(size.w).ok()?.checked_mul(4)?;
    let height = usize::try_from(size.h).ok()?;
    if pixels.len() != row.checked_mul(height)? {
        return None;
    }
    let source = transform.transform_size(size);
    let width = source.w as usize;
    for (y, src) in pixels.chunks_exact(width * 4).enumerate() {
        let y = if flipped {
            source.h as usize - 1 - y
        } else {
            y
        };
        if transform == Transform::Normal {
            write(0, y, src);
            continue;
        }
        for (x, pixel) in src.as_chunks::<4>().0.iter().enumerate() {
            let (dx, dy) = match transform {
                Transform::_90 => (source.h as usize - 1 - y, x),
                Transform::_180 => (width - 1 - x, height - 1 - y),
                Transform::_270 => (y, width - 1 - x),
                _ => return None,
            };
            write(dx, dy, pixel);
        }
    }
    Some(())
}

pub struct Access {
    enabled: bool,
    previews: bool,
}

macro_rules! capture_global {
    ($ty:ty, $data:ty, $visible:expr) => {
        impl GlobalDispatch<$ty, $data> for State {
            fn can_view(client: Client, access: &$data) -> bool {
                client
                    .get_data::<crate::Client>()
                    .is_some_and(|c| ($visible)(c.role, access))
            }
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<$ty>,
                _: &$data,
                init: &mut DataInit<'_, Self>,
            ) {
                init.init(resource, ());
            }
        }
    };
}
capture_global!(Outputs, (), |role, _| matches!(
    role,
    Role::Capture | Role::CaptureOutput(_) | Role::Rdp(_)
));
capture_global!(Toplevels, (), |role, _| role == Role::Shell);
capture_global!(Manager, Access, |role, access: &Access| match role {
    Role::Capture | Role::CaptureOutput(_) | Role::Rdp(_) => access.enabled,
    Role::Shell => access.previews,
    _ => false,
});

impl Dispatch<Toplevels, ()> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Toplevels,
        request: toplevels::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let toplevels::Request::CreateSource {
            source,
            toplevel_handle,
        } = request
        {
            init.init(
                source,
                ForeignToplevelHandle::from_resource(&toplevel_handle).map(Target::Window),
            );
        }
    }
}

impl Dispatch<Outputs, ()> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Outputs,
        request: outputs::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let outputs::Request::CreateSource { source, output } = request {
            init.init(source, Output::from_resource(&output).map(Target::Output));
        }
    }
}

impl Dispatch<Source, Option<Target>> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Source,
        _: source::Request,
        _: &Option<Target>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<Manager, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        manager: &Manager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::CreateSession {
                session,
                source,
                options,
            } => {
                let session = init.init(session, ());
                let WEnum::Value(options) = options else {
                    manager.post_error(manager::Error::InvalidOption, "invalid capture options");
                    return;
                };
                let target = source
                    .data::<Option<Target>>()
                    .and_then(Option::as_ref)
                    .filter(|_| options.is_empty() && !state.lock.active());
                match target {
                    Some(Target::Output(output)) if state.capture.enabled => {
                        let role = client.get_data::<crate::Client>().map(|c| c.role);
                        let authorized = match role {
                            Some(Role::Rdp(DisplayId(1))) if output != &state.output => {
                                (2..=state.extra.login_monitors)
                                    .filter_map(|id| state.extra.output(DisplayId(id)))
                                    .find(|&head| head == output)
                            }
                            Some(
                                Role::Capture
                                | Role::CaptureOutput(DisplayId(1))
                                | Role::Rdp(DisplayId(1)),
                            ) => Some(&state.output),
                            Some(Role::CaptureOutput(id) | Role::Rdp(id)) => state.extra.output(id),
                            _ => None,
                        };
                        let size = authorized
                            .filter(|o| *o == output)
                            .and_then(Output::current_mode)
                            .map(|mode| mode.size)
                            .filter(|size| crate::valid_size(*size))
                            .map(|size| output.current_transform().transform_size(size));
                        state.capture.add(
                            session,
                            size,
                            (output != &state.output).then(|| output.clone()),
                            None,
                            state.buffers.capture_node().filter(|_| {
                                role == Some(Role::Rdp(DisplayId(1)))
                                    && state.wm.kind == DisplayKind::Virtual
                                    && state.extra.login_monitors <= 1
                                    && output == &state.output
                                    && output.current_transform() == Transform::Normal
                            }),
                        );
                    }
                    Some(Target::Window(handle))
                        if state.desktop.previews && state.desktop.page == Page::Overview =>
                    {
                        let preview = state
                            .toplevels
                            .resolve(handle)
                            .map(|id| (id, handle.clone()));
                        state.capture.add(
                            session,
                            preview.as_ref().map(|_| preview_size()),
                            None,
                            preview,
                            None,
                        );
                    }
                    _ => state.capture.add(session, None, None, None, None),
                }
            }
            manager::Request::CreatePointerCursorSession { session, .. } => {
                init.init(session, OnceLock::<()>::new());
            }
            _ => {}
        }
    }
}

impl Dispatch<Cursor, OnceLock<()>> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        cursor: &Cursor,
        request: cursor::Request,
        created: &OnceLock<()>,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let cursor::Request::GetCaptureSession { session } = request {
            let session = init.init(session, ());
            if created.set(()).is_err() {
                cursor.post_error(
                    cursor::Error::DuplicateSession,
                    "cursor session already created",
                );
            } else {
                state.capture.add(session, None, None, None, None);
            }
        }
    }
}

impl Dispatch<Session, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        session: &Session,
        request: session::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let session::Request::CreateFrame { frame } = request {
            let frame = init.init(frame, ());
            let Some(stream) = state
                .capture
                .streams
                .iter_mut()
                .find(|s| s.session == *session)
            else {
                return;
            };
            if stream.frame.is_some() {
                session.post_error(
                    session::Error::DuplicateFrame,
                    "previous frame still exists",
                );
                return;
            }
            stream.frame = Some(Request {
                frame,
                buffer: None,
                repair: None,
                submitted: false,
            });
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, session: &Session, _: &()) {
        state
            .capture
            .streams
            .retain(|s| s.session != *session || s.frame.is_some());
    }
}

impl Dispatch<Frame, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        frame: &Frame,
        request: frame::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let Some((r, stopped, dirty, extra, preview, dma)) =
            state.capture.streams.iter_mut().find_map(|s| {
                s.frame.as_mut().filter(|r| r.frame == *frame).map(|r| {
                    (
                        r,
                        s.stopped,
                        s.damage.is_some(),
                        s.extra.as_ref(),
                        s.preview.as_ref(),
                        s.node.is_some(),
                    )
                })
            })
        else {
            return;
        };
        match request {
            frame::Request::Destroy => {}
            _ if r.submitted => {
                frame.post_error(frame::Error::AlreadyCaptured, "frame already submitted")
            }
            frame::Request::AttachBuffer { buffer } => r.buffer = Some(buffer),
            frame::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } if x < 0 || y < 0 || width <= 0 || height <= 0 => frame.post_error(
                frame::Error::InvalidBufferDamage,
                "invalid damage rectangle",
            ),
            frame::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                let rect = Rect::from_extremities(
                    (x, y),
                    (x.saturating_add(width), y.saturating_add(height)),
                );
                r.repair = Some(r.repair.map_or(rect, |old| old.merge(rect)));
            }
            frame::Request::Capture => {
                r.submitted = true;
                let Some(buffer) = r.buffer.take() else {
                    frame.post_error(frame::Error::NoBuffer, "missing buffer");
                    return;
                };
                let size = match extra {
                    None if preview.is_some() => Some(preview_size()),
                    None => state
                        .output
                        .current_mode()
                        .map(|m| state.output.current_transform().transform_size(m.size)),
                    Some(output) => state
                        .extra
                        .outputs()
                        .find(|(o, _)| *o == output)
                        .and_then(|(o, _)| o.current_mode())
                        .map(|m| output.current_transform().transform_size(m.size)),
                };
                if stopped
                    || state.lock.active()
                    || size.is_none()
                    || preview.is_some_and(|(id, handle)| {
                        !state.desktop.previews
                            || state.desktop.page != Page::Overview
                            || state.toplevels.resolve(handle) != Some(*id)
                    })
                {
                    frame.failed(FailureReason::Stopped);
                } else if !size.is_some_and(|size| {
                    if let Ok(dmabuf) = get_dmabuf(&buffer) {
                        dma && state.buffers.slot(&buffer).is_some()
                            && dmabuf.width() == size.w as u32
                            && dmabuf.height() == size.h as u32
                    } else {
                        copy(&buffer, size, None, Transform::Normal, false)
                    }
                }) {
                    frame.failed(FailureReason::BufferConstraints);
                } else {
                    r.buffer = Some(buffer);
                    state.redraw |= dirty;
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, frame: &Frame, _: &()) {
        state.capture.streams.retain_mut(|s| {
            if s.frame.as_ref().is_some_and(|r| r.frame == *frame) {
                s.frame = None;
                return s.session.is_alive();
            }
            true
        });
    }
}
