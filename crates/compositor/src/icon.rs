use std::{collections::HashMap, sync::Arc};

use pangocairo::cairo::{Format, ImageSurface};
use smithay::{
    reexports::{
        wayland_protocols::xdg::toplevel_icon::v1::server::{
            xdg_toplevel_icon_manager_v1::{self as manager, XdgToplevelIconManagerV1 as Manager},
            xdg_toplevel_icon_v1::{self as icon, XdgToplevelIconV1 as Handle},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_shm, wl_surface::WlSurface},
        },
    },
    wayland::{
        compositor::{Cacheable, with_states},
        shm::{BufferData, with_buffer_contents},
    },
};

use crate::State;

const SIZE: i32 = 24;

pub(crate) fn init(handle: &DisplayHandle) {
    handle.create_global::<State, Manager, _>(1, ());
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Icon(Option<Arc<(i32, Vec<u8>)>>);

impl Icon {
    pub(crate) fn image(&self) -> Option<ImageSurface> {
        let (size, pixels) = self.0.as_deref()?;
        ImageSurface::create_for_data(pixels.clone(), Format::ARgb32, *size, *size, size * 4).ok()
    }
}

impl Cacheable for Icon {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
        *into = self;
    }
}

pub(crate) fn current(surface: &WlSurface) -> Icon {
    with_states(surface, |states| {
        states.cached_state.get::<Icon>().current().clone()
    })
}

#[derive(Default)]
struct Entry {
    buffers: HashMap<(i32, i32), WlBuffer>,
    frozen: Option<Icon>,
}

#[derive(Default)]
pub(crate) struct Icons(HashMap<Handle, Entry>);

impl Icons {
    pub(crate) fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
        for (icon, entry) in &self.0 {
            if icon.is_alive() && entry.buffers.values().any(|b| b == buffer) {
                icon.post_error(icon::Error::NoBuffer, "buffer destroyed before icon");
                break;
            }
        }
    }
}

impl GlobalDispatch<Manager, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let manager = init.init(resource, ());
        manager.icon_size(SIZE);
        manager.done();
    }
}

impl Dispatch<Manager, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &Manager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::CreateIcon { id } => {
                state.icons.0.insert(init.init(id, ()), Entry::default());
            }
            manager::Request::SetIcon { toplevel, icon } => {
                let snapshot = icon
                    .and_then(|id| state.icons.0.get_mut(&id))
                    .map(|entry| {
                        entry
                            .frozen
                            .get_or_insert_with(|| {
                                entry
                                    .buffers
                                    .iter()
                                    .filter(|((_, scale), buffer)| *scale > 0 && buffer.is_alive())
                                    .filter_map(|((width, scale), buffer)| {
                                        with_buffer_contents(buffer, |_, len, data| {
                                            layout(data, len)
                                        })
                                        .ok()??;
                                        Some(((*width, *scale), buffer))
                                    })
                                    .min_by_key(|((width, scale), _)| {
                                        (width.abs_diff(SIZE), *width < SIZE, *scale)
                                    })
                                    .and_then(|(_, buffer)| read_icon(buffer))
                                    .unwrap_or_default()
                            })
                            .clone()
                    })
                    .unwrap_or_default();
                if let Some(surface) = state.xdg.get_toplevel(&toplevel) {
                    with_states(surface.wl_surface(), |states| {
                        *states.cached_state.get::<Icon>().pending() = snapshot;
                    });
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<Handle, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        icon: &Handle,
        request: icon::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if matches!(request, icon::Request::Destroy) {
            state.icons.0.remove(icon);
            return;
        }
        let Some(entry) = state.icons.0.get_mut(icon) else {
            return;
        };
        if entry.frozen.is_some() {
            icon.post_error(icon::Error::Immutable, "icon already assigned");
            return;
        }
        // No icon theme lookup: set_name falls back to the supplied buffers.
        if let icon::Request::AddBuffer { buffer, scale } = request {
            let Ok(Some(width)) = with_buffer_contents(&buffer, |_, _, data| {
                (data.width == data.height).then_some(data.width)
            }) else {
                icon.post_error(
                    icon::Error::InvalidBuffer,
                    "expected a square wl_shm buffer",
                );
                return;
            };
            entry.buffers.insert((width, scale), buffer);
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, icon: &Handle, _: &()) {
        state.icons.0.remove(icon);
    }
}

fn layout(data: BufferData, len: usize) -> Option<(usize, usize)> {
    if data.width != data.height
        || !(1..=256).contains(&data.width)
        || !matches!(
            data.format,
            wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888
        )
        || data.stride < data.width * 4
    {
        return None;
    }
    let offset = usize::try_from(data.offset).ok()?;
    let stride = data.stride as usize;
    let end = offset.checked_add(stride.checked_mul(data.height as usize)?)?;
    (end <= len && end <= isize::MAX as usize).then_some((offset, stride))
}

fn read_icon(buffer: &WlBuffer) -> Option<Icon> {
    with_buffer_contents(buffer, |ptr, len, data| {
        let (offset, stride) = layout(data, len)?;
        let pitch = data.width as usize * 4;
        let mut pixels = vec![0; pitch * data.height as usize];
        for (y, row) in pixels.chunks_exact_mut(pitch).enumerate() {
            for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let start = offset + y * stride + x * 4;
                // SAFETY: layout bounds every row in this mapping. Read only bytes
                // inside the callback, without borrowing client-mutable memory.
                let bytes = std::array::from_fn(|i| unsafe { ptr.add(start + i).read_volatile() });
                let mut argb = u32::from_le_bytes(bytes);
                if data.format == wl_shm::Format::Xrgb8888 {
                    argb |= 0xff00_0000;
                }
                pixel.copy_from_slice(&argb.to_ne_bytes());
            }
        }
        Some(Icon(Some(Arc::new((data.width, pixels)))))
    })
    .ok()?
}
