use std::{
    cell::RefCell,
    f64::consts::{FRAC_PI_2, PI, TAU},
};

use pangocairo::{
    cairo::{Context, Format, ImageSurface, LineCap, LineJoin},
    functions::{create_layout, show_layout},
    pango::{EllipsizeMode, FontDescription, SCALE, Weight},
};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
        },
    },
    desktop::{Window, WindowSurfaceType},
    input::pointer::CursorIcon,
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::{self, ResizeEdge},
    utils::{Logical, Point, Rectangle, Size, Transform},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};

use crate::{State, desktop::Appearance, icon, protocol::decoration_height, wm::Placement};

pub(crate) const HEIGHT: i32 = 44;
pub(crate) const PAD: i32 = 14;
const EDGE: i32 = 7;

#[derive(Clone, PartialEq)]
pub(crate) struct Hit {
    pub window: Window,
    pub part: Part,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Caption,
    Menu,
    Minimize,
    Maximize,
    Close,
    Divider,
    Resize(ResizeEdge),
}

fn buttons(width: i32, can_maximize: bool) -> impl Iterator<Item = (Part, i32)> {
    // Keep at least one target's width for dragging. The menu still has all actions.
    [
        Some(Part::Close),
        (can_maximize && width >= 5 * HEIGHT).then_some(Part::Maximize),
        (width >= 3 * HEIGHT).then_some(Part::Minimize),
    ]
    .into_iter()
    .flatten()
    .enumerate()
    .map(move |(i, part)| {
        (
            part,
            (width - i as i32 * HEIGHT - HEIGHT / 2).max(width.min(HEIGHT) / 2),
        )
    })
}

impl State {
    pub(crate) fn frame_cursor(&self) -> CursorIcon {
        let press = self.frame_input.pressed();
        let hit = press.or_else(|| self.frame_input.hovered());
        match hit.map(|hit| hit.part) {
            Some(Part::Divider) => CursorIcon::EwResize,
            Some(Part::Resize(edge)) => match edge {
                ResizeEdge::Top | ResizeEdge::Bottom => CursorIcon::NsResize,
                ResizeEdge::Left | ResizeEdge::Right => CursorIcon::EwResize,
                ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorIcon::NwseResize,
                ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorIcon::NeswResize,
                _ => CursorIcon::Default,
            },
            Some(Part::Caption) if press.is_some() => CursorIcon::Grabbing,
            Some(Part::Caption) | None => CursorIcon::Default,
            Some(_) => CursorIcon::Pointer,
        }
    }

    pub(crate) fn frame_hit(&self, point: Point<f64, Logical>) -> Option<Hit> {
        let desk = self.local_desk(point)?;
        let work = desk.area;
        let space = desk.space;
        if !self.windows_visible()
            || self.lock.active()
            || self.over_keyboard(point)
            || self.menu.is_some()
            || space
                .elements()
                .next_back()
                .is_some_and(|window| self.wm.is_fullscreen(window))
        {
            return None;
        }
        let point = point - desk.origin.to_f64();
        if point.y >= f64::from(work.h) {
            return None;
        }
        let client = crate::animation::window_under(space, point);
        for window in space.elements().rev() {
            let area = space.element_geometry(window)?;
            if let Some(mut divider) = self.frame_divider(window, area) {
                let middle = (point.y - f64::from(divider.loc.y + divider.size.h / 2)).abs();
                let grip = if middle < f64::from(HEIGHT) { EDGE } else { 1 };
                divider.loc.x -= grip;
                divider.size.w += 2 * grip;
                if divider.to_f64().contains(point) {
                    if client.is_some_and(|(target, origin)| {
                        target
                            .surface_under(point - origin, WindowSurfaceType::POPUP)
                            .is_some()
                    }) {
                        return None;
                    }
                    return Some(Hit {
                        window: window.clone(),
                        part: Part::Divider,
                    });
                }
            }
            let local = crate::animation::inverse(window, area, point);
            let width = area.size.w.min(work.w);
            let height = area.size.h + HEIGHT;
            let x = local.x.floor() as i32 - area.loc.x;
            let y = local.y.floor() as i32 - area.loc.y + HEIGHT;
            let near = (-EDGE..width + EDGE).contains(&x) && (-EDGE..height + EDGE).contains(&y);
            // Where the outer grip is clipped, leave a narrow grip inside the work area.
            let edge = x < 0
                || x >= width
                || y < 3
                || y >= height
                || point.x < 3.0
                || point.x >= f64::from(work.w - 3)
                || point.y >= f64::from(work.h - 3);
            let framed = near
                && !self.wm.is_fullscreen(window)
                && decoration_height(window.toplevel()?) != 0;
            let resize = framed && edge && self.wm.can_resize(window);
            if let Some((_, origin)) = client.filter(|(target, _)| *target == window)
                && (!resize
                    || window
                        .surface_under(point - origin, WindowSurfaceType::POPUP)
                        .is_some())
            {
                return None;
            }
            if !framed {
                continue;
            }
            let part = if resize {
                Part::Resize(match (x < 12, x >= width - 12, y < 12, y >= height - 12) {
                    (true, _, true, _) => ResizeEdge::TopLeft,
                    (_, true, true, _) => ResizeEdge::TopRight,
                    (true, _, _, true) => ResizeEdge::BottomLeft,
                    (_, true, _, true) => ResizeEdge::BottomRight,
                    (true, _, _, _) => ResizeEdge::Left,
                    (_, true, _, _) => ResizeEdge::Right,
                    (_, _, true, _) => ResizeEdge::Top,
                    _ => ResizeEdge::Bottom,
                })
            } else if (0..width).contains(&x) && (0..HEIGHT).contains(&y) {
                if x < HEIGHT && width >= 4 * HEIGHT {
                    Part::Menu
                } else {
                    buttons(width, self.wm.can_maximize(window))
                        .find(|(_, center)| x >= center - HEIGHT / 2)
                        .map_or(Part::Caption, |(part, _)| part)
                }
            } else {
                continue;
            };
            return Some(Hit {
                window: window.clone(),
                part,
            });
        }
        None
    }

    fn frame_divider(
        &self,
        window: &Window,
        area: Rectangle<i32, Logical>,
    ) -> Option<Rectangle<i32, Logical>> {
        if !self.windows_visible()
            || window
                .user_data()
                .get::<Placement>()?
                .visible
                .get()
                .is_some()
        {
            return None;
        }
        let mut rect = self.wm.divider(window)?;
        rect.loc += area.loc - self.wm.origin(window);
        Some(rect)
    }

    pub(crate) fn window_frame<R: ImportMem>(
        &self,
        renderer: &mut R,
        window: &Window,
        area: Rectangle<i32, Logical>,
        appearance: Appearance,
        alpha: f32,
    ) -> Result<Vec<MemoryRenderBufferRenderElement<R>>, R::Error>
    where
        R::TextureId: Send + Clone + 'static,
    {
        let surface = window.toplevel().unwrap();
        if self.wm.is_fullscreen(window) || area.size.is_empty() {
            return Ok(Vec::new());
        }
        let divider = if let Some(rect) = self.frame_divider(window, area) {
            let style = Divider {
                size: rect.size,
                appearance,
                active: self
                    .frame_input
                    .pressed()
                    .or_else(|| self.frame_input.hovered())
                    .is_some_and(|hit| &hit.window == window && hit.part == Part::Divider),
            };
            let mut cache = window
                .user_data()
                .get_or_insert(RefCell::<Option<(Divider, MemoryRenderBuffer)>>::default)
                .borrow_mut();
            if cache.as_ref().is_none_or(|(old, _)| old != &style) {
                match style.paint() {
                    Ok(buffer) => *cache = Some((style, buffer)),
                    Err(error) => eprintln!("Drawing split divider: {error}"),
                }
            }
            cache
                .as_ref()
                .map(|(_, buffer)| {
                    MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        (f64::from(rect.loc.x), f64::from(rect.loc.y)),
                        buffer,
                        Some(alpha),
                        None,
                        None,
                        Kind::Unspecified,
                    )
                })
                .transpose()?
        } else {
            None
        };
        if decoration_height(surface) == 0 {
            return Ok(divider.into_iter().collect());
        }
        let id = window.user_data().get::<Placement>().unwrap().id;
        let (title, initial) = with_states(surface.wl_surface(), |states| {
            let data = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            let title: String = data
                .title
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .or(data.app_id.as_deref())
                .map(|text| text.chars().take(160).collect())
                .unwrap_or_else(|| format!("Window {}", id.0));
            let initial = data
                .app_id
                .as_deref()
                .and_then(|name| name.rsplit('.').next())
                .unwrap_or(&title)
                .chars()
                .next()
                .unwrap_or('W')
                .to_ascii_uppercase();
            (title, initial)
        });
        let hovered = self.frame_input.hovered().filter(|hit| {
            &hit.window == window
                && !matches!(hit.part, Part::Caption | Part::Resize(_) | Part::Divider)
        });
        let floating = self.wm.can_float(window);
        let width = area.size.w;
        let style = Style {
            title,
            initial,
            icon: icon::current(surface.wl_surface()),
            width,
            floating,
            can_maximize: self.wm.can_maximize(window),
            focused: self.focused_window_id() == Some(id),
            appearance,
            maximized: surface
                .current_state()
                .states
                .contains(xdg_toplevel::State::Maximized),
            hovered: hovered.map(|hit| hit.part),
            pressed: hovered.is_some() && self.frame_input.pressed() == hovered,
        };
        let mut cache = window
            .user_data()
            .get_or_insert(RefCell::<Option<(Style, MemoryRenderBuffer)>>::default)
            .borrow_mut();
        if cache.as_ref().is_none_or(|(old, _)| old != &style) {
            match style.paint() {
                Ok(buffer) => *cache = Some((style, buffer)),
                Err(error) => {
                    eprintln!("Drawing window frame: {error}");
                    return Ok(divider.into_iter().collect());
                }
            }
        }
        drop(cache);
        let mut frames = Self::cached_frame(renderer, window, area, alpha)?;
        frames.extend(divider);
        Ok(frames)
    }

    pub(crate) fn cached_frame<R: ImportMem>(
        renderer: &mut R,
        window: &Window,
        area: Rectangle<i32, Logical>,
        alpha: f32,
    ) -> Result<Vec<MemoryRenderBufferRenderElement<R>>, R::Error>
    where
        R::TextureId: Send + Clone + 'static,
    {
        let Some(cache) = window
            .user_data()
            .get::<RefCell<Option<(Style, MemoryRenderBuffer)>>>()
        else {
            return Ok(Vec::new());
        };
        let cache = cache.borrow();
        let Some((style, buffer)) = cache.as_ref() else {
            return Ok(Vec::new());
        };
        let width = style.width;
        let mut elements = Vec::with_capacity(4);
        let mut slice = |x, y, sx, sy, w, h, target_h| {
            elements.push(MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                (f64::from(area.loc.x + x), f64::from(area.loc.y + y)),
                buffer,
                Some(alpha),
                Some(Rectangle::new((sx, sy).into(), (w, h).into()).to_f64()),
                Some((w, target_h).into()),
                Kind::Unspecified,
            )?);
            Ok::<_, R::Error>(())
        };
        let full = width + 2 * PAD;
        let top = HEIGHT + PAD;
        slice(-PAD, -top, 0, 0, full, top, top)?;
        if style.floating {
            // Only stretch a single scanline down the sides; the content is never copied.
            slice(-PAD, 0, 0, top, PAD, 1, area.size.h)?;
            slice(width, 0, width + PAD, top, PAD, 1, area.size.h)?;
            slice(-PAD, area.size.h, 0, top + 1, full, PAD, PAD)?;
        }
        Ok(elements)
    }
}

#[derive(PartialEq)]
struct Divider {
    size: Size<i32, Logical>,
    appearance: Appearance,
    active: bool,
}

impl Divider {
    fn paint(&self) -> crate::Result<MemoryRenderBuffer> {
        let image = ImageSurface::create(Format::ARgb32, self.size.w, self.size.h)?;
        let ctx = Context::new(&image)?;
        let Appearance {
            dark,
            contrast,
            accent,
            ..
        } = self.appearance;
        if dark {
            ctx.set_source_rgb(0.06, 0.09, 0.16);
        } else {
            ctx.set_source_rgb(0.895, 0.924, 0.943);
        }
        ctx.paint()?;
        if self.active
            && !contrast
            && let Some(rgb) = accent
        {
            let [r, g, b] = rgb.map(|v| f64::from(v) / 255.);
            ctx.set_source_rgb(r, g, b);
        } else if dark {
            ctx.set_source_rgb(0.95, 0.96, 0.98);
        } else {
            ctx.set_source_rgb(0.09, 0.18, 0.25);
        }
        ctx.set_line_cap(LineCap::Round);
        ctx.set_line_width(if self.active || contrast { 4.0 } else { 3.0 });
        let x = f64::from(self.size.w) / 2.;
        let y = f64::from(self.size.h) / 2.;
        let half = if self.active { 24.0 } else { 16.0 };
        ctx.move_to(x, y - half);
        ctx.line_to(x, y + half);
        ctx.stroke()?;
        drop(ctx);
        buffer(image)
    }
}

#[derive(PartialEq)]
struct Style {
    title: String,
    initial: char,
    icon: icon::Icon,
    width: i32,
    floating: bool,
    can_maximize: bool,
    focused: bool,
    appearance: Appearance,
    maximized: bool,
    hovered: Option<Part>,
    pressed: bool,
}

impl Style {
    fn paint(&self) -> crate::Result<MemoryRenderBuffer> {
        let Appearance {
            accent,
            dark,
            large_text,
            contrast,
            font,
            radius,
        } = self.appearance;
        let size = (self.width + 2 * PAD, HEIGHT + 2 * PAD + 1);
        let image = ImageSurface::create(Format::ARgb32, size.0, size.1)?;
        let ctx = Context::new(&image)?;
        ctx.translate(PAD as f64, PAD as f64);
        let w = self.width as f64;
        let h = HEIGHT as f64;
        let radius = if self.floating {
            f64::from(radius.unwrap_or(14)).min(w / 2.0)
        } else {
            0.0
        };
        let outline = |inset: f64| {
            ctx.new_path();
            if radius + inset == 0.0 {
                ctx.rectangle(0.0, 0.0, w, h + 1.0);
                return;
            }
            ctx.move_to(-inset, h + 1.0 + inset);
            ctx.arc(radius, radius, radius + inset, PI, PI + FRAC_PI_2);
            ctx.arc(w - radius, radius, radius + inset, -FRAC_PI_2, 0.0);
            ctx.line_to(w + inset, h + 1.0 + inset);
            ctx.close_path();
        };
        if self.floating {
            for offset in 1..=PAD {
                outline(offset as f64);
                let alpha = if self.focused { 0.032 } else { 0.016 };
                ctx.set_source_rgba(0.04, 0.10, 0.19, alpha * (1.0 - offset as f64 / PAD as f64));
                ctx.fill()?;
            }
            outline(0.5);
            if dark {
                ctx.set_source_rgba(1.0, 1.0, 1.0, if contrast { 1.0 } else { 0.22 });
            } else {
                ctx.set_source_rgba(0.05, 0.13, 0.19, if contrast { 1.0 } else { 0.22 });
            }
            ctx.stroke()?;
        }
        outline(0.0);
        if dark && contrast {
            ctx.set_source_rgb(0.0, 0.0, 0.0);
        } else if dark && self.focused {
            ctx.set_source_rgb(0.12, 0.16, 0.23);
        } else if dark {
            ctx.set_source_rgb(0.06, 0.09, 0.16);
        } else if contrast {
            ctx.set_source_rgb(1.0, 1.0, 1.0);
        } else if self.focused {
            ctx.set_source_rgb(0.955, 0.981, 0.99);
        } else {
            ctx.set_source_rgb(0.895, 0.924, 0.943);
        }
        ctx.fill()?;
        ctx.rectangle(0.0, 0.0, w, h);
        ctx.clip();
        if dark {
            ctx.set_source_rgba(1.0, 1.0, 1.0, if contrast { 1.0 } else { 0.14 });
        } else {
            ctx.set_source_rgba(0.04, 0.10, 0.19, if contrast { 1.0 } else { 0.14 });
        }
        ctx.rectangle(0.0, h - 1.0, w, 1.0);
        ctx.fill()?;
        let hover = || {
            let alpha = if self.pressed { 0.26 } else { 0.12 };
            if let Some(rgb) = accent
                && !contrast
            {
                let [r, g, b] = rgb.map(|channel| f64::from(channel) / 255.);
                ctx.set_source_rgba(r, g, b, alpha);
            } else if dark {
                ctx.set_source_rgba(0.60, 0.96, 0.89, alpha);
            } else {
                ctx.set_source_rgba(0.02, 0.30, 0.34, alpha);
            }
        };
        let ink = || {
            if dark && contrast {
                ctx.set_source_rgb(1.0, 1.0, 1.0);
            } else if dark && self.focused {
                ctx.set_source_rgb(0.95, 0.96, 0.98);
            } else if dark {
                ctx.set_source_rgb(0.80, 0.84, 0.88);
            } else if contrast {
                ctx.set_source_rgb(0.0, 0.0, 0.0);
            } else if self.focused {
                ctx.set_source_rgb(0.09, 0.18, 0.25);
            } else {
                ctx.set_source_rgb(0.29, 0.36, 0.42);
            }
        };
        ctx.set_line_width(1.65);
        ctx.set_line_cap(LineCap::Round);
        ctx.set_line_join(LineJoin::Round);
        let mut left = self.width;
        for (part, center) in buttons(self.width, self.can_maximize) {
            left = center - HEIGHT / 2;
            ctx.save()?;
            ctx.translate(center as f64, h / 2.0);
            ink();
            if self.hovered == Some(part) {
                if part == Part::Close {
                    ctx.set_source_rgb(if self.pressed { 0.68 } else { 0.83 }, 0.14, 0.18);
                } else {
                    hover();
                }
                ctx.arc(0.0, 0.0, 16.0, 0.0, TAU);
                ctx.fill()?;
                if part == Part::Close {
                    ctx.set_source_rgb(1.0, 1.0, 1.0);
                } else {
                    ink();
                }
            }
            match part {
                Part::Close => {
                    ctx.move_to(-5.0, -5.0);
                    ctx.line_to(5.0, 5.0);
                    ctx.move_to(5.0, -5.0);
                    ctx.line_to(-5.0, 5.0);
                }
                Part::Maximize if self.maximized => {
                    ctx.rectangle(-6.0, -3.0, 9.0, 9.0);
                    ctx.move_to(-3.0, -6.0);
                    ctx.line_to(6.0, -6.0);
                    ctx.line_to(6.0, 3.0);
                }
                Part::Maximize => ctx.rectangle(-5.0, -5.0, 10.0, 10.0),
                Part::Minimize => {
                    ctx.move_to(-6.0, 3.0);
                    ctx.line_to(6.0, 3.0);
                }
                _ => unreachable!(),
            }
            ctx.stroke()?;
            ctx.restore()?;
        }
        let show_icon = self.width >= 4 * HEIGHT;
        if show_icon {
            let center = HEIGHT as f64 / 2.0;
            if self.hovered == Some(Part::Menu) {
                hover();
                ctx.arc(center, center, 17.0, 0.0, TAU);
                ctx.fill()?;
            }
            if let Some(icon) = self.icon.image() {
                ctx.save()?;
                ctx.translate(center - 12.0, center - 12.0);
                ctx.scale(24.0 / icon.width() as f64, 24.0 / icon.height() as f64);
                ctx.set_source_surface(&icon, 0.0, 0.0)?;
                ctx.paint()?;
                ctx.restore()?;
            } else {
                if let Some(rgb) = accent
                    && self.focused
                    && !contrast
                {
                    let [r, g, b] = rgb.map(|channel| {
                        let value = f64::from(channel) / 255.;
                        if dark {
                            0.65 + value * 0.35
                        } else {
                            value * 0.45
                        }
                    });
                    ctx.set_source_rgb(r, g, b);
                } else if dark && self.focused {
                    ctx.set_source_rgb(0.60, 0.96, 0.89);
                } else if dark {
                    ctx.set_source_rgb(0.80, 0.84, 0.88);
                } else if self.focused {
                    ctx.set_source_rgb(0.05, 0.40, 0.43);
                } else {
                    ctx.set_source_rgb(0.32, 0.40, 0.47);
                }
                ctx.arc(center, center, 11.5, 0.0, TAU);
                ctx.fill()?;
                if dark {
                    ctx.set_source_rgb(0.06, 0.09, 0.16);
                } else {
                    ctx.set_source_rgb(1.0, 1.0, 1.0);
                }
                themed_label(
                    &ctx,
                    font,
                    &self.initial.to_string(),
                    0,
                    0,
                    HEIGHT,
                    if large_text { 16 } else { 13 },
                );
            }
        }
        let start = if show_icon { HEIGHT } else { 10 };
        if left >= start + 24 {
            ink();
            themed_label(
                &ctx,
                font,
                &self.title,
                start,
                0,
                left - start - 8,
                if large_text { 18 } else { 14 },
            );
        }
        ctx.status()?;
        drop(ctx);
        buffer(image)
    }
}

pub(crate) fn buffer(image: ImageSurface) -> crate::Result<MemoryRenderBuffer> {
    let size = (image.width(), image.height());
    Ok(MemoryRenderBuffer::from_slice(
        &image.take_data()?,
        Fourcc::Argb8888,
        size,
        1,
        Transform::Normal,
        None,
    ))
}

pub(crate) fn label(ctx: &Context, text: &str, x: i32, y: i32, width: i32, size: i32) {
    themed_label(ctx, "Sans", text, x, y, width, size);
}

pub(crate) fn themed_label(
    ctx: &Context,
    family: &str,
    text: &str,
    x: i32,
    y: i32,
    width: i32,
    size: i32,
) {
    let layout = create_layout(ctx);
    let mut font = FontDescription::from_string(family);
    font.set_absolute_size((size * SCALE) as f64);
    font.set_weight(Weight::Semibold);
    layout.set_font_description(Some(&font));
    layout.set_single_paragraph_mode(true);
    layout.set_ellipsize(EllipsizeMode::End);
    layout.set_width(width * SCALE);
    layout.set_text(text);
    if x == 0 {
        layout.set_alignment(pangocairo::pango::Alignment::Center);
    }
    let (_, height) = layout.pixel_size();
    ctx.move_to(x as f64, (y + (HEIGHT - height) / 2) as f64);
    show_layout(ctx, &layout);
}
