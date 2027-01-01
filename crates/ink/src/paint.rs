use crate::document::{Document, Sample, Stroke};
use pangocairo::{
    cairo::{Context, Format, ImageSurface, LineCap},
    functions::{create_layout, show_layout},
    pango::{FontDescription, SCALE, Weight},
};
use winnerboard_graphics::{Batch, Blend, Device, Image, Vertex};

pub struct Gpu {
    device: Device,
    target: Option<Image>,
    vertices: Vec<Vertex>,
}

impl Gpu {
    pub fn new() -> Option<Self> {
        Some(Self {
            device: Device::client("Ink")?,
            target: None,
            vertices: Vec::new(),
        })
    }
}

struct InkFrame<'a> {
    device: &'a mut Device,
    target: &'a Image,
    vertices: &'a mut Vec<Vertex>,
    clear: Option<[f32; 4]>,
}

impl InkFrame<'_> {
    fn segment(
        &mut self,
        (x, y): (f64, f64),
        (end_x, end_y): (f64, f64),
        radius: f64,
        eraser: bool,
    ) -> std::io::Result<()> {
        let (dx, dy) = (end_x - x, end_y - y);
        let length = dx.hypot(dy);
        let (tx, ty) = if length == 0. {
            (1., 0.)
        } else {
            (dx / length, dy / length)
        };
        let pad = radius + 0.5;
        let corner = |u: f64, v: f64| Vertex {
            position: [(x + tx * u - ty * v) as f32, (y + ty * u + tx * v) as f32],
            uv: [u as f32, v as f32],
            color: [length as f32, radius as f32, u8::from(eraser) as f32, 0.],
        };
        let a = corner(-pad, -pad);
        let b = corner(length + pad, -pad);
        let c = corner(length + pad, pad);
        let d = corner(-pad, pad);
        self.vertices.extend([a, b, c, a, c, d]);
        if self.vertices.len() >= 4096 * 6 {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.vertices.is_empty() && self.clear.is_none() {
            return Ok(());
        }
        let batch = Batch {
            texture: None,
            linear: false,
            clip: [0, 48, self.target.width(), self.target.height() - 48],
            range: 0..self.vertices.len() as u32,
            blend: Blend::Ink,
        };
        let batches = if self.vertices.is_empty() {
            &[][..]
        } else {
            std::slice::from_ref(&batch)
        };
        self.device
            .draw(self.target, self.vertices, batches, self.clear.take())?;
        self.vertices.clear();
        Ok(())
    }
}

fn width(sample: &Sample) -> f64 {
    sample.pressure.map_or(2.6, |p| 0.9 + 5.2 * p.sqrt())
}

fn viewport(document: &Document, ctx: &Context, w: i32, h: i32) -> crate::Result<()> {
    ctx.save()?;
    if !document.save_only() {
        ctx.rectangle(0., 48., w.into(), (h - 48).into());
        ctx.clip();
    }
    ctx.translate(document.offset[0], document.offset[1]);
    ctx.scale(document.scale, document.scale);
    Ok(())
}

pub struct Canvas {
    image: ImageSurface,
    strokes: usize,
    points: usize,
    toolbar: (bool, bool, Option<&'static str>),
}

pub fn draw<'a>(
    document: &'a mut Document,
    gpu: &mut Option<Gpu>,
    w: i32,
    h: i32,
) -> crate::Result<(&'a mut ImageSurface, [i32; 4])> {
    let toolbar = (
        document.eraser,
        document.pen_only,
        document.annotation.as_ref().map(|a| a.status),
    );
    let rebuild = document.base.is_none() || document.selecting();
    let mut canvas = match document.base.take() {
        Some(cache) => cache,
        None => Canvas {
            image: ImageSurface::create(Format::ARgb32, w, h)?,
            strokes: 0,
            points: 0,
            toolbar,
        },
    };
    let damage = if h > 48
        && let Some(renderer) = gpu
    {
        match render(document, &mut canvas, rebuild, Some(renderer)) {
            Ok(damage) => damage,
            Err(error) => {
                eprintln!("Ink: GPU rendering failed: {error}; switching to Cairo");
                *gpu = None;
                render(document, &mut canvas, true, None)?
            }
        }
    } else {
        render(document, &mut canvas, rebuild, None)?
    };
    canvas.strokes = document.completed().len();
    canvas.points = document.active().map_or(0, |stroke| stroke.points.len());
    let damage = if canvas.toolbar != toolbar || damage == [0, 0, w, h] {
        let ctx = Context::new(&canvas.image)?;
        if document.save_only() {
            if document.active().is_none() {
                ctx.translate(0., (h - 48).into());
                draw_toolbar(document, &ctx, w)?;
            }
        } else {
            draw_toolbar(document, &ctx, w)?;
        }
        canvas.toolbar = toolbar;
        [0, 0, w, h]
    } else {
        damage
    };
    Ok((&mut document.base.insert(canvas).image, damage))
}

fn render(
    document: &Document,
    canvas: &mut Canvas,
    rebuild: bool,
    gpu: Option<&mut Gpu>,
) -> crate::Result<[i32; 4]> {
    let (w, h) = (canvas.image.width(), canvas.image.height());
    let ctx = Context::new(&canvas.image)?;
    let mut frame = if let Some(gpu) = gpu {
        let target = match &gpu.target {
            Some(target) if target.width() == w as u32 && target.height() == h as u32 => target,
            _ => gpu.target.insert(gpu.device.target(w as u32, h as u32)?),
        };
        Some(InkFrame {
            device: &mut gpu.device,
            target,
            vertices: &mut gpu.vertices,
            clear: rebuild.then_some([1.; 4]),
        })
    } else {
        if rebuild {
            ctx.set_source_rgb(1., 1., 1.);
            ctx.paint()?;
        }
        None
    };
    viewport(document, &ctx, w, h)?;
    // A finished stroke keeps its already painted prefix when it moves into completed().
    let [left, top, right, bottom] = layer(
        document,
        &ctx,
        document.completed()[if rebuild { 0 } else { canvas.strokes }..]
            .iter()
            .chain(document.active()),
        if rebuild { 0 } else { canvas.points },
        rebuild,
        frame.as_mut(),
    )?;
    let damage = if rebuild {
        [0, 0, w, h]
    } else {
        let (x0, y0) = ctx.user_to_device(left, top);
        let (x1, y1) = ctx.user_to_device(right, bottom);
        let x = (x0.floor() - 1.).clamp(0., w.into()) as i32;
        let y = (y0.floor() - 1.).clamp(48., h.max(48).into()) as i32;
        let end_x = (x1.ceil() + 1.).clamp(0., w.into()) as i32;
        let end_y = (y1.ceil() + 1.).clamp(0., h.into()) as i32;
        [x, y, end_x - x, end_y - y]
    };
    ctx.restore()?;
    drop(ctx);
    if let Some(mut frame) = frame {
        frame.flush()?;
        if damage[2] > 0 && damage[3] > 0 {
            let stride = canvas.image.stride() as u32;
            let mut pixels = canvas.image.data()?;
            frame.device.read(
                frame.target,
                &mut pixels,
                stride,
                &[damage.map(|n| n as u32)],
            )?;
        }
    }
    Ok(damage)
}

fn draw_toolbar(document: &Document, ctx: &Context, w: i32) -> crate::Result<()> {
    ctx.set_source_rgb(0.94, 0.97, 0.98);
    ctx.rectangle(0., 0., w.into(), 48.);
    ctx.fill()?;
    let label = create_layout(ctx);
    let mut font = FontDescription::from_string("Sans");
    font.set_weight(Weight::Semibold);
    let cell = f64::from(w) / document.cells();
    let font_size = if w < 440 { 11. } else { 14. };
    ctx.set_line_cap(LineCap::Round);
    let zoom = format!("{:.0}%", document.scale * 100.);
    let titles = [
        "Pen",
        "Eraser",
        "Undo",
        "Redo",
        if w < 440 { "Stylus" } else { "Pen only" },
        &zoom,
        document.annotation.as_ref().map_or("", |a| a.status),
    ];
    let titles = match &document.annotation {
        Some(a) if a.selecting && a.save_only => &["Drag to capture · Tap to cancel"][..],
        Some(a) if a.selecting => &["Drag to select an area to annotate"][..],
        _ => &titles[..document.cells() as usize],
    };
    for (i, title) in titles.iter().enumerate() {
        let selected = match i {
            0 => !document.selecting() && !document.eraser,
            1 => document.eraser,
            4 => document.pen_only,
            _ => false,
        };
        let center = cell * (i as f64 + 0.5);
        if selected {
            ctx.set_source_rgb(0.07, 0.36, 0.35);
            ctx.set_line_width(36.);
            let half = ((cell - 42.) / 2.).clamp(0., 36.);
            ctx.move_to(center - half, 24.);
            ctx.line_to(center + half, 24.);
            ctx.stroke()?;
            ctx.set_source_rgb(1., 1., 1.);
        } else {
            ctx.set_source_rgb(0.08, 0.20, 0.29);
        }
        label.set_text(title);
        font.set_absolute_size(f64::from(SCALE) * font_size);
        label.set_font_description(Some(&font));
        let width = f64::from(label.pixel_size().0);
        if width > cell - 10. {
            font.set_absolute_size(f64::from(SCALE) * font_size * (cell - 10.).max(1.) / width);
            label.set_font_description(Some(&font));
        }
        let (tw, th) = label.pixel_size();
        ctx.move_to(
            (center - f64::from(tw) * 0.5).round(),
            f64::from((48 - th) / 2),
        );
        show_layout(ctx, &label);
    }
    Ok(())
}

pub fn content(document: &Document, ctx: &Context) -> crate::Result<()> {
    layer(
        document,
        ctx,
        document.completed().iter().chain(document.active()),
        0,
        true,
        None,
    )
    .map(|_| ())
}

fn layer<'a>(
    document: &Document,
    ctx: &Context,
    strokes: impl Iterator<Item = &'a Stroke>,
    mut rendered: usize,
    paint_background: bool,
    mut frame: Option<&mut InkFrame<'_>>,
) -> crate::Result<[f64; 4]> {
    let bounds = ctx.clip_extents()?;
    let mut damage = [bounds.2, bounds.3, bounds.0, bounds.1];
    let background = if let Some(a) = &document.annotation {
        let [x, y, w, h] = a.crop.map(f64::from);
        ctx.rectangle(0., 0., w, h);
        ctx.clip();
        ctx.set_source_surface(&a.image, -x, -y)?;
        ctx.source().set_extend(pangocairo::cairo::Extend::Pad);
        if paint_background {
            ctx.paint()?;
        }
        if a.selecting {
            let selection = document.selection().map(|rect| rect.map(f64::from));
            ctx.rectangle(0., 0., w, h);
            if let Some([left, top, width, height]) = selection {
                ctx.rectangle(left, top, width, height);
            }
            ctx.set_fill_rule(pangocairo::cairo::FillRule::EvenOdd);
            ctx.set_source_rgba(0.08, 0.20, 0.29, 0.36);
            ctx.fill()?;
            if let Some([left, top, width, height]) = selection {
                ctx.rectangle(left, top, width, height);
                ctx.set_source_rgb(0.07, 0.36, 0.35);
                ctx.set_line_width(2. / document.scale);
                ctx.stroke()?;
            }
            return Ok(damage);
        }
        Some(ctx.source())
    } else {
        None
    };
    ctx.set_line_cap(LineCap::Round);
    for stroke in strokes {
        let start = std::mem::take(&mut rendered);
        let mut last = &stroke.points[start.saturating_sub(1)];
        if stroke.eraser {
            if let Some(pattern) = &background {
                ctx.set_source(pattern)?;
            } else {
                ctx.set_source_rgb(1., 1., 1.);
            }
        } else {
            ctx.set_source_rgb(0.08, 0.20, 0.29);
        }
        for point in &stroke.points[start..] {
            let weight = if stroke.eraser {
                22.
            } else {
                (width(point) + width(last)) * 0.5
            };
            let radius = weight / 2.;
            let left = point.x.min(last.x) - radius;
            let top = point.y.min(last.y) - radius;
            let right = point.x.max(last.x) + radius;
            let bottom = point.y.max(last.y) + radius;
            if right >= bounds.0 && left <= bounds.2 && bottom >= bounds.1 && top <= bounds.3 {
                damage[0] = damage[0].min(left);
                damage[1] = damage[1].min(top);
                damage[2] = damage[2].max(right);
                damage[3] = damage[3].max(bottom);
                if let Some(gpu) = &mut frame {
                    gpu.segment(
                        ctx.user_to_device(last.x, last.y),
                        ctx.user_to_device(point.x, point.y),
                        radius * document.scale,
                        stroke.eraser,
                    )?;
                } else {
                    ctx.set_line_width(weight);
                    ctx.move_to(last.x, last.y);
                    ctx.line_to(point.x, point.y);
                    ctx.stroke()?;
                }
            }
            last = point;
        }
    }
    Ok(damage)
}
