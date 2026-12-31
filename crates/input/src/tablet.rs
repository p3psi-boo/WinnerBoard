use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, event_created_child,
    globals::GlobalList,
    protocol::{wl_seat::WlSeat, wl_surface::WlSurface},
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_group_v2::{self as group, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self as pad, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self as seat, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{ButtonState, Event, Type, ZwpTabletToolV2},
    zwp_tablet_v2::{self, ZwpTabletV2},
};

use crate::{Sample, Source};

pub trait TabletHandler {
    fn tablet(&mut self) -> &mut Tablet;
    fn pen(&mut self, seat: &WlSeat, phase: Phase, sample: Sample, eraser: bool);
    fn pen_enter(&mut self, seat: &WlSeat, surface: &WlSurface);
}

#[macro_export]
macro_rules! delegate_tablet {
    ($state:ty) => {
        wayland_client::delegate_noop!($state: ignore wayland_protocols::wp::tablet::zv2::client::zwp_tablet_manager_v2::ZwpTabletManagerV2);
        wayland_client::delegate_dispatch!($state: [wayland_protocols::wp::tablet::zv2::client::zwp_tablet_seat_v2::ZwpTabletSeatV2: ()] => $crate::Tablet);
        wayland_client::delegate_dispatch!($state: [wayland_protocols::wp::tablet::zv2::client::zwp_tablet_tool_v2::ZwpTabletToolV2: ()] => $crate::Tablet);
        wayland_client::delegate_dispatch!($state: [wayland_protocols::wp::tablet::zv2::client::zwp_tablet_v2::ZwpTabletV2: ()] => $crate::Tablet);
        wayland_client::delegate_dispatch!($state: [wayland_protocols::wp::tablet::zv2::client::zwp_tablet_pad_v2::ZwpTabletPadV2: ()] => $crate::Tablet);
        wayland_client::delegate_dispatch!($state: [wayland_protocols::wp::tablet::zv2::client::zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2: ()] => $crate::Tablet);
        wayland_client::delegate_noop!($state: ignore wayland_protocols::wp::tablet::zv2::client::zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2);
        wayland_client::delegate_noop!($state: ignore wayland_protocols::wp::tablet::zv2::client::zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2);
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Down,
    Move,
    Up,
    Cancel,
    Hover,
    Leave,
    Button { button: u32, pressed: bool },
}

#[derive(Default)]
struct Tool {
    eraser: bool,
    near: bool,
    positioned: bool,
    down: bool,
    pending: Option<Phase>,
    leaving: bool,
    buttons: Vec<Phase>,
    sample: Sample,
}

#[derive(Default)]
struct Seat {
    tablets: Vec<ZwpTabletV2>,
    tools: Vec<(ZwpTabletToolV2, Tool)>,
}

pub struct Tablet {
    manager: Option<ZwpTabletManagerV2>,
    seats: Vec<(WlSeat, ZwpTabletSeatV2, Seat)>,
}

impl Tablet {
    pub fn new<D: Dispatch<ZwpTabletManagerV2, ()> + 'static>(
        globals: &GlobalList,
        qh: &QueueHandle<D>,
    ) -> Self {
        Self {
            manager: globals.bind(qh, 1..=1, ()).ok(),
            seats: Vec::new(),
        }
    }

    pub fn attach<D: Dispatch<ZwpTabletSeatV2, ()> + 'static>(
        &mut self,
        seat: &WlSeat,
        qh: &QueueHandle<D>,
    ) {
        if let Some(manager) = &self.manager
            && !self.seats.iter().any(|(s, _, _)| s == seat)
        {
            self.seats.push((
                seat.clone(),
                manager.get_tablet_seat(seat, qh, ()),
                Seat::default(),
            ));
        }
    }

    pub fn near(&self, owner: &WlSeat) -> bool {
        self.seats
            .iter()
            .any(|(s, _, seat)| s == owner && seat.tools.iter().any(|(_, tool)| tool.near))
    }

    pub fn detach(&mut self, seat: &WlSeat) -> Option<(Sample, bool)> {
        let index = self.seats.iter().position(|(s, _, _)| s == seat)?;
        let (_, proxy, devices) = self.seats.swap_remove(index);
        let mut cancelled = None;
        for (tool, state) in devices.tools {
            if state.down {
                cancelled = Some((state.sample, state.eraser));
            }
            tool.destroy();
        }
        for tablet in devices.tablets {
            tablet.destroy();
        }
        proxy.destroy();
        cancelled
    }
}

impl<D> Dispatch<ZwpTabletSeatV2, (), D> for Tablet
where
    D: TabletHandler
        + Dispatch<ZwpTabletSeatV2, ()>
        + Dispatch<ZwpTabletV2, ()>
        + Dispatch<ZwpTabletToolV2, ()>
        + Dispatch<ZwpTabletPadV2, ()>
        + 'static,
{
    event_created_child!(D, ZwpTabletSeatV2, [
        seat::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        seat::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
        seat::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
    ]);

    fn event(
        app: &mut D,
        proxy: &ZwpTabletSeatV2,
        event: seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        let devices = app.tablet().seats.iter_mut().find(|(_, s, _)| s == proxy);
        match (devices, event) {
            (Some((_, _, devices)), seat::Event::TabletAdded { id }) => devices.tablets.push(id),
            (Some((_, _, devices)), seat::Event::ToolAdded { id }) => {
                devices.tools.push((id, Tool::default()))
            }
            (None, seat::Event::TabletAdded { id }) => id.destroy(),
            (None, seat::Event::ToolAdded { id }) => id.destroy(),
            _ => {}
        }
    }
}

impl<D> Dispatch<ZwpTabletV2, (), D> for Tablet
where
    D: TabletHandler + Dispatch<ZwpTabletV2, ()> + 'static,
{
    fn event(
        app: &mut D,
        proxy: &ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        if let zwp_tablet_v2::Event::Removed = event {
            for (_, _, devices) in &mut app.tablet().seats {
                if let Some(index) = devices.tablets.iter().position(|t| t == proxy) {
                    devices.tablets.swap_remove(index).destroy();
                    break;
                }
            }
        }
    }
}

impl<D> Dispatch<ZwpTabletToolV2, (), D> for Tablet
where
    D: TabletHandler + Dispatch<ZwpTabletToolV2, ()> + 'static,
{
    fn event(
        app: &mut D,
        proxy: &ZwpTabletToolV2,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        let Some((seat, tools, index)) =
            app.tablet()
                .seats
                .iter_mut()
                .find_map(|(seat, _, devices)| {
                    let index = devices.tools.iter().position(|(t, _)| t == proxy)?;
                    Some((seat.clone(), &mut devices.tools, index))
                })
        else {
            return;
        };
        if matches!(event, Event::Down { .. })
            && tools
                .iter()
                .any(|(_, tool)| tool.down || tool.pending == Some(Phase::Down))
        {
            return;
        }
        let tool = &mut tools[index].1;
        match event {
            Event::Type { tool_type } => tool.eraser = tool_type == WEnum::Value(Type::Eraser),
            Event::ProximityIn { surface, .. } => {
                *tool = Tool {
                    eraser: tool.eraser,
                    near: true,
                    sample: Sample {
                        source: Source::Pen,
                        ..Sample::default()
                    },
                    ..Tool::default()
                };
                app.pen_enter(&seat, &surface);
            }
            Event::ProximityOut => {
                tool.near = false;
                tool.leaving = true;
                if tool.pending != Some(Phase::Up) {
                    tool.pending = tool.down.then_some(Phase::Cancel);
                }
            }
            Event::Down { .. } => tool.pending = Some(Phase::Down),
            Event::Up => tool.pending = Some(Phase::Up),
            Event::Motion { x, y } => {
                tool.sample.x = x;
                tool.sample.y = y;
                tool.positioned = true;
            }
            Event::Pressure { pressure } => {
                tool.sample.pressure = Some(f64::from(pressure.min(65535)) / 65535.0)
            }
            Event::Tilt { tilt_x, tilt_y } => tool.sample.tilt = Some([tilt_x, tilt_y]),
            Event::Rotation { degrees } => tool.sample.rotation = Some(degrees),
            Event::Distance { distance } => tool.sample.distance = Some(f64::from(distance)),
            Event::Button {
                button,
                state: WEnum::Value(state),
                ..
            } => {
                tool.buttons.push(Phase::Button {
                    button,
                    pressed: state == ButtonState::Pressed,
                });
            }
            Event::Frame { time } => {
                tool.sample.time = time;
                let phase = match tool.pending {
                    Some(Phase::Down) if !tool.positioned => return,
                    Some(Phase::Down) if tool.near => Some(Phase::Down),
                    Some(phase) if tool.down => Some(phase),
                    None if tool.down => Some(Phase::Move),
                    _ if tool.near && tool.positioned => Some(Phase::Hover),
                    _ => None,
                };
                tool.pending = None;
                tool.down = matches!(phase, Some(Phase::Down | Phase::Move));
                let (sample, eraser) = (tool.sample, tool.eraser);
                let leave = std::mem::take(&mut tool.leaving);
                let buttons = std::mem::take(&mut tool.buttons);
                for phase in phase
                    .into_iter()
                    .chain(buttons)
                    .chain(leave.then_some(Phase::Leave))
                {
                    app.pen(&seat, phase, sample, eraser);
                }
            }
            Event::Removed => {
                let (_, tool) = tools.swap_remove(index);
                proxy.destroy();
                if tool.down {
                    app.pen(&seat, Phase::Cancel, tool.sample, tool.eraser);
                }
                if tool.near || tool.leaving {
                    app.pen(&seat, Phase::Leave, tool.sample, tool.eraser);
                }
            }
            _ => {}
        }
    }
}

// Pads can create child objects even when the client only consumes pen events.
impl<D> Dispatch<ZwpTabletPadV2, (), D> for Tablet
where
    D: TabletHandler + Dispatch<ZwpTabletPadV2, ()> + Dispatch<ZwpTabletPadGroupV2, ()> + 'static,
{
    event_created_child!(D, ZwpTabletPadV2, [
        pad::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
    ]);
    fn event(
        _: &mut D,
        proxy: &ZwpTabletPadV2,
        event: pad::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        if let pad::Event::Done = event {
            proxy.destroy();
        }
    }
}

impl<D> Dispatch<ZwpTabletPadGroupV2, (), D> for Tablet
where
    D: TabletHandler
        + Dispatch<ZwpTabletPadGroupV2, ()>
        + Dispatch<ZwpTabletPadRingV2, ()>
        + Dispatch<ZwpTabletPadStripV2, ()>
        + 'static,
{
    event_created_child!(D, ZwpTabletPadGroupV2, [
        group::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
        group::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
    ]);
    fn event(
        _: &mut D,
        proxy: &ZwpTabletPadGroupV2,
        event: group::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        match event {
            group::Event::Ring { ring } => ring.destroy(),
            group::Event::Strip { strip } => strip.destroy(),
            group::Event::Done => proxy.destroy(),
            _ => {}
        }
    }
}
