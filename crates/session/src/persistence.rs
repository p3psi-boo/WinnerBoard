use crate::{OutputKey, SavedDesktop};
use std::{
    env, fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
};
use winnerboard_core::{MAX_SNAPSHOT_SIZE, WorkspaceId};

fn directory() -> io::Result<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".local/state"))
        })
        .map(|root| root.join("winnerboard"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no state directory"))
}

fn read(path: &Path) -> io::Result<Option<SavedDesktop>> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > MAX_SNAPSHOT_SIZE as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_SNAPSHOT_SIZE as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SNAPSHOT_SIZE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut snapshot: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if let Some(settings) = snapshot["settings"].as_object_mut()
        && !settings.contains_key("mouseScrollSpeed")
        && let Some(speed) = settings.get("scrollSpeed")
    {
        settings.insert("mouseScrollSpeed".into(), speed.clone());
    }
    let mut value: SavedDesktop = serde_json::from_value(snapshot)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if value.version == 1 && value.desks.is_empty() && value.windows.is_empty() {
        value.desks = vec![
            (WorkspaceId(1), "Reading".into()),
            (WorkspaceId(2), "Coding".into()),
        ];
        value.version = 2;
    }
    validate(&value)?;
    Ok(Some(value))
}

fn validate(value: &SavedDesktop) -> io::Result<()> {
    let settings = &value.settings;
    let desks = &value.desks;
    let known = |id| desks.iter().any(|(other, _)| *other == id);
    let valid_geometry = |window: &crate::SavedWindow| {
        known(window.workspace)
            && window
                .size
                .is_none_or(|size| size.into_iter().all(|n| (1..=16_384).contains(&n)))
    };
    if value.version != 2
        || !(1..=16).contains(&desks.len())
        || desks.len() != value.layouts.len()
        || !known(value.workspace)
        || value.columns.len() > desks.len()
        || value.columns.iter().enumerate().any(|(i, (id, _))| {
            !known(*id) || value.columns[..i].iter().any(|(other, _)| other == id)
        })
        || value.pointer_profiles.len() > 64
        || value.pointer_profiles.iter().any(|(key, options)| {
            key.is_empty()
                || key.len() > 256
                || key.chars().any(char::is_control)
                || !options.valid()
        })
        || value.outputs.len() > 16
        || value.outputs.iter().enumerate().any(|(i, output)| {
            !known(output.workspace)
                || value.outputs[..i]
                    .iter()
                    .any(|other| other.key == output.key)
                || output
                    .position
                    .is_some_and(|p| p.into_iter().any(|v| v.unsigned_abs() > 32768))
                || !matches!(output.rotation, 0 | 90 | 180 | 270)
                || !(100..=300).contains(&output.scale)
                || !output.scale.is_multiple_of(25)
                || match &output.key {
                    OutputKey::Connector(name) => {
                        name.is_empty() || name.len() > 128 || name.chars().any(char::is_control)
                    }
                    OutputKey::Virtual(n) | OutputKey::Extension(n) => !(1..=7).contains(n),
                    OutputKey::Primary(_) => false,
                }
                || (matches!(
                    output.key,
                    OutputKey::Virtual(_)
                        | OutputKey::Extension(_)
                        | OutputKey::Primary(winnerboard_core::DisplayKind::Virtual)
                ) && (!(320..=4096).contains(&output.size[0])
                    || !(240..=4096).contains(&output.size[1])
                    || !(24_000..=120_000).contains(&output.refresh)))
        })
        || desks.iter().enumerate().any(|(i, (id, name))| {
            id.0 == 0
                || desks[..i].iter().any(|(other, _)| other == id)
                || name.trim().is_empty()
                || name.chars().count() > 40
                || name.chars().any(char::is_control)
        })
        || settings.pinned.len() > 8
        || settings.disabled_components.len()
            > winnerboard_core::components::MAX_DISABLED_COMPONENTS
        || settings
            .disabled_components
            .iter()
            .any(|id| !winnerboard_core::components::valid_id(id))
        || settings.recent.len() > 6
        || settings.note.len() > 768
        || settings.tasks.len() > 32
        || settings.tasks.iter().any(|(task, _)| task.len() > 160)
        || [&settings.widgets, &settings.wide_widgets]
            .into_iter()
            .any(|widgets| {
                widgets
                    .iter()
                    .enumerate()
                    .any(|(i, widget)| widgets[..i].contains(widget))
            })
        || !(-100..=100).contains(&settings.touchpad_speed)
        || !(-100..=100).contains(&settings.mouse_speed)
        || !matches!(settings.grid, 0 | 2..=4)
        || !(25..=300).contains(&settings.scroll_speed)
        || !(25..=300).contains(&settings.mouse_scroll_speed)
        || !settings.gestures.valid()
        || !(8..=32).contains(&settings.edge_width)
        || !(150..=750).contains(&settings.overview_delay)
        || settings.auto_lock_minutes > 120
        || value.windows.len() > 48
        || value.windows.iter().any(|window| {
            !valid_geometry(window)
                || window.app.starts_with('-')
                || window.app.chars().any(char::is_whitespace)
        })
        || value.sessions.len() > 32
        || value
            .sessions
            .iter()
            .enumerate()
            .any(|(i, (token, name, window))| {
                token.len() != 32
                    || !token
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    || name.len() > 128
                    || name.contains('\0')
                    || !window.app.is_empty()
                    || !valid_geometry(window)
                    || value.sessions[..i]
                        .iter()
                        .any(|(id, key, _)| id == token && key == name)
            })
        || settings
            .pinned
            .iter()
            .chain(&settings.recent)
            .chain(value.windows.iter().map(|window| &window.app))
            .any(|id| id.is_empty() || id.contains('/') || id.chars().any(char::is_control))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

pub fn load() -> io::Result<Option<SavedDesktop>> {
    read(&directory()?.join("desktop.json"))
}

pub struct Writer {
    pending: Arc<Mutex<Option<SavedDesktop>>>,
    wake: mpsc::SyncSender<()>,
    worker: thread::JoinHandle<()>,
}

impl Writer {
    pub fn start(failed: impl Fn() + Send + 'static) -> io::Result<Self> {
        let pending = Arc::<Mutex<Option<SavedDesktop>>>::default();
        let next = pending.clone();
        let (wake, requests) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("desktop-save".into())
            .spawn(move || {
                let mut last = None;
                for () in requests {
                    // Drop the mailbox lock before comparing, serializing or syncing to disk.
                    let Some(desktop) = next.lock().unwrap().take() else {
                        continue;
                    };
                    if last.as_ref() == Some(&desktop) {
                        continue;
                    }
                    match save(&desktop) {
                        Ok(()) => last = Some(desktop),
                        Err(error) => {
                            last = None;
                            eprintln!("Saving desktop: {error}");
                            failed();
                        }
                    }
                }
            })?;
        Ok(Self {
            pending,
            wake,
            worker,
        })
    }

    pub fn submit(&self, desktop: SavedDesktop) {
        if self.pending.lock().unwrap().replace(desktop).is_none()
            && let Err(error) = self.wake.try_send(())
        {
            eprintln!("Scheduling desktop save: {error}");
        }
    }

    pub fn finish(self) -> io::Result<()> {
        drop(self.wake);
        self.worker
            .join()
            .map_err(|_| io::Error::other("Desktop save worker stopped unexpectedly"))
    }
}

fn save(value: &SavedDesktop) -> io::Result<()> {
    validate(value)?;
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_SNAPSHOT_SIZE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let dir = directory()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    if !dir.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let path = dir.join("desktop.json");
    read(&path)?;
    let temp = dir.join(format!(".desktop.{}.tmp", std::process::id()));
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = file
        .write_all(&bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        fs::remove_file(temp)?;
    }
    result?;
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use winnerboard_core::Layout;

    #[test]
    fn restore_migrates_legacy_layouts_and_rejects_invalid_snapshots() -> io::Result<()> {
        let dir = env::temp_dir().join(format!("winnerboard-restore-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let path = dir.join("desktop.json");
        let mut snapshot = json!({
            "version": 1, "workspace": 2, "layouts": ["split", "tiled"],
            "settings": {"grid": 4, "scrollSpeed": 300, "autoLockMinutes": 120}
        });
        fs::write(&path, snapshot.to_string())?;
        let restored = read(&path)?.unwrap();
        assert_eq!(restored.version, 2);
        assert_eq!(restored.settings.mouse_scroll_speed, 300);
        assert_eq!(restored.workspace, WorkspaceId(2));
        assert_eq!(restored.layouts, [Layout::Split, Layout::Tiled]);
        assert_eq!(
            restored.desks,
            [
                (WorkspaceId(1), "Reading".into()),
                (WorkspaceId(2), "Coding".into())
            ]
        );
        assert!(restored.windows.is_empty());

        let reject = |bytes: &str| -> io::Result<()> {
            fs::write(&path, bytes)?;
            assert!(
                matches!(read(&path), Err(error) if error.kind() == io::ErrorKind::InvalidData),
                "{bytes}"
            );
            Ok(())
        };
        reject("{")?;
        snapshot = serde_json::to_value(restored)?;
        snapshot["desks"][0][0] = json!(2);
        reject(&snapshot.to_string())?;
        snapshot["desks"][0][0] = json!(1);
        snapshot["workspace"] = json!(3);
        reject(&snapshot.to_string())?;
        snapshot["workspace"] = json!(2);
        snapshot["windows"] = json!([{
            "app": "editor", "workspace": 3, "position": [12, 34], "size": [800, 600],
            "maximized": false, "minimized": false, "fullscreen": false
        }]);
        reject(&snapshot.to_string())?;
        snapshot["windows"][0]["workspace"] = json!(1);
        for (key, value) in [
            ("grid", 1),
            ("grid", 5),
            ("scrollSpeed", 24),
            ("scrollSpeed", 301),
            ("autoLockMinutes", 121),
        ] {
            snapshot["settings"] = json!({(key): value});
            reject(&snapshot.to_string())?;
        }
        snapshot["settings"] = json!({"grid": 2, "scrollSpeed": 25});
        fs::write(&path, snapshot.to_string())?;
        let restored = read(&path)?.unwrap();
        assert_eq!(restored.windows[0].workspace, WorkspaceId(1));
        assert_eq!(restored.windows[0].size, Some([800, 600]));
        fs::remove_file(path)?;
        fs::remove_dir(dir)
    }
}
