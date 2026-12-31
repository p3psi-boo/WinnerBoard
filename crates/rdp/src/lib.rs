use winnerboard_core::Scope;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    ScreenCast,
    Pointer,
    Keyboard,
    Touch,
    Pen,
    Clipboard,
}

#[derive(Default)]
struct Grants {
    allowed: Vec<(Scope, Capability)>,
}

impl Grants {
    fn authorize(&mut self, scope: Scope, capability: Capability) {
        if !self.allows(scope, capability) {
            self.allowed.push((scope, capability));
        }
    }

    fn allows(&self, scope: Scope, capability: Capability) -> bool {
        self.allowed.contains(&(scope, capability))
    }

    fn revoke_capability(&mut self, scope: Scope, capability: Capability) {
        self.allowed.retain(|entry| *entry != (scope, capability));
    }

    fn revoke(&mut self, scope: Scope) {
        self.allowed.retain(|(current, _)| *current != scope);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Share,
    IndependentLogin,
    Extend,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Input {
    Button(u32),
    Key(u32),
    Touch(u32),
    PenTip(u32),
}

impl Input {
    fn capability(self) -> Capability {
        match self {
            Self::Button(_) => Capability::Pointer,
            Self::Key(_) => Capability::Keyboard,
            Self::Touch(_) => Capability::Touch,
            Self::PenTip(_) => Capability::Pen,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Press(Input),
    Release(Input),
}

pub struct Connection<F: FnMut(Scope, Event)> {
    pub mode: Mode,
    scope: Scope,
    grants: Grants,
    pressed: std::collections::HashSet<Input>,
    receive: F,
}

impl<F: FnMut(Scope, Event)> Connection<F> {
    pub fn new(mode: Mode, scope: Scope, receive: F) -> Self {
        Self {
            mode,
            scope,
            grants: Grants::default(),
            pressed: Default::default(),
            receive,
        }
    }

    pub fn scope(&self) -> Scope {
        self.scope
    }

    pub fn authorize(&mut self, capability: Capability) -> bool {
        if capability != Capability::ScreenCast && !self.permits(Capability::ScreenCast) {
            return false;
        }
        self.grants.authorize(self.scope, capability);
        true
    }

    pub fn permits(&self, capability: Capability) -> bool {
        self.grants.allows(self.scope, capability)
    }

    pub fn dispatch(&mut self, event: Event) -> bool {
        let (Event::Press(input) | Event::Release(input)) = event;
        if !self.permits(input.capability()) {
            return false;
        }
        let changed = match event {
            Event::Press(_) => self.pressed.insert(input),
            Event::Release(_) => self.pressed.remove(&input),
        };
        if changed {
            (self.receive)(self.scope, event);
        }
        changed
    }

    pub fn revoke(&mut self, capability: Capability) {
        let all = capability == Capability::ScreenCast;
        if all {
            self.grants.revoke(self.scope);
        } else {
            self.grants.revoke_capability(self.scope, capability);
        }
        self.pressed.retain(|input| {
            if all || input.capability() == capability {
                (self.receive)(self.scope, Event::Release(*input));
                false
            } else {
                true
            }
        });
    }

    pub fn lock(self) {
        drop(self);
    }

    pub fn disconnect(self) {
        drop(self);
    }
}

impl<F: FnMut(Scope, Event)> Drop for Connection<F> {
    fn drop(&mut self) {
        self.revoke(Capability::ScreenCast);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winnerboard_core::{DisplayId, SeatId, SessionId};

    const SCOPE: Scope = Scope {
        session: SessionId(1),
        display: DisplayId(1),
        seat: SeatId(1),
    };
    const INPUTS: [(Capability, Input); 4] = [
        (Capability::Pointer, Input::Button(1)),
        (Capability::Keyboard, Input::Key(2)),
        (Capability::Touch, Input::Touch(3)),
        (Capability::Pen, Input::PenTip(4)),
    ];

    #[test]
    fn grants_are_scoped_and_connections_start_without_permissions() {
        let other = Scope {
            session: SessionId(2),
            ..SCOPE
        };
        let mut grants = Grants::default();
        grants.authorize(SCOPE, Capability::Keyboard);
        assert!(!grants.allows(other, Capability::Keyboard));

        let mut first = Connection::new(Mode::Share, SCOPE, |_, _| panic!("unexpected input"));
        assert!(!first.authorize(Capability::Keyboard));
        assert!(first.authorize(Capability::ScreenCast));
        assert!(first.authorize(Capability::Clipboard));
        for (capability, input) in INPUTS {
            assert!(!first.permits(capability));
            assert!(!first.dispatch(Event::Press(input)));
            assert!(first.authorize(capability));
        }
        for scope in [SCOPE, other] {
            let mut next = Connection::new(Mode::Share, scope, |_, _| panic!("unexpected input"));
            assert!(!next.permits(Capability::ScreenCast));
            assert!(next.authorize(Capability::ScreenCast));
            assert!(!next.permits(Capability::Clipboard));
            for (_, input) in INPUTS {
                assert!(!next.dispatch(Event::Press(input)));
            }
        }
    }

    #[test]
    fn revocation_and_disconnect_release_each_held_input_once() {
        for revoke_screen in [true, false] {
            let events = std::cell::RefCell::new(Vec::new());
            let mut connection = Connection::new(Mode::Share, SCOPE, |scope, event| {
                assert_eq!(scope, SCOPE);
                events.borrow_mut().push(event);
            });
            assert!(connection.authorize(Capability::ScreenCast));
            assert!(connection.authorize(Capability::Clipboard));
            for (capability, input) in INPUTS {
                assert!(connection.authorize(capability));
                assert!(connection.dispatch(Event::Press(input)));
                assert!(!connection.dispatch(Event::Press(input)));
            }
            connection.revoke(Capability::Keyboard);
            assert_eq!(events.borrow().len(), INPUTS.len() + 1);
            assert!(!connection.dispatch(Event::Press(Input::Key(2))));
            assert!(connection.permits(Capability::Pointer));
            if revoke_screen {
                connection.revoke(Capability::ScreenCast);
                assert_eq!(events.borrow().len(), 2 * INPUTS.len());
                assert!(!connection.permits(Capability::Clipboard));
                for (capability, _) in INPUTS {
                    assert!(!connection.permits(capability));
                }
            }
            connection.disconnect();
            let events = events.into_inner();
            assert_eq!(events.len(), 2 * INPUTS.len());
            assert!(events[INPUTS.len()] == Event::Release(Input::Key(2)));
            for (i, (_, input)) in INPUTS.into_iter().enumerate() {
                assert!(events[i] == Event::Press(input));
                assert!(events[INPUTS.len()..].contains(&Event::Release(input)));
            }
        }
    }
}
