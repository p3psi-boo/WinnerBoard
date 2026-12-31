use std::{collections::BTreeMap, ops::Range, time::Instant};

use smithay::{
    backend::renderer::{
        Texture,
        element::{Id, RenderElement, UnderlyingStorage, surface::WaylandSurfaceTexture},
        utils::Buffer,
    },
    desktop::Window,
    utils::Scale,
};

use super::*;
use crate::{
    animation::{Entry, Flight, Moving, Pose, scale},
    wm::Placement,
};

type Rect = Rectangle<i32, Logical>;

// Hold the imported texture and its release guard, never a copy of the desktop.
struct Surface<T> {
    id: Id,
    texture: T,
    _buffer: Buffer,
    transform: Transform,
    src: Rectangle<f64, Logical>,
    offset: Point<f64, Logical>,
    size: Size<i32, Logical>,
    alpha: f32,
}

struct Actor<T> {
    window: Window,
    area: Rect,
    depth: usize,
    flight: Flight,
    surfaces: Vec<Surface<T>>,
    decorated: bool,
    from_shelf: bool,
}

impl<T> Drop for Actor<T> {
    fn drop(&mut self) {
        self.window
            .user_data()
            .get::<Placement>()
            .unwrap()
            .visible
            .set(None);
    }
}

struct Scene<T> {
    desk: WorkspaceId,
    viewport: Rect,
    windows: BTreeMap<u32, Actor<T>>,
}

pub(crate) fn clear<R: Renderer>(output: &Output)
where
    R::TextureId: 'static,
{
    if let Some(scene) = output.user_data().get::<RefCell<Scene<R::TextureId>>>() {
        scene.borrow_mut().windows.clear();
    }
    output
        .user_data()
        .get_or_insert(Moving::default)
        .0
        .set(false);
}

pub(super) fn begin<R: Renderer>(state: &State, output: &Output, desk: WorkspaceId)
where
    R::TextureId: 'static,
{
    let viewport = crate::occlusion::usable(output);
    let mut scene = output
        .user_data()
        .get_or_insert(|| {
            RefCell::new(Scene::<R::TextureId> {
                desk,
                viewport,
                windows: BTreeMap::new(),
            })
        })
        .borrow_mut();
    let primary = output == &state.output;
    output
        .user_data()
        .get_or_insert(Moving::default)
        .0
        .set(false);
    if state.lock.active()
        || state.consent.is_some()
        || scene.desk != desk
        || scene.viewport != viewport
        || state.reduce_motion_at(viewport.size.w)
        || (primary
            && !state.windows_visible()
            && (!state.desktop.page.is_panel() || state.home)
            && !state.transition_to_overview()
            && !state.transitions.home)
    {
        scene.windows.clear();
        scene.desk = desk;
        scene.viewport = viewport;
    }
}

fn frames<R: Renderer + ImportAll + ImportMem>(
    elements: &mut Vec<WindowElement<R>>,
    frames: Vec<MemoryRenderBufferRenderElement<R>>,
    origin: Point<i32, Physical>,
    density: f64,
    stretch: Scale<f64>,
) {
    elements.extend(frames.into_iter().map(|frame| {
        let location = frame
            .location(1.0.into())
            .to_f64()
            .upscale(density)
            .to_i32_round();
        WindowElement::Frame(RescaleRenderElement::from_element(
            RelocateRenderElement::from_element(frame, location, Relocate::Absolute),
            origin,
            stretch,
        ))
    }));
}

pub(super) fn draw<R: Renderer + ImportAll + ImportMem>(
    state: &State,
    output: &Output,
    renderer: &mut R,
    page: &DeskView<'_>,
    elements: &mut Vec<WindowElement<R>>,
) -> Result<Vec<Range<usize>>, Error<R::Error>>
where
    R::TextureId: Send + Clone + 'static,
{
    let primary = output == &state.output;
    let mut scene = output
        .user_data()
        .get::<RefCell<Scene<R::TextureId>>>()
        .unwrap()
        .borrow_mut();
    let width = scene.viewport.size.w;
    let enabled =
        scene.desk == page.id && state.consent.is_none() && !state.reduce_motion_at(width);
    let moving = &output.user_data().get::<Moving>().unwrap().0;
    let density = output.current_scale().fractional_scale();
    let appearance = state.appearance(width);
    let spring = state.theme(width).map(|t| t.spring()).unwrap_or_default();
    let now = Instant::now();
    let waiting = primary && state.transitions.overview_deadline.is_some();
    let overview = primary && state.transition_to_overview() && !waiting;
    let home = primary && state.transitions.home;
    let reveal = state.wm.slide.overview_reveal().filter(|_| overview);
    let shelf =
        primary && (state.desktop.page == Page::Desktop || home) && !state.wm.slide.paging();
    let mut over_shelf = Vec::new();
    let mut slots = Vec::new();
    let space = page.space;
    let fullscreen = space
        .elements()
        .next_back()
        .filter(|w| state.wm.is_fullscreen(w));
    if (overview || waiting || home) && (!enabled || (scene.windows.is_empty() && reveal.is_none()))
    {
        return Ok(over_shelf);
    }
    let mut exits = Vec::new();
    if enabled {
        scene.windows.retain(|&id, actor| {
            if space.element_location(&actor.window).is_some() {
                return fullscreen.is_none_or(|front| front == &actor.window);
            }
            // A window moved to another desk must never leave a copy behind.
            let owner = state
                .wm
                .locate(WindowId(id))
                .map(|(index, _)| state.wm.desks[index].0);
            if overview
                || home
                || actor.surfaces.is_empty()
                || owner.is_some_and(|desk| desk != page.id)
            {
                return false;
            }
            let destination = if shelf && owner.is_some() {
                state.transitions.shelf(WindowId(id))
            } else {
                None
            };
            let pose = actor
                .flight
                .sample(Pose::anchor(actor.area, destination), now, spring);
            if !actor.flight.moving() {
                return false;
            }
            exits.push((actor.depth, id, pose, destination.is_some()));
            true
        });
        exits.sort_unstable_by_key(|item| std::cmp::Reverse(item.0));
        moving.set(!exits.is_empty());
    }

    // Interleave departing surfaces with live windows in their last stacking order.
    let mut live = space.elements().rev().peekable();
    for depth in 0..live.len() + exits.len() {
        if let Some((_, id, pose, to_shelf)) = exits.pop_if(|(previous, ..)| {
            live.peek().is_none_or(|next| {
                *previous <= depth
                    && next
                        .user_data()
                        .get::<Placement>()
                        .unwrap()
                        .entry
                        .get()
                        .is_none()
            })
        }) {
            let actor = scene.windows.get_mut(&id).unwrap();
            actor.depth = depth;
            let first = elements.len();
            let stretch = scale(actor.area, pose.rect);
            let loc = pose.rect.loc + page.offset;
            let origin = loc.to_physical_precise_round(density);
            for surface in &actor.surfaces {
                let size = surface.size.to_f64().upscale(stretch).to_i32_round();
                if !size.is_empty() {
                    elements.push(WindowElement::Still(
                        TextureRenderElement::from_static_texture(
                            surface.id.clone(),
                            renderer.context_id(),
                            origin.to_f64() + surface.offset.upscale(stretch).to_physical(density),
                            surface.texture.clone(),
                            1,
                            surface.transform,
                            Some(surface.alpha * pose.alpha),
                            Some(surface.src),
                            Some(size),
                            None,
                            Kind::Unspecified,
                        ),
                    ));
                }
            }
            if actor.decorated {
                let frame = State::cached_frame(
                    renderer,
                    &actor.window,
                    Rectangle::new(loc, actor.area.size),
                    pose.decoration,
                )
                .map_err(Error::Rendering)?;
                frames(elements, frame, origin, density, stretch);
            }
            if to_shelf {
                over_shelf.push(first..elements.len());
            }
            continue;
        }
        let window = live.next().unwrap();
        let placement = window.user_data().get::<Placement>().unwrap();
        let id = placement.id;
        let base = space.element_geometry(window).unwrap();
        let mut pose = Pose::normal(base);
        let mut actor = None;
        if enabled && !base.is_empty() {
            let entry = placement.entry.take();
            let direct = placement.direct.take() || (primary && state.wm.slide.moving_space());
            if (home || waiting || overview)
                && reveal.is_none()
                && !scene.windows.contains_key(&id.0)
            {
                continue;
            }
            if overview {
                let Some(rect) = state.transitions.overview(id) else {
                    scene.windows.remove(&id.0);
                    continue;
                };
                pose = Pose::preview(window, rect);
                if let Some(y) = reveal {
                    let fraction =
                        (f64::from(y) / f64::from(page.viewport.size.h.max(1))).clamp(0.0, 1.0);
                    pose = pose.between(Pose::normal(base), fraction);
                }
            } else if home {
                pose = Pose::anchor(base, state.transitions.shelf(id));
            }
            let current = scene.windows.entry(id.0).or_insert_with(|| Actor {
                window: window.clone(),
                area: base,
                depth,
                flight: Flight::new(match entry {
                    Some(Entry::Open(rect)) => Pose::anchor(base, rect),
                    Some(Entry::Preview(rect)) => Pose::preview(window, rect),
                    None => pose,
                }),
                surfaces: Vec::new(),
                decorated: false,
                from_shelf: matches!(entry, Some(Entry::Open(Some(_)))),
            });
            if waiting || state.frame_input.holding(window) {
                pose = current.flight.hold();
            } else if direct || reveal.is_some() {
                current.flight = Flight::new(pose);
            } else {
                let spring = placement
                    .layout_slot()
                    .map_or(spring, |slot| slot.spring(spring));
                pose = current.flight.sample(pose, now, spring);
            }
            if overview {
                state.transitions.reveal.set(f64::from(pose.decoration));
            }
            current.area = base;
            current.depth = depth;
            current.surfaces.clear();
            if current.flight.moving() {
                moving.set(true);
            }
            // The Shell may still display the thumbnail underneath the live surface.
            if primary
                && (current.flight.moving() || reveal.is_some())
                && let Some(rect) = state.transitions.overview(id)
            {
                slots.push(WindowElement::Solid(SolidColorRenderElement::from_buffer(
                    window
                        .user_data()
                        .get_or_insert(|| SolidColorBuffer::new((1, 1), PREVIEW_CLEAR)),
                    (rect.loc + page.viewport.loc).to_physical_precise_round(density),
                    (
                        f64::from(rect.size.w) * density,
                        f64::from(rect.size.h) * density,
                    ),
                    1.0,
                    Kind::Unspecified,
                )));
            }
            placement
                .visible
                .set((pose.rect != base).then_some(pose.rect));
            if !current.flight.moving() && !waiting && reveal.is_none() {
                current.from_shelf = false;
                if overview || home {
                    scene.windows.remove(&id.0);
                    continue;
                }
            }
            actor = Some(current);
        } else if scene.desk == page.id {
            placement.entry.set(None);
            placement.direct.set(false);
            placement.visible.set(None);
        }

        let first = elements.len();
        let stretch = scale(base, pose.rect);
        let loc = pose.rect.loc + page.offset;
        let origin = loc.to_physical_precise_round(density);
        let geometry = window.geometry();
        let mut bounds = window.bbox_with_popups();
        bounds.loc -= geometry.loc;
        bounds = bounds.to_f64().upscale(stretch).to_i32_round();
        bounds.loc += loc;
        if bounds.overlaps(page.viewport) || actor.as_ref().is_some_and(|a| a.from_shelf) {
            let clients = window.render_elements::<WaylandSurfaceRenderElement<R>>(
                renderer,
                (loc - geometry.loc).to_physical_precise_round(density),
                density.into(),
                pose.alpha,
            );
            for client in clients {
                if let Some(actor) = actor.as_mut()
                    && !overview
                    && pose.alpha > 0.0
                    && actor.surfaces.len() < 32
                    && let WaylandSurfaceTexture::Texture(texture) = client.texture()
                    && let Some(UnderlyingStorage::Wayland(buffer)) =
                        client.underlying_storage(renderer)
                {
                    actor.surfaces.push(Surface {
                        id: client.id().clone(),
                        texture: texture.clone(),
                        _buffer: buffer.clone(),
                        transform: client.transform(),
                        src: client.src().to_logical(
                            1.0,
                            client.transform(),
                            &texture.size().to_f64(),
                        ),
                        offset: (client.geometry(density.into()).loc - origin)
                            .to_f64()
                            .to_logical(density),
                        size: client.view().dst,
                        alpha: client.alpha() / pose.alpha,
                    });
                }
                elements.push(WindowElement::Content(RescaleRenderElement::from_element(
                    client, origin, stretch,
                )));
            }
        }
        if fullscreen.is_some() && !overview {
            let mut buffers = output
                .user_data()
                .get_or_insert(RefCell::<SceneBuffers>::default)
                .borrow_mut();
            buffers
                .fullscreen
                .update(pose.rect.size, [0.0, 0.0, 0.0, 1.0]);
            elements.push(WindowElement::Solid(SolidColorRenderElement::from_buffer(
                &buffers.fullscreen,
                origin,
                density,
                pose.alpha,
                Kind::Unspecified,
            )));
            if let Some(actor) = actor {
                actor.decorated = false;
                if shelf && (actor.from_shelf || home) {
                    over_shelf.push(first..elements.len());
                }
            }
            break;
        }
        let frame = Rectangle::new(
            (loc.x - PAD, loc.y - HEIGHT - PAD).into(),
            (
                pose.rect.size.w + 2 * PAD,
                pose.rect.size.h + HEIGHT + 2 * PAD,
            )
                .into(),
        );
        if frame.overlaps(page.viewport) || actor.as_ref().is_some_and(|a| a.from_shelf) {
            let mut area = Rectangle::new(loc, base.size);
            area.size.w = area.size.w.min(page.viewport.size.w);
            let frame = state
                .window_frame(renderer, window, area, appearance, pose.decoration)
                .map_err(Error::Rendering)?;
            if let Some(actor) = actor {
                actor.decorated = !frame.is_empty();
                if shelf && (actor.from_shelf || home) {
                    over_shelf.push(first..elements.len() + frame.len());
                }
            }
            frames(elements, frame, origin, density, stretch);
        }
    }
    elements.extend(slots);
    Ok(over_shelf)
}
