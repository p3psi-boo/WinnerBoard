mod canvas;
mod gpu;
mod nested;
mod scene;
mod window;

pub(crate) use canvas::{Canvas, Graphics};
#[cfg(feature = "tty")]
pub(crate) use scene::clear as clear_scene;

use std::{cell::RefCell, time::Duration};

#[cfg(feature = "tty")]
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
#[cfg(feature = "tty")]
use std::{collections::HashMap, env, fs::File, io::Read};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ExportMem, ImportAll, ImportMem, Offscreen, Renderer, TextureMapping,
            damage::{Error, OutputDamageTracker, RenderOutputResult},
            element::{
                AsRenderElements, Element, Kind,
                memory::MemoryRenderBufferRenderElement,
                render_elements,
                solid::{SolidColorBuffer, SolidColorRenderElement},
                surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
                texture::TextureRenderElement,
                utils::{CropRenderElement, Relocate, RelocateRenderElement, RescaleRenderElement},
            },
            gles::GlesRenderer,
        },
    },
    desktop::{
        Space, layer_map_for_output, space::space_render_elements, utils::send_frames_surface_tree,
    },
    input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData},
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        wayland_server::{DisplayHandle, Resource},
    },
    utils::{Clock, Logical, Monotonic, Physical, Point, Rectangle, Size, Transform},
    wayland::compositor::with_states,
};
use winnerboard_core::{DisplayKind, PREVIEW_SIZE, Page, WindowId, WorkspaceId};

use crate::{
    State,
    frame::{HEIGHT, PAD},
    interactive::Snap,
};

const SIZE: (i32, i32) = (1024, 640);
const CLEAR: [f32; 4] = [0.89, 0.95, 0.96, 1.0];
const PREVIEW_CLEAR: [f32; 4] = [241.0 / 255.0, 245.0 / 255.0, 249.0 / 255.0, 1.0];

enum Target {
    Nested(Box<nested::Nested>),
    Virtual(Canvas),
    #[cfg(feature = "tty")]
    Physical(Box<crate::tty::Tty>),
}

#[derive(Default)]
struct SceneBuffers {
    dim: SolidColorBuffer,
    snap: SolidColorBuffer,
    fullscreen: SolidColorBuffer,
    handle: [SolidColorBuffer; 2],
}

pub struct Backend {
    target: Target,
    damage: OutputDamageTracker,
}

#[derive(Default)]
pub(crate) struct SwapDamage {
    groups: Option<Box<[OutputDamageTracker; 2]>>,
    regions: Vec<Rectangle<i32, Physical>>,
}

render_elements! {
    WindowElement<R> where R: ImportAll + ImportMem;
    Client=WaylandSurfaceRenderElement<R>,
    Memory=MemoryRenderBufferRenderElement<R>,
    Content=RescaleRenderElement<WaylandSurfaceRenderElement<R>>,
    Still=TextureRenderElement<<R as smithay::backend::renderer::RendererSuper>::TextureId>,
    Frame=RescaleRenderElement<RelocateRenderElement<MemoryRenderBufferRenderElement<R>>>,
    Solid=SolidColorRenderElement,
}

render_elements! {
    PanelElement<'a, R, L> where R: ImportAll + ImportMem;
    System=WindowElement<R>,
    Window=CropRenderElement<&'a WindowElement<R>>,
    Layer=&'a L,
}

#[cfg(feature = "tty")]
struct CursorSprite {
    buffer: MemoryRenderBuffer,
    hotspot: (i32, i32),
}

#[cfg(feature = "tty")]
impl CursorSprite {
    fn load(theme: &xcursor::CursorTheme, icon: CursorIcon, size: u32) -> Option<Self> {
        const LIMIT: u64 = 2 * 1024 * 1024;
        let image = std::iter::once(icon.name())
            .chain(icon.alt_names().iter().copied())
            .find_map(|name| {
                let mut bytes = Vec::new();
                File::open(theme.load_icon(name)?)
                    .ok()?
                    .take(LIMIT + 1)
                    .read_to_end(&mut bytes)
                    .ok()?;
                // Xcursor can decode the same image once per table entry.
                if bytes.len() as u64 > LIMIT
                    || u32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?) > 32
                {
                    return None;
                }
                xcursor::parser::parse_xcursor(&bytes)?
                    .into_iter()
                    .filter(|i| {
                        i.width <= 256 && i.height <= 256 && i.xhot < i.width && i.yhot < i.height
                    })
                    .min_by_key(|i| i.size.abs_diff(size))
            })?;
        Some(Self {
            buffer: MemoryRenderBuffer::from_slice(
                &image.pixels_rgba,
                Fourcc::Argb8888,
                (image.width as i32, image.height as i32),
                1,
                Transform::Normal,
                None,
            ),
            hotspot: (image.xhot as i32, image.yhot as i32),
        })
    }
}

pub struct Cursor {
    #[cfg(feature = "tty")]
    theme: xcursor::CursorTheme,
    #[cfg(feature = "tty")]
    size: u32,
    #[cfg(feature = "tty")]
    sprites: RefCell<HashMap<CursorIcon, Option<CursorSprite>>>,
    pub image: CursorImageStatus,
    marker: [(SolidColorBuffer, i32, i32); 4],
}

impl Cursor {
    pub fn new() -> Self {
        let white = [1.0; 4];
        let black = [0.0, 0.0, 0.0, 1.0];
        Self {
            #[cfg(feature = "tty")]
            theme: xcursor::CursorTheme::load(
                &env::var("XCURSOR_THEME").unwrap_or_else(|_| "default".into()),
            ),
            #[cfg(feature = "tty")]
            size: env::var("XCURSOR_SIZE")
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|s| (1..=256).contains(s))
                .unwrap_or(24),
            #[cfg(feature = "tty")]
            sprites: RefCell::default(),
            image: CursorImageStatus::default_named(),
            marker: [
                (15, 1, white),
                (1, 15, white),
                (17, 3, black),
                (3, 17, black),
            ]
            .map(|(w, h, color)| (SolidColorBuffer::new((w, h), color), w / 2, h / 2)),
        }
    }
}

fn set_mode(output: &Output, mode: Mode) {
    if let Some(previous) = output.current_mode() {
        output.delete_mode(previous);
    }
    output.set_preferred(mode);
    output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
}

fn cursor_elements<R: Renderer + ImportAll + ImportMem>(
    state: &State,
    desk: WorkspaceId,
    output: &Output,
    renderer: &mut R,
) -> Result<Vec<WindowElement<R>>, Error<R::Error>>
where
    R::TextureId: Send + Clone + 'static,
{
    let scale = output.current_scale().fractional_scale();
    let mut cursor: Vec<WindowElement<R>> = Vec::new();
    if let Some(pointer) = &state.cursor
        && let Some(point) = state.cursor_point(desk)
    {
        let point = point - output.current_location().to_f64();
        let image = if output == &state.output && state.consent.is_some() {
            &CursorImageStatus::Named(CursorIcon::Default)
        } else if state.frame_input.hovered().is_some() || state.frame_input.pressed().is_some() {
            &CursorImageStatus::Named(state.frame_cursor())
        } else {
            &pointer.image
        };
        match image {
            CursorImageStatus::Hidden => {}
            CursorImageStatus::Surface(surface) if surface.is_alive() => {
                let origin = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<CursorImageSurfaceData>()
                        .map(|data| point - data.lock().unwrap().hotspot.to_f64())
                        .unwrap_or(point)
                });
                cursor = render_elements_from_surface_tree(
                    renderer,
                    surface,
                    origin.to_physical_precise_round(scale),
                    scale,
                    1.0,
                    Kind::Cursor,
                );
            }
            _ => {
                #[cfg(feature = "tty")]
                {
                    let icon = match image {
                        CursorImageStatus::Named(icon) => *icon,
                        _ => CursorIcon::Default,
                    };
                    if let Some(sprite) =
                        pointer.sprites.borrow_mut().entry(icon).or_insert_with(|| {
                            CursorSprite::load(&pointer.theme, icon, pointer.size)
                        })
                    {
                        cursor.push(WindowElement::Memory(
                            MemoryRenderBufferRenderElement::from_buffer(
                                renderer,
                                (
                                    (point.x - f64::from(sprite.hotspot.0)) * scale,
                                    (point.y - f64::from(sprite.hotspot.1)) * scale,
                                ),
                                &sprite.buffer,
                                None,
                                None,
                                None,
                                Kind::Cursor,
                            )
                            .map_err(Error::Rendering)?,
                        ));
                    }
                }
                if cursor.is_empty() {
                    for (part, x, y) in &pointer.marker {
                        cursor.push(
                            SolidColorRenderElement::from_buffer(
                                part,
                                (point - Point::from((*x, *y)).to_f64())
                                    .to_physical_precise_round(scale),
                                scale,
                                1.0,
                                Kind::Cursor,
                            )
                            .into(),
                        );
                    }
                }
            }
        }
    }
    Ok(cursor)
}

fn overlay_elements<R: Renderer + ImportAll + ImportMem>(
    state: &State,
    desk: WorkspaceId,
    output: &Output,
    renderer: &mut R,
    scene: &mut Vec<WindowElement<R>>,
) -> Result<(), Error<R::Error>>
where
    R::TextureId: Send + Clone + 'static,
{
    let scale = output.current_scale().fractional_scale();
    if let Some(menu) = &state.menu
        && state
            .window_desk(&menu.window)
            .is_some_and(|target| target.id == desk)
    {
        scene.push(WindowElement::Memory(
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                (menu.area.loc - output.current_location())
                    .to_f64()
                    .to_physical(scale),
                &menu.buffer,
                None,
                None,
                None,
                Kind::Unspecified,
            )
            .map_err(Error::Rendering)?,
        ));
    }
    if let Some(snap) = state.frame_input.snap()
        && let Some(hit) = state.frame_input.pressed()
        && let Some(target) = state.window_desk(&hit.window)
        && target.id == desk
    {
        let size = target.area;
        let mut buffers = output
            .user_data()
            .get_or_insert(RefCell::<SceneBuffers>::default)
            .borrow_mut();
        let (x, width) = match snap {
            Snap::Top => (0, size.w),
            Snap::Left => (0, size.w / 2),
            Snap::Right => (size.w / 2, size.w - size.w / 2),
        };
        buffers
            .snap
            .update((width - 16, size.h - 16), [0.21, 0.75, 0.79, 1.0]);
        scene.push(WindowElement::Solid(SolidColorRenderElement::from_buffer(
            &buffers.snap,
            (target.origin - output.current_location() + Point::from((x + 8, 8)))
                .to_physical_precise_round(scale),
            scale,
            0.31,
            Kind::Unspecified,
        )));
    }
    Ok(())
}

pub(crate) fn render_desk<'a, R: Renderer + ImportAll + ImportMem>(
    state: &State,
    desk: WorkspaceId,
    output: &Output,
    renderer: &mut R,
    framebuffer: &mut R::Framebuffer<'_>,
    age: usize,
    damage: &'a mut OutputDamageTracker,
) -> Result<RenderOutputResult<'a>, Error<R::Error>>
where
    R::TextureId: Send + Clone + 'static,
{
    if !matches!(damage.mode(), smithay::output::OutputModeSource::Auto(current) if current == output)
    {
        *damage = OutputDamageTracker::from_output(output);
    }
    if state.lock.active() {
        scene::clear::<R>(output);
        return damage.render_output(
            renderer,
            framebuffer,
            0,
            &[] as &[WindowElement<R>],
            [0.0, 0.0, 0.0, 1.0],
        );
    }
    scene::begin::<R>(state, output, desk);
    let scene = if let Some(space) = state.wm.desk_space(desk) {
        let mut scene = cursor_elements(state, desk, output, renderer)?;
        overlay_elements(state, desk, output, renderer, &mut scene)?;
        let page = DeskView {
            id: desk,
            space,
            viewport: Rectangle::from_size(crate::outputs::logical_size(output)),
            offset: Point::default(),
            clips: Vec::new(),
        };
        scene::draw(state, output, renderer, &page, &mut scene)?;
        scene
    } else {
        Vec::new()
    };
    damage.render_output(renderer, framebuffer, age, &scene, CLEAR)
}

pub(crate) fn render<'a, R: Renderer + ImportAll + ImportMem>(
    state: &State,
    renderer: &mut R,
    framebuffer: &mut R::Framebuffer<'_>,
    age: usize,
    damage: &'a mut OutputDamageTracker,
    swap: Option<&'a mut SwapDamage>,
) -> Result<RenderOutputResult<'a>, Error<R::Error>>
where
    R::TextureId: Send + Clone + 'static,
{
    let scale = state.output.current_scale().fractional_scale();
    if state.lock.active() {
        scene::clear::<R>(&state.output);
        let elements: Vec<WaylandSurfaceRenderElement<R>> = state
            .lock
            .surface()
            .map(|surface| {
                render_elements_from_surface_tree(
                    renderer,
                    &surface,
                    (0, 0),
                    scale,
                    1.0,
                    Kind::Unspecified,
                )
            })
            .unwrap_or_default();
        return damage.render_output(
            renderer,
            framebuffer,
            if state.lock.pending() { 0 } else { age },
            &elements,
            [0.0, 0.0, 0.0, 1.0],
        );
    }
    let desk = state.wm.active_id();
    scene::begin::<R>(state, &state.output, desk);
    let mut system = cursor_elements(state, desk, &state.output, renderer)?;
    if let Some(preview) = &state.input.shelf.preview {
        let area = preview.area;
        if state.desktop.previews
            && area.size.h > HEIGHT + 12
            && let Some((_, window)) = preview.window.and_then(|id| state.wm.locate(id))
            && let Some(surface) = window.toplevel()
        {
            let bounds = window.bbox();
            if !bounds.size.is_empty() {
                let ratio = (f64::from(area.size.w - 24) / f64::from(bounds.size.w))
                    .min(f64::from(area.size.h - HEIGHT - 12) / f64::from(bounds.size.h));
                let size: Size<i32, Logical> = bounds.size.to_f64().upscale(ratio).to_i32_round();
                let offset = Point::from((
                    (area.size.w - size.w) / 2,
                    HEIGHT + (area.size.h - HEIGHT - 12 - size.h) / 2,
                ));
                let origin = (area.loc + offset).to_physical_precise_round(scale);
                let surfaces: Vec<WaylandSurfaceRenderElement<R>> =
                    render_elements_from_surface_tree(
                        renderer,
                        surface.wl_surface(),
                        origin - bounds.loc.to_physical_precise_round(scale),
                        scale,
                        1.0,
                        Kind::Unspecified,
                    );
                system.extend(surfaces.into_iter().map(|element| {
                    WindowElement::Content(RescaleRenderElement::from_element(
                        element, origin, ratio,
                    ))
                }));
            }
        }
        system.push(WindowElement::Memory(
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                area.loc.to_f64().to_physical(scale),
                &preview.buffer,
                None,
                None,
                None,
                Kind::Unspecified,
            )
            .map_err(Error::Rendering)?,
        ));
    }
    if let Some(consent) = &state.consent {
        system.push(WindowElement::Memory(
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                (consent.area.loc - state.output.current_location())
                    .to_f64()
                    .to_physical(scale),
                &consent.buffer,
                None,
                None,
                None,
                Kind::Unspecified,
            )
            .map_err(Error::Rendering)?,
        ));
        let mut buffers = state
            .output
            .user_data()
            .get_or_insert(RefCell::<SceneBuffers>::default)
            .borrow_mut();
        buffers
            .dim
            .update(state.output_size(), [0.0, 0.0, 0.0, 1.0]);
        system.push(WindowElement::Solid(SolidColorRenderElement::from_buffer(
            &buffers.dim,
            Point::default(),
            scale,
            0.5,
            Kind::Unspecified,
        )));
    }
    if let Some(area) = state.fullscreen_handle() {
        let mut buffers = state
            .output
            .user_data()
            .get_or_insert(RefCell::<SceneBuffers>::default)
            .borrow_mut();
        let [bar, backdrop] = &mut buffers.handle;
        for (buffer, width, height, color) in [
            (bar, 84, 4, [1.0, 1.0, 1.0, 1.0]),
            (backdrop, 88, 8, [0.0, 0.0, 0.0, 0.65]),
        ] {
            buffer.update((width, height), color);
            let offset = Point::from(((area.size.w - width) / 2, (area.size.h - height) / 2));
            system.push(WindowElement::Solid(SolidColorRenderElement::from_buffer(
                buffer,
                (area.loc - state.output.current_location() + offset)
                    .to_physical_precise_round(scale),
                scale,
                1.0,
                Kind::Unspecified,
            )));
        }
    }
    let mut elements: Vec<_> = system.into_iter().map(PanelElement::System).collect();
    let mut pages = Vec::new();
    for page in state.visible_desks() {
        let mut scene = Vec::new();
        if page.id == desk && state.wm.slide.overview_reveal().is_none() {
            overlay_elements(state, desk, &state.output, renderer, &mut scene)?;
        }
        let over_shelf = scene::draw(state, &state.output, renderer, &page, &mut scene)?;
        pages.push((scene, page.clips, over_shelf));
    }
    for (scene, clips, over_shelf) in &pages {
        let usable = state.usable_area();
        for (i, element) in scene.iter().enumerate() {
            let clips = if over_shelf.iter().any(|range| range.contains(&i)) {
                std::slice::from_ref(&usable)
            } else {
                clips.as_slice()
            };
            for clip in clips {
                let rect = Rectangle::from_extremities(
                    clip.loc.to_physical_precise_round(scale),
                    (clip.loc + clip.size).to_physical_precise_round(scale),
                );
                if let Some(window) = CropRenderElement::from_element(element, scale, rect) {
                    elements.push(PanelElement::Window(window));
                }
            }
        }
    }
    let boundary = elements.len();
    let layers = space_render_elements(
        renderer,
        std::iter::empty::<&Space<smithay::desktop::Window>>(),
        &state.output,
        1.0,
    )?;
    elements.extend(layers.iter().map(PanelElement::Layer));
    let mut result = damage.render_output(renderer, framebuffer, age, &elements, CLEAR)?;
    if let Some(swap) = swap
        && let Some(drawn) = result.damage
    {
        // Occlusion can change the z-index of the entire Shell. Keep the full
        // back-buffer repair, but report only changes within each stack to EGL.
        let groups = swap.groups.get_or_insert_with(|| {
            Box::new(std::array::from_fn(|_| {
                OutputDamageTracker::from_output(&state.output)
            }))
        });
        swap.regions.clear();
        let (windows, layers) = elements.split_at(boundary);
        for (tracker, group) in groups.iter_mut().zip([windows, layers]) {
            if let (Some(changed), _) = tracker.damage_output(1, group)? {
                swap.regions.extend_from_slice(changed);
            }
        }
        let area = |rects: &[Rectangle<i32, Physical>]| {
            rects
                .iter()
                .map(|r| i64::from(r.size.w) * i64::from(r.size.h))
                .sum::<i64>()
        };
        if age > 0 && !swap.regions.is_empty() && area(&swap.regions) < area(drawn) {
            result.damage = Some(&swap.regions);
        }
    }
    Ok(result)
}

pub(crate) fn gles_device(renderer: &mut GlesRenderer) -> (String, bool) {
    let name = renderer
        .with_context(|gl| {
            // The context is current for the duration of the callback.
            let name = unsafe { gl.GetString(smithay::backend::renderer::gles::ffi::RENDERER) };
            if name.is_null() {
                return String::new();
            }
            unsafe { std::ffi::CStr::from_ptr(name.cast()) }
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_default();
    let hardware = !name.is_empty() && !winnerboard_graphics::software(&name);
    (name, hardware)
}

impl Backend {
    pub(crate) fn gles(&mut self) -> Option<&mut GlesRenderer> {
        match &mut self.target {
            Target::Nested(nested) => nested.gles(),
            Target::Virtual(..) => None,
            #[cfg(feature = "tty")]
            Target::Physical(tty) => tty.gles(),
        }
    }

    pub(crate) fn canvas(&self) -> Option<&Canvas> {
        match &self.target {
            Target::Virtual(canvas) => Some(canvas),
            Target::Nested(nested) => nested.canvas(),
            #[cfg(feature = "tty")]
            Target::Physical(tty) => tty.canvas(),
        }
    }

    fn renderer(&self) -> winnerboard_graphics::Renderer {
        match self.canvas() {
            Some(canvas) => canvas
                .device()
                .map_or(winnerboard_graphics::Renderer::Software, |gpu| {
                    gpu.renderer()
                }),
            None => winnerboard_graphics::Renderer::Gles,
        }
    }

    pub(crate) fn diagnostics(&mut self) -> serde_json::Value {
        let backend = self.renderer().name();
        let (name, hardware) = if let Some(device) = self.canvas().and_then(Canvas::device) {
            (device.name().to_owned(), device.hardware())
        } else if self.canvas().is_none()
            && let Some(renderer) = self.gles()
        {
            gles_device(renderer)
        } else {
            ("Pixman".into(), false)
        };
        eprintln!("Compositor: {backend} on {name}");
        serde_json::json!({"renderer":backend, "device":name, "hardware":hardware})
    }

    #[cfg(feature = "tty")]
    pub(crate) fn tty(&self) -> Option<&crate::tty::Tty> {
        match &self.target {
            Target::Physical(tty) => Some(tty),
            _ => None,
        }
    }

    pub fn init(
        handle: &DisplayHandle,
        events: &EventLoop<State>,
        headless: bool,
        tty: bool,
        graphics: &Graphics,
        drm_device: Option<&std::path::Path>,
    ) -> crate::Result<(Self, Output, DisplayKind)> {
        #[cfg(not(feature = "tty"))]
        let _ = drm_device;
        let (target, mode, kind) = if tty {
            #[cfg(not(feature = "tty"))]
            return Err("--tty requires a build with --features tty".into());
            #[cfg(feature = "tty")]
            {
                let (backend, mode) = crate::tty::Tty::init(events, graphics, drm_device)?;
                (
                    Target::Physical(Box::new(backend)),
                    mode,
                    DisplayKind::Physical,
                )
            }
        } else if headless {
            (
                Target::Virtual(Canvas::new(graphics, SIZE.into())?),
                Mode {
                    size: SIZE.into(),
                    refresh: 60_000,
                },
                DisplayKind::Virtual,
            )
        } else {
            let (nested, size) = nested::Nested::new(events, graphics)?;
            (
                Target::Nested(Box::new(nested)),
                Mode {
                    size,
                    refresh: 60_000,
                },
                DisplayKind::Nested,
            )
        };
        let output = Output::new(
            "WB-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "WinnerBoard".into(),
                model: format!("{kind:?}"),
            },
        );
        set_mode(&output, mode);
        output.create_global::<State>(handle);
        let damage = OutputDamageTracker::from_output(&output);
        Ok((Self { target, damage }, output, kind))
    }

    pub fn resize_virtual(
        &mut self,
        graphics: &Graphics,
        size: Size<i32, Physical>,
    ) -> crate::Result<()> {
        let Target::Virtual(canvas) = &mut self.target else {
            return Err("Cannot resize a nested output as a virtual display".into());
        };
        *canvas = Canvas::new(graphics, size)?;
        Ok(())
    }

    pub fn draw(&mut self, state: &mut State, primary_due: bool) -> crate::Result<()> {
        let output = state.output.clone();
        let renderer = self.renderer();
        let states = match &mut self.target {
            #[cfg(feature = "tty")]
            Target::Physical(backend) => {
                backend.draw(state, &mut self.damage, primary_due)?;
                if renderer != self.renderer() {
                    state.metrics.graphics = self.diagnostics();
                }
                return Ok(());
            }
            _ if !primary_due => return Ok(()),
            Target::Nested(nested) => nested.draw(state, &mut self.damage)?,
            Target::Virtual(canvas) => {
                let (states, damaged) =
                    canvas.draw(state, &output, None, &mut self.damage, true)?;
                damaged.then_some(states)
            }
        };
        if renderer != self.renderer() {
            state.metrics.graphics = self.diagnostics();
        }
        if let Some(states) = states {
            state.presentation_submitted(&output, &states);
            state.presentation_shown(&output, Clock::<Monotonic>::new().now().into(), 0, false);
            state.consent_ready = state.consent.is_some() && !state.lock.active();
            state.lock.presented();
        } else {
            state.discard_feedback(&output);
        }
        Ok(())
    }
}

struct DeskView<'a> {
    id: WorkspaceId,
    space: &'a Space<smithay::desktop::Window>,
    viewport: Rectangle<i32, Logical>,
    offset: Point<i32, Logical>,
    clips: Vec<Rectangle<i32, Logical>>,
}

impl State {
    fn visible_desks(&self) -> impl Iterator<Item = DeskView<'_>> {
        let slide = &self.wm.slide;
        let reveal = slide.overview_reveal().filter(|_| self.consent.is_none());
        let active = self.wm.active_id();
        let usable = self.usable_area();
        let work = self.visible_work_area();
        let shared = self.transition_to_overview();
        let main = reveal
            .filter(|_| !shared)
            .map_or_else(Point::default, |y| (0, y.clamp(0, work.h) - work.h).into());
        std::iter::once((active, main))
            .chain(
                slide
                    .previews()
                    .filter(move |(id, _)| reveal.is_none() && !self.extra.has_desk(*id)),
            )
            .filter_map(move |(id, offset)| {
                if !self.windows_visible()
                    && self.panel_clip.is_none()
                    && reveal.is_none()
                    && !shared
                    && !self.transitions.home
                {
                    return None;
                }
                let space = self.wm.desk_space(id)?;
                let size = if reveal.is_none()
                    && self.windows_visible()
                    && space
                        .elements()
                        .next_back()
                        .is_some_and(|w| self.wm.is_fullscreen(w))
                {
                    usable.size
                } else {
                    work
                };
                // advance already moved the active space, but not its clip.
                let origin = if id == active && reveal.is_none() && slide.paging() {
                    slide.offset_presented()
                } else {
                    offset
                };
                let visible =
                    Rectangle::new(origin, size).intersection(Rectangle::from_size(usable.size))?;
                let clips: Vec<_> = self
                    .panel_clip
                    .as_deref()
                    .unwrap_or(std::slice::from_ref(&visible))
                    .iter()
                    .filter_map(|rect| visible.intersection(*rect))
                    .map(|clip| Rectangle::new(usable.loc + clip.loc, clip.size))
                    .collect();
                (!clips.is_empty()).then_some(DeskView {
                    id,
                    space,
                    viewport: Rectangle::new(usable.loc, size),
                    offset: usable.loc + offset,
                    clips,
                })
            })
    }

    pub(crate) fn send_previews<R, T>(&mut self, renderer: &mut R, transform: Transform)
    where
        R: ExportMem + ImportAll + Offscreen<T>,
        R::TextureId: Clone + 'static,
    {
        if let Some(id) = self.pending_window_capture() {
            let frame = (|| {
                if self.capture_window() != Some(id) {
                    return None;
                }
                let (_, window) = self.wm.locate(id)?;
                let size = window
                    .bbox()
                    .size
                    .to_physical_precise_round(self.output.current_scale().fractional_scale());
                if !(1..=4096).contains(&size.w) || !(1..=4096).contains(&size.h) {
                    return None;
                }
                let mapping =
                    self.copy_window::<R, T>(renderer, id, transform, [size.w, size.h])?;
                let pixels = renderer.map_texture(&mapping).ok()?;
                crate::capture::annotation_frame(size, pixels, Transform::Normal, mapping.flipped())
            })();
            self.deliver_annotation(frame);
        }
        if !self.desktop.previews || self.desktop.page != Page::Overview || self.lock.active() {
            return;
        }
        for id in self.capture.pending_previews() {
            if let Some(mapping) =
                self.copy_window::<R, T>(renderer, id, transform, PREVIEW_SIZE.map(|n| n as i32))
                && let Ok(pixels) = renderer.map_texture(&mapping)
            {
                self.capture
                    .present_preview(id, Some(pixels), mapping.flipped());
            } else {
                self.capture.present_preview(id, None, false);
            }
        }
    }

    fn copy_window<R, T>(
        &self,
        renderer: &mut R,
        id: WindowId,
        transform: Transform,
        [w, h]: [i32; 2],
    ) -> Option<R::TextureMapping>
    where
        R: ExportMem + ImportAll + Offscreen<T>,
        R::TextureId: Clone + 'static,
    {
        let (_, window) = self.wm.locate(id)?;
        let bounds = window.bbox();
        if bounds.size.is_empty() {
            return None;
        }
        let scale = (w as f64 / bounds.size.w as f64).min(h as f64 / bounds.size.h as f64);
        let bounds: Rectangle<i32, Physical> = bounds.to_physical_precise_round(scale);
        let origin = (
            (w - bounds.size.w) / 2 - bounds.loc.x,
            (h - bounds.size.h) / 2 - bounds.loc.y,
        );
        let elements: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            window.toplevel()?.wl_surface(),
            origin,
            scale,
            1.0,
            Kind::Unspecified,
        );
        if elements.is_empty() {
            return None;
        }
        let mut target = renderer
            .create_buffer(Fourcc::Xrgb8888, (w, h).into())
            .ok()?;
        let mut framebuffer = renderer.bind(&mut target).ok()?;
        OutputDamageTracker::new((w, h), scale, transform)
            .render_output(renderer, &mut framebuffer, 0, &elements, PREVIEW_CLEAR)
            .ok()?;
        renderer
            .copy_framebuffer(
                &framebuffer,
                Rectangle::from_size((w, h).into()),
                Fourcc::Xrgb8888,
            )
            .ok()
    }

    fn wants_copy(&mut self, damage: Option<&[Rectangle<i32, Physical>]>) -> bool {
        if self.lock.active() || self.consent.is_some() || self.private_frame.is_some() {
            return false;
        }
        let capture = self.capture.wants_frame(damage);
        let size = self.output.current_mode().unwrap().size;
        let annotation = self.wants_annotation();
        if annotation && (!(1..=4096).contains(&size.w) || !(1..=4096).contains(&size.h)) {
            self.deliver_annotation(None);
            return capture;
        }
        capture || annotation
    }

    pub(crate) fn copy_output<R: ExportMem>(
        &mut self,
        renderer: &mut R,
        framebuffer: &R::Framebuffer<'_>,
        damage: Option<&[Rectangle<i32, Physical>]>,
    ) -> Option<Result<R::TextureMapping, R::Error>> {
        if !self.wants_copy(damage) {
            return None;
        }
        let size = self.output.current_mode().unwrap().size;
        let region = Rectangle::from_size((size.w, size.h).into());
        Some(renderer.copy_framebuffer(framebuffer, region, Fourcc::Xrgb8888))
    }

    pub(crate) fn send_copy<R: ExportMem>(
        &mut self,
        renderer: &mut R,
        copy: Result<R::TextureMapping, R::Error>,
    ) {
        let nested = self.wm.kind == DisplayKind::Nested;
        if let Err(error) = copy.and_then(|mapping| {
            let pixels = renderer.map_texture(&mapping)?;
            self.deliver_copy(Some(pixels), nested && mapping.flipped());
            Ok(())
        }) {
            eprintln!("Reading output: {error}");
            self.deliver_copy(None, false);
        }
    }

    fn deliver_copy(&mut self, pixels: Option<&[u8]>, flipped: bool) {
        let size = self.output.current_mode().unwrap().size;
        let transform = self.output.current_transform();
        self.capture.present(size, transform, pixels, flipped);
        if self.wants_annotation() {
            self.deliver_annotation(pixels.and_then(|bytes| {
                crate::capture::annotation_frame(size, bytes, transform, flipped)
            }));
        }
    }

    fn resize_output(&mut self, size: Size<i32, Physical>) {
        self.resize_physical(Mode {
            size,
            refresh: 60_000,
        });
    }
    pub(crate) fn resize_physical(&mut self, mode: Mode) {
        if self.output.current_mode().map(|current| current.size) != Some(mode.size) {
            self.decide(false);
        }
        self.cancel_touches();
        let size = mode.size;
        let previous = self.output_size();
        set_mode(&self.output, mode);
        self.arrange_outputs(Some(previous));
        self.lock.resize(self.output_size().to_physical(1));
        self.capture.resize_main(&self.output, size);
        self.arrange_layers();
        self.panel_clip = None;
        self.wm.resize(&self.output, None);
        self.redraw = true;
    }

    fn cursor_point(&self, desk: WorkspaceId) -> Option<Point<f64, Logical>> {
        let point = self.seat.get_pointer()?.current_location();
        (self.local_desk(point)?.id == desk).then_some(point)
    }

    pub fn frame(&mut self, time: Duration, primary_due: bool) {
        let cursor = match self.cursor.as_ref().map(|c| &c.image) {
            Some(CursorImageStatus::Surface(surface))
                if surface.is_alive()
                    && !self.lock.active()
                    && self.frame_input.hovered().is_none()
                    && self.frame_input.pressed().is_none() =>
            {
                Some(surface)
            }
            _ => None,
        };
        #[cfg(feature = "tty")]
        for (output, states) in std::mem::take(&mut self.extensions.physical_frames) {
            self.extra_frame(&output, &states, time);
            if let Some(surface) = cursor {
                send_frames_surface_tree(surface, &output, time, None, |surface, _| {
                    states
                        .element_was_presented(surface)
                        .then(|| output.clone())
                });
            }
        }
        if !primary_due {
            return;
        }
        if self.lock.active() {
            if let Some(surface) = self.lock.surface() {
                send_frames_surface_tree(&surface, &self.output, time, None, |_, _| {
                    Some(self.output.clone())
                });
            }
            return;
        }
        let moving = self.wm.slide.paging() || self.wm.slide.overview_reveal().is_some();
        for page in self.visible_desks() {
            if (self.transition_to_overview() || self.transitions.home)
                && !moving
                && !crate::animation::moving(&self.output)
            {
                continue;
            }
            for (index, window) in page.space.elements().rev().enumerate() {
                if !moving || {
                    let mut bounds = page.space.element_bbox(window).unwrap();
                    bounds.loc += page.offset;
                    page.clips.iter().any(|clip| bounds.overlaps(*clip))
                } {
                    window.send_frame(&self.output, time, None, |_, _| Some(self.output.clone()));
                }
                if index == 0 && self.wm.is_fullscreen(window) {
                    break;
                }
            }
        }
        if let Some(surface) = cursor
            && self.cursor_point(self.wm.active_id()).is_some()
        {
            send_frames_surface_tree(surface, &self.output, time, None, |_, _| {
                Some(self.output.clone())
            });
        }
        for layer in layer_map_for_output(&self.output).layers() {
            layer.send_frame(&self.output, time, None, |_, _| Some(self.output.clone()));
        }
    }
}
