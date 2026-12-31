use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use ironrdp_egfx::{
    pdu::{
        CapabilitiesAdvertisePdu, CapabilitiesV10Flags, CapabilitiesV81Flags,
        CapabilitiesV103Flags, CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet,
    },
    server::{GraphicsPipelineHandler, GraphicsPipelineServer},
};
use ironrdp_pdu::gcc::Monitor;
use ironrdp_server::{
    DesktopSize, EgfxServerMessage, GfxContext, GfxServerFactory, GfxServerHandle, ServerEvent,
    ServerEventSender,
};
use ironrdp_svc::ChannelFlags;
use tokio::sync::{Notify, mpsc::UnboundedSender, oneshot};

#[derive(Default)]
pub(crate) struct Signals {
    pub(crate) redraw: Notify,
    pub(crate) sender: OnceLock<UnboundedSender<ServerEvent>>,
    pub(crate) acknowledged: Notify,
    pub(crate) frame_ack: AtomicU64,
    pub(crate) layout: Mutex<Option<Vec<[u16; 2]>>>,
}

pub(crate) struct Factory(pub(crate) Arc<Signals>);

impl ServerEventSender for Factory {
    fn set_sender(&mut self, _: UnboundedSender<ServerEvent>) {}
}

impl GfxServerFactory for Factory {
    fn build_gfx_handler(&self, _: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(Self(self.0.clone()))
    }
}

impl GraphicsPipelineHandler for Factory {
    fn capabilities_advertise(&mut self, _: &CapabilitiesAdvertisePdu) {}

    fn on_ready(&mut self, _: &CapabilitySet) {
        self.0.redraw.notify_one();
    }

    fn on_frame_ack(&mut self, frame_id: u32, queue_depth: u32, _: u32) {
        // Reserve zero for connections without active frame acknowledgements.
        let ack = if queue_depth == u32::MAX {
            0
        } else {
            u64::from(frame_id) + 1
        };
        if self.0.frame_ack.swap(ack, Ordering::AcqRel) == 0
            && ack != 0
            && self.0.layout.lock().unwrap().is_some()
        {
            self.0.redraw.notify_one();
        }
        self.0.acknowledged.notify_one();
    }

    // IronRDP only exposes supports_avc420 after the irreversible CapsConfirm.
    fn accept_capabilities(&mut self, negotiated: &CapabilitySet) -> bool {
        use CapabilitySet::*;
        match negotiated {
            V8 { .. } | V12_1 { .. } | V12_2 { .. } => false,
            V8_1 { flags } => flags.contains(CapabilitiesV81Flags::AVC420_ENABLED),
            V10 { flags } | V10_2 { flags } => !flags.contains(CapabilitiesV10Flags::AVC_DISABLED),
            V10_1 => true,
            V10_3 { flags } => !flags.contains(CapabilitiesV103Flags::AVC_DISABLED),
            V10_4 { flags } | V10_5 { flags } | V10_6 { flags } | V10_6Err { flags } => {
                !flags.contains(CapabilitiesV104Flags::AVC_DISABLED)
            }
            V10_7 { flags } => !flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Bitmap,
    Ready,
    Busy,
}

pub(crate) struct Pipeline {
    handle: Option<GfxServerHandle>,
    surface: Option<u16>,
    monitors: Vec<Monitor>,
    started: Instant,
    dispatched: Option<oneshot::Receiver<Option<SocketAddr>>>,
}

impl Pipeline {
    pub(crate) fn new(
        handle: Option<GfxServerHandle>,
        size: DesktopSize,
        monitors: Vec<Monitor>,
    ) -> Self {
        if let Some(handle) = &handle
            && let Ok(mut server) = handle.lock()
            && !server.is_ready()
        {
            server.set_output_dimensions(size.width, size.height);
        }
        Self {
            handle,
            surface: None,
            monitors,
            started: Instant::now(),
            dispatched: None,
        }
    }

    pub(crate) fn status(&self) -> Status {
        let Some(server) = self.handle.as_ref().and_then(|handle| handle.lock().ok()) else {
            return Status::Bitmap;
        };
        self.state(&server)
    }

    pub(crate) async fn wait_for_capacity(&mut self, signals: &Signals) {
        if let Some(done) = &mut self.dispatched {
            let _ = done.await;
            self.dispatched = None;
        }
        while self.status() == Status::Busy {
            signals.acknowledged.notified().await;
        }
    }

    fn state(&self, server: &GraphicsPipelineServer) -> Status {
        if !server.is_ready() || !server.supports_avc420() || server.channel_id().is_none() {
            Status::Bitmap
        } else if server.should_backpressure() {
            Status::Busy
        } else {
            Status::Ready
        }
    }

    pub(crate) fn set_monitors(&mut self, monitors: Vec<Monitor>) {
        self.monitors = monitors;
        self.surface = None;
    }

    pub(crate) fn feedback(&self, kbps: u32) -> (u32, u32) {
        let Some(server) = self.handle.as_ref().and_then(|handle| handle.lock().ok()) else {
            return (0, 0);
        };
        let depth = server.client_queue_depth();
        let queue_ms = if depth == u32::MAX {
            0
        } else {
            depth.saturating_mul(8) / kbps
        };
        let Some(qoe) = server.qoe_snapshot() else {
            return (0, queue_ms);
        };
        let ack_ms = qoe.avg_rtt_ms as u32;
        (
            ack_ms,
            queue_ms.max(ack_ms.saturating_sub(qoe.min_rtt_ms as u32)),
        )
    }

    pub(crate) fn send(
        &mut self,
        frame: &crate::Pixels,
        h264: Option<&crate::encoder::Packet>,
        sender: &UnboundedSender<ServerEvent>,
    ) -> Option<u32> {
        let mut server = self.handle.as_ref()?.lock().ok()?;
        if self.state(&server) != Status::Ready {
            return None;
        }
        let DesktopSize { width, height } = frame.size();
        self.surface = self.surface.filter(|&id| server.get_surface(id).is_some());
        if self.surface.is_none() && !self.monitors.is_empty() {
            server.resize_with_monitors(width, height, self.monitors.clone());
        } else if server.output_dimensions() != (width, height)
            || (self.surface.is_none() && server.surface_ids().next().is_some())
        {
            server.resize(width, height);
            self.surface = None;
        }
        let surface = match self.surface {
            Some(id) => id,
            None => {
                let id = server.create_surface(width, height)?;
                self.surface = Some(id);
                if !server.map_surface_to_output(id, 0, 0) {
                    return None;
                }
                id
            }
        };
        let timestamp = self.started.elapsed().as_millis() as u32;
        // CapsConfirm is irreversible. If both encoders fail, stay on the negotiated channel.
        let frame_id = if let Some(packet) = h264 {
            server
                .try_send_avc420_frame(
                    surface,
                    &packet.data,
                    std::slice::from_ref(&packet.region),
                    timestamp,
                )
                .ok()?
        } else {
            server.send_uncompressed_frame(
                surface,
                &frame.bitmap()?.data[..usize::from(width) * usize::from(height) * 4],
                width,
                height,
                timestamp,
            )?
        };
        if !flush(&mut server, sender) {
            return None;
        }

        // With ACKs suspended IronRDP tracks no frames. Bound the unbounded event
        // queue with a FIFO dispatch marker, not a transport or decoder ACK.
        if server.frames_in_flight() == 0 {
            let (tx, rx) = oneshot::channel();
            self.dispatched = Some(rx);
            sender.send(ServerEvent::GetLocalAddr(tx)).ok()?;
        }
        Some(frame_id)
    }
}

fn flush(server: &mut GraphicsPipelineServer, sender: &UnboundedSender<ServerEvent>) -> bool {
    let Some(channel) = server.channel_id() else {
        return false;
    };
    let Ok(messages) = ironrdp_dvc::encode_dvc_messages(
        channel,
        server.drain_output(),
        ChannelFlags::SHOW_PROTOCOL,
    ) else {
        return false;
    };
    sender
        .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
            messages,
        }))
        .is_ok()
}
