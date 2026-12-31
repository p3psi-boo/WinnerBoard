use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::element::RenderElementStates,
    output::Output,
    reexports::wayland_protocols::wp::{
        commit_timing::v1::server::{
            wp_commit_timer_v1::WpCommitTimerV1,
            wp_commit_timing_manager_v1::{self, WpCommitTimingManagerV1},
        },
        fifo::v1::server::{
            wp_fifo_manager_v1::{self, WpFifoManagerV1},
            wp_fifo_v1::WpFifoV1,
        },
    },
    utils::{Clock, Monotonic, Time},
    wayland::{
        commit_timing::{
            CommitTimerBarrierStateUserData, CommitTimerStateUserData, CommitTimingManagerState,
        },
        compositor::{
            CompositorHandler, add_destruction_hook, add_post_commit_hook, add_pre_commit_hook,
            with_states,
        },
        fifo::{FifoBarrierCachedState, FifoManagerState},
    },
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, Resource, Weak, delegate_dispatch,
    delegate_global_dispatch, protocol::wl_surface::WlSurface,
};

use crate::State;

pub(crate) struct Timing {
    timers: HashSet<Weak<WlSurface>>,
    fifo: HashMap<Weak<WlSurface>, Instant>,
    ready: Vec<Client>,
}

impl Timing {
    pub(crate) fn new(handle: &DisplayHandle) -> Self {
        FifoManagerState::new::<State>(handle);
        CommitTimingManagerState::new::<State>(handle);
        Self {
            timers: HashSet::new(),
            fifo: HashMap::new(),
            ready: Vec::new(),
        }
    }
}

// Intercept only object creation: ordinary surfaces need no hooks or cached state.
macro_rules! timing_manager {
    ($manager:ty, $object:ty, $handler:ty, $protocol:ident, $get:ident) => {
        delegate_global_dispatch!(State: [$manager: bool] => $handler);
        delegate_dispatch!(State: [$object: Weak<WlSurface>] => $handler);

        impl Dispatch<$manager, bool> for State {
            fn request(
                state: &mut Self,
                client: &Client,
                resource: &$manager,
                request: $protocol::Request,
                managed: &bool,
                handle: &DisplayHandle,
                init: &mut DataInit<'_, Self>,
            ) {
                if let $protocol::Request::$get { surface, .. } = &request {
                    state.track_timing(surface);
                }
                <$handler as Dispatch<$manager, bool, Self>>::request(
                    state, client, resource, request, managed, handle, init,
                );
            }
        }
    };
}

timing_manager!(
    WpFifoManagerV1,
    WpFifoV1,
    FifoManagerState,
    wp_fifo_manager_v1,
    GetFifo
);
timing_manager!(
    WpCommitTimingManagerV1,
    WpCommitTimerV1,
    CommitTimingManagerState,
    wp_commit_timing_manager_v1,
    GetTimer
);

impl State {
    fn track_timing(&mut self, surface: &WlSurface) {
        struct Tracked;
        if !with_states(surface, |s| s.data_map.insert_if_missing(|| Tracked)) {
            return;
        }
        // Observe the timestamp before Smithay takes it and blocks the commit.
        add_pre_commit_hook::<Self, _>(surface, |state, _, surface| {
            if with_states(surface, |s| {
                s.data_map
                    .get::<CommitTimerStateUserData>()
                    .is_some_and(|timer| timer.borrow().timestamp.is_some())
            }) {
                state.timing.timers.insert(surface.downgrade());
            }
        });
        add_post_commit_hook::<Self, _>(surface, |state, _, surface| {
            if with_states(surface, |s| {
                s.cached_state.has::<FifoBarrierCachedState>()
                    && s.cached_state
                        .get::<FifoBarrierCachedState>()
                        .current()
                        .barrier
                        .is_some()
            }) {
                // Hidden or cancelled frames may never reach presentation_submitted.
                state
                    .timing
                    .fifo
                    .entry(surface.downgrade())
                    .or_insert_with(|| Instant::now() + Duration::from_secs(1));
            }
        });
        let client = surface.client();
        add_destruction_hook::<Self, _>(surface, move |state, surface| {
            let weak = surface.downgrade();
            if state.timing.timers.remove(&weak) {
                with_states(surface, |s| {
                    if let Some(timers) = s.data_map.get::<CommitTimerBarrierStateUserData>() {
                        let mut timers = timers.lock().unwrap();
                        while let Some(deadline) = timers.next_deadline() {
                            timers.signal_until(deadline);
                        }
                    }
                });
            }
            if state.timing.fifo.remove(&weak).is_some() {
                signal_barrier(surface);
            }
            if let Some(client) = &client {
                state.timing.ready.push(client.clone());
            }
        });
    }

    pub(crate) fn timing_deadline(&mut self) -> Option<Instant> {
        let timer = self
            .timing
            .timers
            .iter()
            .filter_map(|weak| {
                with_states(&weak.upgrade().ok()?, |s| {
                    s.data_map
                        .get::<CommitTimerBarrierStateUserData>()?
                        .lock()
                        .unwrap()
                        .next_deadline()
                })
            })
            .min()
            .and_then(|deadline| {
                let now = Clock::<Monotonic>::new().now();
                let target = Time::<Monotonic>::from(deadline);
                let delay = if target <= now {
                    Duration::ZERO
                } else {
                    Duration::from(target).saturating_sub(now.into())
                };
                Instant::now().checked_add(delay)
            });
        self.timing.fifo.values().copied().chain(timer).min()
    }

    pub(crate) fn release_timers(&mut self) {
        let timing = &mut self.timing;
        if !timing.timers.is_empty() {
            let now = Clock::<Monotonic>::new().now();
            timing.timers.retain(|weak| {
                let Ok(surface) = weak.upgrade() else {
                    return false;
                };
                with_states(&surface, |s| {
                    let Some(timers) = s.data_map.get::<CommitTimerBarrierStateUserData>() else {
                        return false;
                    };
                    let mut timers = timers.lock().unwrap();
                    if timers.signal_until(now)
                        && let Some(client) = surface.client()
                    {
                        timing.ready.push(client);
                    }
                    timers.next_deadline().is_some()
                })
            });
        }
        let now = Instant::now();
        self.signal_fifo(|weak, deadline| (deadline <= now).then(|| weak.upgrade().ok()).flatten());
    }

    pub(crate) fn release_fifo(&mut self, _output: &Output, states: &RenderElementStates) {
        self.signal_fifo(|surface, _| {
            surface
                .upgrade()
                .ok()
                .filter(|surface| states.element_was_presented(surface))
        });
    }

    fn signal_fifo(&mut self, release: impl Fn(&Weak<WlSurface>, Instant) -> Option<WlSurface>) {
        let timing = &mut self.timing;
        timing.fifo.retain(|weak, deadline| {
            let Some(surface) = release(weak, *deadline) else {
                return true;
            };
            signal_barrier(&surface);
            if let Some(client) = surface.client() {
                timing.ready.push(client);
            }
            false
        });
        // Applying transactions can install the next barrier; never release it on this frame.
        while let Some(client) = self.timing.ready.pop() {
            self.client_compositor_state(&client)
                .blocker_cleared(self, &self.handle.clone());
        }
    }
}

fn signal_barrier(surface: &WlSurface) {
    if let Some(barrier) = with_states(surface, |s| {
        s.cached_state
            .get::<FifoBarrierCachedState>()
            .current()
            .barrier
            .take()
    }) {
        barrier.signal();
    }
}
