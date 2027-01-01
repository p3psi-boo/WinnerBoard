mod agent;
mod animation;
mod buffers;
mod capture;
mod clients;
mod clipboard;
mod consent;
mod desktop;
#[cfg(feature = "tty")]
mod devices;
mod display;
mod extensions;
mod frame;
mod icon;
mod idle;
mod input;
mod interactive;
mod lock;
mod login;
mod menu;
mod metrics;
mod occlusion;
mod output_management;
mod outputs;
mod power;
mod protocol;
mod remote;
mod sandbox;
mod session;
mod timing;
mod toplevels;
#[cfg(feature = "tty")]
mod tty;
mod wm;
mod workspace;
mod x11;

use std::{
    env,
    os::{fd::AsFd, unix::net::UnixStream},
    path::PathBuf,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use smithay::{
    desktop::{PopupManager, layer_map_for_output},
    input::{Seat, SeatState},
    output::Output,
    reexports::{
        calloop::{
            EventLoop, Interest, Mode, PostAction, channel, generic::Generic, ping::make_ping,
        },
        wayland_server::{Display, DisplayHandle, backend::ClientData},
    },
    utils::{Logical, Physical, Rectangle, Size},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        output::OutputManagerState,
        security_context::SecurityContext,
        selection::data_device::DataDeviceState,
        shell::{wlr_layer::WlrLayerShellState, xdg::XdgShellState},
        shm::ShmState,
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
    },
};

use clients::{Role, Shell};
use display::Backend;
use input::Input;
use signal_hook::{
    consts::{SIGINT, SIGTERM, SIGUSR1},
    low_level::pipe,
};
use winnerboard_core::{DeviceMode, DisplayId};
use wm::WindowManager;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
struct Client {
    compositor: CompositorClientState,
    role: Role,
    context: Option<Arc<SecurityContext>>,
}

impl ClientData for Client {}

struct State {
    handle: DisplayHandle,
    graphics: display::Graphics,
    compositor: CompositorState,
    buffers: buffers::Buffers,
    timing: timing::Timing,
    power: power::Power,
    shm: ShmState,
    xdg: XdgShellState,
    layers: WlrLayerShellState,
    popups: PopupManager,
    data_device: DataDeviceState,
    data_control: clipboard::DataControl,
    sandbox: sandbox::Sandbox,
    seats: SeatState<Self>,
    seat: Seat<Self>,
    output: Output,
    extra: outputs::Extra,
    extensions: extensions::Extensions,
    idle: idle::Idle,
    metrics: metrics::Metrics,
    agent: Option<agent::Agent>,
    consent: Option<consent::Consent>,
    consent_ready: bool,
    #[cfg(feature = "tty")]
    consent_pen: bool,
    component_dir: Option<PathBuf>,
    companion: Option<protocol::Companion>,
    socket_name: std::ffi::OsString,
    annotation: Option<desktop::Annotation>,
    screenshot_result: channel::Sender<bool>,
    private_frame: Option<u32>,
    hub_config: Option<PathBuf>,
    contacts: Option<PathBuf>,
    remote: Option<remote::Remote>,
    clipboard: clipboard::Clipboard,
    x11: Option<x11::X11>,
    x11_starting: bool,
    restore_windows: Vec<winnerboard_session::SavedWindow>,
    sessions: session::Sessions,
    suspend_pending: bool,
    wm: WindowManager,
    workspaces: workspace::Workspaces,
    toplevels: toplevels::Toplevels,
    output_management: output_management::OutputManagement,
    capture: capture::Capture,
    desktop: winnerboard_core::Desktop,
    catalog: Vec<winnerboard_core::App>,
    launch_counts: std::collections::BTreeMap<String, u32>,
    library: winnerboard_session::persistence::Library,
    transitions: animation::Transitions,
    panel_clip: Option<Vec<Rectangle<i32, Logical>>>,
    home: bool,
    pointer_profiles: std::collections::BTreeMap<String, winnerboard_core::PointerOptions>,
    writer: Option<winnerboard_session::persistence::Writer>,
    service: Option<desktop::Service>,
    lock: lock::Lock,
    locker: Option<PathBuf>,
    locker_running: bool,
    lock_requested: bool,
    shell_exited: bool,
    shell_in_flight: Option<u64>,
    reload_shell: bool,
    recovery_requested: bool,
    input: Input,
    frame_input: interactive::Interaction,
    menu: Option<menu::WindowMenu>,
    icons: icon::Icons,
    cursor: Option<display::Cursor>,
    #[cfg(feature = "tty")]
    tablet: devices::Tablet,
    redraw: bool,
    primary_pending: bool,
    running: bool,
}

fn valid_size(size: Size<i32, Physical>) -> bool {
    (320..=4096).contains(&size.w) && (240..=4096).contains(&size.h)
}

fn dimensions(value: std::ffi::OsString) -> Result<Size<i32, Physical>> {
    let (w, h) = value
        .to_str()
        .and_then(|s| s.split_once('x'))
        .ok_or("expected WIDTHxHEIGHT")?;
    let size = (w.parse::<i32>()?, h.parse::<i32>()?).into();
    if !valid_size(size) {
        return Err("virtual display size must be within 320x240 and 4096x4096".into());
    }
    Ok(size)
}

fn display_id(value: std::ffi::OsString) -> Result<DisplayId> {
    Ok(DisplayId(
        value
            .to_str()
            .and_then(|s| s.strip_prefix("WB-"))
            .ok_or("expected WB-N")?
            .parse()?,
    ))
}

impl State {
    fn refresh_limit(&self, primary: bool) -> i32 {
        if primary
            && self.desktop.settings.device_mode == DeviceMode::Paper
            && !self.lock.active()
            && !self.lock_requested
            && !self.locker_running
            && self.consent.is_none()
        {
            15_000
        } else if self.desktop.constrained || self.desktop.system.power_saver == Some(true) {
            if self.idle.last_activity.elapsed() < Duration::from_secs(1) {
                60_000
            } else {
                30_000
            }
        } else {
            i32::MAX
        }
    }

    fn x11_ready(&mut self, x11: x11::X11) {
        self.x11_starting = false;
        self.x11 = Some(x11);
    }

    fn x11_exited(&mut self) {
        self.x11_starting = false;
        self.x11 = None;
        self.desktop.message = Some("X11 compatibility unavailable".into());
        self.wm.changed = true;
    }
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let mut headless = false;
    let mut tty = false;
    let mut renderer = None;
    let mut gpu = None;
    let mut drm_device = None;
    let mut bundle = None;
    let mut fallback = None;
    let mut size = None;
    let mut locker = None;
    let mut launch = false;
    let mut previews = false;
    let mut annotations = false;
    let mut watch_shell = false;
    let mut allow_documents = false;
    let mut allow_system = false;
    let mut hub_config = None;
    let mut contacts = None;
    let mut handwriting = None;
    let mut allow_network = false;
    let mut metrics = false;
    let mut xwayland = false;
    let mut extended = Vec::new();
    let mut scale = None;
    let mut rotation = None;
    let mut cutouts = Vec::new();
    let mut rdp = false;
    let mut rdp_session = false;
    let mut agent_socket = None;
    let mut agent_permissions = None;
    let mut component_dir = None;
    let mut rdp_outputs = Vec::new();
    let mut rdp_input = None;
    let mut rdp_audio = None;
    let mut rdp_clipboard = false;
    let mut rdp_avc = false;
    let mut rdp_encoder = None;
    let mut rdp_encode_device = None;
    let mut clients = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{} requires a value", arg.display()))
        };
        match arg.to_str() {
            Some("--headless") => headless = true,
            Some("--tty") => tty = true,
            Some("--renderer") if renderer.is_none() => {
                renderer = Some(value()?.to_str().ok_or("invalid renderer")?.parse()?);
            }
            Some("--gpu") if gpu.is_none() => {
                let path = value()?;
                if !winnerboard_graphics::device_path(
                    path.to_str().unwrap_or_default(),
                    "/dev/dri/renderD",
                ) {
                    return Err("expected --gpu /dev/dri/renderD<number>".into());
                }
                gpu = Some(PathBuf::from(path));
            }
            Some("--drm-device") if drm_device.is_none() => {
                let path = value()?;
                if !winnerboard_graphics::device_path(
                    path.to_str().unwrap_or_default(),
                    "/dev/dri/card",
                ) {
                    return Err("expected --drm-device /dev/dri/card<number>".into());
                }
                drm_device = Some(PathBuf::from(path));
            }
            Some("--allow-launch") => launch = true,
            Some("--allow-documents") => allow_documents = true,
            Some("--allow-system") => allow_system = true,
            Some("--hub-config") => hub_config = Some(PathBuf::from(value()?)),
            Some("--contacts") => contacts = Some(PathBuf::from(value()?)),
            Some("--allow-network") => allow_network = true,
            Some("--components") => component_dir = Some(PathBuf::from(value()?)),
            Some("--agent-socket") => {
                agent_socket = Some(value()?.into_string().map_err(|_| "invalid agent socket")?)
            }
            Some("--agent-permissions") => {
                agent_permissions = Some(
                    value()?
                        .into_string()
                        .map_err(|_| "invalid agent permissions")?,
                )
            }
            Some("--metrics") => metrics = true,
            Some("--xwayland") => xwayland = true,
            Some("--extend") => extended.push(dimensions(value()?)?),
            Some("--cutout") => cutouts.push(occlusion::parse(
                value()?.to_str().ok_or("expected X,Y,WIDTH,HEIGHT")?,
            )?),
            Some("--scale") => {
                scale = Some(value()?.to_str().ok_or("expected scale percent")?.parse()?)
            }
            Some("--rotate") => {
                rotation = Some(
                    value()?
                        .to_str()
                        .ok_or("expected rotation in degrees")?
                        .parse()?,
                )
            }
            Some("--rdp") => rdp = true,
            Some("--rdp-session") => rdp_session = true,
            Some("--rdp-output") if rdp_outputs.is_empty() => {
                for name in value()?.to_str().ok_or("expected WB-N")?.split(',') {
                    rdp_outputs.push(display_id(name.into())?);
                }
            }
            Some("--rdp-clipboard") => rdp_clipboard = true,
            Some("--rdp-avc") => rdp_avc = true,
            Some("--rdp-encoder") if rdp_encoder.is_none() => {
                rdp_encoder = Some(value()?.into_string().map_err(|_| "invalid encoder")?);
            }
            Some("--rdp-encode-device") if rdp_encode_device.is_none() => {
                rdp_encode_device = Some(
                    value()?
                        .into_string()
                        .map_err(|_| "invalid encode device")?,
                );
            }
            Some("--rdp-audio") => rdp_audio = Some(value()?),
            Some("--rdp-input") => {
                rdp_input = Some(value()?.into_string().map_err(|_| "invalid input grants")?)
            }
            Some("--allow-previews") => previews = true,
            Some("--allow-annotations") => annotations = true,
            Some("--watch-shell") => watch_shell = true,
            Some("--locker") => locker = Some(PathBuf::from(value()?)),
            Some("--shell") => bundle = Some(PathBuf::from(value()?)),
            Some("--fallback-shell") => fallback = Some(PathBuf::from(value()?)),
            Some("--handwriting") => handwriting = Some(PathBuf::from(value()?)),
            Some("--input-method") => clients.push((Role::InputMethod, value()?)),
            Some("--on-screen-keyboard") => clients.push((
                Role::Keyboard,
                env::current_exe()?
                    .with_file_name("winnerboard-keyboard")
                    .into_os_string(),
            )),
            Some("--workspace-client") => clients.push((Role::Workspace, value()?)),
            Some("--clipboard-client") => {
                if clients.iter().any(|(role, _)| *role == Role::Clipboard) {
                    return Err("Select a single --clipboard-client".into());
                }
                clients.push((Role::Clipboard, value()?));
            }
            Some("--output-manager") => clients.push((Role::OutputManager, value()?)),
            Some("--power-client") => clients.push((Role::PowerManager, value()?)),
            Some("--capture-client") => clients.push((Role::Capture, value()?)),
            Some("--capture-output") => {
                clients.push((Role::CaptureOutput(display_id(value()?)?), value()?))
            }
            Some("--size") => size = Some(dimensions(value()?)?),
            Some("--help") => {
                println!(
                    "winnerboard [--metrics] [--renderer auto|vulkan|gles|software] [--gpu /dev/dri/renderD<number>] [--tty [--drm-device /dev/dri/card<number>] [--power-client PROGRAM] | --headless [--size WIDTHxHEIGHT] [--output-manager PROGRAM]] [--extend WIDTHxHEIGHT] [--cutout X,Y,WIDTH,HEIGHT] [--scale PERCENT] [--rotate DEGREES] [--capture-client PROGRAM | --capture-output WB-N PROGRAM] [--rdp [--rdp-output WB-N[,...]] [--rdp-session] [--rdp-input keyboard,pointer,touch,pen,resize] [--rdp-avc [--rdp-encoder auto|nvenc|vaapi|software] [--rdp-encode-device <ordinal|/dev/dri/renderD<number>>]] [--rdp-clipboard] [--rdp-audio NAME.monitor]] [--shell BUNDLE.pkb [--watch-shell] [--allow-launch] [--allow-previews] [--allow-annotations] [--allow-system] [--allow-documents] [--contacts FILE] [--hub-config FILE] [--components DIRECTORY] [--allow-network] [--agent-socket NAME --agent-permissions status,windows,desks,display,tasks,commands,selection] [--fallback-shell DEFAULT.pkb]] [--xwayland] [--input-method PROGRAM] [--on-screen-keyboard [--handwriting PROGRAM]] [--workspace-client PROGRAM] [--clipboard-client PROGRAM] [--locker PROGRAM]"
                );
                return Ok(());
            }
            _ => return Err(format!("Unknown argument: {}", arg.display()).into()),
        }
    }

    if !tty && drm_device.is_some() {
        return Err("--drm-device requires --tty".into());
    }
    let encoder = winnerboard_core::RdpEncoder::parse(rdp_avc, rdp_encoder, rdp_encode_device)?;
    if headless && tty {
        return Err("--tty and --headless are mutually exclusive".into());
    }
    if !tty && clients.iter().any(|(role, _)| *role == Role::PowerManager) {
        return Err("--power-client requires --tty".into());
    }
    let count = |role| clients.iter().filter(|(r, _)| *r == role).count();
    if count(Role::Keyboard) > 1 || count(Role::InputMethod) > 1 {
        return Err("Select at most one input method and one on-screen keyboard".into());
    }
    let companion = count(Role::Keyboard) == 1 && count(Role::InputMethod) == 1;
    if handwriting
        .as_ref()
        .is_some_and(|path| !path.is_absolute() || companion || count(Role::Keyboard) != 1)
    {
        return Err("--handwriting requires an absolute program path and --on-screen-keyboard without --input-method".into());
    }
    if !headless && (size.is_some() || clients.iter().any(|(role, _)| *role == Role::OutputManager))
    {
        return Err("--size and --output-manager require --headless".into());
    }
    let capture = rdp
        || clients
            .iter()
            .any(|(role, _)| matches!(role, Role::Capture | Role::CaptureOutput(_)));
    if !rdp
        && (rdp_input.is_some()
            || !rdp_outputs.is_empty()
            || rdp_audio.is_some()
            || rdp_clipboard
            || rdp_avc)
    {
        return Err("RDP permissions require --rdp".into());
    }
    if rdp_outputs.is_empty() {
        rdp_outputs.push(DisplayId(1));
    }
    let explicit_display = [size.is_some(), scale.is_some(), rotation.is_some()];
    let scale = scale.unwrap_or(100);
    let rotation = rotation.unwrap_or(0);
    if rdp_outputs.len() > 1
        && (!rdp_session
            || scale != 100
            || rotation != 0
            || !rdp_avc
                && rdp_input
                    .as_deref()
                    .is_some_and(|v| v.split(',').any(|s| s == "resize")))
    {
        return Err("Multiple RDP outputs require a dedicated login at 100% without rotation; resize requires --rdp-avc".into());
    }
    if rdp_session
        && (!headless
            || !rdp
            || bundle.is_none()
            || !rdp_input.as_deref().is_some_and(|grants| {
                grants
                    .split(',')
                    .any(|g| matches!(g, "keyboard" | "pointer" | "touch" | "pen"))
            })
            || rdp_outputs.len() != 1 + extended.len()
            || rdp_outputs.len() > 4
            || rdp_outputs
                .iter()
                .enumerate()
                .any(|(i, id)| id.0 != i as u32 + 1)
            || !clients.is_empty()
            || rdp_clipboard
            || rdp_audio.is_some()
            || annotations
            || allow_system
            || allow_network
            || locker.is_some()
            || agent_socket.is_some())
    {
        return Err("--rdp-session requires a dedicated --headless --rdp --shell session with explicit input and no local control services".into());
    }
    if rdp_clipboard && bundle.is_none() {
        return Err("Clipboard transfers require a local --shell".into());
    }
    if annotations && !launch {
        return Err("--allow-annotations requires --allow-launch".into());
    }
    let agent = match (agent_socket, agent_permissions) {
        (Some(name), Some(grants)) => Some(agent::parse(name, &grants)?),
        (None, None) => None,
        _ => {
            return Err("Agent access requires both --agent-socket and --agent-permissions".into());
        }
    };
    if allow_network && hub_config.is_none() && component_dir.is_none() {
        return Err("Network access requires --hub-config or --components".into());
    }
    if (fallback.is_some()
        || launch
        || contacts.is_some()
        || previews
        || watch_shell
        || allow_documents
        || allow_system
        || agent.is_some()
        || component_dir.is_some()
        || hub_config.is_some())
        && bundle.is_none()
    {
        return Err("Shell permissions, fallback and hot reload require --shell".into());
    }

    let mut display = Display::<State>::new()?;
    let handle = display.handle();
    OutputManagerState::new_with_xdg_output::<State>(&handle);
    ViewporterState::new::<State>(&handle);
    protocol::init(&handle, companion);
    icon::init(&handle);
    let mut events = EventLoop::<State>::try_new()?;
    let (screenshot_result, results) = channel::channel();
    events.handle().insert_source(results, |event, _, state| {
        if let channel::Event::Msg(saved) = event {
            state.screenshot_feedback(saved);
        }
    })?;
    for signal in [SIGINT, SIGTERM, SIGUSR1] {
        let (reader, writer) = UnixStream::pair()?;
        pipe::register(signal, writer)?;
        events.handle().insert_source(
            Generic::new(reader, Interest::READ, Mode::Level),
            move |_, socket, state| {
                use std::io::Read;
                let mut reader = &**socket;
                reader.read_exact(&mut [0])?;
                if signal == SIGUSR1 {
                    state.metrics.report();
                } else {
                    state.running = false;
                }
                Ok(PostAction::Continue)
            },
        )?;
    }
    let graphics = display::Graphics::new(winnerboard_graphics::Options {
        renderer: renderer.unwrap_or_default(),
        gpu,
    });
    let (mut backend, output, kind) = Backend::init(
        &handle,
        &events,
        headless,
        tty,
        &graphics,
        drm_device.as_deref(),
    )?;
    #[cfg(feature = "tty")]
    devices::init(&handle);
    #[cfg(not(feature = "tty"))]
    smithay::wayland::tablet_manager::TabletManagerState::new::<State>(&handle);
    if tty {
        smithay::wayland::pointer_gestures::PointerGesturesState::new::<State>(&handle);
    }
    let mut seats = SeatState::new();
    let mut seat = seats.new_wl_seat(&handle, "seat0");
    seat.add_keyboard(Default::default(), 250, 25)?;
    seat.add_pointer();
    seat.add_touch();
    let socket = ListeningSocketSource::new_auto()?;
    let socket_name = socket.socket_name().to_owned();
    let mut state = State {
        graphics,
        socket_name: socket_name.clone(),
        annotation: None,
        screenshot_result,
        private_frame: None,
        compositor: CompositorState::new::<State>(&handle),
        buffers: buffers::Buffers::new(&handle, &events, &mut backend),
        timing: timing::Timing::new(&handle),
        power: power::Power::new(&handle, tty),
        shm: ShmState::new::<State>(&handle, vec![]),
        xdg: XdgShellState::new::<State>(&handle),
        layers: WlrLayerShellState::new_with_filter::<State, _>(&handle, |client| {
            client
                .get_data::<Client>()
                .is_some_and(|data| matches!(data.role, Role::Shell | Role::Keyboard))
        }),
        popups: PopupManager::default(),
        data_device: DataDeviceState::new::<State>(&handle),
        data_control: clipboard::DataControl::new(&handle),
        sandbox: sandbox::Sandbox::new(&handle, &events),
        workspaces: workspace::Workspaces::new(&handle),
        extra: outputs::Extra::default(),
        extensions: extensions::Extensions::new(&handle),
        idle: idle::Idle::new(&handle, &events),
        metrics: metrics::Metrics::new(metrics),
        agent: None,
        consent: None,
        consent_ready: false,
        #[cfg(feature = "tty")]
        consent_pen: false,
        x11: None,
        x11_starting: xwayland,
        restore_windows: Vec::new(),
        sessions: session::Sessions::new(&handle),
        suspend_pending: false,
        remote: None,
        clipboard: clipboard::Clipboard::new(&mut events),
        toplevels: toplevels::Toplevels::new(&handle),
        output_management: output_management::OutputManagement::new(&handle, headless),
        capture: capture::Capture::new(&handle, capture, previews),
        catalog: Vec::new(),
        launch_counts: Default::default(),
        library: Default::default(),
        desktop: winnerboard_core::Desktop {
            rdp_session,
            previews,
            can_annotate: annotations,
            components_available: component_dir.is_some(),
            can_lock: locker.is_some(),
            can_search_files: allow_documents,
            can_launch: launch,
            can_network: allow_network,
            can_search_contacts: contacts.is_some(),
            can_control_system: allow_system,
            hub_available: hub_config.is_some(),
            ..Default::default()
        },
        component_dir,
        companion: None,
        panel_clip: None,
        transitions: animation::Transitions::default(),
        home: false,
        pointer_profiles: Default::default(),
        writer: None,
        service: None,
        hub_config,
        contacts,
        lock: lock::Lock::new(&handle),
        locker,
        locker_running: false,
        lock_requested: false,
        shell_exited: false,
        shell_in_flight: None,
        reload_shell: false,
        recovery_requested: false,
        handle,
        seats,
        seat,
        wm: WindowManager::new(&output, kind),
        output,
        input: Input::default(),
        frame_input: interactive::Interaction::default(),
        menu: None,
        icons: icon::Icons::default(),
        cursor: tty.then(display::Cursor::new),
        #[cfg(feature = "tty")]
        tablet: devices::Tablet::default(),
        redraw: true,
        primary_pending: false,
        running: true,
    };

    if size.is_some() || scale != 100 || rotation != 0 {
        let size = size.unwrap_or_else(|| state.output.current_mode().unwrap().size);
        state.configure_displays(
            Some(&mut backend),
            &[winnerboard_core::DisplayConfig {
                id: DisplayId(1),
                size: [size.w, size.h],
                scale,
                rotation,
                refresh: None,
                position: None,
            }],
        )?;
    }
    state.metrics.graphics = backend.diagnostics();
    if !cutouts.is_empty() {
        occlusion::install(&state.output, cutouts)?;
        state.wm.resize(&state.output, None);
        state.recheck_pointer();
    }
    if rdp_outputs.len() > 1 {
        let monitors = std::iter::once(&state.output.current_mode().unwrap().size)
            .chain(&extended)
            .map(|s| [s.w as u16, s.h as u16])
            .collect::<Vec<_>>();
        winnerboard_core::rdp_desktop_size(&monitors).ok_or("Invalid RDP desktop size")?;
        state.extra.login_monitors = rdp_outputs.len() as u32;
    }
    println!("WAYLAND_DISPLAY={}", socket_name.display());
    events.handle().insert_source(socket, |stream, _, state| {
        if let Err(error) = state
            .handle
            .insert_client(stream, Arc::new(Client::default()))
        {
            eprintln!("Wayland client: {error}");
        }
    })?;
    events.handle().insert_source(
        Generic::new(
            display.as_fd().try_clone_to_owned()?,
            Interest::READ,
            Mode::Level,
        ),
        |_, _, _| Ok(PostAction::Continue),
    )?;
    if xwayland {
        if let Err(error) = x11::X11::start(&socket_name, &events) {
            eprintln!("Xwayland unavailable: {error}");
            state.x11_exited();
        }
        while state.running && state.x11_starting {
            events.dispatch(None, &mut state)?;
            display.dispatch_clients(&mut state)?;
            display.flush_clients()?;
        }
    }
    let start_services = |state: &mut State, events: &EventLoop<'static, State>, start| {
        if state.service.is_none()
            && let Err(error) = state.start_services(events, start)
        {
            eprintln!("Desktop service unavailable: {error}");
            state.desktop.message = Some("Desktop service unavailable".into());
        }
        if state.agent.is_none()
            && let Some((name, permissions)) = &agent
            && let Err(error) = state.listen_agent(events, name, permissions)
        {
            eprintln!("Agent unavailable: {error}");
            state.desktop.message = Some("Agent unavailable".into());
        }
    };
    let start = bundle.as_ref().map(|_| state.restore_desktop());
    state.restore_outputs(&mut backend, extended, explicit_display, capture)?;
    if let Some(start) = start {
        let (failed, errors) = make_ping()?;
        events.handle().insert_source(errors, |_, _, state| {
            if state.desktop.message.as_deref() != Some("Could not save desktop") {
                state.desktop.message = Some("Could not save desktop".into());
                state.wm.changed = true;
            }
        })?;
        state.writer = winnerboard_session::persistence::Writer::start(move || failed.ping())
            .inspect_err(|error| {
                eprintln!("Desktop persistence unavailable: {error}");
                state.desktop.message = Some("Could not save desktop".into());
            })
            .ok();
        start_services(&mut state, &events, start);
    }
    for (role, program) in clients {
        if let Role::CaptureOutput(id) = role
            && id != DisplayId(1)
            && state.extra.output(id).is_none()
        {
            return Err("Unknown capture output".into());
        }
        let mut command = Command::new(program);
        if role == Role::Keyboard {
            if companion {
                state.attach_companion(&mut command, &events)?;
            } else if let Some(path) = &handwriting {
                command.arg("--handwriting").arg(path);
            }
        }
        if let Err(error) = state.launch(command, role, &events) {
            let service = match role {
                Role::InputMethod => "Input method",
                Role::Keyboard => "On-screen keyboard",
                Role::Clipboard => "Clipboard service",
                Role::PowerManager => "Display power control",
                Role::Workspace => "Workspace client",
                _ => return Err(error),
            };
            eprintln!("{service} unavailable: {error}");
            state.desktop.message = Some(format!("{service} unavailable"));
        }
    }
    if rdp {
        state.start_rdp(
            &events,
            rdp_outputs[0],
            rdp_input,
            rdp_audio,
            rdp_clipboard,
            encoder,
        )?;
    }
    let watched = bundle.as_deref().filter(|_| watch_shell);
    if let Some(path) = watched
        && let Err(error) = Shell::watch(path, &events)
    {
        eprintln!("Shell updates unavailable: {error}");
    }
    let launch_shell = |path, state: &mut State, events: &EventLoop<State>| {
        Shell::launch(path, watched, state, events)
            .inspect_err(|error| eprintln!("Shell unavailable: {error}"))
            .ok()
    };
    let mut shell = bundle
        .clone()
        .and_then(|path| launch_shell(path, &mut state, &events));
    let mut last_failure = None;
    let start = Instant::now();
    let mut next_frame = start;
    let mut save_deadline = None;
    while state.running {
        let mut timeout = if state.redraw {
            Some(Duration::ZERO)
        } else if state.primary_pending {
            Some(next_frame.saturating_duration_since(Instant::now()))
        } else {
            (shell.is_some() && state.wm.changed && !state.lock.active())
                .then(|| outputs::frame_interval(&state.output, state.refresh_limit(true)))
        };
        #[cfg(feature = "tty")]
        let flip_deadline = backend.tty().and_then(tty::Tty::flip_deadline);
        for deadline in [
            #[cfg(feature = "tty")]
            flip_deadline,
            state.extra.deadline(),
            state.transitions.overview_deadline,
            state.frame_menu_deadline(),
            state
                .remote
                .as_ref()
                .and_then(remote::Remote::resize_deadline),
            state.idle_deadline(),
            state.timing_deadline(),
            state.consent.as_ref().map(|dialog| dialog.deadline),
            state.annotation.as_ref().map(|capture| capture.deadline),
            save_deadline,
        ]
        .into_iter()
        .flatten()
        {
            let wait = deadline.saturating_duration_since(Instant::now());
            timeout = Some(timeout.map_or(wait, |frame| frame.min(wait)));
        }
        events.dispatch(timeout, &mut state)?;
        #[cfg(feature = "tty")]
        if flip_deadline.is_some_and(|time| time <= Instant::now())
            && let Some(tty) = backend.tty()
        {
            tty.recover_flips(&mut state)?;
        }
        display.dispatch_clients(&mut state)?;
        state.release_timers();
        state.fire_frame_menu();
        state.check_idle();
        if state
            .annotation
            .as_ref()
            .is_some_and(|capture| Instant::now() >= capture.deadline)
        {
            state.deliver_annotation(None);
        }
        if state.consent.as_ref().is_some_and(|dialog| {
            state.lock_requested || state.lock.active() || Instant::now() >= dialog.deadline
        }) {
            state.decide(false);
        }
        if std::mem::take(&mut state.lock_requested)
            && let Some(path) = state.locker.clone()
        {
            match state.launch(Command::new(path), Role::Locker, &events) {
                Ok(_) => state.locker_running = true,
                Err(error) => {
                    state.suspend_pending = false;
                    eprintln!("Lock client unavailable: {error}");
                }
            }
        }
        if state.suspend_pending && state.lock.confirmed() {
            state.suspend_pending = false;
            if let Some(service) = &state.service
                && service
                    .try_send(winnerboard_session::Request::Suspend)
                    .is_err()
            {
                eprintln!("Suspend unavailable");
            }
        } else if !state.locker_running {
            state.suspend_pending = false;
        }
        if state.lock.active() {
            state.annotation = None;
            state.disconnect_agent();
            state.capture.stop();
            state.capture.stop_previews();
        }
        let sharing = state.capture.active();
        let controlled = state
            .remote
            .as_ref()
            .is_some_and(|remote| remote.connection.is_some());
        if state.desktop.sharing != sharing || state.desktop.remote_control != controlled {
            if sharing || controlled {
                state.clear_clip_history();
            }
            state.desktop.sharing = sharing;
            state.desktop.remote_control = controlled;
            state.wm.changed = true;
        }
        state.apply_remote_resize(&mut backend);
        state.apply_display_action(&mut backend);
        state.apply_pending_output(&mut backend);
        state.update_shelf();
        if state.wm.changed {
            state.apply_layout_policy();
            state.sync_sessions();
            state.publish_agent();
            state.refresh_frame_hover();
            if state.desktop.settings.restore_session
                && state.writer.is_some()
                && !state.lock.active()
            {
                save_deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(750));
            }
        }
        if save_deadline.is_some_and(|time| Instant::now() >= time) {
            save_deadline = None;
            state.save_session();
        }
        state.popups.cleanup();
        layer_map_for_output(&state.output).cleanup();
        state.sync_keyboard_area();
        state.sync_companion();
        state.workspaces.sync(
            &state.handle,
            &state.wm.desks,
            &state.output,
            state.wm.active_id(),
            (
                &state.extra,
                state.desktop.settings.vertical,
                state.desktop.settings.grid,
            ),
        );
        let changed = std::mem::take(&mut state.wm.changed);
        let recover = std::mem::take(&mut state.recovery_requested) && !state.lock.active();
        let restart = state.reload_shell && !state.lock.active() && shell.is_none();
        if recover
            || restart
            || match &mut shell {
                Some(host) => state.shell_exited || !host.publish(&mut state, changed)?,
                None => false,
            }
        {
            if let Some(host) = &shell {
                events.handle().remove(host.commands);
                events.handle().remove(host.process);
            }
            state.transitions = animation::Transitions::default();
            state.set_clipboard_history(false);
            state.show_page(winnerboard_core::Page::Desktop);
            if recover && bundle.is_some() {
                start_services(&mut state, &events, desktop::ServiceStart::Reconnect);
            }
            let now = Instant::now();
            let repeated = last_failure.is_some_and(|last| now - last < Duration::from_secs(10));
            let path = if recover || restart {
                state.reload_shell = false;
                last_failure = None;
                if recover {
                    fallback.clone().or_else(|| bundle.clone())
                } else {
                    bundle.clone()
                }
            } else if repeated {
                last_failure = None;
                fallback
                    .clone()
                    .filter(|path| shell.as_ref().is_some_and(|host| host.bundle != *path))
            } else {
                last_failure = Some(now);
                shell.take().map(|host| host.bundle)
            };
            shell = path.and_then(|path| launch_shell(path, &mut state, &events));
            state.redraw = true;
        }
        let now = Instant::now();
        if state
            .transitions
            .overview_deadline
            .take_if(|deadline| now >= *deadline)
            .is_some()
        {
            state.primary_pending = true;
        }
        if std::mem::take(&mut state.redraw) {
            state.primary_pending = true;
            state.extra.request_frames(!state.lock.active());
        }
        let primary_due = state.primary_pending && now >= next_frame;
        let extra_due = state
            .extra
            .deadline()
            .is_some_and(|deadline| now >= deadline);
        if primary_due {
            let frame_interval = outputs::frame_interval(&state.output, state.refresh_limit(true));
            state.metrics.begin(now, frame_interval);
            next_frame = now + frame_interval;
            if state.wm.slide.is_animating() && state.reduce_motion() {
                state.wm.reset_slide();
            }
            state.wm.advance(
                now,
                state.theme(state.usable_area().size.w).map(|t| t.spring()),
            );
        }
        if primary_due || extra_due {
            state.wm.refresh_desks();
            state.scale_changed();
            let physical_due = state.extra.schedule_frames(now, state.refresh_limit(false));
            if primary_due || physical_due {
                backend.draw(&mut state, primary_due)?;
                state.frame(now - start, primary_due);
            }
        }
        if primary_due {
            state.metrics.end(Instant::now());
            state.primary_pending =
                state.wm.slide.is_animating() || animation::moving(&state.output);
        }
        if extra_due {
            state.draw_extra(now - start)?;
        }
        display.flush_clients()?;
    }
    state.disconnect_agent();
    state.stop_remote();
    state.metrics.report();
    state.save_session();
    if let Some(writer) = state.writer.take() {
        writer.finish()?;
    }
    Ok(())
}
