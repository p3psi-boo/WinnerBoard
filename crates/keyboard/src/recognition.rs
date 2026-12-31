use std::{
    env,
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

static ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Job {
    ready: UnixStream,
    result: mpsc::Receiver<io::Result<Vec<String>>>,
}

impl Job {
    pub fn start(program: &Path, width: u32, height: u32, pixels: Vec<u8>) -> io::Result<Job> {
        if !program.is_absolute()
            || !(1..=1024).contains(&width)
            || !(1..=1024).contains(&height)
            || pixels.len() != (width * height) as usize
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let active = ACTIVE.fetch_add(1, Ordering::Relaxed);
        let slot = Slot;
        if active >= 2 {
            return Err(ErrorKind::WouldBlock.into());
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let program = program.to_owned();
        let (ready, mut worker) = UnixStream::pair()?;
        worker.set_nonblocking(true)?;
        let (sender, result) = mpsc::channel();
        thread::Builder::new().spawn(move || {
            let output = recognize(&program, width, height, pixels, &mut worker, deadline);
            drop(slot);
            if sender.send(output).is_ok() {
                let _ = worker.write_all(&[1]);
            }
        })?;
        Ok(Job { ready, result })
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.ready.as_fd()
    }

    pub fn finish(self) -> io::Result<Vec<String>> {
        self.result.try_recv().map_err(io::Error::other)?
    }
}

fn recognize(
    program: &Path,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    worker: &mut UnixStream,
    deadline: Instant,
) -> io::Result<Vec<String>> {
    if !program.metadata()?.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let (mut input, stdin) = UnixStream::pair()?;
    let (mut output, stdout) = UnixStream::pair()?;
    input.set_nonblocking(true)?;
    output.set_nonblocking(true)?;
    write!(input, "P5\n{width} {height}\n255\n")?;
    let mut child = Command::new("bwrap")
        .env_clear()
        .env("PATH", env::var_os("PATH").ok_or(ErrorKind::NotFound)?)
        .args([
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--ro-bind",
            "/nix/store",
            "/nix/store",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(program)
        .args(["/recognizer", "--chdir", "/", "--", "/recognizer"])
        .stdin(OwnedFd::from(stdin))
        .stdout(OwnedFd::from(stdout))
        .stderr(Stdio::null())
        .spawn()?;

    let mut remaining = pixels.as_slice();
    let mut bytes = [0; 1025];
    let mut len = 0;
    let result = (|| {
        loop {
            if Instant::now() >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
            match worker.read(&mut [0]) {
                Ok(_) => return Err(ErrorKind::Interrupted.into()),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            if !remaining.is_empty() {
                match input.write(remaining) {
                    Ok(n) => {
                        remaining = &remaining[n..];
                        if remaining.is_empty() {
                            input.shutdown(std::net::Shutdown::Write)?;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            match output.read(&mut bytes[len..]) {
                Ok(0) => {
                    if let Some(status) = child.try_wait()? {
                        if !status.success() || !remaining.is_empty() {
                            return Err(ErrorKind::InvalidData.into());
                        }
                        return Ok(());
                    }
                }
                Ok(n) => {
                    len += n;
                    if len == bytes.len() {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            thread::sleep(Duration::from_millis(2));
        }
    })();
    if let Err(error) = result {
        let _ = child.kill();
        child.wait()?;
        return Err(error);
    }

    let text = std::str::from_utf8(&bytes[..len]).map_err(|_| ErrorKind::InvalidData)?;
    let mut candidates = Vec::new();
    for line in text.strip_suffix('\n').unwrap_or(text).split('\n') {
        if candidates.len() == 5
            || line.len() > 96
            || line.trim().is_empty()
            || line.chars().any(char::is_control)
        {
            return Err(ErrorKind::InvalidData.into());
        }
        candidates.push(line.to_owned());
    }
    Ok(candidates)
}
