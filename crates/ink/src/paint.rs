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

pub fn draw(document: &mut Document, pixels: &mut [u8], w: i32, h: i32) -> crate::Result<()> {
    let rebuild = document.base.is_none();
    let (base, rendered) = match document.base.take() {
        Some(cache) => cache,
        None => (ImageSurface::create(Format::ARgb32, w, h)?, 0),
    };
    let completed = document.completed();
    if rebuild || rendered < completed.len() {
        let ctx = Context::new(&base)?;
        if rebuild {
            ctx.set_source_rgb(1., 1., 1.);
            ctx.paint()?;
        }
        viewport(document, &ctx, w, h)?;
        layer(document, &ctx, completed[rendered..].iter(), rebuild)?;
    }
    let mut image = ImageSurface::create(Format::ARgb32, w, h)?;
    let ctx = Context::new(&image)?;
    ctx.set_source_surface(&base, 0., 0.)?;
    ctx.paint()?;
    document.base = Some((base, completed.len()));
    viewport(document, &ctx, w, h)?;
    layer(document, &ctx, document.active().into_iter(), false)?;
    ctx.restore()?;
    ctx.set_source_rgb(0.94, 0.97, 0.98);
    ctx.rectangle(0., 0., w.into(), 48.);
    ctx.fill()?;
    let label = create_layout(&ctx);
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
        show_layout(&ctx, &label);
    }
    drop(ctx);
    let data = image.data()?;
    pixels[..data.len()].copy_from_slice(&data);
    Ok(())
}

pub fn content(document: &Document, ctx: &Context) -> crate::Result<()> {
    layer(
        document,
        ctx,
        document.completed().iter().chain(document.active()),
        true,
    )
}

fn layer<'a>(
    document: &Document,
    ctx: &Context,
    strokes: impl Iterator<Item = &'a Stroke>,
    paint_background: bool,
) -> crate::Result<()> {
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
            if !paint_background && let Some(rect) = document.selection() {
                let [left, top, width, height] = rect.map(f64::from);
                ctx.rectangle(left, top, width, height);
                ctx.set_source_rgba(0.07, 0.36, 0.35, 0.25);
                ctx.fill_preserve()?;
                ctx.set_source_rgb(0.07, 0.36, 0.35);
                ctx.set_line_width(2. / document.scale);
                ctx.stroke()?;
            }
            return Ok(());
        }
        Some(ctx.source())
    } else {
        None
    };
    ctx.set_line_cap(LineCap::Round);
    let bounds = ctx.clip_extents()?;
    for stroke in strokes {
        let Some(mut last) = stroke.points.first() else {
            continue;
        };
        if stroke.eraser {
            if let Some(pattern) = &background {
                ctx.set_source(pattern)?;
            } else {
                ctx.set_source_rgb(1., 1., 1.);
            }
        } else {
            ctx.set_source_rgb(0.08, 0.20, 0.29);
        }
        for point in &stroke.points {
            let weight = if stroke.eraser {
                22.
            } else {
                (width(point) + width(last)) * 0.5
            };
            if point.x.max(last.x) + weight >= bounds.0
                && point.x.min(last.x) - weight <= bounds.2
                && point.y.max(last.y) + weight >= bounds.1
                && point.y.min(last.y) - weight <= bounds.3
            {
                ctx.set_line_width(weight);
                ctx.move_to(last.x, last.y);
                ctx.line_to(point.x, point.y);
                ctx.stroke()?;
            }
            last = point;
        }
    }
    Ok(())
}
