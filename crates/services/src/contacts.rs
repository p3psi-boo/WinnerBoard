use rustix::{
    fs::{CWD, Mode, OFlags, ResolveFlags, openat2},
    process::geteuid,
};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::{fs::MetadataExt, net::UnixDatagram},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{atomic::Ordering, mpsc},
    thread,
    time::Duration,
};
use winnerboard_core::Contact;
use winnerboard_session::Event;

pub enum Job {
    Search(String),
    Compose(u32),
}

fn valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    email.len() <= 254
        && !local.is_empty()
        && local.len() <= 64
        && !local.starts_with(['-', '.'])
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn search(path: &Path, query: &str, next: &mut u32) -> io::Result<Vec<Contact>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let query = query.trim().to_lowercase();
    let mut items = Vec::new();
    if query.is_empty() {
        return Ok(items);
    }
    let file = File::from(openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o022 != 0
        || meta.nlink() != 1
        || meta.len() > LIMIT
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut data = String::new();
    file.take(LIMIT + 1).read_to_string(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }

    let mut lines = data.trim_start_matches('\u{feff}').lines().peekable();
    let mut active = false;
    let mut supported = false;
    let mut name = String::new();
    let mut emails = Vec::<String>::new();
    let mut line = String::new();
    while let Some(first) = lines.next() {
        line.clear();
        line.push_str(first);
        while let Some(fold) = lines.next_if(|s| s.starts_with([' ', '\t'])) {
            line.push_str(&fold[1..]);
        }
        if line.eq_ignore_ascii_case("BEGIN:VCARD") {
            active = true;
            supported = false;
            name.clear();
            emails.clear();
            continue;
        }
        if !active {
            continue;
        }
        if line.eq_ignore_ascii_case("END:VCARD") {
            active = false;
            if supported {
                let matched = name.to_lowercase().contains(&query);
                for email in emails.drain(..) {
                    if matched || email.to_ascii_lowercase().contains(&query) {
                        items.push(Contact {
                            id: *next,
                            name: if name.is_empty() {
                                email.clone()
                            } else {
                                name.clone()
                            },
                            email,
                        });
                        *next = next.wrapping_add(1);
                        if items.len() == 12 {
                            return Ok(items);
                        }
                    }
                }
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.split(';').next().unwrap().rsplit('.').next().unwrap();
        let value = value.trim();
        if key.eq_ignore_ascii_case("VERSION") {
            supported = matches!(value, "3.0" | "4.0");
        } else if key.eq_ignore_ascii_case("FN")
            && value.len() <= 512
            && !value.chars().any(char::is_control)
        {
            name = value
                .replace("\\,", ",")
                .replace("\\;", ";")
                .replace("\\\\", "\\");
        } else if key.eq_ignore_ascii_case("EMAIL") && valid_email(value) {
            emails.push(value.to_owned());
        }
    }
    Ok(items)
}

fn compose(contact: &Contact) -> io::Result<()> {
    if !crate::ALLOW_CONTACTS.load(Ordering::Acquire)
        || !crate::ALLOW_LAUNCH.load(Ordering::Acquire)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut child = Command::new("gio")
        .arg("open")
        .arg(format!("mailto:{}", contact.email))
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    for _ in 0..100 {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other("gio failed"))
            };
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    child.wait()?;
    Err(io::ErrorKind::TimedOut.into())
}

pub fn start(channel: UnixDatagram, path: PathBuf) -> io::Result<mpsc::SyncSender<Job>> {
    let (tx, rx) = mpsc::sync_channel(16);
    thread::Builder::new()
        .name("contacts".into())
        .spawn(move || {
            let mut shown = Vec::<Contact>::new();
            let mut next = 1u32;
            for job in rx {
                if !crate::ALLOW_CONTACTS.load(Ordering::Acquire) {
                    shown.clear();
                    continue;
                }
                let event = match job {
                    Job::Search(query) => {
                        shown.clear();
                        if query.len() > 1024 {
                            Event::Error("Contact query too long".into())
                        } else if let Ok(items) = search(&path, &query, &mut next) {
                            Event::Contacts { query, items }
                        } else {
                            Event::Error("Could not read contacts".into())
                        }
                    }
                    Job::Compose(id) => {
                        if crate::ALLOW_LAUNCH.load(Ordering::Acquire)
                            && shown
                                .iter()
                                .any(|item| item.id == id && compose(item).is_ok())
                        {
                            continue;
                        }
                        Event::Error("Could not compose email".into())
                    }
                };
                if !crate::ALLOW_CONTACTS.load(Ordering::Acquire) {
                    shown.clear();
                    continue;
                }
                let Ok(bytes) = serde_json::to_vec(&event) else {
                    break;
                };
                if channel.send(&bytes).is_err() {
                    break;
                }
                if let Event::Contacts { items, .. } = event {
                    shown = items;
                }
            }
        })?;
    Ok(tx)
}
