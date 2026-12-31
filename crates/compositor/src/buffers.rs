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
    protocol::wl_surface::{self, WlSurface},
};

use crate::{Client, State, display::Backend};

pub struct Buffers {
    dmabuf: DmabufState,
    importer: Option<GlesRenderer>,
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
            formats: Vec::new(),
            events: events.handle(),
            #[cfg(feature = "tty")]
            syncobj: None,
        };
        let Some(renderer) = backend.gles() else {
            return buffers;
        };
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
        let Ok(pixman) = PixmanRenderer::new() else {
            return buffers;
        };
        let formats: Vec<_> = renderer
            .dmabuf_formats()
            .intersection(&pixman.dmabuf_formats())
            .filter(|format| {
                format.modifier == Modifier::Linear
                    && matches!(
                        format.code,
                        Fourcc::Argb8888 | Fourcc::Xrgb8888 | Fourcc::Abgr8888 | Fourcc::Xbgr8888
                    )
                    && context.dmabuf_render_formats().contains(format)
            })
            .copied()
            .collect();
        if formats.is_empty() {
            return buffers;
        }
        let Ok(shared) = EGLContext::new_shared(display, context) else {
            return buffers;
        };
        // SAFETY: the fresh context has never been current on another thread.
        let Ok(importer) = (unsafe { GlesRenderer::new(shared) }) else {
            return buffers;
        };
        let Ok(feedback) = DmabufFeedbackBuilder::new(node.rdev(), formats.iter().copied()).build()
        else {
            return buffers;
        };
        buffers
            .dmabuf
            .create_global_with_default_feedback::<State>(handle, &feedback);
        buffers.formats = formats;
        buffers.importer = Some(importer);
        #[cfg(feature = "tty")]
        if let Some(fd) = backend.drm_fd().filter(supports_syncobj_eventfd) {
            buffers.syncobj = Some(DrmSyncobjState::new::<State>(handle, fd));
        }
        buffers
    }

    fn import(&mut self, buffer: &Dmabuf) -> Option<()> {
        let importer = self.importer.as_mut()?;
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
        let bytes = File::from(buffer.handles().next()?.try_clone_to_owned().ok()?)
            .metadata()
            .ok()?
            .len();
        if !(u64::from(stride) * u64::from(buffer.height())..=256 * 1024 * 1024).contains(&bytes) {
            return None;
        }
        // Check Pixman's mapping without starting CPU access before the acquire fence.
        buffer.map_plane(0, DmabufMappingMode::READ).ok()?;
        importer.cleanup_texture_cache().ok()?;
        importer.import_dmabuf(buffer, None).ok()?;
        Some(())
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.buffers.dmabuf
    }

    fn dmabuf_imported(&mut self, _: &DmabufGlobal, buffer: Dmabuf, notifier: ImportNotifier) {
        if self.buffers.import(&buffer).is_some() {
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
        if self.buffers.importer.is_none() {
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
