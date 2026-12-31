mod adapter;
mod dmabuf;
mod surface;
pub use dmabuf::CaptureBuffer;
pub use surface::Surface;

pub use adapter::{device_path, software};
use std::{
    io,
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use wgpu::util::DeviceExt;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Renderer {
    #[default]
    Auto,
    Vulkan,
    Gles,
    Software,
}

#[derive(Debug, Default, Clone)]
pub struct Options {
    pub renderer: Renderer,
    pub gpu: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Argb,
    Xrgb,
    Abgr,
    Xbgr,
    Alpha,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blend {
    Replace,
    Premultiplied,
    Straight,
    Ink,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    pub position: [f32; 2],
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

pub struct Batch<'a> {
    pub texture: Option<&'a Image>,
    pub linear: bool,
    pub clip: [u32; 4],
    pub range: Range<u32>,
    pub blend: Blend,
}

#[derive(Clone, Debug)]
pub struct Image {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    groups: [wgpu::BindGroup; 2],
}

const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

struct Textures {
    layout: wgpu::BindGroupLayout,
    samplers: [wgpu::Sampler; 2],
    channels: [wgpu::Buffer; 5],
}

impl Textures {
    fn image(
        &self,
        device: &wgpu::Device,
        format: Format,
        width: u32,
        height: u32,
        target: bool,
    ) -> io::Result<Image> {
        let max = device.limits().max_texture_dimension_2d;
        if !(1..=max).contains(&width) || !(1..=max).contains(&height) {
            return Err(io::Error::other("unsupported texture dimensions"));
        }
        let mut usage = wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC;
        if target {
            usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: if format == Format::Alpha {
                wgpu::TextureFormat::R8Unorm
            } else {
                TARGET
            },
            usage,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let groups = self.samplers.each_ref().map(|sampler| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: self.channels[format as usize].as_entire_binding(),
                    },
                ],
            })
        });
        Ok(Image {
            texture,
            view,
            groups,
        })
    }
}

impl Image {
    pub fn width(&self) -> u32 {
        self.texture.width()
    }

    pub fn height(&self) -> u32 {
        self.texture.height()
    }

    fn region(
        &self,
        [x, y, width, height]: [u32; 4],
    ) -> io::Result<(wgpu::TexelCopyTextureInfo<'_>, wgpu::Extent3d)> {
        if width == 0
            || height == 0
            || x.saturating_add(width) > self.width()
            || y.saturating_add(height) > self.height()
        {
            return Err(io::Error::other("invalid texture region"));
        }
        Ok((
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        ))
    }
}

struct Context {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    device: wgpu::Device,
    queue: wgpu::Queue,
    textures: Textures,
    white: Image,
    viewport: wgpu::Buffer,
    viewport_group: wgpu::BindGroup,
    pipelines: [wgpu::RenderPipeline; 4],
    failed: Arc<AtomicBool>,
    renderer: Renderer,
    name: String,
    hardware: bool,
}

impl Context {
    fn submit(
        self: &Arc<Self>,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
    ) -> Submission {
        Submission {
            index: self.queue.submit(commands),
            context: self.clone(),
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.failed.load(Ordering::Relaxed) {
            return Err(io::Error::other("graphics device unavailable"));
        }
        Ok(())
    }
}

pub struct Submission {
    index: wgpu::SubmissionIndex,
    context: Arc<Context>,
}

impl std::fmt::Debug for Submission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.index.fmt(f)
    }
}

impl Submission {
    fn poll(&self, timeout: Duration) -> Result<wgpu::PollStatus, wgpu::PollError> {
        self.context.device.poll(wgpu::PollType::Wait {
            submission_index: Some(self.index.clone()),
            timeout: Some(timeout),
        })
    }

    pub fn is_complete(&self) -> bool {
        self.poll(Duration::ZERO).is_ok()
    }

    pub fn wait(&self) -> io::Result<()> {
        self.poll(Duration::from_secs(2)).map_err(|error| {
            // A timed-out submission can still write into mapped or exported buffers.
            self.context.failed.store(true, Ordering::Relaxed);
            io::Error::other(error)
        })?;
        self.context.check()
    }
}

#[derive(Clone)]
pub struct Device {
    context: Arc<Context>,
    vertices: Option<wgpu::Buffer>,
    staging: Option<wgpu::Buffer>,
}

impl Device {
    fn new(
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        renderer: Renderer,
        name: String,
        hardware: bool,
    ) -> io::Result<Self> {
        let desc = wgpu::DeviceDescriptor {
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        };
        let (device, queue) = match dmabuf::open(adapter, &desc) {
            Some(pair) => pair,
            None => futures_lite::future::block_on(adapter.request_device(&desc))
                .map_err(io::Error::other)?,
        };
        let failed = Arc::new(AtomicBool::new(false));
        let error = failed.clone();
        device.on_uncaptured_error(Arc::new(move |reason: wgpu::Error| {
            if !error.swap(true, Ordering::Relaxed) {
                eprintln!("Graphics: {reason}");
            }
        }));
        let lost = failed.clone();
        device.set_device_lost_callback(move |reason, message| {
            if reason != wgpu::DeviceLostReason::Destroyed && !lost.swap(true, Ordering::Relaxed) {
                eprintln!("Graphics device lost: {message}");
            }
        });
        let uniform = wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        let viewport_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: uniform,
                count: None,
            }],
        });
        let viewport = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let viewport_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &viewport_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: viewport.as_entire_binding(),
            }],
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            ty,
            visibility: wgpu::ShaderStages::FRAGMENT,
            count: None,
        };
        let textures = Textures {
            layout: device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &[
                    entry(
                        0,
                        wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                    ),
                    entry(
                        1,
                        wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    ),
                    entry(2, uniform),
                ],
            }),
            samplers: [wgpu::FilterMode::Nearest, wgpu::FilterMode::Linear].map(|mode| {
                device.create_sampler(&wgpu::SamplerDescriptor {
                    mag_filter: mode,
                    min_filter: mode,
                    ..Default::default()
                })
            }),
            channels: [
                Format::Argb,
                Format::Xrgb,
                Format::Abgr,
                Format::Xbgr,
                Format::Alpha,
            ]
            .map(|format| {
                let flags = [
                    u32::from(matches!(format, Format::Argb | Format::Xrgb)),
                    u32::from(matches!(format, Format::Xrgb | Format::Xbgr)),
                    u32::from(format == Format::Alpha),
                    0,
                ];
                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: None,
                    contents: bytemuck::bytes_of(&flags),
                    usage: wgpu::BufferUsages::UNIFORM,
                })
            }),
        };
        let white = textures.image(&device, Format::Abgr, 1, 1, false)?;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("WinnerBoard"),
            source: wgpu::ShaderSource::Wgsl(include_str!("raster.wgsl").into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&viewport_layout, &textures.layout],
            push_constant_ranges: &[],
        });
        let pipelines = [Blend::Replace, Blend::Premultiplied, Blend::Straight, Blend::Ink].map(|mode| {
            let blend = match mode {
                Blend::Replace => None,
                Blend::Premultiplied => Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                Blend::Straight | Blend::Ink => Some(wgpu::BlendState::ALPHA_BLENDING),
            };
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None, layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader, entry_point: Some("vertex"),
                    buffers: &[wgpu::VertexBufferLayout {
                        array_stride: size_of::<Vertex>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4],
                    }],
                    compilation_options: Default::default(),
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader, entry_point: Some(if mode == Blend::Ink { "ink" } else { "sample_color" }),
                    targets: &[Some(wgpu::ColorTargetState { format: TARGET, blend, write_mask: wgpu::ColorWrites::ALL })],
                    compilation_options: Default::default(),
                }),
                multiview: None, cache: None,
            })
        });
        let mut gpu = Self {
            context: Arc::new(Context {
                instance: instance.clone(),
                adapter: adapter.clone(),
                layout,
                shader,
                device,
                queue,
                textures,
                white,
                viewport,
                viewport_group,
                pipelines,
                failed,
                renderer,
                name,
                hardware,
            }),
            vertices: None,
            staging: None,
        };
        gpu.update(&gpu.context.white, [0, 0, 1, 1], 4, &[255; 4])?;
        let probe = gpu.target(2, 2)?;
        let triangle = [[0., 0.], [4., 0.], [0., 4.]].map(|position| Vertex {
            position,
            uv: [0.; 2],
            color: [1., 0., 0., 1.],
        });
        gpu.draw(
            &probe,
            &triangle,
            &[Batch {
                texture: None,
                linear: false,
                clip: [0, 0, 2, 2],
                range: 0..3,
                blend: Blend::Premultiplied,
            }],
            Some([0.; 4]),
        )?;
        if gpu.read_region(&probe, [0, 0, 1, 1])? != [0, 0, 255, 255] {
            return Err(io::Error::other("graphics probe pixel mismatch"));
        }
        Ok(gpu)
    }

    pub fn renderer(&self) -> Renderer {
        self.context.renderer
    }
    pub fn name(&self) -> &str {
        &self.context.name
    }
    pub fn drm_device(&self) -> Option<u64> {
        self.hardware()
            .then(|| adapter::render_device(&self.context.adapter))
            .flatten()
    }

    pub fn hardware(&self) -> bool {
        self.context.hardware
    }

    pub fn check(&self) -> io::Result<()> {
        self.context.check()
    }

    pub fn target(&self, width: u32, height: u32) -> io::Result<Image> {
        self.check()?;
        let image =
            self.context
                .textures
                .image(&self.context.device, Format::Argb, width, height, true)?;
        self.check()?;
        Ok(image)
    }

    pub fn upload(
        &self,
        format: Format,
        width: u32,
        height: u32,
        stride: u32,
        data: &[u8],
    ) -> io::Result<Image> {
        self.check()?;
        let image =
            self.context
                .textures
                .image(&self.context.device, format, width, height, false)?;
        self.update(&image, [0, 0, width, height], stride, data)?;
        Ok(image)
    }

    pub fn update(
        &self,
        target: &Image,
        rect: [u32; 4],
        stride: u32,
        data: &[u8],
    ) -> io::Result<()> {
        self.check()?;
        let (dst, extent) = target.region(rect)?;
        let row = extent.width
            * if target.texture.format() == wgpu::TextureFormat::R8Unorm {
                1
            } else {
                4
            };
        if stride < row
            || (data.len() as u64)
                < u64::from(stride) * u64::from(extent.height - 1) + u64::from(row)
        {
            return Err(io::Error::other("short texture input"));
        }
        self.context.queue.write_texture(
            dst,
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
            extent,
        );
        self.check()
    }

    pub fn draw(
        &mut self,
        target: &Image,
        vertices: &[Vertex],
        batches: &[Batch<'_>],
        clear: Option<[f32; 4]>,
    ) -> io::Result<Submission> {
        self.check()?;
        let ctx = &self.context;
        let mut encoder = ctx.device.create_command_encoder(&Default::default());
        let load = match clear {
            None => wgpu::LoadOp::Load,
            Some([r, g, b, a]) => wgpu::LoadOp::Clear(wgpu::Color {
                r: b.into(),
                g: g.into(),
                b: r.into(),
                a: a.into(),
            }),
        };
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if !batches.is_empty() {
                let bytes = bytemuck::cast_slice(vertices);
                let buffer = buffer(
                    &ctx.device,
                    &mut self.vertices,
                    bytes.len() as u64,
                    wgpu::BufferUsages::VERTEX,
                )?;
                ctx.queue.write_buffer(buffer, 0, bytes);
                let viewport = [
                    2. / target.width() as f32,
                    -2. / target.height() as f32,
                    0.,
                    0.,
                ];
                ctx.queue
                    .write_buffer(&ctx.viewport, 0, bytemuck::bytes_of(&viewport));
                pass.set_bind_group(0, &ctx.viewport_group, &[]);
                pass.set_vertex_buffer(0, buffer.slice(..));
                let mut last = None;
                for batch in batches {
                    if last != Some(batch.blend) {
                        pass.set_pipeline(&ctx.pipelines[batch.blend as usize]);
                        last = Some(batch.blend);
                    }
                    let [x, y, w, h] = batch.clip;
                    let image = batch.texture.unwrap_or(&ctx.white);
                    pass.set_bind_group(1, &image.groups[usize::from(batch.linear)], &[]);
                    pass.set_scissor_rect(x, y, w, h);
                    pass.draw(batch.range.clone(), 0..1);
                }
            }
        }
        let submission = ctx.submit([encoder.finish()]);
        self.check()?;
        Ok(submission)
    }

    pub fn read(
        &mut self,
        target: &Image,
        pixels: &mut [u8],
        stride: u32,
        regions: &[[u32; 4]],
    ) -> io::Result<()> {
        if stride < target.width() * 4
            || u64::from(stride) * u64::from(target.height()) > pixels.len() as u64
        {
            return Err(io::Error::other("short framebuffer output"));
        }
        self.copy(target, pixels, stride, regions, [0, 0])
    }

    pub fn read_region(&mut self, target: &Image, rect: [u32; 4]) -> io::Result<Vec<u8>> {
        let [x, y, w, h] = rect;
        target.region(rect)?;
        let mut pixels = vec![0; w as usize * h as usize * 4];
        self.copy(target, &mut pixels, w * 4, &[rect], [x, y])?;
        Ok(pixels)
    }

    fn copy(
        &mut self,
        target: &Image,
        pixels: &mut [u8],
        stride: u32,
        regions: &[[u32; 4]],
        origin: [u32; 2],
    ) -> io::Result<()> {
        self.check()?;
        if regions.is_empty() {
            return Ok(());
        }
        let pitch = |w: u32| (w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let mut total = 0u64;
        for &region in regions {
            let (_, extent) = target.region(region)?;
            total += u64::from(pitch(extent.width)) * u64::from(extent.height);
        }
        let ctx = &self.context;
        let staging = buffer(
            &ctx.device,
            &mut self.staging,
            total,
            wgpu::BufferUsages::MAP_READ,
        )?;
        let mut encoder = ctx.device.create_command_encoder(&Default::default());
        let mut offset = 0;
        for &region in regions {
            let (src, extent) = target.region(region)?;
            let row = pitch(extent.width);
            encoder.copy_texture_to_buffer(
                src,
                wgpu::TexelCopyBufferInfo {
                    buffer: staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(row),
                        rows_per_image: None,
                    },
                },
                extent,
            );
            offset += u64::from(row) * u64::from(extent.height);
        }
        let submission = ctx.submit([encoder.finish()]);
        let slice = staging.slice(..total);
        let (tx, rx) = mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        submission.wait()?;
        rx.try_recv()
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        {
            let data = slice.get_mapped_range();
            let mut offset = 0;
            for &[x, y, width, height] in regions {
                let row = width as usize * 4;
                let mut out =
                    (y - origin[1]) as usize * stride as usize + (x - origin[0]) as usize * 4;
                for _ in 0..height {
                    pixels[out..out + row].copy_from_slice(&data[offset..offset + row]);
                    out += stride as usize;
                    offset += pitch(width) as usize;
                }
            }
        }
        staging.unmap();
        self.check()
    }
}

fn buffer<'a>(
    device: &wgpu::Device,
    storage: &'a mut Option<wgpu::Buffer>,
    size: u64,
    usage: wgpu::BufferUsages,
) -> io::Result<&'a wgpu::Buffer> {
    if size == 0 || size > device.limits().max_buffer_size {
        return Err(io::Error::other("unsupported graphics buffer size"));
    }
    if storage.as_ref().is_none_or(|b| b.size() < size) {
        *storage = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage: usage | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
    }
    Ok(storage.as_ref().unwrap())
}
