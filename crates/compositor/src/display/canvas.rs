use super::{
    gpu::{GpuRenderer, Texture},
    render, render_desk, scene,
};
use crate::{Result, State};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, ImportAll, ImportMem, Offscreen, TextureMapping,
            damage::OutputDamageTracker, element::RenderElementStates, pixman::PixmanRenderer,
        },
    },
    output::Output,
    reexports::pixman::{Image, Operation},
    utils::{Physical, Rectangle, Size, Transform},
};
use std::{cell::OnceCell, rc::Rc};
use winnerboard_core::{DisplayKind, WorkspaceId};
use winnerboard_graphics::{Device, Options};

#[derive(Clone)]
pub(crate) struct Graphics {
    pub(crate) options: Options,
    // A desktop with direct GBM scanout need not open a second rendering device.
    device: Rc<OnceCell<Option<GpuRenderer>>>,
}

impl Graphics {
    pub(crate) fn new(options: Options) -> Self {
        Self {
            options,
            device: Rc::default(),
        }
    }
}

pub(crate) enum Canvas {
    Gpu(Box<(GpuRenderer, Texture)>),
    Software(PixmanRenderer, Image<'static, 'static>),
}

impl Canvas {
    pub(crate) fn new(graphics: &Graphics, size: Size<i32, Physical>) -> Result<Self> {
        if let Some(mut renderer) = graphics
            .device
            .get_or_init(|| Device::open(&graphics.options, "Compositor").map(GpuRenderer::new))
            .clone()
        {
            match renderer.create_buffer(Fourcc::Xrgb8888, (size.w, size.h).into()) {
                Ok(texture) => return Ok(Self::Gpu(Box::new((renderer, texture)))),
                Err(error) => eprintln!("Allocating GPU output: {error}; using Pixman"),
            }
        }
        Self::software(size)
    }

    pub(crate) fn software(size: Size<i32, Physical>) -> Result<Self> {
        let mut renderer = PixmanRenderer::new()?;
        let image = renderer.create_buffer(Fourcc::Xrgb8888, (size.w, size.h).into())?;
        Ok(Self::Software(renderer, image))
    }

    pub(crate) fn clear(&self, output: &Output) {
        match self {
            Self::Gpu(_) => scene::clear::<GpuRenderer>(output),
            Self::Software(..) => scene::clear::<PixmanRenderer>(output),
        }
    }

    pub(crate) fn device(&self) -> Option<&Device> {
        match self {
            Self::Gpu(pair) => Some(&pair.0.device),
            Self::Software(..) => None,
        }
    }

    pub(crate) fn copy_xrgb(&mut self, pixels: &mut [u8], stride: u32) -> Result<()> {
        match self {
            Self::Gpu(pair) => {
                let image = &pair.1.image;
                pair.0.device.read(
                    image,
                    pixels,
                    stride,
                    &[[0, 0, image.width(), image.height()]],
                )?;
            }
            Self::Software(_, image) => {
                let (w, h) = (image.width(), image.height());
                let pitch = stride as usize;
                if pitch < w * 4 || pixels.len() / pitch < h {
                    return Err("Invalid XRGB destination size".into());
                }
                let mut dst = Image::from_slice_mut(
                    image.format(),
                    w,
                    h,
                    bytemuck::try_cast_slice_mut(pixels)
                        .map_err(|_| "Unaligned XRGB destination")?,
                    pitch,
                    false,
                )
                .map_err(|_| "Invalid Pixman output")?;
                dst.composite32(
                    Operation::Src,
                    image,
                    None,
                    (0, 0),
                    (0, 0),
                    (0, 0),
                    (w as i32, h as i32),
                );
            }
        }
        Ok(())
    }

    pub(crate) fn draw(
        &mut self,
        state: &mut State,
        output: &Output,
        desk: Option<WorkspaceId>,
        damage: &mut OutputDamageTracker,
        capture: bool,
    ) -> Result<(RenderElementStates, bool)> {
        let mut frame = Frame {
            state,
            output,
            desk,
            damage,
            capture,
        };
        if let Self::Gpu(pair) = self {
            match pair.0.device.check().map_err(Into::into).and_then(|_| {
                frame.draw(
                    &mut pair.0,
                    &mut pair.1,
                    |buffer| Some(buffer.image.clone()),
                    None,
                )
            }) {
                Ok(result) => return Ok(result),
                Err(error) => {
                    eprintln!(
                        "{}: GPU rendering failed: {error}; switching to Pixman",
                        output.name()
                    );
                    self.clear(output);
                    *frame.damage = OutputDamageTracker::from_output(output);
                    *self = Self::software(output.current_mode().unwrap().size)?;
                }
            }
        }
        let Self::Software(renderer, image) = self else {
            unreachable!()
        };
        frame.draw(
            renderer,
            image,
            |_| None,
            Some(|image| {
                // Pixman owns the XRGB pixels. The render binding has been dropped,
                // and the slice cannot outlive this immutable borrow.
                unsafe {
                    std::slice::from_raw_parts(image.data().cast(), image.height() * image.stride())
                }
            }),
        )
    }
}

struct Frame<'a> {
    state: &'a mut State,
    output: &'a Output,
    desk: Option<WorkspaceId>,
    damage: &'a mut OutputDamageTracker,
    capture: bool,
}

impl Frame<'_> {
    fn draw<R, T>(
        &mut self,
        renderer: &mut R,
        image: &mut T,
        capture_image: impl FnOnce(&R::Framebuffer<'_>) -> Option<winnerboard_graphics::Image>,
        software: Option<fn(&T) -> &[u8]>,
    ) -> Result<(RenderElementStates, bool)>
    where
        R: ExportMem + ImportAll + ImportMem + Offscreen<T> + Bind<T>,
        R::TextureId: Send + Clone + 'static,
        R::Error: 'static,
    {
        let mut buffer = renderer.bind(image)?;
        let result = match self.desk {
            Some(desk) => render_desk(
                self.state,
                desk,
                self.output,
                renderer,
                &mut buffer,
                1,
                self.damage,
            )?,
            None => render(self.state, renderer, &mut buffer, 1, self.damage, None)?,
        };
        let damage = result.damage.map(Vec::as_slice);
        let damaged = damage.is_some();
        let mut capture = self.capture
            && if self.desk.is_some() {
                !self.state.lock.active() && self.state.capture.wants_frame_for(self.output, damage)
            } else {
                self.state.wants_copy(damage)
            };
        if capture && self.desk.is_none() && self.state.buffers.capture_node().is_some() {
            capture = self
                .state
                .capture
                .present_dma(&self.state.buffers, capture_image(&buffer).as_ref())
                || self.state.wants_annotation();
        }
        if capture {
            let size = self.output.current_mode().unwrap().size;
            let extra = self.desk.map(|_| self.output);
            let area = if self.output.current_transform() == Transform::Normal
                && (extra.is_some() || !self.state.wants_annotation())
            {
                self.state.capture.copy_region(extra, size)
            } else {
                Rectangle::from_size(size)
            };
            let mapping;
            let (bytes, flipped) = if let Some(pixels) = software.filter(|_| area.size == size) {
                drop(buffer);
                (pixels(image), false)
            } else {
                mapping = renderer.copy_framebuffer(
                    &buffer,
                    Rectangle::new(
                        (area.loc.x, area.loc.y).into(),
                        (area.size.w, area.size.h).into(),
                    ),
                    Fourcc::Xrgb8888,
                )?;
                drop(buffer);
                (renderer.map_texture(&mapping)?, mapping.flipped())
            };
            if area.size != size {
                self.state.capture.present_region(extra, size, area, bytes);
            } else if self.desk.is_some() {
                self.state
                    .capture
                    .present_for(self.output, size, Some(bytes), flipped);
            } else {
                self.state.deliver_copy(Some(bytes), false);
            }
        } else {
            drop(buffer);
        }
        if self.capture && self.desk.is_none() {
            self.state
                .send_previews::<R, T>(renderer, smithay::utils::Transform::Normal);
        }
        // Virtual outputs have no presentation queue or KMS flip to order the frame.
        if damaged
            && result.sync.contains_fence()
            && self
                .desk
                .map_or(self.state.wm.kind == DisplayKind::Virtual, |desk| {
                    !self.state.extra.physical_desk(desk)
                })
        {
            result.sync.wait()?;
        }
        Ok((result.states, damaged))
    }
}
