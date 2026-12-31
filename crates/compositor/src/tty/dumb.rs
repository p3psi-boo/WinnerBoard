use smithay::{
    backend::{
        allocator::{
            Buffer, Fourcc, Modifier, Slot, Swapchain,
            dmabuf::AsDmabuf,
            dumb::{DumbAllocator, DumbBuffer},
        },
        drm::{
            DrmSurface, PlaneConfig, PlaneState,
            dumb::{DumbFramebuffer, framebuffer_from_dumb_buffer},
        },
    },
    reexports::drm::{buffer::Buffer as _, control::Device},
    utils::{Physical, Rectangle, Size, Transform},
};

use super::SubmittedFrame;
use crate::{Result, display::Canvas};
use winnerboard_graphics::{CaptureBuffer, Device as GraphicsDevice};

pub(super) struct Dumb {
    swapchain: Swapchain<DumbAllocator>,
    size: Size<i32, Physical>,
    try_dma: bool,
    scanning: Option<Slot<DumbBuffer>>,
    pending: Option<(Slot<DumbBuffer>, SubmittedFrame)>,
}

impl Dumb {
    pub(super) fn new(surface: &DrmSurface, size: Size<i32, Physical>) -> Result<Self> {
        if size.w <= 0 || size.h <= 0 {
            return Err("invalid DRM output size".into());
        }
        let mut output = Self {
            swapchain: Swapchain::new(
                DumbAllocator::new(surface.device_fd().clone()),
                size.w as u32,
                size.h as u32,
                Fourcc::Xrgb8888,
                vec![Modifier::Linear],
            ),
            size,
            try_dma: true,
            scanning: None,
            pending: None,
        };
        let slot = output
            .swapchain
            .acquire()?
            .ok_or("no free DRM dumb buffer")?;
        let plane = output.plane(surface, &slot)?;
        // Legacy testing would display an unpainted buffer.
        if !surface.is_legacy() {
            surface.test_state([plane], true)?;
        }
        Ok(output)
    }

    fn import(
        &self,
        surface: &DrmSurface,
        slot: &Slot<DumbBuffer>,
        device: &GraphicsDevice,
    ) -> Option<CaptureBuffer> {
        let node = device.capture_node()?;
        let fd = surface.device_fd();
        if super::render_node(fd)?.dev_id() != node {
            return None;
        }
        let mut handle = *slot.handle();
        let dma = slot.export().ok()?;
        // Initialize padding as well as pixels before sharing the buffer with the GPU.
        fd.map_dumb_buffer(&mut handle).ok()?.fill(0);
        let file = dma.handles().next()?.try_clone_to_owned().ok()?.into();
        device.capture_buffer(file, self.size.w as u32, self.size.h as u32, handle.pitch())
    }

    pub(super) fn queue(
        &mut self,
        surface: &DrmSurface,
        canvas: &mut Canvas,
        frame: SubmittedFrame,
    ) -> Result<()> {
        if self.pending.is_some() {
            return Err("DRM flip already pending".into());
        }
        if self.try_dma && canvas.device().is_none() {
            self.try_dma = false;
            self.swapchain.reset_buffers();
        }
        let slot = self.swapchain.acquire()?.ok_or("no free DRM dumb buffer")?;
        if self.try_dma
            && let Canvas::Gpu(pair) = canvas
        {
            match slot
                .userdata()
                .get_or_insert(|| self.import(surface, &slot, &pair.0.device))
            {
                Some(target) if target.copy(&pair.1.image) => {}
                Some(_) => {
                    // A timed-out transfer may still write this slot. Never map or reuse it.
                    self.try_dma = false;
                    self.swapchain.reset_buffers();
                    return Err("GPU scanout transfer failed".into());
                }
                None => self.try_dma = false,
            }
        }
        if !self.try_dma {
            let mut handle = *slot.handle();
            let pitch = handle.pitch();
            let mut mapping = surface.device_fd().map_dumb_buffer(&mut handle)?;
            canvas.copy_xrgb(&mut mapping, pitch)?;
        }
        let plane = self.plane(surface, &slot)?;
        if surface.commit_pending() {
            if let Err(error) = surface.commit([plane], true) {
                // Legacy modesetting can succeed before the follow-up flip fails.
                if surface.is_legacy() && !surface.commit_pending() {
                    self.scanning = Some(slot);
                }
                return Err(error.into());
            }
        } else {
            surface.page_flip([plane], true)?;
        }
        self.swapchain.submitted(&slot);
        self.pending = Some((slot, frame));
        Ok(())
    }

    fn plane(&self, surface: &DrmSurface, slot: &Slot<DumbBuffer>) -> Result<PlaneState<'static>> {
        let fb = match slot.userdata().get::<DumbFramebuffer>() {
            Some(fb) => fb,
            None => {
                let fb = framebuffer_from_dumb_buffer(surface.device_fd(), slot, false)?;
                slot.userdata().get_or_insert_threadsafe(|| fb)
            }
        };
        Ok(PlaneState {
            handle: surface.plane(),
            config: Some(PlaneConfig {
                src: Rectangle::from_size(slot.size()).to_f64(),
                dst: Rectangle::from_size(self.size),
                transform: Transform::Normal,
                alpha: 1.0,
                damage_clips: None,
                fb: *fb.as_ref(),
                fence: None,
            }),
        })
    }

    pub(super) fn submitted(&mut self) -> Option<SubmittedFrame> {
        let (slot, frame) = self.pending.take()?;
        self.scanning = Some(slot);
        Some(frame)
    }

    pub(super) fn reset(&mut self) {
        self.pending = None;
        self.scanning = None;
    }
}
