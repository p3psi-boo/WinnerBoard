use std::{io, os::unix::net::UnixDatagram, sync::mpsc, thread, time::Duration};
use winnerboard_core::SystemStatus;
use winnerboard_session::{Event, Request};
use zbus::{
    blocking::{Connection, Proxy, connection, proxy},
    proxy::CacheProperties,
};

pub fn start(channel: UnixDatagram) -> io::Result<mpsc::SyncSender<Request>> {
    let (tx, rx) = mpsc::sync_channel(8);
    thread::Builder::new()
        .name("system-controls".into())
        .spawn(move || {
            let send = |event| channel.send(&serde_json::to_vec(&event)?);
            for request in rx {
                if !matches!(request, Request::RefreshSystem)
                    && !crate::ALLOW_SYSTEM.load(std::sync::atomic::Ordering::Acquire)
                {
                    continue;
                }
                let bus = connection::Builder::system()
                    .and_then(|builder| builder.method_timeout(Duration::from_secs(3)).build());
                let status = match bus {
                    Ok(bus) => {
                        if !matches!(request, Request::RefreshSystem)
                            && let Err(message) = write(&bus, request)
                            && send(Event::Error(message.into())).is_err()
                        {
                            break;
                        }
                        read(&bus)
                    }
                    Err(_) => {
                        if !matches!(request, Request::RefreshSystem)
                            && send(Event::Error("System bus unavailable".into())).is_err()
                        {
                            break;
                        }
                        SystemStatus::default()
                    }
                };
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
    const NM: &str = "org.freedesktop.NetworkManager";
    properties(bus, NM, "/org/freedesktop/NetworkManager", NM)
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
    SystemStatus {
        wifi: wifi(bus)
            .and_then(|proxy| proxy.get_property("WirelessEnabled"))
            .ok(),
        bluetooth: bluetooth(bus)
            .and_then(|proxy| proxy.get_property("Powered"))
            .ok(),
        power_saver: power(bus).ok().map(|(_, profile)| profile == "power-saver"),
        suspend: suspend_manager(bus).is_some(),
    }
}

fn write(bus: &Connection, request: Request) -> Result<(), &'static str> {
    match request {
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
