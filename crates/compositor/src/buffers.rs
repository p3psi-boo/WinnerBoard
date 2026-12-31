use std::{
    fs::File,
    os::unix::fs::{FileTypeExt, MetadataExt},
};

use smithay::{
    backend::{
        allocator::{
            Buffer, Format, Fourcc, Modifier,
            dmabuf::{Dmabuf, DmabufMappingMode},
        },
        egl::{EGLContext, EGLDevice},
        renderer::{ImportDma, Renderer, gles::GlesRenderer, pixman::PixmanRenderer},
    },
    delegate_dmabuf,
    reexports::calloop::{EventLoop, Interest, LoopHandle},
    wayland::{
        compositor::{
            BufferAssignment, SurfaceAttributes, add_blocker, add_pre_commit_hook, with_states,
        },
        dmabuf::{
            DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
            get_dmabuf,
        },
    },
};
#[cfg(feature = "tty")]
use smithay::{
    delegate_drm_syncobj,
    wayland::drm_syncobj::{
        DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState, supports_syncobj_eventfd,
    },
};
use wayland_server::{
    DisplayHandle, Resource,
    protocol::{
        wl_buffer::WlBuffer,
        wl_surface::{self, WlSurface},
    },
};
use winnerboard_core::DisplayId;
use winnerboard_graphics::{CaptureBuffer, Device};

use crate::{Client, Role, State, display::Backend};

pub struct Buffers {
    dmabuf: DmabufState,
    importer: Option<GlesRenderer>,
    capture: Option<(Device, u64, DmabufGlobal)>,
    slots: Vec<(WlBuffer, CaptureBuffer)>,
    formats: Vec<Format>,
    events: LoopHandle<'static, State>,
    #[cfg(feature = "tty")]
    syncobj: Option<DrmSyncobjState>,
}

impl Buffers {
    pub fn new(
        handle: &DisplayHandle,
        events: &EventLoop<'static, State>,
        backend: &mut Backend,
    ) -> Self {
        let mut buffers = Self {
            dmabuf: DmabufState::new(),
            importer: None,
            capture: None,
            slots: Vec::new(),
            formats: Vec::new(),
            events: events.handle(),
            #[cfg(feature = "tty")]
            syncobj: None,
        };
        let Ok(pixman) = PixmanRenderer::new() else {
            return buffers;
        };
        let mut formats: Vec<_> = pixman
            .dmabuf_formats()
            .iter()
            .filter(|format| {
                format.modifier == Modifier::Linear
                    && matches!(
                        format.code,
                        Fourcc::Argb8888 | Fourcc::Xrgb8888 | Fourcc::Abgr8888 | Fourcc::Xbgr8888
                    )
            })
            .copied()
            .collect();
        let node = if let Some(renderer) = backend.gles() {
            let context = renderer.egl_context();
            let display = context.display();
            let Some(node) = EGLDevice::device_for_display(display)
                .ok()
                .and_then(|device| {
                    device
                        .render_device_path()
                        .or_else(|_| device.drm_device_path())
                        .ok()
                })
                .and_then(|path| path.metadata().ok())
                .filter(|meta| meta.file_type().is_char_device())
            else {
                return buffers;
            };
            let supported = renderer.dmabuf_formats();
            formats.retain(|format| {
                supported.contains(format) && context.dmabuf_render_formats().contains(format)
            });
            let Ok(shared) = EGLContext::new_shared(display, context) else {
                return buffers;
            };
            // SAFETY: the fresh context has never been current on another thread.
            let Ok(importer) = (unsafe { GlesRenderer::new(shared) }) else {
                return buffers;
            };
            buffers.importer = Some(importer);
            node.rdev()
        } else {
            let Some(device) = backend.canvas().and_then(|canvas| canvas.device()) else {
                return buffers;
            };
            let Some(node) = device.drm_device() else {
                return buffers;
            };
            node
        };
        if formats.is_empty() {
            return buffers;
        }
        let Ok(feedback) = DmabufFeedbackBuilder::new(node, formats.iter().copied()).build() else {
            return buffers;
        };
        let rdp = |client: &wayland_server::Client| {
            client
                .get_data::<Client>()
                .is_some_and(|c| c.role == Role::Rdp(DisplayId(1)))
        };
        if buffers.importer.is_none()
            && let Some(device) = backend.canvas().and_then(|canvas| canvas.device())
            && device.capture_node() == Some(node)
        {
            let global = buffers.dmabuf.create_global_with_filter::<State, _>(
                handle,
                [Format {
                    code: Fourcc::Xrgb8888,
                    modifier: Modifier::Linear,
                }],
                rdp,
            );
            buffers.capture = Some((device.clone(), node, global));
        }
        let dedicated = buffers.capture.is_some();
        buffers
            .dmabuf
            .create_global_with_filter_and_default_feedback::<State, _>(
                handle,
                &feedback,
                move |client| !dedicated || !rdp(client),
            );
        buffers.formats = formats;
        #[cfg(feature = "tty")]
        if let Some(fd) = backend
            .tty()
            .map(crate::tty::Tty::drm_fd)
            .filter(supports_syncobj_eventfd)
        {
            buffers.syncobj = Some(DrmSyncobjState::new::<State>(handle, fd));
        }
        buffers
    }

    pub fn capture_node(&self) -> Option<u64> {
        self.capture.as_ref().map(|(_, node, _)| *node)
    }

    pub fn slot(&self, buffer: &WlBuffer) -> Option<&CaptureBuffer> {
        self.slots
            .iter()
            .find(|(b, _)| b == buffer)
            .map(|(_, slot)| slot)
    }

    pub fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
        self.slots.retain(|(b, _)| b != buffer);
    }

    fn layout(&self, buffer: &Dmabuf) -> Option<(File, u32)> {
        if !self.formats.contains(&buffer.format())
            || buffer.num_planes() != 1
            || buffer.offsets().next()? != 0
            || buffer.y_inverted()
            || !(1..=8192).contains(&buffer.width())
            || !(1..=8192).contains(&buffer.height())
        {
            return None;
        }
        let stride = buffer.strides().next()?;
        if stride % 4 != 0 || stride < buffer.width() * 4 || stride > 65536 {
            return None;
        }
        let file = File::from(buffer.handles().next()?.try_clone_to_owned().ok()?);
        let bytes = file.metadata().ok()?.len();
        if !(u64::from(stride) * u64::from(buffer.height())..=256 * 1024 * 1024).contains(&bytes) {
            return None;
        }
        Some((file, stride))
    }

    fn import(&mut self, buffer: &Dmabuf) -> Option<()> {
        self.layout(buffer)?;
        // Check Pixman's mapping without starting CPU access before the acquire fence.
        buffer.map_plane(0, DmabufMappingMode::READ).ok()?;
        if let Some(importer) = &mut self.importer {
            importer.cleanup_texture_cache().ok()?;
            importer.import_dmabuf(buffer, None).ok()?;
        }
        Some(())
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.buffers.dmabuf
    }

    fn dmabuf_imported(&mut self, global: &DmabufGlobal, buffer: Dmabuf, notifier: ImportNotifier) {
        if let Some((device, _, capture)) = &self.buffers.capture
            && global == capture
        {
            if self.buffers.slots.len() < 3
                && buffer.format().code == Fourcc::Xrgb8888
                && let Some((file, stride)) = self.buffers.layout(&buffer)
                && let Some(slot) =
                    device.capture_buffer(file, buffer.width(), buffer.height(), stride)
            {
                if let Ok(resource) = notifier.successful::<Self>() {
                    self.buffers.slots.push((resource, slot));
                }
            } else {
                notifier.failed();
            }
        } else if self.buffers.import(&buffer).is_some() {
            let _ = notifier.successful::<Self>();
        } else {
            notifier.failed();
        }
    }
}
delegate_dmabuf!(State);

#[cfg(feature = "tty")]
impl DrmSyncobjHandler for State {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.buffers.syncobj.as_mut()
    }
}
#[cfg(feature = "tty")]
delegate_drm_syncobj!(State);

impl State {
    pub fn track_buffer(&mut self, surface: &WlSurface) {
        if self.buffers.formats.is_empty() {
            return;
        }
        add_pre_commit_hook::<Self, _>(surface, |state, handle, surface| {
            let Some(client) = surface.client() else {
                return;
            };
            let handle = handle.clone();
            let ready = move |state: &mut State| {
                if let Some(data) = client.get_data::<Client>() {
                    data.compositor.blocker_cleared(state, &handle);
                }
                Ok(())
            };
            let Some(dmabuf) = with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let Some(BufferAssignment::NewBuffer(buffer)) = &attrs.pending().buffer else {
                    return None;
                };
                get_dmabuf(buffer).ok().cloned()
            }) else {
                return;
            };
            let reject = || {
                with_states(surface, |states| {
                    states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .pending()
                        .buffer = None;
                });
                surface.post_error(
                    wl_surface::Error::InvalidSize,
                    "cannot monitor buffer acquire fence",
                );
            };
            #[cfg(feature = "tty")]
            if let Some(acquire) = with_states(surface, |states| {
                states
                    .cached_state
                    .get::<DrmSyncobjCachedState>()
                    .pending()
                    .acquire_point
                    .clone()
            }) {
                let Ok((blocker, source)) = acquire.generate_blocker() else {
                    return reject();
                };
                if state
                    .buffers
                    .events
                    .insert_source(source, move |_, _, state| ready(state))
                    .is_err()
                {
                    return reject();
                }
                add_blocker(surface, blocker);
                return;
            }
            if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
                if state
                    .buffers
                    .events
                    .insert_source(source, move |_, _, state| ready(state))
                    .is_err()
                {
                    return reject();
                }
                add_blocker(surface, blocker);
            }
        });
    }
}
