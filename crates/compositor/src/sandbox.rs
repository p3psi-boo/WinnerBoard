use std::{io, os::unix::net::UnixStream, rc::Rc, sync::Arc};

use smithay::{
    delegate_security_context,
    reexports::calloop::{
        self, EventLoop, EventSource, LoopHandle, Poll, PostAction, Readiness, Token, TokenFactory,
    },
    wayland::security_context::{
        SecurityContext, SecurityContextHandler, SecurityContextListenerSource,
        SecurityContextState,
    },
};
use wayland_server::DisplayHandle;

use crate::{Client, Role, State};

const MAX_LISTENERS: usize = 128;

pub struct Sandbox {
    events: LoopHandle<'static, State>,
    slots: Rc<()>,
}

impl Sandbox {
    pub fn new(handle: &DisplayHandle, events: &EventLoop<'static, State>) -> Self {
        SecurityContextState::new::<State, _>(handle, |client| {
            client
                .get_data::<Client>()
                .is_some_and(|data| data.role == Role::Application && data.context.is_none())
        });
        Self {
            events: events.handle(),
            slots: Rc::new(()),
        }
    }
}

struct Listener {
    source: SecurityContextListenerSource,
    _slot: Rc<()>,
}

impl EventSource for Listener {
    type Event = UnixStream;
    type Metadata = ();
    type Ret = ();
    type Error = io::Error;

    fn process_events<F: FnMut(UnixStream, &mut ())>(
        &mut self,
        readiness: Readiness,
        token: Token,
        callback: F,
    ) -> io::Result<PostAction> {
        // A faulty client-supplied socket must not terminate compositor dispatch.
        Ok(self
            .source
            .process_events(readiness, token, callback)
            .unwrap_or_else(|error| {
                eprintln!("Security context listener: {error}");
                PostAction::Remove
            }))
    }

    fn register(&mut self, poll: &mut Poll, tokens: &mut TokenFactory) -> calloop::Result<()> {
        self.source.register(poll, tokens)
    }

    fn reregister(&mut self, poll: &mut Poll, tokens: &mut TokenFactory) -> calloop::Result<()> {
        self.source.reregister(poll, tokens)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.source.unregister(poll)
    }
}

impl SecurityContextHandler for State {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        if Rc::strong_count(&self.sandbox.slots) > MAX_LISTENERS
            || [
                &context.sandbox_engine,
                &context.app_id,
                &context.instance_id,
            ]
            .into_iter()
            .flatten()
            .any(|value| {
                value.trim().is_empty() || value.len() > 4096 || value.contains(char::is_control)
            })
        {
            return;
        }

        let context = Arc::new(context);
        if let Err(error) = self.sandbox.events.insert_source(
            Listener {
                source,
                _slot: self.sandbox.slots.clone(),
            },
            move |stream, _, state| {
                if let Err(error) = state.handle.insert_client(
                    stream,
                    Arc::new(Client {
                        role: Role::Application,
                        context: Some(context.clone()),
                        ..Client::default()
                    }),
                ) {
                    eprintln!("Sandboxed Wayland client: {error}");
                }
            },
        ) {
            eprintln!("Registering security context listener: {}", error.error);
        }
    }
}

delegate_security_context!(State);
