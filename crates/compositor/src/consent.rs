use std::{
    f64::consts::PI,
    time::{Duration, Instant},
};

use pangocairo::{
    cairo::{Context, Format, ImageSurface},
    functions::{create_layout, show_layout},
    pango::{FontDescription, SCALE, WrapMode},
};
use smithay::{
    backend::renderer::element::memory::MemoryRenderBuffer,
    input::keyboard::Keysym,
    utils::{Logical, Point, Rectangle},
};
use wayland_server::protocol::wl_surface::WlSurface;
use winnerboard_core::{Action, agent::AgentPermission, components::WidgetEffect};

use crate::{
    State,
    frame::{self, HEIGHT},
};

const PAD: i32 = 12;

pub(crate) struct Consent {
    pub(crate) action: Action,
    pub(crate) selection: Option<String>,
    pub(crate) area: Rectangle<i32, Logical>,
    pub(crate) buffer: MemoryRenderBuffer,
    pub(crate) deadline: Instant,
    pub(crate) focus: Option<WlSurface>,
    alternate: MemoryRenderBuffer,
    allow: bool,
    pressed: Option<bool>,
}

impl Consent {
    pub(crate) fn new(state: &State, action: Action) -> crate::Result<Self> {
        let (title, body) = match action {
            Action::EndSession => (
                "End desktop session?".into(),
                "Applications will close. Unsaved changes may be lost.".into(),
            ),
            Action::RecoverShell => (
                "Restart desktop shell?".into(),
                "Reload the default shell and stop sharing. Open windows will stay in place."
                    .into(),
            ),
            Action::AcceptAgent(id) => {
                let agent = state
                    .desktop
                    .agent
                    .as_ref()
                    .filter(|a| a.id == id && !a.allowed)
                    .ok_or("No pending agent request")?;
                let mut grants = Vec::new();
                for permission in &agent.permissions {
                    grants.push(match permission {
                        AgentPermission::Commands => "List commands in Launcher",
                        AgentPermission::Selection => "Receive text you confirm each time",
                        AgentPermission::Status => "Read battery and network status",
                        AgentPermission::Desks => "Read and switch desks",
                        AgentPermission::Windows => "Read titles and focus windows",
                        AgentPermission::Display => "Create virtual displays",
                        AgentPermission::Tasks => "Publish tasks and request decisions",
                    });
                }
                (
                    format!("Allow local agent (PID {})?", agent.pid),
                    grants.join("\n"),
                )
            }
            Action::AnswerAgent {
                connection,
                id,
                approved: true,
            } => {
                let agent = state
                    .desktop
                    .agent
                    .as_ref()
                    .filter(|a| {
                        a.id == connection
                            && a.allowed
                            && a.permissions.contains(&AgentPermission::Tasks)
                    })
                    .ok_or("No authorized agent")?;
                let prompt = state
                    .desktop
                    .agent_prompt
                    .as_ref()
                    .filter(|p| p.id == id)
                    .ok_or("No pending agent decision")?;
                (
                    format!("Reply yes to agent (PID {})?", agent.pid),
                    prompt.prompt.clone(),
                )
            }
            Action::ShareNotification { connection, id } => {
                let text = state
                    .agent_selection(connection, id)
                    .ok_or("No selected text")?;
                let pid = state
                    .desktop
                    .agent
                    .as_ref()
                    .ok_or("Agent disconnected")?
                    .pid;
                (
                    format!("Send this text to agent (PID {pid})?"),
                    text.to_owned(),
                )
            }
            Action::SendClipboard => (
                "Allow remote access?".into(),
                "Send your copied text to the remote client once.".into(),
            ),
            Action::ClipboardHistory(true) => (
                "Enable clipboard history?".into(),
                "Keep the last five copied texts in memory for this session. Locking or sharing your screen clears them.".into(),
            ),
            Action::PressWidget(ref press) => {
                let detail = match state.widget_effect(press) {
                    Some(WidgetEffect::Fetch) => "Read the configured HTTPS data source once.",
                    Some(WidgetEffect::Mute) => "Mute system audio.",
                    Some(WidgetEffect::Unmute) => "Unmute system audio.",
                    _ => return Err("No pending widget permission".into()),
                };
                (
                    "Allow widget action?".into(),
                    format!("{}\n{detail}", press.id),
                )
            }
            Action::ReceiveClipboard => (
                "Allow remote access?".into(),
                "Let the remote client replace your clipboard with its text once.".into(),
            ),
            Action::Screenshot { target, annotate } => {
                use winnerboard_core::CaptureTarget;
                let source = match target {
                    CaptureTarget::Screen => "Capture this display once",
                    CaptureTarget::Area => "Capture this display once and select an area",
                    CaptureTarget::Window(_) => "Capture the active window once",
                };
                let destination = if annotate { "Open in WinnerBoard Ink." } else { "Save a PNG in Pictures." };
                ("Allow screen capture?".into(), format!("{source}.\n{destination}"))
            }
            _ => return Err("Unsupported consent request".into()),
        };
        let usable = state.usable_area();
        let output = usable.size;
        let width = (output.w - 16).min(460);
        if width < 2 * HEIGHT + 3 * PAD {
            return Err("Display too narrow for consent".into());
        }
        let appearance = state.appearance(output.w);
        let contrast = appearance.contrast;
        let size = if appearance.large_text { 19 } else { 15 };
        let measure = Context::new(&ImageSurface::create(Format::ARgb32, 1, 1)?)?;
        let heading = create_layout(&measure);
        heading.set_text(&title);
        let details = create_layout(&measure);
        details.set_text(&body);
        details.set_width((width - 2 * PAD) * SCALE);
        details.set_wrap(WrapMode::WordChar);
        let mut font = FontDescription::from_string("Sans");
        let mut bold = FontDescription::from_string("Sans Bold");
        let mut pixels = size;
        let height = loop {
            bold.set_absolute_size(((pixels + 2) * SCALE) as f64);
            heading.set_font_description(Some(&bold));
            font.set_absolute_size((pixels * SCALE) as f64);
            details.set_font_description(Some(&font));
            let height = heading.pixel_size().1 + details.pixel_size().1 + HEIGHT + 3 * PAD + 4;
            if heading.pixel_size().0 <= width - 2 * PAD && height <= output.h - 8 {
                break height;
            }
            pixels -= 1;
            if pixels < 11 {
                return Err("Consent text does not fit".into());
            }
        };
        let area = Rectangle::new(
            state.output.current_location()
                + usable.loc
                + Point::from(((output.w - width) / 2, (output.h - height) / 2)),
            (width, height).into(),
        );
        let paint = |allow: bool| -> crate::Result<MemoryRenderBuffer> {
            let image = ImageSurface::create(Format::ARgb32, width, height)?;
            let ctx = Context::new(&image)?;
            let rounded = |w: i32, h: i32, r: f64| {
                let (w, h) = (w as f64, h as f64);
                ctx.new_path();
                ctx.arc(w - r, r, r, -PI / 2., 0.);
                ctx.arc(w - r, h - r, r, 0., PI / 2.);
                ctx.arc(r, h - r, r, PI / 2., PI);
                ctx.arc(r, r, r, PI, 1.5 * PI);
                ctx.close_path();
            };
            let paper = || {
                if appearance.dark {
                    ctx.set_source_rgb(0.06, 0.09, 0.16);
                } else {
                    ctx.set_source_rgb(1., 1., 1.);
                }
            };
            let ink = || {
                if appearance.dark {
                    ctx.set_source_rgb(1., 1., 1.)
                } else if contrast {
                    ctx.set_source_rgb(0., 0., 0.)
                } else {
                    ctx.set_source_rgb(0.08, 0.16, 0.25)
                }
            };
            rounded(width, height, 18.);
            paper();
            ctx.fill()?;
            ink();
            ctx.move_to(PAD as f64, PAD as f64);
            show_layout(&ctx, &heading);
            ctx.move_to(PAD as f64, (PAD + heading.pixel_size().1 + 4) as f64);
            show_layout(&ctx, &details);
            let accept = match action {
                Action::EndSession => "End",
                Action::RecoverShell => "Restart",
                _ => "Allow",
            };
            for (confirm, label) in [(false, "Cancel"), (true, accept)] {
                let button = Self::button(area, confirm);
                let offset = button.loc - area.loc;
                ctx.save()?;
                ctx.translate(offset.x as f64, offset.y as f64);
                rounded(button.size.w, HEIGHT, 12.);
                ink();
                if allow == confirm {
                    ctx.fill()?;
                    paper();
                } else {
                    ctx.set_line_width(if contrast { 3. } else { 1. });
                    ctx.stroke()?;
                }
                frame::label(&ctx, label, 0, 0, button.size.w, size);
                ctx.restore()?;
            }
            ctx.status()?;
            drop(ctx);
            frame::buffer(image)
        };
        Ok(Self {
            selection: matches!(action, Action::ShareNotification { .. }).then_some(body),
            area,
            buffer: paint(false)?,
            alternate: paint(true)?,
            action,
            focus: state.seat.get_keyboard().unwrap().current_focus(),
            deadline: Instant::now() + Duration::from_secs(30),
            allow: false,
            pressed: None,
        })
    }

    fn button(area: Rectangle<i32, Logical>, confirm: bool) -> Rectangle<i32, Logical> {
        let width = (area.size.w - 3 * PAD) / 2;
        let x = if confirm {
            area.size.w - PAD - width
        } else {
            PAD
        };
        Rectangle::new(
            area.loc + Point::from((x, area.size.h - PAD - HEIGHT)),
            (width, HEIGHT).into(),
        )
    }

    fn hit(&self, point: Point<f64, Logical>) -> Option<bool> {
        let point = point.to_i32_floor();
        if !self.area.contains(point) || Self::button(self.area, false).contains(point) {
            Some(false)
        } else {
            Self::button(self.area, true)
                .contains(point)
                .then_some(true)
        }
    }

    pub(crate) fn press(&mut self, point: Point<f64, Logical>) {
        self.pressed = self.hit(point);
    }

    pub(crate) fn release(&mut self, point: Point<f64, Logical>) -> Option<bool> {
        let pressed = self.pressed.take();
        match self.hit(point) {
            Some(true) if pressed == Some(true) => Some(Instant::now() < self.deadline),
            Some(false) => Some(false),
            _ => None,
        }
    }

    pub(crate) fn key(&mut self, key: Keysym) -> Option<bool> {
        match key {
            Keysym::Tab
            | Keysym::ISO_Left_Tab
            | Keysym::Left
            | Keysym::Right
            | Keysym::Up
            | Keysym::Down => {
                self.pressed = None;
                self.allow = !self.allow;
                std::mem::swap(&mut self.buffer, &mut self.alternate);
                None
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                Some(self.allow && Instant::now() < self.deadline)
            }
            Keysym::Escape => Some(false),
            _ => None,
        }
    }
}
