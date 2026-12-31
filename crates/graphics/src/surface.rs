use super::{Device, Image};
use std::io;

pub struct Surface {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
}

impl Device {
    pub fn surface(&self, window: impl Into<wgpu::SurfaceTarget<'static>>) -> io::Result<Surface> {
        let ctx = &self.context;
        let surface = ctx
            .instance
            .create_surface(window)
            .map_err(io::Error::other)?;
        let capabilities = surface.get_capabilities(&ctx.adapter);
        let unsupported = || io::Error::other("no compatible unorm presentation surface");
        let mut config = surface
            .get_default_config(&ctx.adapter, 0, 0)
            .ok_or_else(unsupported)?;
        config.format = capabilities
            .formats
            .into_iter()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .ok_or_else(unsupported)?;
        config.present_mode = wgpu::PresentMode::AutoNoVsync;
        let pipeline = ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Desktop presentation"),
                layout: Some(&ctx.layout),
                vertex: wgpu::VertexState {
                    module: &ctx.shader,
                    entry_point: Some("fullscreen"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &ctx.shader,
                    entry_point: Some("present"),
                    targets: &[Some(config.format.into())],
                    compilation_options: Default::default(),
                }),
                multiview: None,
                cache: None,
            });
        self.check()?;
        Ok(Surface {
            surface,
            config,
            pipeline,
        })
    }
}

impl Surface {
    pub fn present(&mut self, device: &Device, image: &Image) -> io::Result<()> {
        device.check()?;
        let ctx = &device.context;
        if (self.config.width, self.config.height) != (image.width(), image.height()) {
            self.config.width = image.width();
            self.config.height = image.height();
            self.surface.configure(&ctx.device, &self.config);
            device.check()?;
        }
        let frame = match self.surface.get_current_texture() {
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                self.surface.configure(&ctx.device, &self.config);
                self.surface.get_current_texture()
            }
            result => result,
        }
        .map_err(io::Error::other)?;
        let view = frame.texture.create_view(&Default::default());
        let mut encoder = ctx.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &ctx.viewport_group, &[]);
            pass.set_bind_group(1, &image.groups[0], &[]);
            pass.draw(0..3, 0..1);
        }
        ctx.queue.submit([encoder.finish()]);
        device.check()?;
        frame.present();
        device.check()
    }
}
