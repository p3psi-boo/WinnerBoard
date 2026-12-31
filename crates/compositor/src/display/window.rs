use std::{sync::Arc, time::Duration};

use crate::{
    State,
    login::{LoginDevice, Packet},
};
use smithay::{
    backend::input::InputEvent,
    reexports::{
        calloop::{
            self, EventSource, Interest, Mode, Poll, PostAction, Readiness, Token, TokenFactory,
            generic::Generic,
        },
        winit::{
            application::ApplicationHandler,
            error::OsError,
            event::{MouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
            event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
            platform::{
                pump_events::{EventLoopExtPumpEvents, PumpStatus},
                scancode::PhysicalKeyExtScancode,
            },
            raw_window_handle::{HasWindowHandle, RawWindowHandle},
            window::{Window, WindowAttributes, WindowId},
        },
    },
    utils::{Clock, Monotonic, Physical, Size},
};

#[derive(Default)]
struct App {
    attributes: Option<WindowAttributes>,
    window: Option<Result<Window, OsError>>,
    pending: Vec<WindowEvent>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if let Some(attributes) = self.attributes.take() {
            self.window = Some(events.create_window(attributes));
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        self.pending.push(event);
    }
}

struct Source {
    events: Generic<EventLoop<()>>,
    app: App,
    wake: Option<Token>,
    exited: bool,
}

impl Source {
    fn pump(&mut self) {
        if !self.exited {
            // SAFETY: pumping leaves the registered event loop and its fd in place.
            let events = unsafe { self.events.get_mut() };
            self.exited = matches!(
                events.pump_app_events(Some(Duration::ZERO), &mut self.app),
                PumpStatus::Exit(_)
            );
            if self.exited {
                self.app.pending.push(WindowEvent::CloseRequested);
            }
        }
    }
}

impl EventSource for Source {
    type Event = WindowEvent;
    type Metadata = ();
    type Ret = ();
    type Error = std::io::Error;

    const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true;

    fn before_sleep(&mut self) -> calloop::Result<Option<(Readiness, Token)>> {
        self.pump();
        Ok((!self.app.pending.is_empty()).then(|| (Readiness::EMPTY, self.wake.unwrap())))
    }

    fn process_events<F>(
        &mut self,
        _: Readiness,
        _: Token,
        mut callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(WindowEvent, &mut ()),
    {
        self.pump();
        for event in self.app.pending.drain(..) {
            callback(event, &mut ());
        }
        Ok(if self.exited {
            PostAction::Remove
        } else {
            PostAction::Continue
        })
    }

    fn register(&mut self, poll: &mut Poll, tokens: &mut TokenFactory) -> calloop::Result<()> {
        self.wake = Some(tokens.token());
        self.events.register(poll, tokens)
    }

    fn reregister(&mut self, poll: &mut Poll, tokens: &mut TokenFactory) -> calloop::Result<()> {
        self.wake = Some(tokens.token());
        self.events.reregister(poll, tokens)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.events.unregister(poll)
    }
}

pub(super) fn open(
    events: &calloop::EventLoop<State>,
    attributes: WindowAttributes,
) -> crate::Result<Arc<Window>> {
    let host = EventLoop::new()?;
    host.set_control_flow(ControlFlow::Poll);
    let mut source = Source {
        events: Generic::new(host, Interest::READ, Mode::Level),
        app: App {
            attributes: Some(attributes),
            ..Default::default()
        },
        wake: None,
        exited: false,
    };
    source.pump();
    let window = Arc::new(source.app.window.take().ok_or("winit did not resume")??);
    let x11 = matches!(
        window.window_handle()?.as_raw(),
        RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
    );
    let host = window.clone();
    let clock = Clock::<Monotonic>::new();
    let mut count = 0u32;
    events
        .handle()
        .insert_source(source, move |event, _, state| {
            let mut packet = Packet {
                device: LoginDevice {
                    id: "winit",
                    keyboard: true,
                    pointer: true,
                    touch: true,
                },
                time: clock.now().as_millis(),
                ..Default::default()
            };
            let input = match event {
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                    let physical = match event {
                        WindowEvent::Resized(size) => size,
                        _ => host.inner_size(),
                    };
                    let size: Size<i32, Physical> =
                        (physical.width as i32, physical.height as i32).into();
                    if !size.is_empty() && state.output.current_mode().unwrap().size != size {
                        state.resize_output(size);
                    }
                    return;
                }
                WindowEvent::Focused(false) => {
                    count = 0;
                    return state.cancel_input();
                }
                WindowEvent::RedrawRequested => return state.redraw = true,
                WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                    return state.running = false;
                }
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic: false,
                    ..
                } if !event.repeat => {
                    packet.code = event.physical_key.to_scancode().unwrap_or(0);
                    packet.pressed = event.state.is_pressed();
                    count = if packet.pressed {
                        count + 1
                    } else {
                        count.saturating_sub(1)
                    };
                    packet.count = count;
                    InputEvent::Keyboard { event: packet }
                }
                WindowEvent::CursorMoved { position, .. } => {
                    packet.position = (position.x, position.y).into();
                    InputEvent::PointerMotionAbsolute { event: packet }
                }
                WindowEvent::MouseInput { state, button, .. } => {
                    packet.pressed = state.is_pressed();
                    packet.code = match button {
                        MouseButton::Left => 0x110,
                        MouseButton::Right => 0x111,
                        MouseButton::Middle => 0x112,
                        MouseButton::Forward => 0x115,
                        MouseButton::Back => 0x116,
                        MouseButton::Other(b) if x11 => match b {
                            0 => 0,
                            1 => 0x110,
                            2 => 0x112,
                            3 => 0x111,
                            _ => u32::from(b) + 0x113 - 8,
                        },
                        MouseButton::Other(b) => u32::from(b),
                    };
                    InputEvent::PointerButton { event: packet }
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    packet.scroll = match delta {
                        MouseScrollDelta::LineDelta(x, y) => {
                            [x, y].map(|v| Some(-f64::from(v) * 120.0))
                        }
                        MouseScrollDelta::PixelDelta(pos) => {
                            packet.continuous = true;
                            [Some(-pos.x), Some(-pos.y)]
                        }
                    };
                    InputEvent::PointerAxis { event: packet }
                }
                WindowEvent::Touch(touch) => {
                    packet.position = (touch.location.x, touch.location.y).into();
                    packet.code = touch.id as u32;
                    match touch.phase {
                        TouchPhase::Started => InputEvent::TouchDown { event: packet },
                        TouchPhase::Moved => InputEvent::TouchMotion { event: packet },
                        TouchPhase::Ended => {
                            state.input_event::<LoginDevice>(
                                InputEvent::TouchMotion { event: packet },
                                None,
                            );
                            InputEvent::TouchUp { event: packet }
                        }
                        TouchPhase::Cancelled => InputEvent::TouchCancel { event: packet },
                    }
                }
                _ => return,
            };
            state.input_event::<LoginDevice>(input, None);
        })?;
    Ok(window)
}
