use std::{
    f64::consts::FRAC_PI_2,
    time::{Duration, Instant},
};

use pangocairo::cairo::{Context, Format, ImageSurface};
use smithay::{
    backend::renderer::element::memory::MemoryRenderBuffer,
    utils::{Logical, Point, Rectangle},
};
use winnerboard_core::{Page, WindowId};

use crate::{
    State,
    frame::{self, HEIGHT},
};

#[derive(Default)]
pub(crate) struct Shelf {
    pub(super) reveal_until: Option<Instant>,
    feedback_until: Option<Instant>,
    hover: Option<(WindowId, Option<Instant>)>,
    pub preview: Option<Preview>,
}

pub(crate) struct Preview {
    pub window: Option<WindowId>,
    pub area: Rectangle<i32, Logical>,
    pub buffer: MemoryRenderBuffer,
}

impl Shelf {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.reveal_until
            .into_iter()
            .chain(self.feedback_until)
            .chain(self.hover.and_then(|(_, deadline)| deadline))
            .min()
    }
}

impl State {
    pub(crate) fn screenshot_feedback(&mut self, saved: bool) {
        if self.lock.active() || !matches!(self.desktop.page, Page::Desktop | Page::Home) {
            return;
        }
        let title = if saved {
            "Screenshot saved to Pictures"
        } else {
            "Could not capture screen"
        };
        if let Ok(preview) = self.shelf_preview(None, title) {
            self.input.shelf.preview = Some(preview);
            self.input.shelf.hover = None;
            self.input.shelf.feedback_until = Some(Instant::now() + Duration::from_secs(3));
            self.redraw = true;
        }
    }

    pub(crate) fn update_shelf(&mut self) {
        let usable = self.usable_area();
        let pointer = self.seat.get_pointer().unwrap();
        let point =
            pointer.current_location() - (self.output.current_location() + usable.loc).to_f64();
        let now = Instant::now();
        let desktop = self.desktop.page == Page::Desktop
            && !self.lock.active()
            && !self.wm.front_fullscreen();
        let auto = desktop
            && self.desktop.settings.auto_hide_shelf
            && !self.desktop.sharing
            && self.wm.space().elements().next().is_some();
        self.input
            .shelf
            .reveal_until
            .take_if(|time| !auto || now >= *time);
        let edge = if self.desktop.shelf_hidden {
            3
        } else {
            self.wm.shelf_height
        };
        let over = self.input.pointer_active
            && Rectangle::from_size(usable.size).to_f64().contains(point)
            && point.y >= f64::from(usable.size.h - edge);
        let hidden = auto
            && self.input.shelf.reveal_until.is_none()
            && !(over && !self.frame_input.active())
            && (self.desktop.shelf_hidden
                || self.input.touches.is_empty() && self.input.buttons.is_empty());
        if hidden != self.desktop.shelf_hidden {
            self.desktop.shelf_hidden = hidden;
            self.wm.changed = true;
            self.redraw = true;
            self.recheck_pointer();
        }

        if let Some(until) = self.input.shelf.feedback_until {
            if now < until
                && !self.lock.active()
                && matches!(self.desktop.page, Page::Desktop | Page::Home)
                && self.consent.is_none()
                && self.annotation.is_none()
            {
                return;
            }
            self.input.shelf.feedback_until = None;
            self.input.shelf.preview = None;
            self.redraw = true;
        }
        let target = if desktop
            && over
            && !hidden
            && self.desktop.keyboard_height == 0
            && self.consent.is_none()
            && self.menu.is_none()
            && !self.frame_input.active()
            && self.input.buttons.is_empty()
            && !pointer.is_grabbed()
            && !self.desktop.sharing
        {
            self.transitions
                .shelf_at(point)
                .filter(|id| self.switchable_windows().any(|w| w == *id))
        } else {
            None
        };
        if target != self.input.shelf.hover.map(|(id, _)| id) {
            self.redraw |= self.input.shelf.preview.take().is_some();
            self.input.shelf.hover = target.map(|id| (id, Some(now + Duration::from_millis(350))));
        }
        if let Some((id, deadline)) = &mut self.input.shelf.hover
            && deadline.take_if(|time| now >= *time).is_some()
        {
            let id = *id;
            self.input.shelf.preview = self
                .toplevels
                .title(id)
                .and_then(|title| self.shelf_preview(Some(id), &title).ok());
            self.redraw = true;
        }
    }

    fn shelf_preview(&self, window: Option<WindowId>, title: &str) -> crate::Result<Preview> {
        let usable = self.usable_area();
        let theme = self.appearance(usable.size.w);
        let width = (if window.is_some() { 256 } else { 320 }).min(usable.size.w - 16);
        let bottom = usable.size.h - self.wm.shelf_height;
        let height = if window.is_some() && self.desktop.previews {
            188.min(bottom - 8).max(HEIGHT)
        } else {
            HEIGHT
        };
        let center = window
            .and_then(|id| self.transitions.shelf(id))
            .map_or(usable.size.w / 2, |icon| icon.loc.x + icon.size.w / 2);
        let x = (center - width / 2).clamp(8, usable.size.w - 8 - width);
        let area = Rectangle::new(
            usable.loc + Point::from((x, bottom - height)),
            (width, height).into(),
        );
        let image = ImageSurface::create(Format::ARgb32, width, height)?;
        let ctx = Context::new(&image)?;
        let r = f64::from(theme.radius.unwrap_or(16)).min(f64::from(height) / 2.0);
        let (w, h) = (f64::from(width), f64::from(height));
        for (x, y, start) in [
            (w - r, r, -1.),
            (w - r, h - r, 0.),
            (r, h - r, 1.),
            (r, r, 2.),
        ] {
            ctx.arc(x, y, r, start * FRAC_PI_2, (start + 1.) * FRAC_PI_2);
        }
        ctx.close_path();
        let (bg, fg) = if theme.dark { (0.09, 1.0) } else { (1.0, 0.09) };
        ctx.set_source_rgb(bg, bg, bg);
        ctx.fill_preserve()?;
        ctx.set_source_rgba(fg, fg, fg, if theme.contrast { 1.0 } else { 0.32 });
        ctx.stroke()?;
        ctx.set_source_rgb(fg, fg, fg);
        frame::themed_label(
            &ctx,
            theme.font,
            title,
            16,
            0,
            width - 32,
            if theme.large_text { 18 } else { 14 },
        );
        drop(ctx);
        Ok(Preview {
            window,
            area,
            buffer: frame::buffer(image)?,
        })
    }
}
