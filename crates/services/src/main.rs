mod applications;
mod audio;
mod brightness;
mod components;
mod contacts;
mod documents;
mod hub;
mod notifications;
mod status;
mod system;
mod widget;

use std::{
    env, io,
    os::{fd::AsFd, unix::net::UnixDatagram},
    sync::atomic::{AtomicBool, Ordering},
};
use winnerboard_core::{HubData, MAX_SNAPSHOT_SIZE, ServiceAccess};
use winnerboard_session::{Event, Request};

pub(crate) static ALLOW_LAUNCH: AtomicBool = AtomicBool::new(false);
pub(crate) static ALLOW_CONTACTS: AtomicBool = AtomicBool::new(false);
pub(crate) static ALLOW_SYSTEM: AtomicBool = AtomicBool::new(false);
static ALLOW_DOCUMENTS: AtomicBool = AtomicBool::new(false);
static ALLOW_HUB: AtomicBool = AtomicBool::new(false);
static ALLOW_NETWORK: AtomicBool = AtomicBool::new(false);
static RUN_WIDGETS: AtomicBool = AtomicBool::new(false);

fn main() -> io::Result<()> {
    if env::args_os().nth(1).as_deref() == Some("--render-widget".as_ref()) {
        return widget::run();
    }
    let channel = UnixDatagram::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut contact_path = None;
    let mut hub_config = None;
    let mut component_dir = None;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--allow-system") => ALLOW_SYSTEM.store(true, Ordering::Release),
            Some("--allow-launch") => ALLOW_LAUNCH.store(true, Ordering::Release),
            Some("--allow-documents") => ALLOW_DOCUMENTS.store(true, Ordering::Release),
            Some("--allow-network") => ALLOW_NETWORK.store(true, Ordering::Release),
            Some("--contacts") => {
                contact_path = Some(args.next().ok_or(io::ErrorKind::InvalidInput)?.into())
            }
            Some("--components") => {
                component_dir = Some(args.next().ok_or(io::ErrorKind::InvalidInput)?.into())
            }
            Some("--hub-config") => {
                hub_config = Some(args.next().ok_or(io::ErrorKind::InvalidInput)?.into())
            }
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    let mut applications = ALLOW_LAUNCH
        .load(Ordering::Acquire)
        .then(applications::Applications::discover);
    let notifications = notifications::start(channel.try_clone()?);
    let send = |event| channel.send(&serde_json::to_vec(&event)?);
    let mut apps = Vec::new();
    let mut size = 0;
    for app in applications
        .iter()
        .flat_map(applications::Applications::list)
    {
        let bytes = serde_json::to_vec(app)?.len() + 1;
        if size + bytes > MAX_SNAPSHOT_SIZE / 2 {
            send(Event::AppBatch(std::mem::take(&mut apps)))?;
            size = 0;
        }
        apps.push(app.clone());
        size += bytes;
    }
    send(Event::Ready {
        apps,
        notifications: notifications.is_some(),
    })?;
    status::start(channel.try_clone()?);
    let controls = status::start_controls(channel.try_clone()?);
    let components = component_dir.and_then(|path| {
        channel
            .try_clone()
            .and_then(|events| components::start(path, events, controls.clone()))
            .inspect_err(|error| eprintln!("Cannot load desktop components: {error}"))
            .ok()
    });
    let system = system::start(channel.try_clone()?)?;
    ALLOW_HUB.store(hub_config.is_some(), Ordering::Release);
    ALLOW_CONTACTS.store(contact_path.is_some(), Ordering::Release);
    let mut contacts = contact_path
        .map(|path| contacts::start(channel.try_clone()?, path))
        .transpose()?;
    let mut hub = hub_config
        .map(|path| hub::start(channel.try_clone()?, path))
        .transpose()?;
    let mut documents = ALLOW_DOCUMENTS
        .load(Ordering::Acquire)
        .then(|| documents::start(channel.try_clone()?))
        .transpose()?;
    for request in serde_json::Deserializer::from_reader(io::stdin().lock()).into_iter::<Request>()
    {
        match request? {
            Request::RunWidgets(run) => {
                if let Some(wake) = &components
                    && let Err(error) = wake.run(run)
                {
                    eprintln!("Cannot notify components: {error}");
                }
            }
            Request::DisabledComponents(ids) => {
                if let Some(wake) = &components {
                    wake.disable(ids)?;
                }
            }
            Request::PressWidget(press) => {
                if let Some(components) = &components
                    && components.press(press).is_err()
                {
                    send(Event::Error("Widget busy".into()))?;
                }
            }
            Request::Revoke(access) => match access {
                ServiceAccess::Launch => {
                    ALLOW_LAUNCH.store(false, Ordering::Release);
                    applications = None;
                }
                ServiceAccess::Documents => {
                    ALLOW_DOCUMENTS.store(false, Ordering::Release);
                    documents = None;
                }
                ServiceAccess::Contacts => {
                    ALLOW_CONTACTS.store(false, Ordering::Release);
                    contacts = None;
                }
                ServiceAccess::System => ALLOW_SYSTEM.store(false, Ordering::Release),
                ServiceAccess::Network => {
                    if ALLOW_NETWORK.swap(false, Ordering::AcqRel)
                        && let Some(hub) = &hub
                    {
                        let _ = hub.try_send(hub::Job::Refresh);
                    }
                }
                ServiceAccess::Hub => {
                    ALLOW_HUB.store(false, Ordering::Release);
                    if hub.take().is_some() {
                        send(Event::Hub(HubData::default()))?;
                    }
                }
                ServiceAccess::Annotations | ServiceAccess::Previews => {}
            },
            Request::Launch { id, pen_only } => {
                if let Some(apps) = &applications {
                    match apps.launch(&id, pen_only) {
                        Ok(()) => send(Event::Launched(id))?,
                        Err(_) => send(Event::Error("Could not open application".into()))?,
                    };
                }
            }
            Request::Dismiss(id) => {
                if let Some(notifications) = &notifications {
                    notifications.dismiss(id);
                }
            }
            Request::NotificationAction { id, key } => {
                if let Some(notifications) = &notifications {
                    notifications.invoke(id, key);
                }
            }
            request @ (Request::SearchContacts(_) | Request::Compose(_)) => {
                if let Some(queue) = &contacts {
                    let job = match request {
                        Request::SearchContacts(query) => contacts::Job::Search(query),
                        Request::Compose(id) if applications.is_some() => {
                            contacts::Job::Compose(id)
                        }
                        _ => continue,
                    };
                    if queue.try_send(job).is_err() {
                        send(Event::Error("Contacts unavailable".into()))?;
                    }
                }
            }
            request @ (Request::SearchDocuments(_)
            | Request::OpenDocument(_)
            | Request::PinDocument { .. }) => {
                if let Some(queue) = &documents {
                    let job = match request {
                        Request::SearchDocuments(query) => documents::Job::Search(query),
                        Request::PinDocument { id, pinned } => documents::Job::Pin { id, pinned },
                        Request::OpenDocument(id) if applications.is_some() => {
                            documents::Job::Open(id)
                        }
                        _ => continue,
                    };
                    if queue.try_send(job).is_err() {
                        send(Event::Error("Documents unavailable".into()))?;
                    }
                }
            }
            request @ (Request::RefreshHub | Request::ToggleDevice(_)) => {
                if let Some(hub) = &hub {
                    let job = if let Request::ToggleDevice(i) = request {
                        if !ALLOW_NETWORK.load(Ordering::Acquire) {
                            continue;
                        }
                        hub::Job::Toggle(i)
                    } else {
                        hub::Job::Refresh
                    };
                    if hub.try_send(job).is_err() {
                        send(Event::Error("Hub busy".into()))?;
                    }
                }
            }
            request @ (Request::RefreshSystem
            | Request::SetWifi(_)
            | Request::ConnectNetwork(_)
            | Request::SelectOutput(_)
            | Request::SetBluetooth(_)
            | Request::SetPowerSaver(_)
            | Request::Suspend) => {
                if ALLOW_SYSTEM.load(Ordering::Acquire) || matches!(request, Request::RefreshSystem)
                {
                    if system.try_send(request).is_err() {
                        send(Event::Error("System unavailable".into()))?;
                    }
                } else if matches!(
                    request,
                    Request::ConnectNetwork(_) | Request::SelectOutput(_)
                ) {
                    send(Event::Error("System control not permitted".into()))?;
                }
            }
            request @ (Request::SetVolume(_)
            | Request::SetMuted(_)
            | Request::SetBrightness(_)
            | Request::RefreshControls) => {
                if (ALLOW_SYSTEM.load(Ordering::Acquire)
                    || matches!(request, Request::RefreshControls))
                    && controls.try_send(request).is_err()
                {
                    send(Event::Error("Controls unavailable".into()))?;
                }
            }
        }
    }
    Ok(())
}
