use serde::Deserialize;
use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::{fs::MetadataExt, net::UnixDatagram},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{atomic::Ordering, mpsc},
    thread,
    time::Duration,
};
use winnerboard_core::{HubData, MAX_SNAPSHOT_SIZE};
use winnerboard_session::Event;

pub enum Job {
    Refresh,
    Toggle(usize),
}

#[derive(Clone, Copy)]
enum Request {
    Refresh,
    Periodic,
    Toggle,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    weather: Option<PathBuf>,
    agents: Option<PathBuf>,
    home_assistant: Option<Home>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Home {
    url: String,
    token_file: PathBuf,
    entities: Vec<Entity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entity {
    entity_id: String,
    name: String,
    #[serde(default)]
    toggle: bool,
}

#[derive(Deserialize)]
struct Weather {
    summary: String,
}

#[derive(Deserialize)]
struct Task {
    name: String,
    status: String,
    progress: Option<u8>,
}

#[derive(Deserialize)]
struct State {
    entity_id: String,
    state: String,
}

fn read(path: &Path, private: bool) -> io::Result<String> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || private
            && (meta.mode() & 0o077 != 0 || meta.uid() != std::fs::metadata("/proc/self")?.uid())
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut value = String::new();
    file.take(MAX_SNAPSHOT_SIZE as u64 + 1)
        .read_to_string(&mut value)?;
    if value.len() > MAX_SNAPSHOT_SIZE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

fn valid(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 128 && !value.contains(char::is_control)
}

fn network_allowed() -> bool {
    crate::ALLOW_HUB.load(Ordering::Acquire) && crate::ALLOW_NETWORK.load(Ordering::Acquire)
}

impl Home {
    fn validate(&self) -> bool {
        let Some(host) = self.url.strip_prefix("https://") else {
            return false;
        };
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
            && (1..=12).contains(&self.entities.len())
            && self.entities.iter().all(|entity| {
                let Some((domain, id)) = entity.entity_id.split_once('.') else {
                    return false;
                };
                valid(&entity.name)
                    && !id.is_empty()
                    && id != "all"
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    && (matches!(domain, "switch" | "light")
                        || !entity.toggle && matches!(domain, "sensor" | "binary_sensor"))
            })
    }

    fn request(&self, base: &Path, entity: &Entity, request: Request) -> io::Result<Vec<u8>> {
        if !network_allowed() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let token = read(&base.join(&self.token_file), true)?;
        let token = token.trim();
        if token.is_empty()
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-=".contains(&b))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut curl = if matches!(request, Request::Periodic)
            && std::env::var("WINNERBOARD_QOS").as_deref() == Ok("true")
            && let Ok(exe) = std::env::current_exe()
            && let wrapper = exe.with_file_name("winnerboard-background")
            && wrapper
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
        {
            let mut command = Command::new(wrapper);
            command.arg("curl");
            command
        } else {
            Command::new("curl")
        };
        curl.args([
            "-q",
            "--silent",
            "--fail",
            "--proto",
            "=https",
            "--max-redirs",
            "0",
            "--max-time",
            "5",
            "--max-filesize",
            "65536",
            "--header",
            "@-",
            "--write-out",
            "%{http_code}",
        ]);
        if matches!(request, Request::Toggle) {
            let domain = entity.entity_id.split_once('.').unwrap().0;
            curl.args(["--header", "Content-Type: application/json", "--data"])
                .arg(serde_json::json!({"entity_id":entity.entity_id}).to_string())
                .arg(format!("{}/api/services/{domain}/toggle", self.url));
        } else {
            curl.arg(format!("{}/api/states/{}", self.url, entity.entity_id));
        }
        if !network_allowed() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut child = curl
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let sent = writeln!(child.stdin.take().unwrap(), "Authorization: Bearer {token}");
        let output = child.wait_with_output()?;
        sent?;
        if !output.status.success() || !output.stdout.ends_with(b"200") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut body = output.stdout;
        body.truncate(body.len() - 3);
        Ok(body)
    }
}

fn send(channel: &UnixDatagram, event: Event) -> io::Result<usize> {
    channel.send(&serde_json::to_vec(&event)?)
}

fn run(channel: &UnixDatagram, path: PathBuf, jobs: mpsc::Receiver<Job>) -> io::Result<()> {
    let config: Config = serde_json::from_str(&read(&path, true)?)?;
    let base = path.parent().unwrap_or(Path::new("."));
    if network_allowed()
        && config
            .home_assistant
            .as_ref()
            .is_some_and(|home| !home.validate())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut request = Request::Refresh;
    let mut last: Option<HubData> = None;
    loop {
        if !crate::ALLOW_HUB.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut data = HubData::default();
        if let Some(path) = &config.weather {
            data.weather = read(&base.join(path), false)
                .ok()
                .and_then(|s| serde_json::from_str::<Weather>(&s).ok())
                .map(|weather| weather.summary)
                .filter(|s| valid(s));
        }
        if let Some(path) = &config.agents {
            if let Some(tasks) = read(&base.join(path), false)
                .ok()
                .and_then(|s| serde_json::from_str::<Vec<Task>>(&s).ok())
                .filter(|tasks| {
                    tasks.iter().all(|t| {
                        valid(&t.name) && valid(&t.status) && t.progress.is_none_or(|p| p <= 100)
                    })
                })
            {
                data.agents = tasks
                    .into_iter()
                    .take(12)
                    .map(|t| (t.name, t.status, t.progress))
                    .collect();
            } else {
                send(channel, Event::Error("Agent tasks unavailable".into()))?;
            }
        }
        if config.weather.is_some() && data.weather.is_none() {
            send(channel, Event::Error("Weather unavailable".into()))?;
        }
        if network_allowed()
            && let Some(home) = &config.home_assistant
        {
            // Preserve the configured index of every toggle even when a read fails.
            for entity in &home.entities {
                let Some(state) = home
                    .request(base, entity, request)
                    .ok()
                    .and_then(|body| serde_json::from_slice::<State>(&body).ok())
                    .filter(|s| s.entity_id == entity.entity_id && valid(&s.state))
                else {
                    data.devices.clear();
                    if network_allowed() {
                        send(channel, Event::Error("Home Assistant unavailable".into()))?;
                    }
                    break;
                };
                data.devices.push((
                    entity.name.clone(),
                    state.state.clone(),
                    entity.toggle && matches!(state.state.as_str(), "on" | "off"),
                ));
            }
        }
        if !crate::ALLOW_HUB.load(Ordering::Acquire) {
            return Ok(());
        }
        if !network_allowed() {
            data.devices.clear();
        }
        if last.as_ref() != Some(&data) {
            send(channel, Event::Hub(data.clone()))?;
            last = Some(data);
        }
        request = Request::Refresh;
        loop {
            match jobs.recv_timeout(Duration::from_secs(300)) {
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(Job::Toggle(index)) => {
                    if !network_allowed() {
                        break;
                    }
                    let Some(home) = &config.home_assistant else {
                        continue;
                    };
                    if !last
                        .as_ref()
                        .and_then(|snapshot| snapshot.devices.get(index))
                        .is_some_and(|device| device.2)
                    {
                        continue;
                    }
                    if home
                        .request(base, &home.entities[index], Request::Toggle)
                        .is_err()
                    {
                        send(channel, Event::Error("Could not toggle device".into()))?;
                    }
                    break;
                }
                Ok(Job::Refresh) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    request = Request::Periodic;
                    break;
                }
            }
        }
    }
}

pub fn start(channel: UnixDatagram, path: PathBuf) -> io::Result<mpsc::SyncSender<Job>> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new().name("hub".into()).spawn(move || {
        if run(&channel, path, rx).is_err() {
            let _ = send(
                &channel,
                Event::Error("Hub configuration unavailable".into()),
            );
        }
    })?;
    Ok(tx)
}
