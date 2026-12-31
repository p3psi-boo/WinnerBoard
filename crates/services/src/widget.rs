use rquickjs::{Array, Context, Function, Object, Runtime, context::intrinsic};
use rustix::{
    fs::{OFlags, fcntl_setfl},
    process::{Resource, Rlimit, setrlimit},
};
use std::{
    env,
    io::{self, ErrorKind, Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Command, Stdio},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

pub(crate) fn run() -> io::Result<()> {
    for (resource, limit) in [
        (Resource::Core, 0),
        (Resource::Cpu, 1),
        (Resource::As, 128 << 20),
        (Resource::Stack, 4 << 20),
    ] {
        setrlimit(
            resource,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )?;
    }

    // JSON escapes can expand each input byte to six bytes.
    let mut input = Vec::new();
    io::stdin().take(32768).read_to_end(&mut input)?;
    if input.len() == 32768 {
        return Err(ErrorKind::InvalidInput.into());
    }
    let (program, title, value, minute): (String, String, String, u64) =
        serde_json::from_slice(&input).map_err(|_| ErrorKind::InvalidInput)?;
    if program.len() > 4096 || title.len() > 128 || value.len() > 128 {
        return Err(ErrorKind::InvalidInput.into());
    }

    let runtime = Runtime::new().map_err(|_| ErrorKind::OutOfMemory)?;
    runtime.set_memory_limit(8 << 20);
    runtime.set_max_stack_size(256 << 10);
    let deadline = Instant::now() + Duration::from_millis(50);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let context =
        Context::custom::<intrinsic::Eval>(&runtime).map_err(|_| ErrorKind::InvalidData)?;
    let output = context
        .with(|ctx| -> rquickjs::Result<[String; 2]> {
            ctx.globals().get::<_, Object>("Math")?.remove("random")?;
            let input = Object::new(ctx.clone())?;
            input.set("title", title)?;
            input.set("value", value)?;
            input.set("minute", minute as f64)?;
            let render: Function = ctx.eval(format!("({program}\n)"))?;
            let result: Array = render.call((input,))?;
            if result.as_object().get::<_, f64>("length")? != 2.0 {
                return Err(rquickjs::Error::new_from_js("array", "pair"));
            }
            Ok([result.get(0)?, result.get(1)?])
        })
        .map_err(|_| ErrorKind::InvalidData)?;
    if output.iter().any(|s| s.len() > 128) {
        return Err(ErrorKind::InvalidData.into());
    }
    io::stdout().write_all(&serde_json::to_vec(&output)?)
}

pub(crate) fn evaluate(
    program: &str,
    title: &str,
    value: &str,
    minute: u64,
) -> io::Result<[String; 2]> {
    // Queue the entire request before spawn so a stalled worker cannot block the caller.
    let (mut sender, receiver) = UnixStream::pair()?;
    sender.set_nonblocking(true)?;
    sender.write_all(&serde_json::to_vec(&(program, title, value, minute))?)?;
    drop(sender);

    let deadline = Instant::now() + Duration::from_millis(500);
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
            "--ro-bind",
        ])
        .arg(env::current_exe()?)
        .args(["/worker", "--", "/worker", "--render-widget"])
        .stdin(OwnedFd::from(receiver))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        let error = match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(ErrorKind::InvalidData.into()),
            Ok(None) if !crate::RUN_WIDGETS.load(Ordering::Acquire) => {
                ErrorKind::Interrupted.into()
            }
            Ok(None) if Instant::now() >= deadline => ErrorKind::TimedOut.into(),
            Ok(None) => {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            Err(error) => error,
        };
        let _ = child.kill();
        child.wait()?;
        return Err(error);
    }

    let stdout = child.stdout.ok_or(ErrorKind::BrokenPipe)?;
    fcntl_setfl(&stdout, OFlags::NONBLOCK)?;
    let mut bytes = Vec::new();
    stdout.take(2048).read_to_end(&mut bytes)?;
    if bytes.len() == 2048 {
        return Err(ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&bytes).map_err(|_| ErrorKind::InvalidData.into())
}
