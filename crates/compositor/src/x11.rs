use std::{
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        net::UnixDatagram,
        process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use smithay::reexports::{
    calloop::{
        EventLoop, Interest, Mode, PostAction,
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    rustix::process::{Pid, PidfdFlags, Signal, kill_process_group, pidfd_open},
};

use crate::{Result, State};

pub struct X11 {
    display: String,
    runtime: tempfile::TempDir,
    child: Child,
}

impl X11 {
    pub fn display(&self) -> &str {
        &self.display
    }

    pub fn authority(&self) -> PathBuf {
        self.runtime.path().join("Xauthority")
    }

    pub fn start(socket: &OsStr, events: &EventLoop<State>) -> Result<()> {
        let parent =
            PathBuf::from(env::var_os("XDG_RUNTIME_DIR").ok_or("Missing XDG_RUNTIME_DIR")?);
        if !parent.is_absolute() {
            return Err("Invalid XDG_RUNTIME_DIR".into());
        }
        let runtime = tempfile::Builder::new()
            .prefix("wb-x11-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&parent)?;
        let notify = runtime.path().join("ready");
        let reader = UnixDatagram::bind(&notify)?;
        reader.set_nonblocking(true)?;
        let number = (1000 + getrandom::u32().map_err(io::Error::other)? % 48_000).to_string();
        let display = format!(":{number}");
        let authority = runtime.path().join("Xauthority");
        let hostname = fs::read("/proc/sys/kernel/hostname")?;
        let mut cookie = [0; 16];
        getrandom::fill(&mut cookie).map_err(io::Error::other)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&authority)?;
        file.write_all(&256u16.to_be_bytes())?; // FamilyLocal
        for field in [
            hostname.strip_suffix(b"\n").unwrap_or(&hostname),
            number.as_bytes(),
            b"MIT-MAGIC-COOKIE-1",
            &cookie,
        ] {
            file.write_all(&(field.len() as u16).to_be_bytes())?;
            file.write_all(field)?;
        }
        let child = Command::new("xwayland-satellite")
            .arg(&display)
            .args(["-nolisten", "tcp", "-auth"])
            .arg(authority)
            .env_clear()
            .env("PATH", env::var_os("PATH").ok_or("Missing PATH")?)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("WAYLAND_DISPLAY", parent.join(socket))
            .env("NOTIFY_SOCKET", notify)
            .env("RUST_LOG", "error")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?;

        let handle = events.handle().downgrade();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut pending = Some(Self {
            display,
            runtime,
            child,
        });
        let mut stopping = false;
        events
            .handle()
            .insert_source(Timer::immediate(), move |_, _, state| {
                let mut x11 = pending.take().unwrap();
                if stopping {
                    drop(x11);
                    state.x11_exited();
                    return TimeoutAction::Drop;
                }
                let ready = (|| -> Result<bool> {
                    let child = &mut x11.child;
                    if let Some(status) = child.try_wait()? {
                        return Err(format!("Xwayland exited: {status}").into());
                    }
                    let mut bytes = [0u8; 64];
                    match reader.recv(&mut bytes) {
                        Ok(n) if bytes[..n].split(|b| *b == b'\n').any(|s| s == b"READY=1") => (),
                        Ok(_) => return Err("Invalid Xwayland readiness notification".into()),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return Err("Xwayland startup timed out".into());
                            }
                            return Ok(false);
                        }
                        Err(error) => return Err(error.into()),
                    }
                    let pidfd = pidfd_open(Pid::from_child(child), PidfdFlags::empty())?;
                    handle.upgrade().ok_or("Event loop closed")?.insert_source(
                        Generic::new(pidfd, Interest::READ, Mode::Level),
                        |_, _, state| {
                            state.x11_exited();
                            Ok(PostAction::Remove)
                        },
                    )?;
                    Ok(true)
                })();
                match ready {
                    Ok(false) => {
                        pending = Some(x11);
                        return TimeoutAction::ToDuration(Duration::from_millis(20));
                    }
                    Ok(true) => state.x11_ready(x11),
                    Err(error) => {
                        eprintln!("Starting Xwayland: {error}");
                        let child = &mut x11.child;
                        if matches!(child.try_wait(), Ok(None))
                            && kill_process_group(Pid::from_child(child), Signal::TERM).is_ok()
                        {
                            stopping = true;
                            pending = Some(x11);
                            return TimeoutAction::ToDuration(Duration::from_millis(100));
                        }
                        drop(x11);
                        state.x11_exited();
                    }
                }
                TimeoutAction::Drop
            })?;
        Ok(())
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        let child = &mut self.child;
        if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = kill_process_group(Pid::from_child(child), Signal::TERM);
            for _ in 0..10 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
            let _ = child.wait();
        }
    }
}
