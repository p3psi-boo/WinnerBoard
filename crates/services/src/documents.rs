use std::{
    cmp::Reverse,
    collections::BTreeSet,
    env, fs,
    io::{self, Read},
    os::unix::{fs::MetadataExt, net::UnixDatagram},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};
use winnerboard_core::Document;
use winnerboard_session::Event;

pub enum Job {
    Search(String),
    Open(u32),
}

fn indexed(dir: &Path) -> bool {
    matches!(dir.join(".noindex").symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

fn roots() -> Vec<PathBuf> {
    let Some(home) = env::home_dir().filter(|p| p.is_absolute()) else {
        return Vec::new();
    };
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join("user-dirs.dirs");
    let mut dirs = String::new();
    match config.symlink_metadata() {
        Ok(meta) if meta.is_file() && meta.len() <= 65536 => {
            if fs::File::open(config)
                .and_then(|f| f.take(65537).read_to_string(&mut dirs))
                .is_err()
                || dirs.len() > 65536
            {
                return Vec::new();
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => return Vec::new(),
    }
    [
        ("XDG_DOCUMENTS_DIR", "Documents"),
        ("XDG_DOWNLOAD_DIR", "Downloads"),
    ]
    .into_iter()
    .filter_map(|(key, default)| {
        let value = dirs
            .lines()
            .rev()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| name.trim() == key);
        let root = if let Some((_, value)) = value {
            let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
            if let Some(relative) = value.strip_prefix("$HOME/") {
                home.join(relative.trim_start_matches('/'))
            } else {
                PathBuf::from(value)
            }
        } else {
            home.join(default)
        };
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
                .all(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
        {
            return None;
        }
        Some(root)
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

struct ResultFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

fn search(query: &str) -> Vec<ResultFile> {
    let until = Instant::now() + Duration::from_millis(150);
    let query = query.trim().to_lowercase();
    let mut best = BTreeSet::new();
    let mut pending = roots();
    let mut remaining = 8192;
    'scan: while let Some(dir) = pending.pop() {
        if Instant::now() >= until {
            break;
        }
        if !indexed(&dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries {
            if remaining == 0 || Instant::now() >= until {
                break 'scan;
            }
            remaining -= 1;
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') || name.chars().any(char::is_control) {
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
            best.insert((position, Reverse(modified), path, meta.dev(), meta.ino()));
            if best.len() > 32 {
                best.pop_last();
            }
        }
    }
    best.into_iter()
        .map(|(_, _, path, dev, ino)| ResultFile { path, dev, ino })
        .collect()
}

fn open(file: &ResultFile) -> io::Result<()> {
    let path = &file.path;
    let allowed = roots().iter().any(|root| {
        path.starts_with(root)
            && path
                .ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(root))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .all(|dir| dir.symlink_metadata().is_ok_and(|m| m.is_dir()) && indexed(dir))
    });
    if !allowed || !document(path).is_some_and(|m| (m.dev(), m.ino()) == (file.dev, file.ino)) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if !crate::ALLOW_DOCUMENTS.load(Ordering::Acquire)
        || !crate::ALLOW_LAUNCH.load(Ordering::Acquire)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut child = Command::new("gio")
        .arg("open")
        .arg(path)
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

pub fn start(channel: UnixDatagram) -> io::Result<mpsc::SyncSender<Job>> {
    let (tx, rx) = mpsc::sync_channel(16);
    thread::Builder::new()
        .name("documents".into())
        .spawn(move || {
            let mut shown = Vec::new();
            let mut next = 1u32;
            for job in rx {
                if !crate::ALLOW_DOCUMENTS.load(Ordering::Acquire) {
                    break;
                }
                if matches!(job, Job::Open(_)) && !crate::ALLOW_LAUNCH.load(Ordering::Acquire) {
                    continue;
                }
                let event = match job {
                    Job::Search(query) if query.len() <= 1024 => {
                        shown.clear();
                        let items = search(&query)
                            .into_iter()
                            .map(|file| {
                                let id = next;
                                next = next.wrapping_add(1);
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
                                };
                                shown.push((id, file));
                                item
                            })
                            .collect();
                        Event::Documents { query, items }
                    }
                    Job::Search(_) => Event::Error("Document query too long".into()),
                    Job::Open(id) => {
                        if shown
                            .iter()
                            .any(|(sent, file)| *sent == id && open(file).is_ok())
                        {
                            continue;
                        }
                        Event::Error("Could not open document".into())
                    }
                };
                let Ok(bytes) = serde_json::to_vec(&event) else {
                    break;
                };
                if !crate::ALLOW_DOCUMENTS.load(Ordering::Acquire) || channel.send(&bytes).is_err()
                {
                    break;
                }
            }
        })?;
    Ok(tx)
}
