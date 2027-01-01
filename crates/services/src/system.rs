use crate::{ALLOW_SYSTEM, audio};
use std::{
    collections::HashMap,
    io,
    os::unix::net::UnixDatagram,
    sync::{atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};
use winnerboard_core::SystemStatus;
use winnerboard_session::{Event, Request};
use zbus::{
    blocking::{Connection, Proxy, connection, proxy},
    proxy::CacheProperties,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue},
};

const NM: &str = "org.freedesktop.NetworkManager";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const WIFI_DEVICE: u32 = 2;
const ACTIVATING: u32 = 1;
const ACTIVATED: u32 = 2;

pub fn start(channel: UnixDatagram) -> io::Result<mpsc::SyncSender<Request>> {
    let (tx, rx) = mpsc::sync_channel(8);
    thread::Builder::new()
        .name("system-controls".into())
        .spawn(move || {
            let send = |event| channel.send(&serde_json::to_vec(&event)?);
            let mut connecting: Option<(Connection, OwnedObjectPath, Instant)> = None;
            loop {
                // Activation returns before association and DHCP finish. Keep serving controls.
                let request = if let Some((bus, path, deadline)) = &connecting {
                    if !ALLOW_SYSTEM.load(Ordering::Acquire) {
                        connecting = None;
                        continue;
                    }
                    match properties(bus, NM, path.as_str(), ACTIVE)
                        .and_then(|active| active.get_property::<u32>("State"))
                    {
                        Ok(ACTIVATING) if Instant::now() < *deadline => {
                            match rx.recv_timeout(Duration::from_millis(400)) {
                                Ok(request) => request,
                                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        state => {
                            connecting = None;
                            if !matches!(state, Ok(ACTIVATED))
                                && send(Event::Error("Wi-Fi connection failed or timed out".into()))
                                    .is_err()
                            {
                                break;
                            }
                            Request::RefreshSystem
                        }
                    }
                } else if let Ok(request) = rx.recv() {
                    request
                } else {
                    break;
                };
                if !matches!(request, Request::RefreshSystem)
                    && !ALLOW_SYSTEM.load(Ordering::Acquire)
                {
                    continue;
                }
                let bus = connection::Builder::system()
                    .and_then(|builder| builder.method_timeout(Duration::from_secs(3)).build());
                let result = match (&bus, &request) {
                    (_, Request::RefreshSystem) => Ok(()),
                    (_, Request::SelectOutput(name)) => audio::select_output(name),
                    (Ok(bus), Request::ConnectNetwork(name)) => connect(bus, name).map(|active| {
                        connecting = active.map(|path| {
                            (bus.clone(), path, Instant::now() + Duration::from_secs(30))
                        });
                    }),
                    (Ok(bus), request) => {
                        if matches!(request, Request::SetWifi(false)) {
                            connecting = None;
                        }
                        write(bus, request)
                    }
                    (Err(_), _) => Err("System bus unavailable"),
                };
                if let Err(message) = result
                    && send(Event::Error(message.into())).is_err()
                {
                    break;
                }
                let mut status = bus.as_ref().map(read).unwrap_or_default();
                if ALLOW_SYSTEM.load(Ordering::Acquire) {
                    status.outputs = audio::outputs()
                        .into_iter()
                        .map(|(name, current, _)| (name, current))
                        .collect();
                    if result.is_ok()
                        && let Request::SelectOutput(name) = request
                        && !status
                            .outputs
                            .iter()
                            .any(|(label, current)| *current && *label == name)
                        && send(Event::Error("Audio output did not change".into())).is_err()
                    {
                        break;
                    }
                }
                if !ALLOW_SYSTEM.load(Ordering::Acquire) {
                    status.networks.clear();
                    status.outputs.clear();
                }
                if send(Event::System(status)).is_err() {
                    break;
                }
            }
        })?;
    Ok(tx)
}

fn properties<'a>(
    bus: &Connection,
    service: &'static str,
    path: &'a str,
    interface: &'static str,
) -> zbus::Result<Proxy<'a>> {
    proxy::Builder::<Proxy>::new(bus)
        .destination(service)?
        .path(path)?
        .interface(interface)?
        .cache_properties(CacheProperties::No)
        .build()
}

fn wifi(bus: &Connection) -> zbus::Result<Proxy<'static>> {
    properties(bus, NM, "/org/freedesktop/NetworkManager", NM)
}

struct Network {
    name: String,
    current: bool,
    profile: OwnedObjectPath,
    device: OwnedObjectPath,
}

fn network_name(bus: &Connection, profile: &OwnedObjectPath) -> Option<String> {
    let mut settings: HashMap<String, HashMap<String, OwnedValue>> = properties(
        bus,
        NM,
        profile.as_str(),
        "org.freedesktop.NetworkManager.Settings.Connection",
    )
    .ok()?
    .call("GetSettings", &())
    .ok()?;
    let wifi = settings.get_mut("802-11-wireless")?;
    if let Some(mode) = wifi.get("mode")
        && <&str>::try_from(mode).ok()? != "infrastructure"
    {
        return None;
    }
    let name = String::from_utf8(Vec::<u8>::try_from(wifi.remove("ssid")?).ok()?).ok()?;
    (!name.trim().is_empty() && name.len() <= 32 && !name.contains(char::is_control))
        .then_some(name)
}

fn networks(manager: &Proxy<'_>) -> zbus::Result<Vec<Network>> {
    let bus = manager.connection();
    let permissions: HashMap<String, String> = manager.call("GetPermissions", &())?;
    if !permissions
        .get("org.freedesktop.NetworkManager.network-control")
        .is_some_and(|p| p == "yes")
    {
        return Ok(Vec::new());
    }
    let devices: Vec<OwnedObjectPath> = manager.call("GetDevices", &())?;
    let mut networks = Vec::new();
    for device in devices {
        let proxy = properties(
            bus,
            NM,
            device.as_str(),
            "org.freedesktop.NetworkManager.Device",
        )?;
        if proxy.get_property::<u32>("DeviceType").ok() != Some(WIFI_DEVICE) {
            continue;
        }
        let active: OwnedObjectPath = proxy.get_property("ActiveConnection")?;
        let current = if active.as_str() != "/" {
            let active = properties(bus, NM, active.as_str(), ACTIVE)?;
            if active.get_property::<u32>("State")? == ACTIVATED {
                Some(active.get_property::<OwnedObjectPath>("Connection")?)
            } else {
                None
            }
        } else {
            None
        };
        let mut profiles: Vec<OwnedObjectPath> = proxy.get_property("AvailableConnections")?;
        if let Some(profile) = &current
            && !profiles.contains(profile)
        {
            profiles.push(profile.clone());
        }
        for profile in profiles {
            if let Some(name) = network_name(bus, &profile) {
                networks.push(Network {
                    name,
                    current: current.as_ref() == Some(&profile),
                    profile,
                    device: device.clone(),
                });
            }
        }
    }
    networks.sort_by(|a, b| a.name.cmp(&b.name).then(b.current.cmp(&a.current)));
    networks.dedup_by(|a, b| a.name == b.name);
    networks.sort_by_key(|network| !network.current);
    networks.truncate(32);
    Ok(networks)
}

fn connect(bus: &Connection, name: &str) -> Result<Option<OwnedObjectPath>, &'static str> {
    let manager = wifi(bus).map_err(|_| "Wi-Fi unavailable")?;
    if manager.get_property::<bool>("WirelessEnabled").ok() != Some(true) {
        return Err("Wi-Fi unavailable or disabled");
    }
    let network = networks(&manager)
        .map_err(|_| "Wi-Fi unavailable or access denied")?
        .into_iter()
        .find(|network| network.name == name)
        .ok_or("Wi-Fi network no longer available")?;
    if network.current {
        return Ok(None);
    }
    if !ALLOW_SYSTEM.load(Ordering::Acquire) {
        return Err("System control not permitted");
    }
    manager
        .call(
            "ActivateConnection",
            &(network.profile, network.device, ObjectPath::default()),
        )
        .map(Some)
        .map_err(|_| "Wi-Fi connection denied or failed")
}

fn bluetooth(bus: &Connection) -> zbus::Result<Proxy<'static>> {
    const ADAPTER: &str = "org.bluez.Adapter1";
    let objects: zbus::fdo::ManagedObjects =
        Proxy::new(bus, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager")?
            .call("GetManagedObjects", &())?;
    let path = objects
        .into_iter()
        .filter(|(_, interfaces)| interfaces.contains_key(ADAPTER))
        .map(|(path, _)| path)
        .min_by(|a, b| a.as_str().cmp(b.as_str()))
        .ok_or_else(|| zbus::Error::Failure("Bluetooth unavailable".into()))?;
    proxy::Builder::<Proxy>::new(bus)
        .destination("org.bluez")?
        .path(path)?
        .interface(ADAPTER)?
        .cache_properties(CacheProperties::No)
        .build()
}

fn power(bus: &Connection) -> zbus::Result<(Proxy<'static>, String)> {
    const PPD: &str = "org.freedesktop.UPower.PowerProfiles";
    const LEGACY: &str = "net.hadess.PowerProfiles";
    let proxy = properties(bus, PPD, "/org/freedesktop/UPower/PowerProfiles", PPD)?;
    match proxy.get_property("ActiveProfile") {
        Ok(profile) => Ok((proxy, profile)),
        Err(zbus::Error::MethodError(name, ..))
            if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown" =>
        {
            let legacy = properties(bus, LEGACY, "/net/hadess/PowerProfiles", LEGACY)?;
            let profile = legacy.get_property("ActiveProfile")?;
            Ok((legacy, profile))
        }
        Err(error) => Err(error),
    }
}

fn suspend_manager(bus: &Connection) -> Option<Proxy<'static>> {
    let manager = Proxy::new(
        bus,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .ok()?;
    let permission: String = manager.call("CanSuspend", &()).ok()?;
    (permission == "yes").then_some(manager)
}

fn read(bus: &Connection) -> SystemStatus {
    let manager = wifi(bus).ok();
    let wifi = manager
        .as_ref()
        .and_then(|proxy| proxy.get_property("WirelessEnabled").ok());
    SystemStatus {
        wifi,
        networks: if let Some(manager) = manager
            && wifi == Some(true)
            && ALLOW_SYSTEM.load(Ordering::Acquire)
        {
            networks(&manager)
                .unwrap_or_default()
                .into_iter()
                .map(|network| (network.name, network.current))
                .collect()
        } else {
            Vec::new()
        },
        outputs: Vec::new(),
        bluetooth: bluetooth(bus)
            .and_then(|proxy| proxy.get_property("Powered"))
            .ok(),
        power_saver: power(bus).ok().map(|(_, profile)| profile == "power-saver"),
        suspend: suspend_manager(bus).is_some(),
    }
}

fn write(bus: &Connection, request: &Request) -> Result<(), &'static str> {
    match *request {
        Request::SetWifi(enabled) => wifi(bus)
            .map_err(|_| "Wi-Fi unavailable")?
            .set_property("WirelessEnabled", enabled)
            .map_err(|_| "Wi-Fi change denied or failed"),
        Request::SetBluetooth(enabled) => bluetooth(bus)
            .map_err(|_| "Bluetooth unavailable or access denied")?
            .set_property("Powered", enabled)
            .map_err(|_| "Bluetooth change denied or failed"),
        Request::SetPowerSaver(enabled) => power(bus)
            .map_err(|_| "Power profiles unavailable or access denied")?
            .0
            .set_property(
                "ActiveProfile",
                if enabled { "power-saver" } else { "balanced" },
            )
            .map_err(|_| "Power profile change denied or failed"),
        Request::Suspend => suspend_manager(bus)
            .ok_or("Suspend unavailable or not permitted")?
            .call("Suspend", &(false,))
            .map_err(|_| "Suspend denied or failed"),
        _ => Err("Unsupported system request"),
    }
}
