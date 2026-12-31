use crate::pad::Pad;
use pangocairo::{
    cairo::{Context, Format, ImageSurface, LineJoin},
    functions::{create_layout, show_layout},
    pango::{FontDescription, SCALE, Weight},
};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Text(char),
    Space,
    Backspace,
    Enter,
    Shift,
    Symbols,
    Hide,
    Write,
    Ink,
    Clear,
    Back,
    Recognize,
    Candidate(usize),
}

#[derive(Default)]
pub struct Keys {
    handwriting: bool,
    pub pad: Option<Pad>,
    shift: bool,
    symbols: bool,
}

impl Keys {
    pub fn new(handwriting: bool) -> Self {
        Self {
            handwriting,
            ..Self::default()
        }
    }
    pub fn press(&mut self, key: Key) {
        match key {
            Key::Shift => self.shift = !self.shift,
            Key::Symbols => {
                self.symbols = !self.symbols;
                self.shift = false;
            }
            Key::Text(_) => self.shift = false,
            Key::Space | Key::Enter | Key::Hide => {
                self.shift = false;
                self.symbols = false;
            }
            _ => {}
        }
    }

    fn cells(&self, w: i32, h: i32) -> impl Iterator<Item = (Key, f64, f64, f64, f64)> {
        let rows = match (self.symbols, self.shift) {
            (false, false) => ["qwertyuiop", "asdfghjkl", "zxcvbnm"],
            (false, true) => ["QWERTYUIOP", "ASDFGHJKL", "ZXCVBNM"],
            (true, false) => ["1234567890", "-/:;()$&@", "!?'\"_+="],
            (true, true) => ["1234567890", "[]{}#%^*~", "\\|<>`!?"],
        };
        let unit = f64::from(w) / 10.;
        let height = f64::from(h) / 4.;
        let mut cells = Vec::with_capacity(34);
        if let Some(pad) = &self.pad {
            cells.push((Key::Ink, 0., 0., f64::from(w), 3. * height));
            let count = pad.candidates.len() + 4;
            let width = f64::from(w) / count as f64;
            for (i, key) in [Key::Back, Key::Clear, Key::Recognize]
                .into_iter()
                .chain((0..pad.candidates.len()).map(Key::Candidate))
                .chain([Key::Hide])
                .enumerate()
            {
                cells.push((key, i as f64 * width, 3. * height, width, height));
            }
            return cells.into_iter();
        }
        let mut add = |row: f64, start: f64, width: f64, key| {
            cells.push((key, start * unit, row * height, width * unit, height));
        };
        for (row, chars) in rows.iter().enumerate() {
            let offset = (10. - chars.len() as f64) / 2.;
            for (i, ch) in chars.chars().enumerate() {
                add(row as f64, offset + i as f64, 1., Key::Text(ch));
            }
        }
        add(2., 0., 1.5, Key::Shift);
        add(2., 8.5, 1.5, Key::Backspace);
        add(3., 0., 1.5, Key::Symbols);
        add(3., 1.5, 1., Key::Text(','));
        if self.handwriting {
            add(3., 2.5, 1.5, Key::Write);
            add(3., 4., 2.5, Key::Space);
        } else {
            add(3., 2.5, 4., Key::Space);
        }
        add(3., 6.5, 1., Key::Text('.'));
        add(3., 7.5, 1.25, Key::Hide);
        add(3., 8.75, 1.25, Key::Enter);
        cells.into_iter()
    }

    pub fn hit(&self, x: f64, y: f64, w: i32, h: i32) -> Option<Key> {
        self.cells(w, h)
            .find_map(|(key, left, top, width, height)| {
                ((left..left + width).contains(&x) && (top..top + height).contains(&y))
                    .then_some(key)
            })
    }

    pub fn draw(
        &self,
        pixels: &mut [u8],
        w: i32,
        h: i32,
        pressed: Option<Key>,
    ) -> crate::Result<()> {
        let mut image = ImageSurface::create(Format::ARgb32, w, h)?;
        let ctx = Context::new(&image)?;
        ctx.set_source_rgb(0.94, 0.97, 0.98);
        ctx.paint()?;
        ctx.set_line_join(LineJoin::Round);
        let label = create_layout(&ctx);
        let mut font = FontDescription::from_string("Sans");
        font.set_weight(Weight::Semibold);
        for (key, x, y, width, height) in self.cells(w, h) {
            if key == Key::Ink {
                ctx.set_source_rgb(1., 1., 1.);
                ctx.rectangle(x, y, width, height);
                ctx.fill()?;
                self.pad.as_ref().unwrap().draw(&ctx)?;
                continue;
            }
            let edge = width.min(height);
            let gap = (edge * 0.06).min(4.);
            let radius = (edge * 0.18).min(9.);
            let inset = gap + radius;
            let active = pressed == Some(key) || (key == Key::Shift && self.shift);
            if active {
                ctx.set_source_rgb(0.07, 0.36, 0.35);
            } else if matches!(key, Key::Text(_) | Key::Space | Key::Candidate(_)) {
                ctx.set_source_rgb(1., 1., 1.);
            } else {
                ctx.set_source_rgb(0.83, 0.91, 0.93);
            }
            ctx.rectangle(
                x + inset,
                y + inset,
                width - 2. * inset,
                height - 2. * inset,
            );
            ctx.set_line_width(2. * radius);
            ctx.fill_preserve()?;
            ctx.stroke()?;

            let mut buf = [0; 4];
            label.set_text(match key {
                Key::Text(ch) => ch.encode_utf8(&mut buf),
                Key::Space => "Space",
                Key::Backspace => "⌫",
                Key::Enter => "↵",
                Key::Shift if self.symbols => {
                    if self.shift {
                        "123"
                    } else {
                        "#+="
                    }
                }
                Key::Shift => "⇧",
                Key::Symbols if self.symbols => "ABC",
                Key::Symbols => "123",
                Key::Hide => "Hide",
                Key::Write => "Write",
                Key::Back => "Back",
                Key::Clear => "Clear",
                Key::Recognize => {
                    let pad = self.pad.as_ref().unwrap();
                    if pad.job.is_some() {
                        "…"
                    } else if pad.failed {
                        "Retry"
                    } else {
                        "Recognize"
                    }
                }
                Key::Candidate(i) => &self.pad.as_ref().unwrap().candidates[i],
                Key::Ink => unreachable!(),
            });
            let size = (height * 0.58).min(23.).min(width * 0.7);
            font.set_absolute_size(size * f64::from(SCALE));
            label.set_font_description(Some(&font));
            let (tw, th) = label.pixel_size();
            let scale = ((width - 4. * gap) / f64::from(tw))
                .min((height - 2. * gap) / f64::from(th))
                .min(1.);
            ctx.save()?;
            ctx.translate(x + width / 2., y + height / 2.);
            ctx.scale(scale, scale);
            if active {
                ctx.set_source_rgb(1., 1., 1.);
            } else {
                ctx.set_source_rgb(0.08, 0.20, 0.29);
            }
            ctx.move_to(-f64::from(tw) / 2., -f64::from(th) / 2.);
            show_layout(&ctx, &label);
            ctx.restore()?;
        }
        drop(ctx);
        let data = image.data()?;
        pixels[..data.len()].copy_from_slice(&data);
        Ok(())
    }
}
