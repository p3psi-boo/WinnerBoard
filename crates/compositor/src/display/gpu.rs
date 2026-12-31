use smithay::{
    backend::{
        allocator::{
            Buffer as _, Fourcc, Modifier,
            dmabuf::{DmabufMappingMode, DmabufSyncFlags},
        },
        renderer::{
            Bind, BufferType, Color32F, ContextId, DebugFlags, ExportMem, Frame, ImportAll,
            ImportMem, Offscreen, Renderer, RendererSuper, Texture as SmithayTexture,
            TextureFilter, TextureMapping, buffer_type,
            sync::{Fence, Interrupted, SyncPoint},
        },
    },
    reexports::wayland_server::{Resource, protocol::wl_buffer::WlBuffer},
    utils::{Buffer, Physical, Rectangle, Size, Transform},
    wayland::{
        compositor::SurfaceData,
        dmabuf::get_dmabuf,
        shm::{shm_format_to_fourcc, with_buffer_contents},
    },
};
use std::{cell::RefCell, fmt, io};
use winnerboard_graphics::{Batch, Blend, Device, Format, Image, Submission, Vertex};

#[derive(Debug)]
struct GpuFence(Submission);

impl Fence for GpuFence {
    fn is_signaled(&self) -> bool {
        self.0.is_complete()
    }

    fn wait(&self) -> Result<(), Interrupted> {
        self.0.wait().map_err(|_| Interrupted)
    }

    fn is_exportable(&self) -> bool {
        false
    }

    fn export(&self) -> Option<std::os::fd::OwnedFd> {
        None
    }
}

type Rect = Rectangle<i32, Physical>;
type Region = Rectangle<i32, Buffer>;

#[derive(Clone, Debug)]
pub(crate) struct Texture {
    pub(crate) image: Image,
    format: Fourcc,
    flipped: bool,
}

impl SmithayTexture for Texture {
    fn width(&self) -> u32 {
        self.image.width()
    }
    fn height(&self) -> u32 {
        self.image.height()
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.format)
    }
}

#[derive(Clone)]
pub(crate) struct GpuRenderer {
    pub(crate) device: Device,
    context: ContextId<Texture>,
    flags: DebugFlags,
    up: TextureFilter,
    down: TextureFilter,
}

impl fmt::Debug for GpuRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuRenderer")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl GpuRenderer {
    pub(crate) fn new(device: Device) -> Self {
        Self {
            device,
            context: ContextId::new(),
            flags: DebugFlags::empty(),
            up: TextureFilter::Linear,
            down: TextureFilter::Linear,
        }
    }
}

impl RendererSuper for GpuRenderer {
    type Error = io::Error;
    type TextureId = Texture;
    type Framebuffer<'a> = Texture;
    type Frame<'a, 'b>
        = GpuFrame<'a>
    where
        'b: 'a;
}

impl Bind<Texture> for GpuRenderer {
    fn bind<'a>(&mut self, target: &'a mut Texture) -> io::Result<Self::Framebuffer<'a>> {
        Ok(target.clone())
    }
}

impl Offscreen<Texture> for GpuRenderer {
    fn create_buffer(&mut self, format: Fourcc, size: Size<i32, Buffer>) -> io::Result<Texture> {
        if size.w <= 0 || size.h <= 0 || !matches!(format, Fourcc::Xrgb8888 | Fourcc::Argb8888) {
            return Err(invalid());
        }
        Ok(Texture {
            image: self.device.target(size.w as u32, size.h as u32)?,
            format,
            flipped: false,
        })
    }
}

impl Renderer for GpuRenderer {
    fn context_id(&self) -> ContextId<Texture> {
        self.context.clone()
    }
    fn downscale_filter(&mut self, filter: TextureFilter) -> io::Result<()> {
        self.down = filter;
        Ok(())
    }
    fn upscale_filter(&mut self, filter: TextureFilter) -> io::Result<()> {
        self.up = filter;
        Ok(())
    }
    fn set_debug_flags(&mut self, flags: DebugFlags) {
        self.flags = flags;
    }
    fn debug_flags(&self) -> DebugFlags {
        self.flags
    }
    fn render<'a, 'b>(
        &'a mut self,
        target: &'a mut Self::Framebuffer<'b>,
        size: Size<i32, Physical>,
        transform: Transform,
    ) -> io::Result<Self::Frame<'a, 'b>>
    where
        'b: 'a,
    {
        if size.w != target.width() as i32 || size.h != target.height() as i32 {
            return Err(invalid());
        }
        Ok(GpuFrame {
            renderer: self,
            target: &target.image,
            transform,
            size: transform.transform_size(size),
            vertices: Vec::new(),
            draws: Vec::new(),
            clear: None,
        })
    }
    fn wait(&mut self, sync: &SyncPoint) -> io::Result<()> {
        sync.wait().map_err(io::Error::other)
    }
}

struct Draw {
    image: Option<Image>,
    linear: bool,
    blend: Blend,
    clips: Vec<Rect>,
}

pub(crate) struct GpuFrame<'a> {
    renderer: &'a mut GpuRenderer,
    target: &'a Image,
    transform: Transform,
    size: Size<i32, Physical>,
    vertices: Vec<Vertex>,
    draws: Vec<Draw>,
    clear: Option<[f32; 4]>,
}

fn coords<K>(rect: Rectangle<i32, K>) -> [u32; 4] {
    [
        rect.loc.x as u32,
        rect.loc.y as u32,
        rect.size.w as u32,
        rect.size.h as u32,
    ]
}

impl GpuFrame<'_> {
    fn quad(
        &mut self,
        dst: Rect,
        damage: &[Rect],
        color: [f32; 4],
        blend: Blend,
        source: Option<(&Texture, Rectangle<f64, Buffer>, Transform)>,
    ) {
        let mut clips = Vec::new();
        for rect in damage {
            let Some(mut rect) = rect.intersection(Rect::from_size(dst.size)) else {
                continue;
            };
            rect.loc += dst.loc;
            let Some(rect) = rect.intersection(Rect::from_size(self.size)) else {
                continue;
            };
            let rect = self.transform.transform_rect_in(rect, &self.size);
            if !rect.is_empty() {
                let remaining = rect.subtract_rects(clips.iter().copied());
                clips.extend(remaining);
            }
        }
        if clips.is_empty() {
            return;
        }
        let linear = source.is_some_and(|(_, src, t)| {
            let size = t.transform_size(src.size);
            matches!(
                if size.w > dst.size.w as f64 || size.h > dst.size.h as f64 {
                    self.renderer.down
                } else {
                    self.renderer.up
                },
                TextureFilter::Linear
            )
        });
        for (x, y) in [(0, 0), (1, 0), (0, 1), (0, 1), (1, 0), (1, 1)] {
            let point = dst.loc + Size::from((x * dst.size.w, y * dst.size.h));
            // Use the same rectangle transform as the scissors, including mirrored rotations.
            let pos = self
                .transform
                .transform_rect_in(Rect::new(point, Size::default()), &self.size)
                .loc;
            let uv = source.map_or([0.; 2], |(texture, src, t)| {
                let p = t
                    .invert()
                    .transform_rect_in(Region::new((x, y).into(), Size::default()), &(1, 1).into())
                    .loc;
                let u = (src.loc.x + src.size.w * p.x as f64) / texture.width() as f64;
                let v = (src.loc.y + src.size.h * p.y as f64) / texture.height() as f64;
                [
                    u as f32,
                    if texture.flipped {
                        1. - v as f32
                    } else {
                        v as f32
                    },
                ]
            });
            self.vertices.push(Vertex {
                position: [pos.x as f32, pos.y as f32],
                uv,
                color,
            });
        }
        self.draws.push(Draw {
            image: source.map(|(texture, _, _)| texture.image.clone()),
            linear,
            blend,
            clips,
        });
    }
}

impl Frame for GpuFrame<'_> {
    type Error = io::Error;
    type TextureId = Texture;
    fn context_id(&self) -> ContextId<Texture> {
        self.renderer.context_id()
    }
    fn transformation(&self) -> Transform {
        self.transform
    }
    fn wait(&mut self, sync: &SyncPoint) -> io::Result<()> {
        self.renderer.wait(sync)
    }
    fn clear(&mut self, color: Color32F, at: &[Rect]) -> io::Result<()> {
        let full = Rect::from_size(self.size);
        if at.contains(&full) {
            self.vertices.clear();
            self.draws.clear();
            self.clear = Some(color.components());
        } else {
            self.quad(full, at, color.components(), Blend::Replace, None);
        }
        Ok(())
    }
    fn draw_solid(&mut self, dst: Rect, damage: &[Rect], color: Color32F) -> io::Result<()> {
        self.quad(dst, damage, color.components(), Blend::Premultiplied, None);
        Ok(())
    }
    fn render_texture_from_to(
        &mut self,
        texture: &Texture,
        src: Rectangle<f64, Buffer>,
        dst: Rect,
        damage: &[Rect],
        _: &[Rect],
        transform: Transform,
        alpha: f32,
    ) -> io::Result<()> {
        if !src.is_empty() {
            self.quad(
                dst,
                damage,
                [alpha; 4],
                Blend::Premultiplied,
                Some((texture, src, transform)),
            );
        }
        Ok(())
    }
    fn finish(self) -> io::Result<SyncPoint> {
        let mut batches = Vec::new();
        for (i, draw) in self.draws.iter().enumerate() {
            let start = i as u32 * 6;
            for &clip in &draw.clips {
                batches.push(Batch {
                    texture: draw.image.as_ref(),
                    linear: draw.linear,
                    blend: draw.blend,
                    clip: coords(clip),
                    range: start..start + 6,
                });
            }
        }
        let submission =
            self.renderer
                .device
                .draw(self.target, &self.vertices, &batches, self.clear)?;
        Ok(GpuFence(submission).into())
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid GPU buffer format, size or region",
    )
}

fn pixel_format(format: Fourcc) -> io::Result<Format> {
    match format {
        Fourcc::Argb8888 => Ok(Format::Argb),
        Fourcc::Xrgb8888 => Ok(Format::Xrgb),
        Fourcc::Abgr8888 => Ok(Format::Abgr),
        Fourcc::Xbgr8888 => Ok(Format::Xbgr),
        _ => Err(invalid()),
    }
}

impl ImportMem for GpuRenderer {
    fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>> {
        Box::new(
            [
                Fourcc::Argb8888,
                Fourcc::Xrgb8888,
                Fourcc::Abgr8888,
                Fourcc::Xbgr8888,
            ]
            .into_iter(),
        )
    }
    fn import_memory(
        &mut self,
        data: &[u8],
        format: Fourcc,
        size: Size<i32, Buffer>,
        flipped: bool,
    ) -> io::Result<Texture> {
        let stride = (size.w as u32).checked_mul(4).ok_or_else(invalid)?;
        if size.w <= 0 || size.h <= 0 || data.len() < stride as usize * size.h as usize {
            return Err(invalid());
        }
        Ok(Texture {
            image: self.device.upload(
                pixel_format(format)?,
                size.w as u32,
                size.h as u32,
                stride,
                data,
            )?,
            format,
            flipped,
        })
    }
    fn update_memory(&mut self, texture: &Texture, data: &[u8], region: Region) -> io::Result<()> {
        let stride = texture.width() * 4;
        if region.size.w <= 0
            || region.size.h <= 0
            || !Region::from_size(texture.size()).contains_rect(region)
            || data.len() < stride as usize * texture.height() as usize
        {
            return Err(invalid());
        }
        let offset = region.loc.y as usize * stride as usize + region.loc.x as usize * 4;
        self.device
            .update(&texture.image, coords(region), stride, &data[offset..])
    }
}

type SurfaceTexture = RefCell<Option<(ContextId<Texture>, Texture)>>;

impl ImportAll for GpuRenderer {
    fn import_buffer(
        &mut self,
        buffer: &WlBuffer,
        surface: Option<&SurfaceData>,
        damage: &[Region],
    ) -> Option<io::Result<Texture>> {
        if !buffer.is_alive() {
            return Some(Err(invalid()));
        }
        let cache = surface.map(|s| s.data_map.get_or_insert(SurfaceTexture::default));
        let import = |ptr: *const u8,
                      len: usize,
                      offset: usize,
                      stride: usize,
                      size: Size<i32, Buffer>,
                      format: Fourcc|
         -> io::Result<Texture> {
            let gpu_format = pixel_format(format)?;
            if !(1..=8192).contains(&size.w) || !(1..=8192).contains(&size.h) {
                return Err(invalid());
            }
            let row = size.w as usize * 4;
            if stride > i32::MAX as usize
                || stride < row
                || offset > len
                || row > len - offset
                || (size.h as usize - 1) > (len - offset - row) / stride
            {
                return Err(invalid());
            }
            let previous = cache
                .and_then(|c| c.take())
                .filter(|(id, t)| *id == self.context && t.size() == size && t.format == format);
            let bounds = Region::from_size(size);
            let snapshot = |region: Region| {
                let [x, y, w, h] = coords(region);
                let bytes = w as usize * 4;
                let mut data = vec![0; bytes * h as usize];
                for (i, dst) in data.chunks_exact_mut(bytes).enumerate() {
                    let start = offset + (y as usize + i) * stride + x as usize * 4;
                    // SAFETY: the checked plane covers each clipped row. Copy while mapped;
                    // a client can mutate shared bytes, so never borrow them as a slice.
                    unsafe {
                        std::ptr::copy_nonoverlapping(ptr.add(start), dst.as_mut_ptr(), bytes);
                    }
                }
                data
            };
            let texture = if let Some((_, texture)) = previous {
                for region in damage
                    .iter()
                    .filter_map(|r| r.intersection(bounds))
                    .filter(|r| r.size.w > 0 && r.size.h > 0)
                {
                    self.device.update(
                        &texture.image,
                        coords(region),
                        region.size.w as u32 * 4,
                        &snapshot(region),
                    )?;
                }
                texture
            } else {
                Texture {
                    image: self.device.upload(
                        gpu_format,
                        size.w as u32,
                        size.h as u32,
                        row as u32,
                        &snapshot(bounds),
                    )?,
                    format,
                    flipped: false,
                }
            };
            if let Some(cache) = cache {
                cache.replace(Some((self.context.clone(), texture.clone())));
            }
            Ok(texture)
        };
        match buffer_type(buffer)? {
            BufferType::Shm => Some(
                with_buffer_contents(buffer, |ptr, len, data| {
                    import(
                        ptr,
                        len,
                        data.offset as usize,
                        data.stride as usize,
                        (data.width, data.height).into(),
                        shm_format_to_fourcc(data.format).ok_or_else(invalid)?,
                    )
                })
                .map_err(io::Error::other)
                .and_then(|result| result),
            ),
            BufferType::Dma => Some((|| {
                let dma = get_dmabuf(buffer).map_err(|_| invalid())?;
                if dma.y_inverted()
                    || dma.num_planes() != 1
                    || dma.format().modifier != Modifier::Linear
                    || dma.offsets().next() != Some(0)
                {
                    return Err(invalid());
                }
                let stride = dma.strides().next().ok_or_else(invalid)?;
                let mapping = dma
                    .map_plane(0, DmabufMappingMode::READ)
                    .map_err(io::Error::other)?;
                dma.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ)
                    .map_err(io::Error::other)?;
                let result = import(
                    mapping.ptr().cast(),
                    mapping.length(),
                    0,
                    stride as usize,
                    dma.size(),
                    dma.format().code,
                );
                dma.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::READ)
                    .map_err(io::Error::other)?;
                result
            })()),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Mapping {
    size: Size<i32, Buffer>,
    pixels: Vec<u8>,
}
impl SmithayTexture for Mapping {
    fn width(&self) -> u32 {
        self.size.w as u32
    }
    fn height(&self) -> u32 {
        self.size.h as u32
    }
    fn format(&self) -> Option<Fourcc> {
        Some(Fourcc::Xrgb8888)
    }
}
impl TextureMapping for Mapping {
    fn flipped(&self) -> bool {
        false
    }
}
impl ExportMem for GpuRenderer {
    type TextureMapping = Mapping;
    fn copy_framebuffer(
        &mut self,
        target: &Self::Framebuffer<'_>,
        region: Region,
        format: Fourcc,
    ) -> io::Result<Mapping> {
        self.copy_texture(target, region, format)
    }
    fn copy_texture(
        &mut self,
        texture: &Texture,
        region: Region,
        format: Fourcc,
    ) -> io::Result<Mapping> {
        if format != Fourcc::Xrgb8888
            || region.size.w <= 0
            || region.size.h <= 0
            || !Region::from_size(texture.size()).contains_rect(region)
        {
            return Err(invalid());
        }
        Ok(Mapping {
            size: region.size,
            pixels: self.device.read_region(&texture.image, coords(region))?,
        })
    }
    fn can_read_texture(&mut self, _: &Texture) -> io::Result<bool> {
        Ok(true)
    }
    fn map_texture<'a>(&mut self, mapping: &'a Mapping) -> io::Result<&'a [u8]> {
        Ok(&mapping.pixels)
    }
}
