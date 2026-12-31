use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};
use winnerboard_core::App;

pub struct Applications(Vec<(App, PathBuf)>);

impl Applications {
    pub fn discover() -> Self {
        let home = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".local/share")));
        let dirs = env::var_os("XDG_DATA_DIRS")
            .filter(|dirs| !dirs.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .find_map(|key| env::var(key).ok().filter(|value| !value.is_empty()))
            .unwrap_or_default();
        let locale = locale.split('.').next().unwrap_or_default();
        let language = locale.split('_').next().unwrap_or_default();
        let suffixes = [
            format!("[{locale}]"),
            format!("[{language}]"),
            String::new(),
        ];
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        if executable("gio").is_some() {
            let data_dirs: Vec<_> = home
                .into_iter()
                .chain(env::split_paths(&dirs))
                .filter(|dir| dir.is_absolute())
                .collect();
            'directories: for dir in &data_dirs {
                let root = dir.join("applications");
                let mut pending = vec![root.clone()];
                while let Some(dir) = pending.pop() {
                    let Ok(files) = fs::read_dir(dir) else {
                        continue;
                    };
                    for file in files.flatten() {
                        let path = file.path();
                        if file.file_type().is_ok_and(|kind| kind.is_dir()) {
                            pending.push(path);
                            continue;
                        }
                        if path.extension().is_none_or(|ext| ext != "desktop") {
                            continue;
                        }
                        let Some(relative) = path.strip_prefix(&root).ok().and_then(Path::to_str)
                        else {
                            continue;
                        };
                        let id = relative.replace('/', "-");
                        if id.len() <= 255
                            && !id.chars().any(char::is_control)
                            && seen.insert(id.clone())
                            && let Some(app) = desktop_app(&path, id, &suffixes, &data_dirs)
                        {
                            entries.push((app, path));
                            if entries.len() == 4096 {
                                break 'directories;
                            }
                        }
                    }
                }
            }
        }
        entries.sort_by_cached_key(|(app, _)| (app.name.to_lowercase(), app.id.clone()));
        if let Some(path) = executable("weston-terminal")
            && !seen.contains("weston-terminal.desktop")
        {
            entries.insert(
                0,
                (
                    App {
                        id: "weston-terminal".into(),
                        name: "Terminal".into(),
                        keywords: String::new(),
                        icon: None,
                        startup_class: Some("org.freedesktop.weston.wayland-terminal".into()),
                    },
                    path,
                ),
            );
        }
        if let Ok(exe) = env::current_exe()
            && let Some(path) = exe
                .with_file_name("winnerboard-ink")
                .to_str()
                .and_then(executable)
        {
            entries.insert(
                0,
                (
                    App {
                        id: "winnerboard-ink".into(),
                        name: "Ink".into(),
                        keywords: "Quick note pen drawing handwriting 手写 笔记".into(),
                        icon: None,
                        startup_class: Some("dev.winnerboard.Ink".into()),
                    },
                    path,
                ),
            );
        }
        Self(entries)
    }

    pub fn list(&self) -> impl Iterator<Item = &App> {
        self.0.iter().map(|(app, _)| app)
    }

    pub fn launch(&self, id: &str) -> io::Result<()> {
        let (_, path) = self
            .0
            .iter()
            .find(|(app, _)| app.id == id)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let mut command = if id == "weston-terminal" || id == "winnerboard-ink" {
            let mut app = Command::new(path);
            if id == "winnerboard-ink"
                && winnerboard_session::persistence::load()?
                    .is_some_and(|state| state.settings.pen_only)
            {
                app.arg("--pen-only");
            }
            app
        } else {
            let mut gio = Command::new("gio");
            gio.arg("launch").arg(path);
            gio
        };
        if env::var_os("XAUTHORITY").is_some_and(|file| !Path::new(&file).is_file()) {
            command.env_remove("DISPLAY").env_remove("XAUTHORITY");
        }
        let mut child = command
            .env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

fn executable(name: &str) -> Option<PathBuf> {
    let available = |path: &Path| {
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    let path = Path::new(name);
    if path.is_absolute() {
        return available(path).then(|| path.to_owned());
    }
    if name.contains('/') {
        return None;
    }
    env::split_paths(&env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| available(path))
}

fn desktop_app(path: &Path, id: String, suffixes: &[String], data_dirs: &[PathBuf]) -> Option<App> {
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let fields: HashMap<_, _> = text
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect();
    if *fields.get("Type")? != "Application"
        || ["Hidden", "NoDisplay", "Terminal"].iter().any(|key| {
            fields
                .get(key)
                .is_some_and(|value| value.eq_ignore_ascii_case("true"))
        })
        || fields
            .get("TryExec")
            .is_some_and(|name| executable(name).is_none())
        || fields.get("Exec").is_none_or(|value| value.is_empty())
            && fields.get("DBusActivatable") != Some(&"true")
    {
        return None;
    }
    let localized = |key: &str| {
        suffixes.iter().find_map(|suffix| {
            fields
                .get(format!("{key}{suffix}").as_str())
                .filter(|value| !value.is_empty())
                .map(|value| value.replace(r"\s", " "))
        })
    };
    Some(App {
        id,
        name: localized("Name")
            .filter(|name| !name.trim().is_empty() && !name.chars().any(char::is_control))?
            .chars()
            .take(96)
            .collect(),
        icon: localized("Icon").and_then(|value| {
            if value.contains("..") || value.contains('\\') || value.chars().any(char::is_control) {
                return None;
            }
            let path = Path::new(&value);
            let name = if path.is_absolute() {
                let relative = data_dirs.iter().find_map(|dir| {
                    let relative = path.strip_prefix(dir).ok()?;
                    relative
                        .strip_prefix("icons")
                        .or_else(|_| relative.strip_prefix("pixmaps"))
                        .ok()
                })?;
                if value.ends_with('/') || !matches!(relative.extension()?.to_str()?, "png" | "svg")
                {
                    return None;
                }
                relative.file_stem()?.to_str()?
            } else {
                value.as_str()
            };
            (!name.trim().is_empty() && name != "." && name.len() <= 160 && !name.contains('/'))
                .then(|| name.to_owned())
        }),
        keywords: format!(
            "{} {}",
            localized("GenericName").unwrap_or_default(),
            localized("Keywords").unwrap_or_default().replace(';', " ")
        )
        .trim()
        .chars()
        .take(256)
        .collect(),
        startup_class: fields
            .get("StartupWMClass")
            .filter(|value| !value.is_empty() && value.len() <= 255)
            .map(|value| value.replace(r"\s", " ")),
    })
}
