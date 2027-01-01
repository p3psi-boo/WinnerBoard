use std::f64::consts::PI;

use pangocairo::cairo::{Context, Format, ImageSurface};
use smithay::{
    backend::renderer::element::memory::MemoryRenderBuffer,
    desktop::Window,
    input::keyboard::Keysym,
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::{Logical, Point, Rectangle},
};

use crate::{
    State,
    desktop::Appearance,
    frame::{self, HEIGHT},
    wm::Placement,
};

const WIDTH: i32 = 238;
const MARGIN: i32 = 8;

#[derive(Clone, Copy)]
enum Item {
    Minimize,
    Maximize,
    Fullscreen,
    Snap(bool),
    Ungroup,
    Close,
}

pub(crate) struct WindowMenu {
    pub window: Window,
    pub area: Rectangle<i32, Logical>,
    pub buffer: MemoryRenderBuffer,
    items: Vec<(&'static str, &'static str, Item)>,
    selected: Option<usize>,
    pressed: Option<usize>,
}

impl WindowMenu {
    fn paint(
        &self,
        Appearance {
            accent,
            dark,
            large_text,
            contrast,
            font,
            radius,
        }: Appearance,
    ) -> crate::Result<MemoryRenderBuffer> {
        let image = ImageSurface::create(Format::ARgb32, WIDTH, self.area.size.h)?;
        let ctx = Context::new(&image)?;
        let rounded = |x: f64, y: f64, w: f64, h: f64, default_radius: f64| {
            ctx.new_path();
            let r = radius.map_or(default_radius, f64::from).min(w.min(h) / 2.0);
            if r == 0.0 {
                ctx.rectangle(x, y, w, h);
                return;
            }
            ctx.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
            ctx.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
            ctx.arc(x + r, y + h - r, r, PI / 2.0, PI);
            ctx.arc(x + r, y + r, r, PI, PI * 1.5);
            ctx.close_path();
        };
        rounded(
            0.5,
            0.5,
            (WIDTH - 1) as f64,
            (self.area.size.h - 1) as f64,
            18.0,
        );
        if dark && contrast {
            ctx.set_source_rgb(0.0, 0.0, 0.0);
        } else if dark {
            ctx.set_source_rgb(0.06, 0.09, 0.16);
        } else {
            ctx.set_source_rgb(1.0, 1.0, 1.0);
        }
        ctx.fill_preserve()?;
        ctx.set_line_width(if contrast { 3.0 } else { 1.0 });
        if dark {
            ctx.set_source_rgba(1.0, 1.0, 1.0, if contrast { 1.0 } else { 0.32 });
        } else {
            ctx.set_source_rgba(0.08, 0.16, 0.25, if contrast { 1.0 } else { 0.32 });
        }
        ctx.stroke()?;
        for (index, &(label, hint, item)) in self.items.iter().enumerate() {
            let y = MARGIN + HEIGHT * index as i32;
            let selected = self.selected == Some(index);
            let close = matches!(item, Item::Close);
            if selected {
                rounded(
                    MARGIN as f64,
                    y as f64,
                    (WIDTH - 2 * MARGIN) as f64,
                    HEIGHT as f64,
                    12.0,
                );
                if dark && contrast {
                    ctx.set_source_rgb(1.0, 1.0, 1.0);
                } else if contrast {
                    ctx.set_source_rgb(0.0, 0.0, 0.0);
                } else if let Some(rgb) = accent
                    && !close
                {
                    let [r, g, b] = rgb.map(|channel| f64::from(channel) / 255.);
                    ctx.set_source_rgba(r, g, b, 0.24);
                } else if dark && close {
                    ctx.set_source_rgb(0.45, 0.11, 0.11);
                } else if dark {
                    ctx.set_source_rgb(0.05, 0.31, 0.29);
                } else if close {
                    ctx.set_source_rgb(1.0, 0.9, 0.9);
                } else {
                    ctx.set_source_rgb(0.81, 0.97, 0.95);
                }
                ctx.fill()?;
            }
            if dark && contrast && selected {
                ctx.set_source_rgb(0.0, 0.0, 0.0);
            } else if contrast && (dark || selected) {
                ctx.set_source_rgb(1.0, 1.0, 1.0);
            } else if dark && close {
                ctx.set_source_rgb(1.0, 0.79, 0.79);
            } else if dark && selected && accent.is_none() {
                ctx.set_source_rgb(0.60, 0.96, 0.89);
            } else if dark {
                ctx.set_source_rgb(0.95, 0.96, 0.98);
            } else if close {
                ctx.set_source_rgb(0.7, 0.1, 0.12);
            } else {
                ctx.set_source_rgb(0.08, 0.16, 0.25);
            }
            let width = if hint.is_empty() { WIDTH - 40 } else { 116 };
            frame::themed_label(
                &ctx,
                font,
                label,
                20,
                y,
                width,
                if large_text { 18 } else { 14 },
            );
            if !hint.is_empty() {
                if dark && !contrast {
                    ctx.set_source_rgb(0.80, 0.84, 0.88);
                } else if !contrast {
                    ctx.set_source_rgb(0.31, 0.38, 0.45);
                }
                frame::themed_label(
                    &ctx,
                    font,
                    hint,
                    138,
                    y,
                    WIDTH - 150,
                    if large_text { 15 } else { 12 },
                );
            }
        }
        ctx.status()?;
        drop(ctx);
        frame::buffer(image)
    }
}

impl State {
    pub(crate) fn open_window_menu(&mut self, window: Window, anchor: Point<i32, Logical>) {
        if !self.windows_visible() {
            return;
        }
        let Some(desk) = self.window_desk(&window) else {
            return;
        };
        let full = self.wm.is_fullscreen(&window);
        let size = if full && desk.id == self.wm.active_id() {
            self.usable_area().size
        } else {
            desk.area
        };
        let offset = desk.origin;
        let anchor = anchor - offset;
        self.prepare_menu_input();
        self.focus(Some(window.clone()));
        let mut items = vec![("Minimize", "Super+↓", Item::Minimize)];
        if self.wm.can_maximize(&window) {
            let maximized = window
                .toplevel()
                .unwrap()
                .current_state()
                .states
                .contains(xdg_toplevel::State::Maximized);
            items.push((
                if maximized { "Restore" } else { "Maximize" },
                "Super+M",
                Item::Maximize,
            ));
        }
        if full || self.wm.can_fullscreen(&window) {
            items.push((
                if full {
                    "Exit full screen"
                } else {
                    "Full screen"
                },
                "Super+F",
                Item::Fullscreen,
            ));
        }
        let snapped = self.wm.snapped(&window);
        for (right, label) in [(false, "Snap left"), (true, "Snap right")] {
            let unsnap = snapped == Some(right);
            if unsnap || self.wm.can_snap(&window, right) {
                items.push((if unsnap { "Float" } else { label }, "", Item::Snap(right)));
            }
        }
        if self
            .snap_partner(window.user_data().get::<Placement>().unwrap().id)
            .is_some()
        {
            items.push(("Ungroup", "", Item::Ungroup));
        }
        items.push(("Close", "Alt+F4", Item::Close));
        let height = items.len() as i32 * HEIGHT + 2 * MARGIN;
        let origin = (
            anchor.x.clamp(0, (size.w - WIDTH).max(0)),
            anchor.y.clamp(0, (size.h - height).max(0)),
        );
        self.menu = Some(WindowMenu {
            window,
            area: Rectangle::new(offset + Point::from(origin), (WIDTH, height).into()),
            buffer: MemoryRenderBuffer::default(),
            items,
            selected: None,
            pressed: None,
        });
        self.paint_menu();
    }

    pub(crate) fn paint_menu(&mut self) {
        let Some(menu) = &self.menu else { return };
        let Some(desk) = self.window_desk(&menu.window) else {
            self.dismiss_window_menu();
            return;
        };
        match menu.paint(self.appearance(desk.viewport.w)) {
            Ok(buffer) => self.menu.as_mut().unwrap().buffer = buffer,
            Err(error) => {
                eprintln!("Drawing window menu: {error}");
                self.menu = None;
            }
        }
        self.redraw = true;
    }

    pub(crate) fn dismiss_window_menu(&mut self) {
        self.redraw |= self.menu.take().is_some();
    }

    fn menu_item_at(&self, point: Point<f64, Logical>) -> Option<usize> {
        let menu = self.menu.as_ref()?;
        self.local_desk(point)?
            .space
            .element_location(&menu.window)?;
        let local = point.to_i32_floor() - menu.area.loc;
        let row = local.y - MARGIN;
        ((MARGIN..WIDTH - MARGIN).contains(&local.x)
            && (0..HEIGHT * menu.items.len() as i32).contains(&row))
        .then_some((row / HEIGHT) as usize)
    }

    pub(crate) fn menu_motion(&mut self, point: Point<f64, Logical>) {
        let next = self.menu_item_at(point);
        if let Some(menu) = &mut self.menu
            && menu.selected != next
        {
            menu.selected = next;
            self.paint_menu();
        }
    }

    pub(crate) fn menu_button(&mut self, point: Point<f64, Logical>, pressed: bool) {
        let target = self.menu_item_at(point);
        let Some(menu) = &mut self.menu else { return };
        if pressed {
            if target.is_none() {
                self.dismiss_window_menu();
            } else {
                menu.pressed = target;
                self.menu_motion(point);
            }
        } else if let Some(index) = target
            && menu.pressed == Some(index)
        {
            self.activate_menu(index);
        } else {
            self.dismiss_window_menu();
        }
    }

    pub(crate) fn menu_key(&mut self, key: Keysym) {
        let Some(menu) = &mut self.menu else { return };
        let count = menu.items.len();
        menu.selected = match key {
            Keysym::Up | Keysym::ISO_Left_Tab => {
                Some((menu.selected.unwrap_or(0) + count - 1) % count)
            }
            Keysym::Down | Keysym::Tab => Some(menu.selected.map_or(0, |i| (i + 1) % count)),
            Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                if let Some(index) = menu.selected {
                    return self.activate_menu(index);
                }
                Some(0)
            }
            Keysym::Escape => return self.dismiss_window_menu(),
            _ => return,
        };
        self.paint_menu();
    }

    fn activate_menu(&mut self, index: usize) {
        let Some(menu) = self.menu.take() else { return };
        self.redraw = true;
        let id = menu.window.user_data().get::<Placement>().unwrap().id;
        if !self.windows_visible() || self.focused_window_id() != Some(id) {
            return;
        }
        match menu.items[index].2 {
            Item::Minimize => self.shelf_window(id),
            Item::Maximize => self.toggle_maximize(id),
            Item::Fullscreen => self.toggle_fullscreen(id),
            Item::Snap(right) => self.snap_window(id, right),
            Item::Ungroup => self.ungroup_window(id),
            Item::Close => self.close_window(id),
        }
    }
}
