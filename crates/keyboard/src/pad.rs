use crate::{Result, recognition::Job};
use pangocairo::cairo::{Context, Format, ImageSurface, LineCap};
use std::path::Path;

pub struct Pad {
    ink: ImageSurface,
    scale: f64,
    last: Option<(f64, f64)>,
    pub job: Option<Job>,
    pub candidates: Vec<String>,
    pub failed: bool,
}

impl Pad {
    pub fn new((w, h): (i32, i32)) -> Result<Self> {
        let height = f64::from(h) * 0.75;
        let scale = (1024. / f64::from(w).max(height)).min(1.);
        Ok(Self {
            ink: ImageSurface::create(
                Format::A8,
                (f64::from(w) * scale).ceil().min(1024.) as i32,
                (height * scale).ceil().min(1024.) as i32,
            )?,
            scale,
            last: None,
            job: None,
            candidates: Vec::new(),
            failed: false,
        })
    }

    pub fn stroke(&mut self, point: (f64, f64), start: bool) -> Result<()> {
        self.job = None;
        self.candidates.clear();
        self.failed = false;
        let ctx = Context::new(&self.ink)?;
        ctx.scale(self.scale, self.scale);
        ctx.set_line_cap(LineCap::Round);
        ctx.set_line_width(3.0_f64.max(1. / self.scale));
        let (x, y) = if start {
            point
        } else {
            self.last.unwrap_or(point)
        };
        ctx.move_to(x, y);
        ctx.line_to(point.0, point.1);
        ctx.stroke()?;
        self.last = Some(point);
        Ok(())
    }

    pub fn draw(&self, ctx: &Context) -> Result<()> {
        ctx.save()?;
        ctx.scale(1. / self.scale, 1. / self.scale);
        ctx.set_source_rgb(0.08, 0.20, 0.29);
        ctx.mask_surface(&self.ink, 0., 0.)?;
        ctx.restore()?;
        Ok(())
    }

    pub fn recognize(&mut self, program: &Path) -> Result<()> {
        if self.last.is_none() || self.job.is_some() {
            return Ok(());
        }
        self.candidates.clear();
        let width = self.ink.width() as usize;
        let stride = self.ink.stride() as usize;
        let data = self.ink.data()?;
        let (mut left, mut top, mut right, mut bottom) = (width, data.len() / stride, 0, 0);
        for (y, row) in data.chunks_exact(stride).enumerate() {
            let row = &row[..width];
            if let Some(x) = row.iter().position(|&v| v != 0) {
                left = left.min(x);
                top = top.min(y);
                right = right.max(row.iter().rposition(|&v| v != 0).unwrap() + 1);
                bottom = y + 1;
            }
        }
        if bottom == 0 {
            return Ok(());
        }
        let (w, h) = (right - left, bottom - top);
        let border = 10.min((1024 - w.max(h)) / 2);
        let (pitch, height) = (w + border * 2, h + border * 2);
        let mut pixels = vec![255; pitch * height];
        for y in 0..h {
            let src = (top + y) * stride + left;
            let dst = (border + y) * pitch + border;
            for (a, b) in pixels[dst..dst + w].iter_mut().zip(&data[src..src + w]) {
                *a = !*b;
            }
        }
        self.job = Some(Job::start(program, pitch as u32, height as u32, pixels)?);
        Ok(())
    }
}
