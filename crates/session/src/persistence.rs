use crate::{OutputKey, Recovery, SavedDesktop};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
};
use winnerboard_core::{Layout, MAX_SNAPSHOT_SIZE, Settings, WorkspaceId};

pub const WORKSPACES: [(WorkspaceId, &str); 2] =
    [(WorkspaceId(1), "Reading"), (WorkspaceId(2), "Coding")];

fn home(variable: &str, fallback: &str) -> io::Result<PathBuf> {
    env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::home_dir()
                .filter(|home| home.is_absolute())
                .map(|home| home.join(fallback))
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no {variable}")))
}

fn state_directory() -> io::Result<PathBuf> {
    Ok(home("XDG_STATE_HOME", ".local/state")?.join("winnerboard"))
}

pub fn data_directory() -> io::Result<PathBuf> {
    Ok(home("XDG_DATA_HOME", ".local/share")?.join("winnerboard"))
}

pub fn user_directory(key: &str, default: &str) -> io::Result<PathBuf> {
    let base = env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or(io::ErrorKind::NotFound)?;
    let path = home("XDG_CONFIG_HOME", ".config")?.join("user-dirs.dirs");
    let mut dirs = String::new();
    match path.metadata() {
        Ok(meta) if meta.is_file() && meta.len() <= 65536 => {
            fs::File::open(path)?
                .take(65537)
                .read_to_string(&mut dirs)?;
            if dirs.len() > 65536 {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    }
    let directory = if let Some((_, value)) = dirs
        .lines()
        .rev()
        .filter_map(|line| line.split_once('='))
        .find(|(name, _)| name.trim() == key)
    {
        let value = value
            .trim()
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .ok_or(io::ErrorKind::InvalidData)?;
        if let Some(relative) = value.strip_prefix("$HOME/") {
            base.join(relative.trim_start_matches('/'))
        } else {
            PathBuf::from(value)
        }
    } else {
        base.join(default)
    };
    if !directory.is_absolute()
        || directory == base
        || directory
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(directory)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, config: bool) -> io::Result<Option<T>> {
    let metadata = match if config {
        path.metadata()
    } else {
        path.symlink_metadata()
    } {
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
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read(path: &Path) -> io::Result<Option<SavedDesktop>> {
    let Some(mut snapshot) = read_json::<serde_json::Value>(path, false)? else {
        return Ok(None);
    };
    if let Some(settings) = snapshot["settings"].as_object_mut()
        && !settings.contains_key("mouseScrollSpeed")
        && let Some(speed) = settings.get("scrollSpeed")
    {
        settings.insert("mouseScrollSpeed".into(), speed.clone());
    }
    let mut value: SavedDesktop = serde_json::from_value(snapshot)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if value.version == 1 && value.desks.is_empty() && value.recovery.windows.is_empty() {
        value.desks = WORKSPACES.map(|(id, name)| (id, name.into())).into();
        value.version = 2;
    }
    validate(&value)?;
    Ok(Some(value))
}

fn validate(value: &SavedDesktop) -> io::Result<()> {
    let settings = &value.settings;
    let desks = &value.desks;
    let known = |id| desks.iter().any(|(other, _)| *other == id);
    if value.version != 2
        || !(1..=16).contains(&desks.len())
        || desks.len() != value.layouts.len()
        || !known(value.workspace)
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
        || settings
            .pinned
            .iter()
            .chain(&settings.recent)
            .any(|id| id.is_empty() || id.contains('/') || id.chars().any(char::is_control))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    validate_recovery(&value.recovery, desks)
}

fn validate_recovery(value: &Recovery, desks: &[(WorkspaceId, String)]) -> io::Result<()> {
    let known = |id| desks.iter().any(|(other, _)| *other == id);
    let valid_geometry = |window: &crate::SavedWindow| {
        known(window.workspace)
            && window
                .size
                .is_none_or(|size| size.into_iter().all(|n| (1..=16_384).contains(&n)))
    };
    if value.columns.len() > desks.len()
        || value.columns.iter().enumerate().any(|(i, (id, _))| {
            !known(*id) || value.columns[..i].iter().any(|(other, _)| other == id)
        })
        || value.windows.len() > 48
        || value.windows.iter().any(|window| {
            !valid_geometry(window)
                || window.app.is_empty()
                || window.app.starts_with('-')
                || window.app.contains('/')
                || window
                    .app
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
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
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

pub fn load_config() -> io::Result<Option<SavedDesktop>> {
    let dirs = env::var_os("XDG_CONFIG_DIRS")
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    for root in home("XDG_CONFIG_HOME", ".config")
        .into_iter()
        .chain(env::split_paths(&dirs).filter(|dir| dir.is_absolute()))
    {
        let path = root.join("winnerboard/desktop.json");
        let Some(mut config) =
            read_json::<serde_json::Map<String, serde_json::Value>>(&path, true)?
        else {
            continue;
        };
        if config.keys().any(|key| {
            !matches!(
                key.as_str(),
                "settings" | "workspace" | "desks" | "layouts" | "outputs" | "pointerProfiles"
            )
        }) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        config.insert("version".into(), 2.into());
        let settings = config
            .entry("settings")
            .or_insert_with(|| serde_json::json!({}));
        let defaults = serde_json::to_value(Settings::default())?;
        if settings.as_object().is_none_or(|fields| {
            fields.keys().any(|key| {
                matches!(key.as_str(), "note" | "tasks" | "recent") || defaults.get(key).is_none()
            })
        }) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        config
            .entry("desks")
            .or_insert_with(|| serde_json::json!(WORKSPACES));
        let desks = config["desks"]
            .as_array()
            .ok_or(io::ErrorKind::InvalidData)?;
        let count = desks.len();
        if !(1..=16).contains(&count) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let workspace = desks[0][0].clone();
        config.entry("workspace").or_insert(workspace);
        config
            .entry("layouts")
            .or_insert_with(|| serde_json::json!(vec![Layout::Floating; count]));
        let desktop = serde_json::from_value(serde_json::Value::Object(config))?;
        validate(&desktop)?;
        return Ok(Some(desktop));
    }
    Ok(None)
}

pub fn load_recovery(desks: &[(WorkspaceId, String)]) -> io::Result<Recovery> {
    let mut recovery =
        read_json::<Recovery>(&state_directory()?.join("session.json"), false)?.unwrap_or_default();
    let known = |id| desks.iter().any(|(other, _)| *other == id);
    recovery.columns.retain(|(id, _)| known(*id));
    recovery.windows.retain(|window| known(window.workspace));
    recovery
        .sessions
        .retain(|(_, _, window)| known(window.workspace));
    validate_recovery(&recovery, desks)?;
    Ok(recovery)
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Library {
    pub order: Vec<(usize, String)>,
    pub folders: Vec<(String, Vec<String>)>,
    pub desks: Vec<DeskTemplate>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeskTemplate {
    pub name: String,
    pub layout: Layout,
    pub windows: Vec<crate::SavedWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<([usize; 2], u16)>,
}

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserData {
    pub note: String,
    pub tasks: Vec<(String, bool)>,
    #[serde(default)]
    pub library: Library,
}

impl UserData {
    fn validate(&self) -> io::Result<()> {
        let valid_app = |id: &str| {
            !id.is_empty()
                && id.len() <= 255
                && !id.contains('/')
                && !id.chars().any(char::is_control)
        };
        let mut ordered = std::collections::BTreeSet::new();
        let mut grouped = std::collections::BTreeSet::new();
        if self.note.len() > 768
            || self.tasks.len() > 32
            || self.tasks.iter().any(|(task, _)| task.len() > 160)
            || self.library.order.len() > 128
            || self
                .library
                .order
                .iter()
                .any(|(_, id)| !valid_app(id) || !ordered.insert(id))
            || self.library.folders.iter().any(|(name, ids)| {
                name.trim().is_empty()
                    || name.chars().count() > 32
                    || name.chars().any(char::is_control)
                    || !(2..=16).contains(&ids.len())
                    || ids.iter().any(|id| !valid_app(id) || !grouped.insert(id))
            })
            || grouped.len() > 32
            || self.library.desks.len() > 6
            || self.library.desks.iter().any(|desk| {
                let mut paired = std::collections::BTreeSet::new();
                desk.name.trim().is_empty()
                    || desk.name.chars().count() > 40
                    || desk.name.chars().any(char::is_control)
                    || !(1..=12).contains(&desk.windows.len())
                    || desk.groups.iter().any(|(members, ratio)| {
                        desk.layout != Layout::Floating
                            || !(1..10_000).contains(ratio)
                            || members.iter().enumerate().any(|(side, &slot)| {
                                !paired.insert(slot)
                                    || desk.windows.get(slot).is_none_or(|w| {
                                        w.snapped != Some(side == 1)
                                            || w.minimized
                                            || w.fullscreen
                                            || w.maximized
                                    })
                            })
                    })
                    || desk.windows.iter().any(|window| {
                        !valid_app(&window.app)
                            || window
                                .size
                                .is_some_and(|size| size.iter().any(|v| !(1..=16_384).contains(v)))
                    })
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    pub fn load() -> io::Result<Self> {
        let path = data_directory()?.join("hub.json");
        if let Some(data) = read_json::<Self>(&path, false)? {
            data.validate()?;
            return Ok(data);
        }
        let Some(legacy) = read(&state_directory()?.join("desktop.json"))? else {
            return Ok(Self::default());
        };
        let data = Self {
            note: legacy.settings.note,
            tasks: legacy.settings.tasks,
            library: Library::default(),
        };
        if data != Self::default()
            && let Err(error) = save(&path, &data)
        {
            eprintln!("Migrating notes and tasks: {error}");
        }
        Ok(data)
    }
}

#[derive(Default)]
struct Pending {
    data: Option<UserData>,
    recovery: Option<Recovery>,
}

pub struct Writer {
    pending: Arc<Mutex<Pending>>,
    wake: mpsc::SyncSender<()>,
    worker: thread::JoinHandle<()>,
}

impl Writer {
    pub fn start(failed: impl Fn() + Send + 'static) -> io::Result<Self> {
        let pending = Arc::<Mutex<Pending>>::default();
        let next = pending.clone();
        let (wake, requests) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("desktop-save".into())
            .spawn(move || {
                let mut last = None;
                for () in requests {
                    let Pending { data, recovery } = std::mem::take(&mut *next.lock().unwrap());
                    if let Some(data) = data
                        && let Err(error) = data_directory().and_then(|dir| {
                            let path = dir.join("hub.json");
                            if let Some(current) = read_json::<UserData>(&path, false)? {
                                current.validate()?;
                            }
                            save(&path, &data)
                        })
                    {
                        eprintln!("Saving notes and tasks: {error}");
                        failed();
                    }
                    if let Some(recovery) = recovery
                        && last.as_ref() != Some(&recovery)
                    {
                        match state_directory()
                            .and_then(|dir| save(&dir.join("session.json"), &recovery))
                        {
                            Ok(()) => last = Some(recovery),
                            Err(error) => {
                                eprintln!("Saving session: {error}");
                                failed();
                            }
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

    pub fn submit_data(&self, settings: &Settings, library: &Library) {
        self.pending.lock().unwrap().data = Some(UserData {
            note: settings.note.clone(),
            tasks: settings.tasks.clone(),
            library: library.clone(),
        });
        self.notify();
    }

    pub fn submit_recovery(&self, recovery: Recovery) {
        self.pending.lock().unwrap().recovery = Some(recovery);
        self.notify();
    }

    fn notify(&self) {
        if let Err(mpsc::TrySendError::Disconnected(())) = self.wake.try_send(()) {
            eprintln!("Desktop save worker stopped unexpectedly");
        }
    }

    pub fn finish(self) -> io::Result<()> {
        drop(self.wake);
        self.worker
            .join()
            .map_err(|_| io::Error::other("Desktop save worker stopped unexpectedly"))
    }
}

fn save(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_SNAPSHOT_SIZE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let dir = path.parent().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    if !dir.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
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
        assert!(restored.recovery.windows.is_empty());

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
        assert_eq!(restored.recovery.windows[0].workspace, WorkspaceId(1));
        assert_eq!(restored.recovery.windows[0].size, Some([800, 600]));
        fs::remove_file(path)?;
        fs::remove_dir(dir)
    }
}
