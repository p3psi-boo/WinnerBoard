use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{ED25519, UnparsedPublicKey},
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::inotify::{self, CreateFlags, WatchFlags},
    fs::{AtFlags, CWD, Mode, OFlags, ResolveFlags, openat, openat2, renameat, unlinkat},
    process::geteuid,
};
use serde::Deserialize;
use std::{
    collections::{BTreeSet, HashMap},
    fs::{DirBuilder, File},
    io::{self, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::UnixDatagram,
        },
    },
    path::{Path, PathBuf},
    sync::{
        RwLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use winnerboard_core::components::{
    COMPONENT_SDK_VERSION, Component, ComponentPermission, Entry, SlotItem, SlotLocation,
    WidgetEffect, WidgetLocation, WidgetPress,
};
use winnerboard_session::{Event, Request};

const BUDGET: usize = 8192;
const SIGNATURE_BYTES: usize = 64;
static EPOCH: AtomicU64 = AtomicU64::new(0);
struct Policy {
    disabled: BTreeSet<String>,
    retired: BTreeSet<String>,
}

static POLICY: RwLock<Policy> = RwLock::new(Policy {
    disabled: BTreeSet::new(),
    retired: BTreeSet::new(),
});

pub(crate) fn running(id: &str) -> bool {
    let policy = POLICY.read().unwrap();
    crate::RUN_WIDGETS.load(Ordering::Acquire)
        && !policy.disabled.contains(id)
        && !policy.retired.contains(id)
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mount {
    Theme,
    Widget,
    Layout,
    // Authorize the exact Shell location, never a blanket slot replacement.
    #[serde(untagged)]
    Slot(SlotLocation),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Grant {
    id: String,
    public_key: String,
    mounts: Vec<Mount>,
    permissions: Vec<ComponentPermission>,
    source: Option<String>,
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
    fn installed(&self, dir: &File) -> bool {
        // Losing one file is an incomplete update; removing both withdraws the package.
        ["sig", "json"].iter().any(|suffix| {
            !rustix::fs::statat(
                dir,
                format!("{}.{suffix}", self.id),
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .is_err_and(|e| e == rustix::io::Errno::NOENT)
        })
    }

    fn key(&self) -> Option<[u8; 32]> {
        if !winnerboard_core::components::valid_id(&self.id)
            || !(self.permissions.is_empty()
                || (distinct(&self.permissions) && self.mounts.contains(&Mount::Widget)))
            || self.source.as_deref().is_some_and(|url| {
                let Some(rest) = url.strip_prefix("https://") else {
                    return true;
                };
                let host = rest.split('/').next().unwrap_or_default();
                host.is_empty()
                    || !host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
                    || url.len() > 512
                    || !url
                        .bytes()
                        .all(|b| b.is_ascii_graphic() && !b"@#\\\"".contains(&b))
            })
            || !distinct(&self.mounts)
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
            Entry::Theme(_) => Mount::Theme,
            Entry::Widget { .. } => Mount::Widget,
            Entry::Layout { .. } => Mount::Layout,
            Entry::Slot { location, .. } => Mount::Slot(location),
        };
        component.id == self.id
            && self.mounts.contains(&mount)
            && component
                .permissions
                .iter()
                .all(|p| self.permissions.contains(p))
            && (!component
                .permissions
                .contains(&ComponentPermission::Network)
                || self.source.is_some())
    }

    fn verify(&self, key: &[u8; 32], signed: Vec<u8>) -> Option<Package> {
        let (signature, bytes) = signed.split_at_checked(SIGNATURE_BYTES)?;
        UnparsedPublicKey::new(&ED25519, key)
            .verify(bytes, signature)
            .ok()?;
        let manifest: Component<ManifestEntry> = serde_json::from_slice(bytes).ok()?;
        if manifest.version == 0
            || manifest.instance.is_some()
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
                permissions @ [ComponentPermission::Compute, ..],
            ) if distinct(permissions) && !program.trim().is_empty() && program.len() <= 4096 => {
                (entry, Some(program))
            }
            _ => return None,
        };
        let valid = match &entry {
            Entry::Slot {
                location,
                columns,
                items,
            } => {
                (1..=6).contains(columns)
                    && items.len() <= 12
                    && distinct(items)
                    && items.iter().all(|item| match item {
                        SlotItem::Widgets {} => matches!(
                            location,
                            SlotLocation::Home
                                | SlotLocation::Shelf
                                | SlotLocation::Hub
                                | SlotLocation::Notifications
                        ),
                        SlotItem::Page { page } => *page != winnerboard_core::Page::Desktop,
                        _ => true,
                    })
            }
            Entry::Theme(theme) => {
                theme.corner_radius.is_none_or(|v| v <= 24)
                    && theme.touch_size.is_none_or(|v| (44..=48).contains(&v))
                    && theme.spring_percent.is_none_or(|v| (75..=125).contains(&v))
            }
            Entry::Widget {
                title,
                value,
                location,
                buttons,
            } => {
                let permissions = &manifest.permissions;
                let network = buttons.iter().any(|b| b.effect == WidgetEffect::Fetch);
                let system = buttons
                    .iter()
                    .any(|b| matches!(b.effect, WidgetEffect::Mute | WidgetEffect::Unmute));
                text(title)
                    && text(value)
                    && (buttons.is_empty() || program.is_some())
                    && (!buttons.is_empty() || !permissions.contains(&ComponentPermission::Storage))
                    && network == permissions.contains(&ComponentPermission::Network)
                    && system == permissions.contains(&ComponentPermission::System)
                    && buttons.len()
                        <= if *location == WidgetLocation::Shelf {
                            1
                        } else {
                            2
                        }
                    && buttons.iter().enumerate().all(|(index, b)| {
                        !b.id.is_empty()
                            && b.id.len() <= 32
                            && b.id
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                            && text(&b.label)
                            && b.label.len() <= 32
                            && !buttons[..index].iter().any(|other| other.id == b.id)
                    })
            }
            Entry::Layout {
                columns,
                gap,
                slots,
            } => {
                (1..=6).contains(columns)
                    && *gap <= 24
                    && slots.len() <= 16
                    && slots.iter().enumerate().all(|(i, slot)| {
                        let [x, y, w, h] = slot.rect.map(u32::from);
                        w > 0
                            && h > 0
                            && x + w <= 10_000
                            && y + h <= 10_000
                            && slot.spring_percent.is_none_or(|s| (75..=125).contains(&s))
                            && slots[..i].iter().all(|other| {
                                let [a, b, c, d] = other.rect.map(u32::from);
                                x + w <= a || a + c <= x || y + h <= b || b + d <= y
                            })
                    })
            }
        };
        if !valid {
            return None;
        }
        let instance = if matches!(&entry, Entry::Widget {buttons,..} if !buttons.is_empty()) {
            let mut bytes = [0; 4];
            SystemRandom::new().fill(&mut bytes).ok()?;
            Some(u32::from_ne_bytes(bytes))
        } else {
            None
        };
        let source = Component {
            id: manifest.id,
            version: manifest.version,
            min_sdk: manifest.min_sdk,
            max_sdk: manifest.max_sdk,
            min_width: manifest.min_width,
            max_width: manifest.max_width,
            inputs: manifest.inputs,
            permissions: manifest.permissions,
            instance,
            entry,
        };
        self.allows(&source).then_some(Package {
            signer: *key,
            endpoint: self.source.clone(),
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
    endpoint: Option<String>,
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
        replace(dir, &format!(".{}.accepted", self.source.id), &self.signed)
    }

    fn state(&self, dir: &File) -> io::Result<Option<String>> {
        if !self
            .source
            .permissions
            .contains(&ComponentPermission::Storage)
        {
            return Ok(None);
        }
        let bytes = match read(dir, &format!(".{}.state", self.source.id), BUDGET, 0o077) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Some(String::new()));
            }
            Err(error) => return Err(error),
        };
        let (signer, data): ([u8; 32], String) = serde_json::from_slice(&bytes)?;
        if data.len() > 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some(if signer == self.signer {
            data
        } else {
            String::new()
        }))
    }

    fn evaluate(
        &self,
        dir: &File,
        visible: &mut Component,
        minute: u64,
        action: Option<&str>,
        response: Option<&str>,
    ) -> io::Result<Option<String>> {
        let (Some(program), Entry::Widget { title, value, .. }) =
            (&self.program, &mut visible.entry)
        else {
            return Ok(None);
        };
        let state = self.state(dir)?;
        let ([name, result], new_state) = crate::widget::evaluate(
            program,
            crate::widget::Input {
                id: &self.source.id,
                title,
                value,
                minute,
                action,
                state: state.as_deref(),
                response,
            },
        )?;
        if !text(&name) || !text(&result) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        *title = name;
        *value = result;
        Ok(new_state)
    }

    fn render(
        &self,
        dir: &File,
        attempts: &mut Attempts,
        minute: u64,
        start: Instant,
    ) -> Option<Component> {
        let mut visible = self.source.clone();
        if self.program.is_some() {
            if !running(&self.source.id)
                || start.elapsed() >= Duration::from_millis(150)
                || !attempts.insert(self, minute)
            {
                return None;
            }
            let output = self.evaluate(dir, &mut visible, minute, None, None);
            if !running(&self.source.id)
                || output
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::Interrupted)
            {
                attempts.tried.remove(&self.signed[..SIGNATURE_BYTES]);
                return None;
            }
            output.ok()?;
        }
        Some(visible)
    }
}

fn replace(dir: &File, name: &str, data: &[u8]) -> io::Result<()> {
    let temp = format!("{name}.{}.new", std::process::id());
    let mut file = File::from(openat(
        dir,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .and_then(|()| Ok(renameat(dir, temp.as_str(), dir, name)?));
    if result.is_err() {
        unlinkat(dir, temp.as_str(), AtFlags::empty())?;
    }
    result?;
    dir.sync_all()
}

struct Installed {
    package: Package,
    visible: Component,
}

struct Click {
    epoch: u64,
    press: WidgetPress,
    response: Option<String>,
}

impl Click {
    fn allowed(&self, effect: WidgetEffect) -> bool {
        running(&self.press.id)
            && self.epoch == EPOCH.load(Ordering::Acquire)
            && match effect {
                WidgetEffect::Update => true,
                WidgetEffect::Fetch => crate::ALLOW_NETWORK.load(Ordering::Acquire),
                WidgetEffect::Mute | WidgetEffect::Unmute => {
                    crate::ALLOW_SYSTEM.load(Ordering::Acquire)
                }
            }
    }
}

pub struct Control {
    wake: UnixDatagram,
    clicks: SyncSender<Click>,
}

impl Control {
    pub fn disable(&self, ids: BTreeSet<String>) -> io::Result<()> {
        // A rapid re-enable must not revive an old action before the next refresh.
        let mut policy = POLICY.write().unwrap();
        let Policy { disabled, retired } = &mut *policy;
        retired.extend(ids.difference(disabled).cloned());
        *disabled = ids;
        drop(policy);
        self.notify()
    }

    pub fn run(&self, enabled: bool) -> io::Result<()> {
        if crate::RUN_WIDGETS.swap(enabled, Ordering::AcqRel) != enabled {
            EPOCH.fetch_add(1, Ordering::AcqRel);
            self.notify()?;
        }
        Ok(())
    }

    fn notify(&self) -> io::Result<()> {
        match self.wake.send(&[1]) {
            Err(error) if error.kind() != io::ErrorKind::WouldBlock => Err(error),
            _ => Ok(()),
        }
    }

    pub fn press(&self, press: WidgetPress) -> io::Result<()> {
        if running(&press.id) {
            self.clicks
                .try_send(Click {
                    epoch: EPOCH.load(Ordering::Acquire),
                    press,
                    response: None,
                })
                .map_err(|_| io::ErrorKind::WouldBlock)?;
            self.notify()?;
        }
        Ok(())
    }
}

// Only the user-owned grant supplies the URL. No widget data goes into the request.
fn fetch(source: &str) -> Option<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--fail",
            "--globoff",
            "--proto",
            "=https",
            "--max-redirs",
            "0",
            "--max-time",
            "3",
            "--max-filesize",
            "4096",
            "--write-out",
            "%{http_code}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let sent = writeln!(child.stdin.take()?, "url = \"{source}\"");
    let mut output = child.wait_with_output().ok()?;
    sent.ok()?;
    if !output.status.success() || output.stdout.len() > 4099 || !output.stdout.ends_with(b"200") {
        return None;
    }
    output.stdout.truncate(output.stdout.len() - 3);
    String::from_utf8(output.stdout).ok()
}

fn press(
    path: &Path,
    storage: &Path,
    active: &mut [Installed],
    click: Click,
    network: &SyncSender<(String, Click)>,
    controls: &SyncSender<Request>,
) -> io::Result<()> {
    let Some((index, effect)) = active.iter().enumerate().find_map(|(i, c)| {
        c.visible
            .button(&click.press)
            .map(|(_, effect)| (i, effect))
    }) else {
        return Ok(());
    };
    if !click.allowed(effect) {
        return Ok(());
    }
    let package = &active[index].package;
    let current = || -> io::Result<File> {
        let (dir, grants) = grants(path)?;
        let mut matching = grants.iter().filter(|g| g.id == package.source.id);
        if !click.allowed(effect)
            || !matching.next().is_some_and(|g| {
                g.key() == Some(package.signer)
                    && g.source == package.endpoint
                    && g.allows(&package.source)
                    && g.installed(&dir)
            })
            || matching.next().is_some()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(dir)
    };
    let dir = current()?;
    if effect == WidgetEffect::Fetch && click.response.is_none() {
        return network
            .try_send((package.endpoint.clone().unwrap(), click))
            .map_err(|_| io::ErrorKind::WouldBlock.into());
    }
    let storage = private_directory(storage)?;
    storage.try_lock()?;
    let minute = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs()
        / 60;
    let mut visible = active[index].visible.clone();
    let next = package.evaluate(
        &storage,
        &mut visible,
        minute,
        Some(&click.press.button),
        click.response.as_deref(),
    )?;
    let payload = Event::Components(
        active
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i == index {
                    visible.clone()
                } else {
                    c.visible.clone()
                }
            })
            .collect(),
    );
    if serde_json::to_vec(&payload)?.len() >= BUDGET {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let original = dir.metadata()?;
    let latest = current()?.metadata()?;
    if original.dev() != latest.dev() || original.ino() != latest.ino() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if let Some(data) = next {
        replace(
            &storage,
            &format!(".{}.state", package.source.id),
            &serde_json::to_vec(&(package.signer, data))?,
        )?;
    }
    if matches!(effect, WidgetEffect::Mute | WidgetEffect::Unmute) && click.allowed(effect) {
        controls
            .try_send(Request::SetMuted(effect == WidgetEffect::Mute))
            .map_err(|_| io::ErrorKind::WouldBlock)?;
    }
    active[index].visible = visible;
    Ok(())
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

fn private_directory(path: &Path) -> io::Result<File> {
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
    Ok(dir)
}

fn grants(path: &Path) -> io::Result<(File, Vec<Grant>)> {
    let dir = private_directory(path)?;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Record {
        Valid(Grant),
        Invalid { id: String },
        Unknown(serde::de::IgnoredAny),
    }
    let records: Vec<Record> = serde_json::from_slice(&read(&dir, "trusted.json", BUDGET, 0o077)?)?;
    if records.len() > 16 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut grants = Vec::new();
    let mut invalid = Vec::new();
    for record in records {
        match record {
            Record::Valid(grant) => grants.push(grant),
            Record::Invalid { id } => invalid.push(id),
            Record::Unknown(_) => {}
        }
    }
    grants.retain(|grant| !invalid.contains(&grant.id));
    Ok((dir, grants))
}

fn refresh(
    path: &Path,
    storage: &Path,
    mut previous: Vec<Installed>,
    attempts: &mut Attempts,
) -> io::Result<Vec<Installed>> {
    let retired = std::mem::take(&mut POLICY.write().unwrap().retired);
    previous.retain(|c| !retired.contains(&c.package.source.id));
    let (dir, grants) = grants(path)?;
    let storage = &private_directory(storage)?;
    let mut active = Vec::new();
    let mut remaining = BUDGET - serde_json::to_vec(&Event::Components(vec![]))?.len();
    let mut updates = Vec::new();
    for grant in &grants {
        let Some(key) = grant.key() else { continue };
        if POLICY.read().unwrap().disabled.contains(&grant.id)
            || grants.iter().filter(|g| g.id == grant.id).count() != 1
            || !grant.installed(&dir)
        {
            continue;
        }
        let old = previous
            .iter()
            .position(|c| {
                c.package.signer == key
                    && c.package.endpoint == grant.source
                    && grant.allows(&c.package.source)
            })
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
            && !retired.contains(id)
            && !previous.iter().any(|c| c.package.source.id == *id)
            && updates.iter().any(|(g, key, _, _)| {
                g.id == *id
                    && key == signer
                    && g.permissions.contains(&ComponentPermission::Compute)
            })
    });
    let start = Instant::now();
    for (grant, key, old, size) in updates {
        remaining += size;
        if old.is_none() {
            storage.try_lock()?;
            for (suffix, limit) in [("accepted", BUDGET + SIGNATURE_BYTES), ("state", BUDGET)] {
                let name = format!(".{}.{suffix}", grant.id);
                if rustix::fs::statat(storage, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                    .is_err_and(|e| e == rustix::io::Errno::NOENT)
                    && let Ok(bytes) = read(&dir, &name, limit, 0o077)
                {
                    replace(storage, &name, &bytes)?;
                }
            }
            storage.unlock()?;
        }
        let published = grant.published(&dir).ok();
        let previous = old.as_ref().map(|c| &c.package);
        let changed = published.filter(|bytes| previous.is_none_or(|p| p.signed != *bytes));
        let cached = if previous.is_none() || changed.is_some() {
            grant
                .accepted(storage, &key)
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
            let Some(visible) = package.render(storage, attempts, minute, start) else {
                continue;
            };
            let cost = serde_json::to_vec(&visible)?.len() + 1;
            if cost > remaining {
                continue;
            }
            if publish && let Err(error) = package.persist(storage, grant) {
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
                && let Some(visible) = c.package.render(storage, attempts, minute, start)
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

pub fn start(
    directory: PathBuf,
    channel: UnixDatagram,
    controls: SyncSender<Request>,
) -> io::Result<Control> {
    let source = ring::digest::digest(
        &ring::digest::SHA256,
        directory.as_os_str().as_encoded_bytes(),
    );
    let storage = winnerboard_session::persistence::data_directory()?
        .join("components")
        .join(
            source
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        );
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&storage)?;
    let (wake, control) = UnixDatagram::pair()?;
    wake.set_nonblocking(true)?;
    control.set_nonblocking(true)?;
    let (clicks, incoming) = mpsc::sync_channel(16);
    let (network, downloads) = mpsc::sync_channel::<(String, Click)>(0);
    let reply = Control {
        wake: wake.try_clone()?,
        clicks: clicks.clone(),
    };
    let events = channel.try_clone()?;
    thread::Builder::new()
        .name("widget-source".into())
        .spawn(move || {
            for (source, mut click) in downloads {
                if !click.allowed(WidgetEffect::Fetch) {
                    continue;
                }
                click.response = fetch(&source);
                if !click.allowed(WidgetEffect::Fetch) {
                    continue;
                }
                if click.response.is_some() && reply.clicks.try_send(click).is_ok() {
                    if reply.notify().is_err() {
                        break;
                    }
                } else {
                    let _ = events.send(
                        &serde_json::to_vec(&Event::Error("Widget source unavailable".into()))
                            .unwrap(),
                    );
                }
            }
        })?;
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
                active =
                    refresh(&directory, &storage, active, &mut attempts).unwrap_or_else(|_| {
                        attempts.tried.clear();
                        Vec::new()
                    });
                let clicked = incoming.try_recv().ok();
                let again = clicked.is_some();
                if let Some(click) = clicked
                    && press(
                        &directory,
                        &storage,
                        &mut active,
                        click,
                        &network,
                        &controls,
                    )
                    .is_err()
                {
                    let _ = channel.send(
                        &serde_json::to_vec(&Event::Error("Widget action failed".into())).unwrap(),
                    );
                }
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
                if again {
                    continue;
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
    Ok(Control { wake, clicks })
}
