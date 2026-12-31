use super::{Canvas, Graphics, SwapDamage, render, scene, window};
use crate::{Result, State};
use smithay::{
    backend::{
        egl::{
            EGLContext, EGLDisplay, EGLSurface,
            context::{GlAttributes, PixelFormatRequirements},
            ffi::egl,
            native::XlibWindow,
            wrap_egl_call_bool,
        },
        renderer::{
            Bind,
            damage::OutputDamageTracker,
            element::RenderElementStates,
            gles::{GlesRenderbuffer, GlesRenderer},
        },
    },
    input::pointer::CursorIcon,
    reexports::{
        calloop::EventLoop,
        winit::{
            dpi::PhysicalSize,
            raw_window_handle::{HasWindowHandle, RawWindowHandle},
            window::Window,
        },
    },
    utils::{Physical, Scale, Size, Transform},
};
use std::sync::Arc;
use winnerboard_graphics::Renderer;

pub(super) struct Nested {
    path: Option<Path>,
    window: Arc<Window>,
    cursor: CursorIcon,
}

enum Path {
    Native(Box<Native>),
    Composed(Box<Composed>),
}

struct Native {
    renderer: GlesRenderer,
    surface: EGLSurface,
    size: Size<i32, Physical>,
    supports_damage: bool,
    set_interval: bool,
    swap: SwapDamage,
}

impl Native {
    fn new(window: &Arc<Window>, size: Size<i32, Physical>) -> Result<Self> {
        // The window is owned until after both the context and its surface are dropped.
        let display = unsafe { EGLDisplay::new(window.clone())? };
        let create = |requirements| {
            EGLContext::new_with_config(
                &display,
                GlAttributes {
                    version: (3, 0),
                    profile: None,
                    debug: cfg!(debug_assertions),
                    vsync: false,
                },
                requirements,
            )
        };
        let context = create(PixelFormatRequirements::_10_bit())
            .or_else(|_| create(PixelFormatRequirements::_8_bit()))?;
        let format = context.pixel_format().ok_or("No EGL window format")?;
        let config = context.config_id();
        // Use the chosen EGL config only with the native window that owns this display.
        let (surface, set_interval) = unsafe {
            match window.window_handle()?.as_raw() {
                RawWindowHandle::Wayland(handle) => {
                    let native = wayland_egl::WlEglSurface::new_from_raw(
                        handle.surface.as_ptr().cast(),
                        size.w,
                        size.h,
                    )?;
                    (EGLSurface::new(&display, format, config, native)?, true)
                }
                RawWindowHandle::Xlib(handle) => (
                    EGLSurface::new(&display, format, config, XlibWindow(handle.window))?,
                    false,
                ),
                _ => return Err("No EGL surface for this window system".into()),
            }
        };
        context.unbind()?;
        Ok(Self {
            renderer: unsafe { GlesRenderer::new(context)? },
            surface,
            size,
            supports_damage: display.supports_damage(),
            set_interval,
            swap: SwapDamage::default(),
        })
    }

    fn draw(
        &mut self,
        window: &Window,
        state: &mut State,
        damage: &mut OutputDamageTracker,
    ) -> Result<Option<RenderElementStates>> {
        let size = state.output.current_mode().unwrap().size;
        if self.size != size {
            self.surface.resize(size.w, size.h, 0, 0);
            self.size = size;
        }
        let scale = state.output.current_scale().fractional_scale();
        let rotation = state.output.current_transform().invert();
        let transform = rotation + Transform::Flipped180;
        if damage.mode().try_into().ok() != Some((size, Scale::from(scale), transform)) {
            *damage = OutputDamageTracker::new(size, scale, transform);
            self.swap.groups = None;
        }
        if state.lock.active() {
            self.swap.groups = None;
        }
        let age = if self.supports_damage {
            self.surface.buffer_age().unwrap_or(0) as usize
        } else {
            0
        };
        let mut framebuffer = self.renderer.bind(&mut self.surface)?;
        let result = render(
            state,
            &mut self.renderer,
            &mut framebuffer,
            age,
            damage,
            Some(&mut self.swap),
        )?;
        let copy = state.copy_output(
            &mut self.renderer,
            &framebuffer,
            result.damage.map(Vec::as_slice),
        );
        drop(framebuffer);
        if let Some(regions) = result.damage {
            // The compositor already paces submissions; waiting here also blocks input.
            if self.set_interval && self.surface.is_current() {
                self.set_interval = false;
                // SAFETY: rendering just made this draw surface current.
                if let Err(error) =
                    wrap_egl_call_bool(|| unsafe { egl::SwapInterval(egl::GetCurrentDisplay(), 0) })
                {
                    eprintln!("Nested EGL swap interval: {error}");
                }
            }
            let extent = rotation.transform_size(size);
            let mut rects = self.supports_damage.then(|| {
                regions
                    .iter()
                    .map(|rect| {
                        let mut rect = rotation.transform_rect_in(*rect, &extent);
                        rect.loc.y = size.h - rect.loc.y - rect.size.h;
                        rect
                    })
                    .collect::<Vec<_>>()
            });
            window.pre_present_notify();
            self.surface.swap_buffers(rects.as_deref_mut())?;
        }
        // Mapping a GLES texture switches to a surfaceless context.
        if let Some(mapping) = copy {
            state.send_copy(&mut self.renderer, mapping);
        }
        state.send_previews::<_, GlesRenderbuffer>(&mut self.renderer, Transform::Flipped180);
        Ok(result.damage.map(|_| result.states))
    }
}

enum Presenter {
    Direct(winnerboard_graphics::Surface),
    Shared(softbuffer::Surface<Arc<Window>, Arc<Window>>),
}

impl Presenter {
    fn shared(window: &Arc<Window>) -> Result<Self> {
        let context = softbuffer::Context::new(window.clone())?;
        Ok(Self::Shared(softbuffer::Surface::new(
            &context,
            window.clone(),
        )?))
    }
}

struct Composed {
    canvas: Canvas,
    presenter: Presenter,
    size: Size<i32, Physical>,
}

impl Composed {
    fn new(window: &Arc<Window>, canvas: Canvas, size: Size<i32, Physical>) -> Result<Self> {
        if let Some(device) = canvas.device() {
            match device.surface(window.clone()) {
                Ok(surface) => {
                    return Ok(Self {
                        canvas,
                        presenter: Presenter::Direct(surface),
                        size,
                    });
                }
                Err(error) => eprintln!("Nested presentation: {error}; using shared memory"),
            }
        }
        Ok(Self {
            canvas,
            presenter: Presenter::shared(window)?,
            size,
        })
    }

    fn draw(
        &mut self,
        window: &Arc<Window>,
        state: &mut State,
        damage: &mut OutputDamageTracker,
    ) -> Result<Option<RenderElementStates>> {
        let output = state.output.clone();
        let size = output.current_mode().unwrap().size;
        if self.size != size {
            self.canvas = if self.canvas.device().is_some() {
                Canvas::new(&state.graphics, size)?
            } else {
                Canvas::software(size)?
            };
            self.size = size;
            *damage = OutputDamageTracker::from_output(&output);
        }
        let (states, changed) = self.canvas.draw(state, &output, None, damage, true)?;
        if !changed {
            return Ok(None);
        }
        if let Presenter::Direct(surface) = &mut self.presenter {
            if let Canvas::Gpu(pair) = &self.canvas {
                window.pre_present_notify();
                match surface.present(&pair.0.device, &pair.1.image) {
                    Ok(()) => return Ok(Some(states)),
                    Err(error) => eprintln!("Nested presentation: {error}; using shared memory"),
                }
            }
            self.presenter = Presenter::shared(window)?;
        }
        let Presenter::Shared(surface) = &mut self.presenter else {
            unreachable!()
        };
        surface.resize((size.w as u32).try_into()?, (size.h as u32).try_into()?)?;
        let mut frame = surface.buffer_mut()?;
        self.canvas
            .copy_xrgb(bytemuck::cast_slice_mut(&mut frame), size.w as u32 * 4)?;
        for pixel in frame.iter_mut() {
            *pixel &= 0x00ff_ffff;
        }
        window.pre_present_notify();
        frame.present()?;
        Ok(Some(states))
    }
}

impl Nested {
    pub(super) fn new(
        events: &EventLoop<State>,
        graphics: &Graphics,
    ) -> Result<(Self, Size<i32, Physical>)> {
        let window = window::open(
            events,
            Window::default_attributes()
                .with_title("WinnerBoard")
                .with_inner_size(PhysicalSize::new(
                    super::SIZE.0 as u32,
                    super::SIZE.1 as u32,
                ))
                .with_min_inner_size(PhysicalSize::new(320, 240)),
        )?;
        let dimensions = window.inner_size();
        let size = (dimensions.width as i32, dimensions.height as i32).into();
        let mut path = None;
        if graphics.options.gpu.is_none()
            && matches!(graphics.options.renderer, Renderer::Auto | Renderer::Gles)
        {
            match Native::new(&window, size) {
                Ok(mut native) => {
                    if graphics.options.renderer == Renderer::Gles
                        || super::gles_device(&mut native.renderer).1
                    {
                        path = Some(Path::Native(Box::new(native)));
                    }
                }
                Err(error) => {
                    eprintln!("Native EGL unavailable: {error}; trying offscreen rendering")
                }
            }
        }
        if path.is_none() {
            path = Some(Path::Composed(Box::new(Composed::new(
                &window,
                Canvas::new(graphics, size)?,
                size,
            )?)));
        }
        Ok((
            Self {
                path,
                window,
                cursor: CursorIcon::Default,
            },
            size,
        ))
    }

    pub(super) fn gles(&mut self) -> Option<&mut GlesRenderer> {
        match self.path.as_mut()? {
            Path::Native(native) => Some(&mut native.renderer),
            _ => None,
        }
    }

    pub(super) fn canvas(&self) -> Option<&Canvas> {
        match self.path.as_ref()? {
            Path::Composed(composed) => Some(&composed.canvas),
            _ => None,
        }
    }

    pub(super) fn draw(
        &mut self,
        state: &mut State,
        damage: &mut OutputDamageTracker,
    ) -> Result<Option<RenderElementStates>> {
        let icon = if state.consent.is_some() && !state.lock.active() {
            CursorIcon::Default
        } else {
            state.frame_cursor()
        };
        if self.cursor != icon {
            self.window.set_cursor(icon);
            self.cursor = icon;
        }
        let result = match self.path.as_mut().unwrap() {
            Path::Native(native) => native.draw(&self.window, state, damage),
            Path::Composed(composed) => composed.draw(&self.window, state, damage),
        };
        let Err(error) = result else { return result };
        match self.path.take().unwrap() {
            Path::Native(_) => scene::clear::<GlesRenderer>(&state.output),
            Path::Composed(composed)
                if composed.canvas.device().is_some()
                    || matches!(composed.presenter, Presenter::Direct(_)) =>
            {
                composed.canvas.clear(&state.output)
            }
            _ => return Err(error),
        }
        eprintln!("Nested presentation failed: {error}; switching to Pixman");
        let size = state.output.current_mode().unwrap().size;
        let mut composed = Composed::new(&self.window, Canvas::software(size)?, size)?;
        *damage = OutputDamageTracker::from_output(&state.output);
        let result = composed.draw(&self.window, state, damage)?;
        self.path = Some(Path::Composed(Box::new(composed)));
        Ok(result)
    }
}
