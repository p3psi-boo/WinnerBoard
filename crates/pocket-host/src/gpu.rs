use std::{
    collections::BTreeMap,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
};

use bytemuck::TransparentWrapper;
use pocket_drivers::{DamageRect, RenderError, RenderResources};
use pocket_render::{
    Backend, Batch, Fill, GlyphCell, Vertex, build,
    damage::{DamagePlan, DamageTarget},
    glyph_pages::GlyphPageLayout,
};
use pocketjs_core::spec::tex_format;
use winnerboard_graphics::{self as graphics, Blend, Device, Format, Image};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Texture {
    Image(i32),
    Glyph(u8, u32),
}

#[repr(transparent)]
#[derive(Clone, Copy, TransparentWrapper)]
struct Point(graphics::Vertex);

impl Vertex for Point {
    fn from_components(position: [f32; 2], uv: [f32; 2], color: u32) -> Self {
        Self(graphics::Vertex {
            position,
            uv,
            color: color.to_le_bytes().map(|c| f32::from(c) / 255.0),
        })
    }
}

pub struct Gpu {
    device: Device,
    target: Option<Image>,
    textures: BTreeMap<Texture, (u64, Image)>,
    vertices: Vec<Point>,
    batches: Vec<Batch<Option<Texture>, DamageRect>>,
}

const MAX_TEXTURES: usize = 256;

struct Frame<'a> {
    ui: &'a dyn RenderResources,
    device: &'a Device,
    textures: &'a mut BTreeMap<Texture, (u64, Image)>,
}

impl Backend for Frame<'_> {
    type Vertex = Point;
    type Texture = Option<Texture>;
    type Clip = DamageRect;
    type GlyphData = ();

    fn start(&self) -> Fill<Self::Texture> {
        Fill::point(None, [0.0; 2])
    }

    fn clip(&self, clip: DamageRect) -> DamageRect {
        clip
    }

    fn fill(&mut self, _: Self::Texture) -> Fill<Self::Texture> {
        self.start()
    }

    fn image(&mut self, handle: i32) -> Result<Option<Self::Texture>, RenderError> {
        let key = Texture::Image(handle);
        let revision = self
            .ui
            .texture_revision(handle)
            .ok_or(RenderError::InvalidFrame)?;
        if self
            .textures
            .get(&key)
            .is_none_or(|entry| entry.0 != revision)
        {
            if self.textures.len() >= MAX_TEXTURES && !self.textures.contains_key(&key) {
                return Err(RenderError::Unsupported);
            }
            let view = self.ui.texture(handle).ok_or(RenderError::InvalidFrame)?;
            let mut rgba;
            let pixels = if view.format == tex_format::RGBA8 {
                view.pixels
            } else {
                rgba = Vec::with_capacity((view.w * view.h * 4) as usize);
                for index in 0..(view.w * view.h) as usize {
                    let (r, g, b, a) =
                        pocket_raster::texel(&view, index).ok_or(RenderError::Unsupported)?;
                    rgba.extend_from_slice(&[r as u8, g as u8, b as u8, a as u8]);
                }
                &rgba
            };
            let image = self
                .device
                .upload(Format::Abgr, view.w, view.h, view.w * 4, pixels)
                .map_err(|_| RenderError::Failed)?;
            self.textures.insert(key, (revision, image));
        }
        Ok(Some(Some(key)))
    }

    fn glyph(
        &mut self,
        slot: u8,
        gid: u16,
    ) -> Result<Option<GlyphCell<Self::Texture, ()>>, RenderError> {
        let font = self.ui.font_atlas(slot).ok_or(RenderError::InvalidFrame)?;
        let layout = GlyphPageLayout::new(font, gid).ok_or(RenderError::Unsupported)?;
        let key = Texture::Glyph(slot, layout.page());
        let revision = self
            .ui
            .font_revision(slot)
            .ok_or(RenderError::InvalidFrame)?;
        if self
            .textures
            .get(&key)
            .is_none_or(|entry| entry.0 != revision)
        {
            if self.textures.len() >= MAX_TEXTURES && !self.textures.contains_key(&key) {
                return Err(RenderError::Unsupported);
            }
            let mut bytes = vec![0; layout.coverage_bytes()];
            if !layout.expand_a8(font, &mut bytes) {
                return Err(RenderError::InvalidFrame);
            }
            let image = self
                .device
                .upload(
                    Format::Alpha,
                    layout.width(),
                    layout.height(),
                    layout.width(),
                    &bytes,
                )
                .map_err(|_| RenderError::Failed)?;
            self.textures.insert(key, (revision, image));
        }
        Ok(Some(GlyphCell {
            texture: Some(key),
            uv: layout.sampler(0).uv(gid),
            width: font.cell_w as f32,
            height: font.cell_h as f32,
            data: (),
        }))
    }
}

impl Gpu {
    pub fn new() -> Option<Self> {
        Some(Self {
            device: catch_unwind(|| Device::client("Shell")).ok()??,
            target: None,
            textures: BTreeMap::new(),
            vertices: Vec::new(),
            batches: Vec::new(),
        })
    }

    pub fn clear_resources(&mut self) {
        self.textures.clear();
    }

    pub fn draw(
        &mut self,
        ui: &dyn RenderResources,
        words: &[u32],
        size: DamageTarget,
        repaint: &DamagePlan,
        pixels: &mut [u8],
    ) -> io::Result<()> {
        if repaint.is_empty() {
            return Ok(());
        }
        catch_unwind(AssertUnwindSafe(|| {
            let scale = size.scale;
            let screen = DamageRect::new(
                0,
                0,
                (size.width / scale) as i32,
                (size.height / scale) as i32,
            );
            let physical =
                |r: DamageRect| [r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0].map(|v| v as u32 * scale);
            if self
                .target
                .as_ref()
                .is_none_or(|t| t.width() != size.width || t.height() != size.height)
            {
                self.target = Some(self.device.target(size.width, size.height)?);
            }
            let target = self
                .target
                .as_ref()
                .ok_or_else(|| io::Error::other("missing target"))?;
            if self.textures.len() > MAX_TEXTURES / 2 {
                self.textures.clear();
            }
            build(
                &mut Frame {
                    ui,
                    device: &self.device,
                    textures: &mut self.textures,
                },
                words,
                screen,
                &mut self.vertices,
                &mut self.batches,
            )
            .map_err(|e| io::Error::other(format!("DrawList: {e:?}")))?;
            if scale != 1 {
                for Point(vertex) in &mut self.vertices {
                    vertex.position = vertex.position.map(|x| x * scale as f32);
                }
            }
            let mut batches = Vec::new();
            let mut regions = Vec::new();
            for &region in repaint.regions() {
                regions.push(physical(region));
                for batch in &self.batches {
                    let clip = batch.clip.intersect(region);
                    if clip.is_empty() {
                        continue;
                    }
                    let texture = match batch.texture {
                        None => None,
                        Some(key) => Some(&self.textures[&key].1),
                    };
                    batches.push(graphics::Batch {
                        texture,
                        linear: match batch.texture {
                            Some(Texture::Image(handle)) => {
                                ui.texture(handle).is_some_and(|view| view.linear)
                            }
                            _ => true,
                        },
                        clip: physical(clip),
                        range: batch.first as u32..(batch.first + batch.count) as u32,
                        blend: Blend::Straight,
                    });
                }
            }
            self.device.draw(
                target,
                Point::peel_slice(&self.vertices),
                &batches,
                Some([0.0, 0.0, 0.0, 1.0]),
            )?;
            self.device.read(target, pixels, size.width * 4, &regions)
        }))
        .map_err(|_| io::Error::other("graphics backend panicked"))?
    }
}
