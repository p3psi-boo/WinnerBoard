use rustix::{
    fs::{AtFlags, Mode, OFlags, mkdirat, openat, renameat, unlinkat},
    io::Errno,
    process::geteuid,
};
use std::{
    cmp::Reverse,
    collections::BTreeSet,
    env, fs,
    io::{self, Read, Write},
    os::unix::{fs::MetadataExt, net::UnixDatagram},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};
use winnerboard_core::{Document, MAX_SNAPSHOT_SIZE};
use winnerboard_session::{Event, persistence};

const MAX_PINS: usize = 8;
const MAX_RESULTS: usize = 32;
const PINS: &str = "pins.json";

pub enum Job {
    Search(String),
    Open(u32),
    Pin { id: u32, pinned: bool },
}

fn enabled() -> bool {
    crate::ALLOW_DOCUMENTS.load(Ordering::Acquire)
}

fn indexed(dir: &Path) -> bool {
    enabled()
        && matches!(dir.join(".noindex").symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

fn visible(name: &str) -> bool {
    !name.starts_with('.') && !name.contains(char::is_control)
}

fn roots() -> Vec<(&'static str, PathBuf)> {
    let Some(home) = env::home_dir().filter(|p| p.is_absolute()) else {
        return Vec::new();
    };
    [
        ("XDG_DOCUMENTS_DIR", "Documents"),
        ("XDG_DOWNLOAD_DIR", "Downloads"),
    ]
    .into_iter()
    .take_while(|_| enabled())
    .filter_map(|(key, default)| {
        let root = persistence::user_directory(key, default).ok()?;
        if !root.is_absolute()
            || home.starts_with(&root)
            || root.as_os_str().len() > 4096
            || root.components().any(|c| match c {
                Component::RootDir => false,
                Component::Normal(s) => s.as_encoded_bytes().starts_with(b"."),
                _ => true,
            })
            || !root
                .ancestors()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .all(|p| enabled() && p.symlink_metadata().is_ok_and(|m| m.is_dir()))
        {
            return None;
        }
        Some((default, root))
    })
    .collect()
}

fn document(path: &Path) -> Option<fs::Metadata> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "txt" | "md" | "pdf" | "csv" | "rtf" | "odt" | "ods" | "odp" | "docx" | "xlsx" | "pptx"
        | "png" | "jpg" | "jpeg" | "webp" | "gif" => {}
        _ => return None,
    }
    let meta = path.symlink_metadata().ok()?;
    (meta.is_file() && meta.mode() & 0o111 == 0).then_some(meta)
}

#[derive(Clone, PartialEq, Eq)]
struct ResultFile {
    path: PathBuf,
    identity: (u64, u64),
}

impl ResultFile {
    fn pinned(&self, pins: &[Self]) -> bool {
        pins.iter().any(|pin| pin.identity == self.identity)
    }
}

fn search(query: &str, roots: &[(&str, PathBuf)], pins: &[ResultFile]) -> Vec<ResultFile> {
    let until = Instant::now() + Duration::from_millis(150);
    let query = query.trim().to_lowercase();
    let mut best = BTreeSet::new();
    let mut pending: Vec<_> = roots.iter().map(|(_, root)| root.clone()).collect();
    let mut remaining = 8192;
    'scan: while let Some(dir) = pending.pop() {
        if !enabled() || Instant::now() >= until {
            break;
        }
        if !indexed(&dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries {
            if remaining == 0 || !enabled() || Instant::now() >= until {
                break 'scan;
            }
            remaining -= 1;
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !visible(name) {
                continue;
            }
            let path = entry.path();
            if path.as_os_str().len() > 4096 {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if pending.len() < 512 {
                    pending.push(path);
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let Some(position) = name.to_lowercase().find(&query) else {
                continue;
            };
            let Some(meta) = document(&path) else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            best.insert((position, Reverse(modified), path, (meta.dev(), meta.ino())));
            if best.len() > MAX_RESULTS {
                best.pop_last();
            }
        }
    }
    let mut seen = BTreeSet::new();
    let pins = if query.is_empty() { pins } else { &[] };
    pins.iter()
        .cloned()
        .chain(
            best.into_iter()
                .map(|(_, _, path, identity)| ResultFile { path, identity }),
        )
        .filter(|file| seen.insert(file.identity))
        .take(MAX_RESULTS)
        .collect()
}

fn allowed(file: &ResultFile, roots: &[(&str, PathBuf)]) -> bool {
    let path = &file.path;
    roots.iter().any(|(_, root)| {
        path.starts_with(root)
            && path
                .ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(root))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .all(|dir| {
                    enabled() && dir.symlink_metadata().is_ok_and(|m| m.is_dir()) && indexed(dir)
                })
    }) && enabled()
        && document(path).is_some_and(|m| (m.dev(), m.ino()) == file.identity)
}

fn storage(create: bool) -> io::Result<fs::File> {
    let mut dir = fs::File::open("/")?;
    let path = persistence::data_directory()?.join("documents");
    let mut parts = path.components().skip(1).peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        if !enabled() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let access = if parts.peek().is_some() {
            OFlags::PATH
        } else {
            OFlags::RDONLY
        };
        let open = || {
            openat(
                &dir,
                name,
                access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
        };
        dir = fs::File::from(match open() {
            Err(Errno::NOENT) if create => {
                match mkdirat(&dir, name, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                open()?
            }
            result => result?,
        });
    }
    let meta = dir.metadata()?;
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(dir)
}

fn load_pins(dir: &fs::File, roots: &[(&str, PathBuf)]) -> io::Result<Vec<ResultFile>> {
    if !enabled() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let file = match openat(
        dir,
        PINS,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
    ) {
        Ok(fd) => fs::File::from(fd),
        Err(Errno::NOENT) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > MAX_SNAPSHOT_SIZE as u64
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_SIZE as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SNAPSHOT_SIZE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let stored: Vec<(String, PathBuf, (u64, u64))> = serde_json::from_slice(&bytes)?;
    if stored.len() > MAX_PINS {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut pins = Vec::new();
    for (source, relative, identity) in stored {
        let Some((_, root)) = roots.iter().find(|(key, _)| *key == source) else {
            continue;
        };
        if !relative
            .components()
            .all(|c| matches!(c, Component::Normal(name) if name.to_str().is_some_and(visible)))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let file = ResultFile {
            path: root.join(relative),
            identity,
        };
        if file.path.as_os_str().len() <= 4096 && allowed(&file, roots) && !file.pinned(&pins) {
            pins.push(file);
        }
    }
    Ok(pins)
}

fn save_pins(dir: &fs::File, roots: &[(&str, PathBuf)], pins: &[ResultFile]) -> io::Result<()> {
    let mut stored = Vec::new();
    for file in pins {
        let (source, relative) = roots
            .iter()
            .find_map(|(source, root)| file.path.strip_prefix(root).ok().map(|path| (source, path)))
            .ok_or(io::ErrorKind::PermissionDenied)?;
        stored.push((source, relative, file.identity));
    }
    let bytes = serde_json::to_vec(&stored)?;
    if bytes.len() > MAX_SNAPSHOT_SIZE || !enabled() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let temp = format!("pins.{}.tmp", std::process::id());
    let mut file = fs::File::from(openat(
        dir,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = file
        .write_all(&bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            if !enabled() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(renameat(dir, temp.as_str(), dir, PINS)?)
        });
    if result.is_err() {
        unlinkat(dir, temp.as_str(), AtFlags::empty())?;
    }
    result?;
    dir.sync_all()
}

fn pin(roots: &[(&str, PathBuf)], file: &ResultFile, pinned: bool) -> io::Result<Vec<ResultFile>> {
    if !allowed(file, roots) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let dir = storage(true)?;
    dir.try_lock()?;
    let mut pins = load_pins(&dir, roots)?;
    if file.pinned(&pins) != pinned {
        if pinned {
            if pins.len() == MAX_PINS {
                return Err(io::ErrorKind::QuotaExceeded.into());
            }
            pins.insert(0, file.clone());
        } else {
            pins.retain(|other| other.identity != file.identity);
        }
        save_pins(&dir, roots, &pins)?;
    }
    Ok(pins)
}

fn open(file: &ResultFile, roots: &[(&str, PathBuf)]) -> io::Result<()> {
    if !allowed(file, roots) || !enabled() || !crate::ALLOW_LAUNCH.load(Ordering::Acquire) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut child = Command::new("gio")
        .arg("open")
        .arg(&file.path)
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[derive(Default)]
struct Documents {
    query: String,
    shown: Vec<(u32, ResultFile)>,
    next: u32,
}

impl Documents {
    fn file(&self, id: u32) -> Result<&ResultFile, &'static str> {
        self.shown
            .iter()
            .find(|(sent, _)| *sent == id)
            .map(|(_, file)| file)
            .ok_or("Document unavailable")
    }

    fn handle(&mut self, job: Job) -> Result<Option<Event>, String> {
        let roots = roots();
        let pins = match job {
            Job::Search(text) => {
                self.shown.clear();
                if text.len() > 1024 {
                    return Err("Document query too long".into());
                }
                self.query = text;
                storage(false)
                    .and_then(|dir| load_pins(&dir, &roots))
                    .unwrap_or_default()
            }
            Job::Pin { id, pinned } => pin(&roots, self.file(id)?, pinned).map_err(|error| {
                if error.kind() == io::ErrorKind::QuotaExceeded {
                    format!("You can pin up to {MAX_PINS} documents")
                } else {
                    "Could not update pinned documents".into()
                }
            })?,
            Job::Open(id) => {
                if crate::ALLOW_LAUNCH.load(Ordering::Acquire) {
                    open(self.file(id)?, &roots).map_err(|_| "Could not open document")?;
                }
                return Ok(None);
            }
        };
        let previous = std::mem::take(&mut self.shown);
        let items = search(&self.query, &roots, &pins)
            .into_iter()
            .map(|file| {
                let id = previous
                    .iter()
                    .find(|(_, old)| old == &file)
                    .map(|(id, _)| *id)
                    .unwrap_or_else(|| {
                        self.next = self.next.wrapping_add(1);
                        self.next
                    });
                let item = Document {
                    id,
                    name: file
                        .path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    folder: file
                        .path
                        .parent()
                        .and_then(Path::file_name)
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    pinned: file.pinned(&pins),
                };
                self.shown.push((id, file));
                item
            })
            .collect();
        Ok(Some(Event::Documents {
            query: self.query.clone(),
            items,
        }))
    }
}

pub fn start(channel: UnixDatagram) -> io::Result<mpsc::SyncSender<Job>> {
    let (tx, rx) = mpsc::sync_channel(16);
    thread::Builder::new()
        .name("documents".into())
        .spawn(move || {
            let mut documents = Documents::default();
            for job in rx {
                if !enabled() {
                    break;
                }
                let event = match documents.handle(job) {
                    Ok(Some(event)) => event,
                    Ok(None) => continue,
                    Err(error) => Event::Error(error),
                };
                let Ok(bytes) = serde_json::to_vec(&event) else {
                    break;
                };
                if !enabled() || channel.send(&bytes).is_err() {
                    break;
                }
            }
        })?;
    Ok(tx)
}
