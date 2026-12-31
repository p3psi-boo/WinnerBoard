use ring::signature::{ED25519, UnparsedPublicKey};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::inotify::{self, CreateFlags, WatchFlags},
    fs::{AtFlags, CWD, Mode, OFlags, ResolveFlags, openat, openat2, renameat, unlinkat},
    process::geteuid,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{fs::MetadataExt, net::UnixDatagram},
    },
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant, SystemTime},
};
use winnerboard_core::components::{COMPONENT_SDK_VERSION, Component, ComponentPermission, Entry};
use winnerboard_session::Event;

const BUDGET: usize = 8192;
const SIGNATURE_BYTES: usize = 64;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Grant {
    id: String,
    public_key: String,
    mounts: Vec<String>,
    permissions: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ManifestEntry {
    Static(Entry),
    Computed {
        program: String,
        #[serde(flatten)]
        entry: Entry,
    },
}

fn distinct<T: Eq>(values: &[T]) -> bool {
    !values.is_empty()
        && values
            .iter()
            .enumerate()
            .all(|(i, v)| !values[..i].contains(v))
}

impl Grant {
    fn key(&self) -> Option<[u8; 32]> {
        if self.id == "trusted"
            || self.id.len() > 64
            || !self.id.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !self
                .id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
            || !(self.permissions.is_empty()
                || (self.permissions == ["compute"] && self.mounts.iter().any(|m| m == "widget")))
            || !distinct(&self.mounts)
            || !self
                .mounts
                .iter()
                .all(|mount| matches!(mount.as_str(), "theme" | "widget" | "layout"))
            || self.public_key.len() != 64
            || !self.public_key.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return None;
        }
        let mut key = [0; 32];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&self.public_key[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(key)
    }

    fn allows(&self, component: &Component) -> bool {
        let mount = match component.entry {
            Entry::Theme(_) => "theme",
            Entry::Widget { .. } => "widget",
            Entry::Layout { .. } => "layout",
        };
        component.id == self.id
            && self.mounts.iter().any(|m| m == mount)
            && (component.permissions.is_empty() || self.permissions == ["compute"])
    }

    fn verify(&self, key: &[u8; 32], signed: Vec<u8>) -> Option<Package> {
        let (signature, bytes) = signed.split_at_checked(SIGNATURE_BYTES)?;
        UnparsedPublicKey::new(&ED25519, key)
            .verify(bytes, signature)
            .ok()?;
        let manifest: Component<ManifestEntry> = serde_json::from_slice(bytes).ok()?;
        if manifest.version == 0
            || !(manifest.min_sdk..=manifest.max_sdk).contains(&COMPONENT_SDK_VERSION)
            || !(1..=manifest.max_width).contains(&manifest.min_width)
            || !distinct(&manifest.inputs)
        {
            return None;
        }
        let (entry, program) = match (manifest.entry, manifest.permissions.as_slice()) {
            (ManifestEntry::Static(entry), []) => (entry, None),
            (
                ManifestEntry::Computed {
                    entry: entry @ Entry::Widget { .. },
                    program,
                },
                [ComponentPermission::Compute],
            ) if !program.trim().is_empty() && program.len() <= 4096 => (entry, Some(program)),
            _ => return None,
        };
        let valid = match &entry {
            Entry::Theme(theme) => {
                theme.corner_radius.is_none_or(|v| v <= 24)
                    && theme.touch_size.is_none_or(|v| (44..=48).contains(&v))
                    && theme.spring_percent.is_none_or(|v| (75..=125).contains(&v))
            }
            Entry::Widget { title, value, .. } => text(title) && text(value),
            Entry::Layout { columns, gap } => (1..=6).contains(columns) && *gap <= 24,
        };
        if !valid {
            return None;
        }
        let source = Component {
            id: manifest.id,
            version: manifest.version,
            min_sdk: manifest.min_sdk,
            max_sdk: manifest.max_sdk,
            min_width: manifest.min_width,
            max_width: manifest.max_width,
            inputs: manifest.inputs,
            permissions: manifest.permissions,
            entry,
        };
        self.allows(&source).then_some(Package {
            signer: *key,
            source,
            program,
            signed,
        })
    }

    fn published(&self, dir: &File) -> io::Result<Vec<u8>> {
        let mut signature = read(dir, &format!("{}.sig", self.id), SIGNATURE_BYTES, 0o022)?;
        if signature.len() != SIGNATURE_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        signature.extend(read(dir, &format!("{}.json", self.id), BUDGET, 0o022)?);
        Ok(signature)
    }

    fn accepted(&self, dir: &File, key: &[u8; 32]) -> Option<Package> {
        let signed = read(
            dir,
            &format!(".{}.accepted", self.id),
            BUDGET + SIGNATURE_BYTES,
            0o077,
        )
        .ok()?;
        self.verify(key, signed)
    }
}

fn text(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 128 && !s.contains(char::is_control)
}

fn read(dir: &File, name: &str, limit: usize, forbidden: u32) -> io::Result<Vec<u8>> {
    let file = File::from(openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & forbidden != 0
        || meta.len() > limit as u64
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

struct Package {
    signer: [u8; 32],
    source: Component,
    program: Option<String>,
    // Preserve the exact signed payload, including whitespace and any private program.
    signed: Vec<u8>,
}

impl Package {
    fn persist(&self, dir: &File, grant: &Grant) -> io::Result<()> {
        let lock = File::from(openat(
            dir,
            ".",
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        lock.try_lock()?;
        if let Some(current) = grant.accepted(dir, &self.signer)
            && current.source.version >= self.source.version
        {
            return if self.signed == current.signed {
                Ok(())
            } else {
                Err(io::ErrorKind::AlreadyExists.into())
            };
        }
        let id = &self.source.id;
        let temp = format!(".{id}.{}.new", std::process::id());
        let mut file = File::from(openat(
            dir,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = file
            .write_all(&self.signed)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                Ok(renameat(
                    dir,
                    temp.as_str(),
                    dir,
                    format!(".{id}.accepted"),
                )?)
            });
        if result.is_err() {
            unlinkat(dir, temp.as_str(), AtFlags::empty())?;
        }
        result?;
        dir.sync_all()
    }

    fn render(&self, attempts: &mut Attempts, minute: u64, start: Instant) -> Option<Component> {
        let mut visible = self.source.clone();
        if let Some(program) = &self.program
            && let Entry::Widget { title, value, .. } = &mut visible.entry
        {
            if !crate::RUN_WIDGETS.load(Ordering::Acquire)
                || start.elapsed() >= Duration::from_millis(150)
                || !attempts.insert(self, minute)
            {
                return None;
            }
            let output = crate::widget::evaluate(program, title, value, minute);
            if !crate::RUN_WIDGETS.load(Ordering::Acquire)
                || output
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::Interrupted)
            {
                attempts.tried.remove(&self.signed[..SIGNATURE_BYTES]);
                return None;
            }
            let [name, result] = output.ok()?;
            if !text(&name) || !text(&result) {
                return None;
            }
            *title = name;
            *value = result;
        }
        Some(visible)
    }
}

struct Installed {
    package: Package,
    visible: Component,
}

#[derive(Default)]
struct Attempts {
    tried: HashMap<[u8; SIGNATURE_BYTES], (String, [u8; 32], u64)>,
}

impl Attempts {
    fn insert(&mut self, package: &Package, minute: u64) -> bool {
        // A failed preview does not reserve the version of a corrected, re-signed package.
        if self.tried.len() >= 64 || self.tried.contains_key(&package.signed[..SIGNATURE_BYTES]) {
            return false;
        }
        self.tried.insert(
            package.signed[..SIGNATURE_BYTES].try_into().unwrap(),
            (package.source.id.clone(), package.signer, minute),
        );
        true
    }
}

fn refresh(
    path: &Path,
    mut previous: Vec<Installed>,
    attempts: &mut Attempts,
) -> io::Result<Vec<Installed>> {
    let dir = File::from(openat2(
        CWD,
        path,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    let meta = dir.metadata()?;
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let grants: Vec<Grant> = serde_json::from_slice(&read(&dir, "trusted.json", BUDGET, 0o077)?)?;
    if grants.len() > 16 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut active = Vec::new();
    let mut remaining = BUDGET - serde_json::to_vec(&Event::Components(vec![]))?.len();
    let mut updates = Vec::new();
    for grant in &grants {
        let Some(key) = grant.key() else { continue };
        if grants.iter().filter(|g| g.id == grant.id).count() != 1 {
            continue;
        }
        let old = previous
            .iter()
            .position(|c| c.package.signer == key && grant.allows(&c.package.source))
            .map(|index| previous.swap_remove(index));
        let size = old.as_ref().map_or(Ok(0), |c| {
            serde_json::to_vec(&c.visible).map(|v| v.len() + 1)
        })?;
        remaining -= size;
        updates.push((grant, key, old, size));
    }
    let minute = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs()
        / 60;
    attempts.tried.retain(|_, (id, signer, time)| {
        *time == minute
            && updates
                .iter()
                .any(|(g, key, _, _)| g.id == *id && key == signer && g.permissions == ["compute"])
    });
    let start = Instant::now();
    for (grant, key, old, size) in updates {
        remaining += size;
        let published = grant.published(&dir).ok();
        let previous = old.as_ref().map(|c| &c.package);
        let changed = published.filter(|bytes| previous.is_none_or(|p| p.signed != *bytes));
        let cached = if previous.is_none() || changed.is_some() {
            grant
                .accepted(&dir, &key)
                .filter(|p| previous.is_none_or(|old| p.source.version > old.source.version))
        } else {
            None
        };
        let accepted = cached.as_ref().or(previous);
        let new = changed
            .and_then(|signed| grant.verify(&key, signed))
            .filter(|p| accepted.is_none_or(|a| p.source.version > a.source.version));
        let mut selected = None;
        for (package, publish) in new
            .into_iter()
            .map(|p| (p, true))
            .chain(cached.map(|p| (p, false)))
        {
            let Some(visible) = package.render(attempts, minute, start) else {
                continue;
            };
            let cost = serde_json::to_vec(&visible)?.len() + 1;
            if cost > remaining {
                continue;
            }
            if publish && let Err(error) = package.persist(&dir, grant) {
                if error.kind() == io::ErrorKind::AlreadyExists || old.is_some() {
                    continue;
                }
                eprintln!("Cannot save last working component: {error}");
            }
            selected = Some((Installed { package, visible }, cost));
            break;
        }
        if let Some((c, cost)) = selected {
            remaining -= cost;
            active.push(c);
        } else if let Some(mut c) = old {
            let mut cost = size;
            if c.package.program.is_some()
                && let Some(visible) = c.package.render(attempts, minute, start)
            {
                let updated = serde_json::to_vec(&visible)?.len() + 1;
                if updated <= remaining {
                    c.visible = visible;
                    cost = updated;
                }
            }
            remaining -= cost;
            active.push(c);
        }
    }
    Ok(active)
}

fn watch(directory: &Path) -> io::Result<OwnedFd> {
    let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
    inotify::add_watch(
        &fd,
        directory,
        WatchFlags::ONLYDIR
            | WatchFlags::DONT_FOLLOW
            | WatchFlags::ONESHOT
            | WatchFlags::ATTRIB
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::MOVE
            | WatchFlags::DELETE
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF,
    )?;
    Ok(fd)
}

pub fn start(directory: PathBuf, channel: UnixDatagram) -> io::Result<UnixDatagram> {
    let (wake, control) = UnixDatagram::pair()?;
    wake.set_nonblocking(true)?;
    control.set_nonblocking(true)?;
    thread::Builder::new()
        .name("components".into())
        .spawn(move || {
            let mut active = Vec::new();
            let mut attempts = Attempts::default();
            let mut last = Vec::new();
            loop {
                // Watch before reading: an upgrade during validation must trigger another pass.
                let watch = watch(&directory).ok();
                let start = Instant::now();
                active = refresh(&directory, active, &mut attempts).unwrap_or_else(|_| {
                    attempts.tried.clear();
                    Vec::new()
                });
                let event = Event::Components(active.iter().map(|c| c.visible.clone()).collect());
                let Ok(bytes) = serde_json::to_vec(&event) else {
                    break;
                };
                if last != bytes {
                    if channel.send(&bytes).is_err() {
                        break;
                    }
                    last = bytes;
                }
                let now = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
                let wait = if watch.is_none() || start.elapsed() >= Duration::from_millis(150) {
                    Duration::from_secs(1)
                } else {
                    Duration::from_secs((now.as_secs() / 60 + 1) * 60) - now
                };
                let mut fds = vec![PollFd::new(&control, PollFlags::IN)];
                if let Some(ref watch) = watch {
                    fds.push(PollFd::new(watch, PollFlags::IN));
                }
                if let Err(error) = poll(&mut fds, Timespec::try_from(wait).ok().as_ref())
                    && error != rustix::io::Errno::INTR
                {
                    eprintln!("Component events: {error}");
                    break;
                }
                if fds[0].revents().contains(PollFlags::IN) {
                    while control.recv(&mut [0]).is_ok() {}
                }
            }
        })?;
    Ok(wake)
}
