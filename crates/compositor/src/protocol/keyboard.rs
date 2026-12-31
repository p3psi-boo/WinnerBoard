use std::{
    collections::HashSet,
    io,
    os::{fd::OwnedFd, unix::net::UnixDatagram},
    process::{Command, Stdio},
    time::Instant,
};

use smithay::{
    backend::input::{KeyState, Keycode},
    input::keyboard::FilterResult,
    reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        wayland_protocols::wp::text_input::zv3::server::{
            zwp_text_input_manager_v3::ZwpTextInputManagerV3,
            zwp_text_input_v3::{Request, ZwpTextInputV3},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, Resource,
            backend::{ClientId, ObjectId},
            delegate_dispatch, delegate_global_dispatch,
        },
    },
    utils::SERIAL_COUNTER,
    wayland::text_input::{TextInputManagerState, TextInputSeat, TextInputUserData},
};

use crate::State;

pub(crate) struct Companion {
    socket: UnixDatagram,
    target: Option<(ObjectId, ObjectId)>,
    pending: HashSet<ObjectId>,
    generation: u32,
    sent: u32,
    start: Instant,
}

delegate_global_dispatch!(State: [ZwpTextInputManagerV3: ()] => TextInputManagerState);
delegate_dispatch!(State: [ZwpTextInputManagerV3: ()] => TextInputManagerState);

impl Dispatch<ZwpTextInputV3, TextInputUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        input: &ZwpTextInputV3,
        request: Request,
        data: &TextInputUserData,
        handle: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        // A new field can reuse both Wayland objects within a single dispatch.
        if let Some(companion) = &mut state.companion {
            match request {
                Request::Enable | Request::Disable => {
                    companion.pending.insert(input.id());
                }
                Request::Commit
                    if companion.pending.remove(&input.id())
                        && companion
                            .target
                            .as_ref()
                            .is_some_and(|(id, _)| *id == input.id()) =>
                {
                    companion.target = None;
                }
                _ => {}
            }
        }
        <TextInputManagerState as Dispatch<_, _, Self>>::request(
            state, client, input, request, data, handle, init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: ClientId,
        input: &ZwpTextInputV3,
        data: &TextInputUserData,
    ) {
        if let Some(companion) = &mut state.companion {
            companion.pending.remove(&input.id());
        }
        <TextInputManagerState as Dispatch<_, _, Self>>::destroyed(state, client, input, data);
    }
}

impl State {
    pub(crate) fn attach_companion(
        &mut self,
        command: &mut Command,
        events: &EventLoop<'_, State>,
    ) -> crate::Result<()> {
        let (socket, child) = UnixDatagram::pair()?;
        socket.set_nonblocking(true)?;
        child.set_nonblocking(true)?;
        command
            .arg("--companion")
            .stdout(Stdio::from(OwnedFd::from(child)));
        events.handle().insert_source(
            Generic::new(socket.try_clone()?, Interest::READ, Mode::Level),
            |_, socket, state| {
                let mut packet = [0; 6];
                match socket.recv(&mut packet) {
                    Ok(5) => {
                        state.sync_companion();
                        if let Some(companion) = &state.companion
                            && companion.target.is_some()
                            && packet[..4] == companion.generation.to_le_bytes()
                        {
                            state.companion_key(
                                packet[4],
                                companion.start.elapsed().as_millis() as u32,
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        state.companion = None;
                        return Ok(PostAction::Remove);
                    }
                }
                Ok(PostAction::Continue)
            },
        )?;
        self.companion = Some(Companion {
            socket,
            target: None,
            pending: HashSet::new(),
            generation: 0,
            sent: 0,
            start: Instant::now(),
        });
        Ok(())
    }

    fn companion_target(&self) -> Option<(ObjectId, ObjectId)> {
        if self.locker_running || self.consent.is_some() {
            return None;
        }
        let focus = self.seat.get_keyboard()?.current_focus()?;
        let mut target = None;
        self.seat
            .text_input()
            .with_active_text_input(|input, surface| {
                if input.is_alive() && surface == &focus {
                    target = Some((input.id(), surface.id()));
                }
            });
        target.filter(|_| {
            self.input_viewport(&focus)
                .is_some_and(|(_, size)| !size.is_empty())
        })
    }

    pub(crate) fn sync_companion(&mut self) {
        if self.companion.is_none() {
            return;
        }
        let target = self.companion_target();
        let companion = self.companion.as_mut().unwrap();
        if companion.target != target {
            companion.target = target;
            if companion.target.is_some() {
                companion.generation = companion.generation.wrapping_add(1).max(1);
            }
        }
        let generation = if companion.target.is_some() {
            companion.generation
        } else {
            0
        };
        if generation != companion.sent {
            match companion.socket.send(&generation.to_le_bytes()) {
                Ok(_) => companion.sent = generation,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => self.companion = None,
            }
        }
    }

    fn companion_key(&mut self, byte: u8, time: u32) {
        let keyboard = self.seat.get_keyboard().unwrap();
        let mods = keyboard.modifier_state();
        if mods.ctrl || mods.alt || mods.logo || mods.iso_level3_shift || mods.iso_level5_shift {
            return;
        }
        let rows: &[(u32, &[u8], &[u8])] = &[
            (2, b"1234567890-=", b"!@#$%^&*()_+"),
            (16, b"qwertyuiop[]", b"QWERTYUIOP{}"),
            (30, b"asdfghjkl;'\x60", b"ASDFGHJKL:\"~"),
            (43, b"\\zxcvbnm,./", b"|ZXCVBNM<>?"),
        ];
        let (code, shift) = match byte {
            8 => (14, false),
            13 => (28, false),
            b' ' => (57, false),
            _ => {
                let Some(key) = rows.iter().find_map(|(base, lower, upper)| {
                    lower
                        .iter()
                        .position(|&c| c == byte)
                        .map(|i| (base + i as u32, false))
                        .or_else(|| {
                            upper
                                .iter()
                                .position(|&c| c == byte)
                                .map(|i| (base + i as u32, true))
                        })
                }) else {
                    return;
                };
                key
            }
        };
        let shift = shift ^ (byte.is_ascii_alphabetic() && mods.caps_lock);
        let key = Keycode::from(code + 8);
        let left_shift = Keycode::from(42u32 + 8);
        let pressed = keyboard.pressed_keys();
        if pressed.contains(&key) || (mods.shift && !shift) {
            return;
        }
        let add_shift = shift && !mods.shift;
        if add_shift && pressed.contains(&left_shift) {
            return;
        }
        let mut send = |key, action| {
            keyboard.input::<(), _>(
                self,
                key,
                action,
                SERIAL_COUNTER.next_serial(),
                time,
                |_, _, _| FilterResult::Forward,
            );
        };
        if add_shift {
            send(left_shift, KeyState::Pressed);
        }
        send(key, KeyState::Pressed);
        send(key, KeyState::Released);
        if add_shift {
            send(left_shift, KeyState::Released);
        }
    }
}
