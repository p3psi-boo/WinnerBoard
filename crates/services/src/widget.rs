use rquickjs::{Array, Context, Function, Null, Object, Runtime, context::intrinsic};
use rustix::process::{Resource, Rlimit, setrlimit};
use std::{
    env,
    io::{self, ErrorKind, Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) struct Input<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub value: &'a str,
    pub minute: u64,
    pub action: Option<&'a str>,
    pub state: Option<&'a str>,
    pub response: Option<&'a str>,
}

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
    io::stdin().take(65536).read_to_end(&mut input)?;
    if input.len() == 65536 {
        return Err(ErrorKind::InvalidInput.into());
    }
    let (program, title, value, minute, action, state, response) = serde_json::from_slice::<(
        String,
        String,
        String,
        u64,
        Option<String>,
        Option<String>,
        Option<String>,
    )>(&input)
    .map_err(|_| ErrorKind::InvalidInput)?;
    if program.len() > 4096
        || title.len() > 128
        || value.len() > 128
        || action.as_ref().is_some_and(|s| s.len() > 32)
        || state.as_ref().is_some_and(|s| s.len() > 1024)
        || response.as_ref().is_some_and(|s| s.len() > 4096)
    {
        return Err(ErrorKind::InvalidInput.into());
    }

    let runtime = Runtime::new().map_err(|_| ErrorKind::OutOfMemory)?;
    runtime.set_memory_limit(8 << 20);
    runtime.set_max_stack_size(256 << 10);
    let deadline = Instant::now() + Duration::from_millis(50);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let context =
        Context::custom::<intrinsic::Eval>(&runtime).map_err(|_| ErrorKind::InvalidData)?;
    let output: ([String; 2], Option<String>) = context
        .with(|ctx| -> rquickjs::Result<_> {
            ctx.globals().get::<_, Object>("Math")?.remove("random")?;
            let input = Object::new(ctx.clone())?;
            input.set("title", title)?;
            input.set("value", value)?;
            input.set("minute", minute as f64)?;
            let can_write = action.is_some() && state.is_some();
            for (key, text) in [("action", action), ("state", state), ("response", response)] {
                match text {
                    Some(text) => input.set(key, text)?,
                    None => input.set(key, Null)?,
                }
            }
            let render: Function = ctx.eval(format!("({program}\n)"))?;
            let result: Array = render.call((input,))?;
            let new_state = match result.as_object().get::<_, f64>("length")? {
                2.0 => None,
                3.0 if can_write => Some(result.get(2)?),
                _ => return Err(rquickjs::Error::new_from_js("array", "widget output")),
            };
            Ok(([result.get(0)?, result.get(1)?], new_state))
        })
        .map_err(|_| ErrorKind::InvalidData)?;
    if output.0.iter().any(|s| s.len() > 128) || output.1.as_ref().is_some_and(|s| s.len() > 1024) {
        return Err(ErrorKind::InvalidData.into());
    }
    io::stdout().write_all(&serde_json::to_vec(&output)?)
}

pub(crate) fn evaluate(
    program: &str,
    input: Input<'_>,
) -> io::Result<([String; 2], Option<String>)> {
    // Queue the entire request before spawn so a stalled worker cannot block the caller.
    let (mut sender, receiver) = UnixStream::pair()?;
    sender.set_nonblocking(true)?;
    sender.write_all(&serde_json::to_vec(&(
        program,
        input.title,
        input.value,
        input.minute,
        input.action,
        input.state,
        input.response,
    ))?)?;
    drop(sender);

    // Escaped state can exceed a pipe buffer before the parent starts reading.
    let (stdout, writer) = UnixStream::pair()?;
    stdout.set_nonblocking(true)?;
    writer.set_nonblocking(true)?;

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
        .stdout(OwnedFd::from(writer))
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        let error = match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(ErrorKind::InvalidData.into()),
            Ok(None) if !crate::components::running(input.id) => ErrorKind::Interrupted.into(),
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

    let mut bytes = Vec::new();
    stdout.take(8192).read_to_end(&mut bytes)?;
    if bytes.len() == 8192 {
        return Err(ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&bytes).map_err(|_| ErrorKind::InvalidData.into())
}
