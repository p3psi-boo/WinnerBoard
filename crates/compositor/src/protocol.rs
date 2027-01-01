use std::{cell::Cell, os::fd::OwnedFd};

use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    delegate_compositor, delegate_data_device, delegate_layer_shell, delegate_output,
    delegate_seat, delegate_shm, delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{
        LayerSurface, PopupKind, PopupManager, Window, WindowSurfaceType, find_popup_root_surface,
        get_popup_toplevel_coords, layer_map_for_output,
    },
    input::{Seat, SeatHandler, SeatState, pointer::CursorImageStatus},
    reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge,
    reexports::wayland_protocols_misc::{
        zwp_input_method_v2::server::{
            zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
            zwp_input_method_manager_v2::{self, ZwpInputMethodManagerV2},
            zwp_input_method_v2::ZwpInputMethodV2,
            zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2,
        },
        zwp_virtual_keyboard_v1::server::{
            zwp_virtual_keyboard_manager_v1::{self, ZwpVirtualKeyboardManagerV1},
            zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
        },
    },
    reexports::wayland_server::{
        self, DataInit, Dispatch, DisplayHandle, Resource, delegate_dispatch,
        delegate_global_dispatch,
        protocol::{
            wl_buffer::WlBuffer, wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface,
        },
    },
    utils::{Logical, Point, Rectangle, Serial, Size},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, get_parent,
            is_sync_subsurface, with_states,
        },
        input_method::{
            InputMethodHandler, InputMethodKeyboardUserData, InputMethodManagerGlobalData,
            InputMethodManagerState, InputMethodPopupSurfaceUserData, InputMethodUserData,
            PopupSurface as InputPopup,
        },
        output::OutputHandler,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
        },
        shell::{
            wlr_layer::{
                Anchor, ExclusiveZone, KeyboardInteractivity, Layer,
                LayerSurface as WlrLayerSurface, LayerSurfaceCachedState, Margins,
                WlrLayerShellHandler, WlrLayerShellState,
            },
            xdg::{
                PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface,
                XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
                decoration::{XdgDecorationHandler, XdgDecorationState},
            },
        },
        shm::{ShmHandler, ShmState},
        text_input::{TextInputManagerState, TextInputSeat},
        virtual_keyboard::{
            VirtualKeyboardManagerGlobalData, VirtualKeyboardManagerState, VirtualKeyboardUserData,
        },
    },
};

use crate::{Client, Role, State, wm::Placement};

mod keyboard;
pub(crate) use keyboard::Companion;

const KEYBOARD_NAMESPACE: &str = "winnerboard-keyboard";

smithay::delegate_pointer_gestures!(State);

pub fn init(handle: &DisplayHandle, companion: bool) {
    XdgDecorationState::new::<State>(handle);
    TextInputManagerState::new::<State>(handle);
    let trusted = move |client: &wayland_server::Client| {
        client.get_data::<Client>().is_some_and(|data| {
            data.role == Role::InputMethod || (!companion && data.role == Role::Keyboard)
        })
    };
    InputMethodManagerState::new::<State, _>(handle, trusted);
    VirtualKeyboardManagerState::new::<State, _>(handle, trusted);
}

struct ClientFrame(bool);

#[derive(Default)]
struct KeyboardHeight(Cell<i32>);

fn decoration_mode(surface: &ToplevelSurface) -> Option<Mode> {
    with_states(surface.wl_surface(), |states| {
        let data = states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .unwrap()
            .lock()
            .unwrap();
        data.server_pending
            .as_ref()
            .unwrap_or_else(|| data.current_server_state())
            .decoration_mode
    })
}

pub(crate) fn decoration_height(surface: &ToplevelSurface) -> i32 {
    let server_side = match decoration_mode(surface) {
        Some(mode) => mode == Mode::ServerSide,
        None => with_states(surface.wl_surface(), |states| {
            !states
                .data_map
                .get::<ClientFrame>()
                .is_some_and(|frame| frame.0)
        }),
    };
    if server_side { crate::frame::HEIGHT } else { 0 }
}

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, surface: ToplevelSurface) {
        self.request_mode(surface, Mode::ServerSide);
    }

    fn request_mode(&mut self, surface: ToplevelSurface, mode: Mode) {
        let changed =
            surface.with_pending_state(|state| state.decoration_mode.replace(mode) != Some(mode));
        if changed && let Some(window) = self.wm.find(surface.wl_surface()) {
            self.wm.decoration_changed(&window);
            self.redraw = true;
        }
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }

    fn unset_mode(&mut self, surface: ToplevelSurface) {
        self.request_mode(surface, Mode::ServerSide);
    }
}

#[derive(Default)]
struct InputPopupRectangle(Cell<Option<Rectangle<i32, Logical>>>);

impl State {
    fn input_viewport(
        &self,
        parent: &WlSurface,
    ) -> Option<(Point<i32, Logical>, Size<i32, Logical>)> {
        if self.lock.active() || self.lock_requested || self.menu.is_some() || !parent.is_alive() {
            return None;
        }
        let usable = self.usable_area();
        let mut viewport = usable.size;
        viewport.h -= self.desktop.keyboard_height;
        if let Some(window) = self.wm.find(parent) {
            if !self.windows_visible() {
                return None;
            }
            let desk = self.window_desk(&window)?;
            let origin = desk.space.element_location(&window)? - window.geometry().loc;
            if desk.id != self.wm.active_id() {
                viewport = desk.area;
            }
            return Some((origin, viewport));
        }
        let map = layer_map_for_output(&self.output);
        let layer = map.layer_for_surface(parent, WindowSurfaceType::TOPLEVEL)?;
        let geometry = map.layer_geometry(layer)?;
        (!geometry.size.is_empty()).then_some((geometry.loc - usable.loc, viewport))
    }

    fn place_input_popup(&mut self, surface: InputPopup, force_event: bool) {
        let Some(parent) = surface.get_parent() else {
            return;
        };
        let Some((origin, viewport)) = self.input_viewport(&parent.surface) else {
            return;
        };
        let cursor = surface.text_input_rectangle();
        let size = with_renderer_surface_state(surface.wl_surface(), |state| state.surface_size())
            .flatten()
            .unwrap_or_default();
        let bottom = origin
            .y
            .saturating_add(cursor.loc.y)
            .saturating_add(cursor.size.h.max(0));
        let y = if bottom <= viewport.h - size.h {
            bottom
        } else {
            origin.y.saturating_add(cursor.loc.y).saturating_sub(size.h)
        };
        // Smithay adds the current window geometry and subtracts the stored parent geometry.
        let geometry = self.parent_geometry(&parent.surface).loc;
        let offset = parent.location.loc - geometry;
        let x = origin
            .x
            .saturating_add(cursor.loc.x)
            .clamp(0, (viewport.w - size.w).max(0))
            .saturating_sub(origin.x);
        let y = y
            .clamp(0, (viewport.h - size.h).max(0))
            .saturating_sub(origin.y);
        surface.set_location((x.saturating_add(offset.x), y.saturating_add(offset.y)).into());

        let local = Rectangle::new(
            (
                cursor.loc.x.saturating_sub(x),
                cursor.loc.y.saturating_sub(y),
            )
                .into(),
            cursor.size,
        );
        let previous = with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get_or_insert(InputPopupRectangle::default)
                .0
                .replace(Some(local))
        });
        if force_event || previous != Some(local) {
            surface.surface_role.text_input_rectangle(
                local.loc.x,
                local.loc.y,
                local.size.w,
                local.size.h,
            );
        }
        self.redraw = true;
    }
}

impl InputMethodHandler for State {
    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.wm
            .find(parent)
            .map(|window| window.geometry())
            .unwrap_or_else(|| {
                let map = layer_map_for_output(&self.output);
                map.layer_for_surface(parent, WindowSurfaceType::TOPLEVEL)
                    .and_then(|layer| map.layer_geometry(layer))
                    .map(|rect| Rectangle::from_size(rect.size))
                    .unwrap_or_default()
            })
    }

    fn new_popup(&mut self, surface: InputPopup) {
        if surface
            .get_parent()
            .and_then(|parent| self.input_viewport(&parent.surface))
            .is_some()
            && self
                .popups
                .track_popup(PopupKind::InputMethod(surface.clone()))
                .is_ok()
        {
            self.place_input_popup(surface, true);
        }
    }

    fn popup_repositioned(&mut self, surface: InputPopup) {
        // Smithay 0.7.1 sends parent coordinates before every reposition callback.
        self.place_input_popup(surface, true);
    }

    fn dismiss_popup(&mut self, surface: InputPopup) {
        if let Some(parent) = surface.get_parent() {
            let _ = PopupManager::dismiss_popup(
                &parent.surface,
                &PopupKind::InputMethod(surface.clone()),
            );
            self.redraw = true;
        }
    }
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(
        &self,
        client: &'a wayland_server::Client,
    ) -> &'a CompositorClientState {
        &client.get_data::<Client>().unwrap().compositor
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        self.track_buffer(surface);
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.surface_commit_extensions(surface);
        self.popups.commit(surface);
        if is_sync_subsurface(surface) {
            return;
        }
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        if let Some(toplevel) = self
            .xdg
            .toplevel_surfaces()
            .iter()
            .find(|t| t.wl_surface() == &root)
            .cloned()
        {
            let size = with_renderer_surface_state(&root, |state| state.surface_size()).flatten();
            // Unnegotiated windows with client margins keep their own frame, even
            // after maximizing removes the shadows. Bare surfaces need a title bar.
            let first_frame = size.is_some_and(|size| {
                let geometry = with_states(&root, |states| {
                    if states.data_map.get::<ClientFrame>().is_some() {
                        return None;
                    }
                    states
                        .cached_state
                        .get::<SurfaceCachedState>()
                        .current()
                        .geometry
                });
                let Some(geometry) = geometry else {
                    return false;
                };
                let own = geometry != Rectangle::from_size(size)
                    || (crate::wm::tiled(&toplevel) && toplevel.current_state().size == Some(size));
                with_states(&root, |states| {
                    states.data_map.insert_if_missing(|| ClientFrame(own))
                }) && own
            });
            if !toplevel.is_initial_configure_sent() {
                self.initial_window(&toplevel);
            } else if size.is_none() {
                self.unmap(&root);
            } else if let Some((index, window)) = self.wm.find_surface(&root) {
                window.on_commit();
                if first_frame && decoration_mode(&toplevel).is_none() {
                    self.wm.decoration_changed(&window);
                }
                self.wm.window_committed(&window);
                if !self.lock.active() {
                    self.primary_pending |= !self.extra.request_desk_frame(self.wm.desks[index].0)
                        || (self.desktop.previews
                            && self.desktop.page == winnerboard_core::Page::Overview);
                    return;
                }
            } else if surface == &root {
                self.map(toplevel);
            }
        } else if let Some(popup) = self.popups.find_popup(&root) {
            match popup {
                PopupKind::InputMethod(surface) => self.place_input_popup(surface, false),
                PopupKind::Xdg(popup) => {
                    if !popup.is_initial_configure_sent() && popup.send_configure().is_err() {
                        popup.send_popup_done();
                    }
                }
            }
        } else {
            let mut map = layer_map_for_output(&self.output);
            if let Some(layer) = map
                .layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)
                .cloned()
            {
                let keyboard = layer.namespace() == KEYBOARD_NAMESPACE;
                let valid = surface != &root
                    || with_states(&root, |states| {
                        let state = *states
                            .cached_state
                            .get::<LayerSurfaceCachedState>()
                            .current();
                        if keyboard {
                            layer
                                .user_data()
                                .get_or_insert(KeyboardHeight::default)
                                .0
                                .set(state.size.h);
                            state.layer == Layer::Overlay
                                && state.anchor == (Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT)
                                && state.margin.bottom == 0
                                && !matches!(state.exclusive_zone, ExclusiveZone::Exclusive(_))
                                && state.keyboard_interactivity == KeyboardInteractivity::None
                        } else {
                            state.layer == Layer::Background && state.anchor == Anchor::all()
                        }
                    });
                if !valid {
                    map.unmap_layer(&layer);
                    layer.layer_surface().send_close();
                    drop(map);
                    self.sync_keyboard_area();
                    self.refresh_input_popup();
                    self.redraw = true;
                    return;
                }
                drop(map);
                self.arrange_layers();
                layer.layer_surface().send_pending_configure();
                if !keyboard
                    && let Some(Some(size)) =
                        with_renderer_surface_state(&root, |state| state.surface_size())
                    && size.h > 0
                {
                    if surface == &root && self.desktop.page != winnerboard_core::Page::Overview {
                        self.transitions.overview = None;
                    }
                    self.wm.resize(&self.output, Some(size.h));
                }
                self.primary_pending = true;
                return;
            }
        }
        self.redraw = true;
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        self.unmap(surface);
        self.redraw = true;
    }
}

impl State {
    fn client_window(&self, surface: &ToplevelSurface, seat: &WlSeat) -> Option<Window> {
        if !self.windows_visible()
            || self.lock_requested
            || self.menu.is_some()
            || Seat::from_resource(seat).as_ref() != Some(&self.seat)
            || self.seat.get_keyboard().unwrap().current_focus().as_ref()
                != Some(surface.wl_surface())
        {
            return None;
        }
        let window = self.wm.find(surface.wl_surface())?;
        (self.window_desk(&window)?.space.elements().next_back() == Some(&window)).then_some(window)
    }

    fn client_grab(&self, root: &WlSurface, serial: Serial) -> Option<(bool, Point<f64, Logical>)> {
        let (focus, start, touch) = if let Some(grab) = self
            .seat
            .get_pointer()
            .filter(|pointer| pointer.has_grab(serial))
            .and_then(|pointer| pointer.grab_start_data())
        {
            (grab.focus, grab.location, false)
        } else {
            let grab = self
                .seat
                .get_touch()
                .filter(|touch| touch.has_grab(serial))
                .and_then(|touch| touch.grab_start_data())?;
            (grab.focus, grab.location, true)
        };
        let (mut origin, _) = focus?;
        while let Some(parent) = get_parent(&origin) {
            origin = parent;
        }
        let desk = self.local_desk(start)?;
        (&origin == root && desk.space.elements().next_back()?.toplevel()?.wl_surface() == root)
            .then_some((touch, start))
    }

    fn position_popup(&self, surface: &PopupSurface, positioner: PositionerState) {
        let popup = PopupKind::Xdg(surface.clone());
        let target = find_popup_root_surface(&popup)
            .ok()
            .and_then(|root| self.wm.find(&root))
            .and_then(|window| {
                let desk = self.window_desk(&window)?;
                let mut target = Rectangle::from_size(desk.area);
                target.loc -= desk.space.element_location(&window)?;
                target.loc -= get_popup_toplevel_coords(&popup);
                Some(target)
            });
        surface.with_pending_state(|state| {
            state.geometry = match target {
                Some(target) => positioner.get_unconstrained_geometry(target),
                None => positioner.get_geometry(),
            };
            state.positioner = positioner;
        });
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg
    }
    fn new_toplevel(&mut self, _: ToplevelSurface) {}
    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.unmap(surface.wl_surface());
    }
    fn title_changed(&mut self, _: ToplevelSurface) {
        self.wm.changed = true;
        self.redraw = true;
    }
    fn app_id_changed(&mut self, _: ToplevelSurface) {
        self.wm.changed = true;
        self.redraw = true;
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: WlSeat, serial: Serial) {
        if let Some(window) = self.client_window(&surface, &seat)
            && let Some((touch, start)) = self.client_grab(surface.wl_surface(), serial)
        {
            self.begin_client_drag(window, None, touch, start);
        }
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: WlSeat,
        serial: Serial,
        edge: ResizeEdge,
    ) {
        if matches!(
            edge,
            ResizeEdge::Top
                | ResizeEdge::Bottom
                | ResizeEdge::Left
                | ResizeEdge::Right
                | ResizeEdge::TopLeft
                | ResizeEdge::TopRight
                | ResizeEdge::BottomLeft
                | ResizeEdge::BottomRight
        ) && let Some(window) = self.client_window(&surface, &seat)
            && self.wm.can_resize(&window)
            && let Some((touch, start)) = self.client_grab(surface.wl_surface(), serial)
        {
            self.begin_client_drag(window, Some(edge), touch, start);
        }
    }

    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        seat: WlSeat,
        serial: Serial,
        location: Point<i32, Logical>,
    ) {
        if let Some(window) = self.client_window(&surface, &seat)
            && (self.client_grab(surface.wl_surface(), serial).is_some()
                || self.input.take_menu_click(surface.wl_surface(), serial))
            && let Some(desk) = self.window_desk(&window)
            && let Some(origin) = desk.space.element_location(&window)
        {
            let geometry = window.geometry().loc;
            let absolute = |base: i32, origin: i32, offset: i32, local: i32| {
                (i64::from(origin) - i64::from(offset) + i64::from(local))
                    .clamp(0, i64::from(i32::MAX - base)) as i32
                    + base
            };
            self.open_window_menu(
                window,
                (
                    absolute(desk.origin.x, origin.x, geometry.x, location.x),
                    absolute(desk.origin.y, origin.y, geometry.y, location.y),
                )
                    .into(),
            );
        }
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _: Option<WlOutput>) {
        self.set_fullscreen(surface.wl_surface(), true);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.set_fullscreen(surface.wl_surface(), false);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.set_maximized(surface.wl_surface(), true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.set_maximized(surface.wl_surface(), false);
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        let root = surface.wl_surface();
        if self.windows_visible()
            && !self.lock_requested
            && self.seat.get_keyboard().unwrap().current_focus().as_ref() == Some(root)
            && let Some(window) = self.wm.find(root)
            && self.window_desk(&window).is_some()
        {
            self.shelf_window(window.user_data().get::<Placement>().unwrap().id);
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        self.position_popup(&surface, positioner);
        if self
            .popups
            .track_popup(PopupKind::Xdg(surface.clone()))
            .is_err()
        {
            surface.send_popup_done();
        }
    }

    fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        self.position_popup(&surface, positioner);
        surface.send_repositioned(token);
    }
}

impl State {
    pub(crate) fn arrange_layers(&mut self) {
        let usable = self.usable_area();
        let output = self.output_size();
        let mut map = layer_map_for_output(&self.output);
        for layer in map.layers() {
            with_states(layer.wl_surface(), |states| {
                // Smithay copies the client's pending state on each root commit.
                // Only change the current layout, keeping the requested height across rotations.
                let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                let state = cached.current();
                state.margin = Margins {
                    left: usable.loc.x,
                    right: output.w - usable.loc.x - usable.size.w,
                    top: usable.loc.y,
                    bottom: output.h - usable.loc.y - usable.size.h,
                };
                if let Some(height) = layer.user_data().get::<KeyboardHeight>() {
                    state.size.h = height.0.get().clamp(1, (usable.size.h * 42 / 100).max(1));
                }
            });
        }
        map.arrange();
        drop(map);
        self.sync_keyboard_area();
        self.refresh_input_popup();
    }

    fn refresh_input_popup(&mut self) {
        if let Some(parent) = self.seat.get_keyboard().and_then(|kbd| kbd.current_focus()) {
            for (popup, _) in PopupManager::popups_for_surface(&parent) {
                if let PopupKind::InputMethod(surface) = popup {
                    self.place_input_popup(surface, false);
                }
            }
        }
    }

    pub fn keyboard_area(&self) -> Option<Rectangle<i32, Logical>> {
        if self.lock.active() {
            return None;
        }
        let map = layer_map_for_output(&self.output);
        let layer = map.layers().find(|layer| {
            layer.namespace() == KEYBOARD_NAMESPACE && layer.layer_surface().alive()
        })?;
        with_renderer_surface_state(layer.wl_surface(), |state| state.surface_size())??;
        map.layer_geometry(layer)?.intersection(self.usable_area())
    }

    pub fn sync_keyboard_area(&mut self) {
        let height = self.keyboard_area().map_or(0, |area| area.size.h);
        if self.desktop.keyboard_height != height {
            self.desktop.keyboard_height = height;
            self.wm.set_keyboard_height(height);
            self.wm.changed = true;
            self.redraw = true;
        }
    }
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layers
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        output: Option<WlOutput>,
        layer: Layer,
        namespace: String,
    ) {
        let role = surface
            .wl_surface()
            .client()
            .and_then(|client| client.get_data::<Client>().map(|data| data.role));
        let mut map = layer_map_for_output(&self.output);
        let allowed = match (role, layer) {
            (Some(Role::Shell), Layer::Background) => namespace != KEYBOARD_NAMESPACE,
            (Some(Role::Keyboard), Layer::Overlay) => {
                namespace == KEYBOARD_NAMESPACE
                    && !map.layers().any(|other| {
                        other.namespace() == KEYBOARD_NAMESPACE && other.layer_surface().alive()
                    })
            }
            _ => false,
        };
        if !allowed
            || output.is_some_and(|resource| {
                smithay::output::Output::from_resource(&resource).as_ref() != Some(&self.output)
            })
            || map
                .map_layer(&LayerSurface::new(surface.clone(), namespace))
                .is_err()
        {
            surface.send_close();
        } else if layer == Layer::Background {
            self.wm.changed = true;
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let mut map = layer_map_for_output(&self.output);
        if let Some(layer) = map
            .layer_for_surface(surface.wl_surface(), WindowSurfaceType::TOPLEVEL)
            .cloned()
        {
            map.unmap_layer(&layer);
            self.wm.changed |= layer.layer() == Layer::Background;
        }
        drop(map);
        self.sync_keyboard_area();
        self.refresh_input_popup();
        self.redraw = true;
    }
}

impl SeatHandler for State {
    // Smithay’s WlSurface keyboard target sends text-input enter/leave when an IME is bound.
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }
    fn focus_changed(&mut self, seat: &Seat<Self>, focus: Option<&WlSurface>) {
        if seat != &self.seat {
            return;
        }
        let client = focus
            .filter(|_| !self.lock.active())
            .and_then(Resource::client);
        set_data_device_focus(&self.handle, seat, client);
    }
    fn cursor_image(&mut self, seat: &Seat<Self>, image: CursorImageStatus) {
        if seat == &self.seat
            && let Some(cursor) = &mut self.cursor
        {
            cursor.image = image;
            self.redraw = true;
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}
impl BufferHandler for State {
    fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
        self.icons.buffer_destroyed(buffer);
        self.buffers.buffer_destroyed(buffer);
    }
}
impl OutputHandler for State {}
impl SelectionHandler for State {
    type SelectionUserData = std::sync::Weak<str>;

    fn new_selection(
        &mut self,
        target: SelectionTarget,
        source: Option<SelectionSource>,
        seat: Seat<Self>,
    ) {
        if seat == self.seat && target == SelectionTarget::Clipboard {
            if self.consent.as_ref().is_some_and(|dialog| {
                matches!(
                    dialog.action,
                    winnerboard_core::Action::SendClipboard
                        | winnerboard_core::Action::ReceiveClipboard
                )
            }) {
                self.decide(false);
            }
            self.clipboard.selection_changed();
            self.record_clip(source);
        }
    }

    fn send_selection(
        &mut self,
        target: SelectionTarget,
        mime: String,
        fd: OwnedFd,
        seat: Seat<Self>,
        data: &Self::SelectionUserData,
    ) {
        if seat == self.seat
            && target == SelectionTarget::Clipboard
            && seat
                .get_keyboard()
                .and_then(|keyboard| keyboard.current_focus())
                .and_then(|surface| surface.client())
                .is_some_and(|client| {
                    client
                        .get_data::<Client>()
                        .is_some_and(|data| data.role == crate::Role::Application)
                })
        {
            self.paste_clipboard(&mime, fd, data.clone());
        }
    }
}
impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}
impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {
    fn send(&mut self, _: String, _: OwnedFd, _: Seat<Self>) {}
}

delegate_compositor!(State);
smithay::delegate_viewporter!(State);
delegate_shm!(State);
delegate_output!(State);
delegate_seat!(State);
delegate_data_device!(State);
delegate_xdg_shell!(State);
delegate_layer_shell!(State);
delegate_xdg_decoration!(State);
// Smithay stores the seat privately on each child, so check it before creation.
macro_rules! local_manager {
    ($manager:ty, $global:ty, $handler:ty, $request:ty, $create:path) => {
        delegate_global_dispatch!(State: [$manager: $global] => $handler);
        impl Dispatch<$manager, ()> for State {
            fn request(state: &mut Self, client: &wayland_server::Client, manager: &$manager,
                request: $request, data: &(), handle: &DisplayHandle, init: &mut DataInit<'_, Self>) {
                if let $create { seat, .. } = &request
                    && Seat::from_resource(seat).as_ref() != Some(&state.seat) {
                    manager.post_error(0u32, "input methods require the local seat");
                    return;
                }
                <$handler as Dispatch<$manager, (), Self>>::request(state, client, manager, request, data, handle, init);
            }
        }
    };
}

local_manager!(
    ZwpInputMethodManagerV2,
    InputMethodManagerGlobalData,
    InputMethodManagerState,
    zwp_input_method_manager_v2::Request,
    zwp_input_method_manager_v2::Request::GetInputMethod
);
delegate_dispatch!(State: [ZwpInputMethodV2: InputMethodUserData<Self>] => InputMethodManagerState);
delegate_dispatch!(State: [ZwpInputMethodKeyboardGrabV2: InputMethodKeyboardUserData<Self>] => InputMethodManagerState);
delegate_dispatch!(State: [ZwpInputPopupSurfaceV2: InputMethodPopupSurfaceUserData] => InputMethodManagerState);
local_manager!(
    ZwpVirtualKeyboardManagerV1,
    VirtualKeyboardManagerGlobalData,
    VirtualKeyboardManagerState,
    zwp_virtual_keyboard_manager_v1::Request,
    zwp_virtual_keyboard_manager_v1::Request::CreateVirtualKeyboard
);

impl Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<Self>> for State {
    fn request(
        state: &mut Self,
        client: &wayland_server::Client,
        keyboard: &ZwpVirtualKeyboardV1,
        request: zwp_virtual_keyboard_v1::Request,
        data: &VirtualKeyboardUserData<Self>,
        handle: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use zwp_virtual_keyboard_v1::Request;
        if !matches!(request, Request::Keymap { .. } | Request::Destroy) {
            let Some(focus) = state
                .seat
                .get_keyboard()
                .and_then(|kbd| kbd.current_focus())
            else {
                return;
            };
            let mut active = false;
            state
                .seat
                .text_input()
                .with_active_text_input(|input, surface| {
                    active = input.is_alive() && surface == &focus;
                });
            if !active || state.input_viewport(&focus).is_none() {
                return;
            }
        }
        <VirtualKeyboardManagerState as Dispatch<_, _, Self>>::request(
            state, client, keyboard, request, data, handle, init,
        );
    }
}
