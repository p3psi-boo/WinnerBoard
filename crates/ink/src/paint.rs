use crate::document::{Document, Sample, Stroke};
use pangocairo::{
    cairo::{Context, Format, ImageSurface, LineCap},
    functions::{create_layout, show_layout},
    pango::{FontDescription, SCALE, Weight},
};

fn width(sample: &Sample) -> f64 {
    sample.pressure.map_or(2.6, |p| 0.9 + 5.2 * p.sqrt())
}

fn viewport(document: &Document, ctx: &Context, w: i32, h: i32) -> crate::Result<()> {
    ctx.save()?;
    ctx.rectangle(0., 48., w.into(), (h - 48).into());
    ctx.clip();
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

pub fn draw(
    document: &mut Document,
    w: i32,
    h: i32,
) -> crate::Result<(&mut ImageSurface, [i32; 4])> {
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
    let ctx = Context::new(&canvas.image)?;
    if rebuild {
        ctx.set_source_rgb(1., 1., 1.);
        ctx.paint()?;
    }
    viewport(document, &ctx, w, h)?;
    // A finished stroke keeps its already painted prefix when it moves into completed().
    let [left, top, right, bottom] = layer(
        document,
        &ctx,
        document.completed()[canvas.strokes..]
            .iter()
            .chain(document.active()),
        canvas.points,
        rebuild,
    )?;
    canvas.strokes = document.completed().len();
    canvas.points = document.active().map_or(0, |stroke| stroke.points.len());
    let (x0, y0) = ctx.user_to_device(left, top);
    let (x1, y1) = ctx.user_to_device(right, bottom);
    ctx.restore()?;
    let damage = if rebuild || canvas.toolbar != toolbar {
        draw_toolbar(document, &ctx, w)?;
        canvas.toolbar = toolbar;
        [0, 0, w, h]
    } else {
        let x = (x0.floor() - 1.).clamp(0., w.into()) as i32;
        let y = (y0.floor() - 1.).clamp(0., h.into()) as i32;
        let end_x = (x1.ceil() + 1.).clamp(0., w.into()) as i32;
        let end_y = (y1.ceil() + 1.).clamp(0., h.into()) as i32;
        [x, y, end_x - x, end_y - y]
    };
    Ok((&mut document.base.insert(canvas).image, damage))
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
    let titles = if document.selecting() {
        &["Drag to select an area"][..]
    } else {
        &titles[..document.cells() as usize]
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
    )
    .map(|_| ())
}

fn layer<'a>(
    document: &Document,
    ctx: &Context,
    strokes: impl Iterator<Item = &'a Stroke>,
    mut rendered: usize,
    paint_background: bool,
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
            if let Some(rect) = document.selection() {
                let [left, top, width, height] = rect.map(f64::from);
                ctx.rectangle(left, top, width, height);
                ctx.set_source_rgba(0.07, 0.36, 0.35, 0.25);
                ctx.fill_preserve()?;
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
                ctx.set_line_width(weight);
                ctx.move_to(last.x, last.y);
                ctx.line_to(point.x, point.y);
                ctx.stroke()?;
            }
            last = point;
        }
    }
    Ok(damage)
}
