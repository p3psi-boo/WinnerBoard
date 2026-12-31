use std::cell::Cell;
use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError};
use ironrdp_server::{
    RdpsndServerHandler, RdpsndServerMessage, ServerEvent, ServerEventSender, SoundServerFactory,
};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use tokio::sync::{Semaphore, mpsc::UnboundedSender};

pub fn factory(monitor: String) -> Result<Box<dyn SoundServerFactory>> {
    ensure!(
        monitor.len() <= 127
            && monitor.strip_suffix(".monitor").is_some_and(|sink| {
                sink.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                    && sink
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            }),
        "--rdp-audio requires an exact NAME.monitor playback source"
    );
    Ok(Box::new(Factory {
        monitor: Cell::new(Some(monitor)),
        sender: None,
    }))
}

struct Factory {
    monitor: Cell<Option<String>>,
    sender: Option<UnboundedSender<ServerEvent>>,
}

impl ServerEventSender for Factory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.sender = Some(sender);
    }
}

impl SoundServerFactory for Factory {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        // The grant belongs to one connection, even if it never negotiates audio.
        let grant = self.monitor.take().zip(self.sender.clone());
        Box::new(Playback {
            formats: if grant.is_some() {
                [48_000, 44_100]
                    .map(|rate| AudioFormat {
                        format: WaveFormat::PCM,
                        n_channels: 2,
                        n_samples_per_sec: rate,
                        n_avg_bytes_per_sec: rate * 4,
                        n_block_align: 4,
                        bits_per_sample: 16,
                        data: None,
                    })
                    .into()
            } else {
                Vec::new()
            },
            grant,
            writes: Arc::new(Semaphore::new(2)),
            unconfirmed: Arc::new(AtomicUsize::new(0)),
            worker: None,
        })
    }
}

#[derive(Debug)]
struct Playback {
    formats: Vec<AudioFormat>,
    grant: Option<(String, UnboundedSender<ServerEvent>)>,
    writes: Arc<Semaphore>,
    unconfirmed: Arc<AtomicUsize>,
    worker: Option<thread::JoinHandle<()>>,
}

impl RdpsndServerHandler for Playback {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(
        &mut self,
        common: &'a [NegotiatedFormat],
    ) -> Option<&'a NegotiatedFormat> {
        self.grant.as_ref()?;
        common.first()
    }

    fn start(&mut self, format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        let Some((monitor, sender)) = self.grant.take() else {
            return Err(Box::new(io::Error::other("audio grant expired")));
        };
        let rate = format.format().n_samples_per_sec;
        let writes = self.writes.clone();
        let unconfirmed = self.unconfirmed.clone();
        self.worker = Some(
            thread::Builder::new()
                .name("rdp-audio".into())
                .spawn(move || {
                    if writes.is_closed() || sender.is_closed() {
                        return;
                    }
                    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
                        .filter(|dir| std::path::Path::new(dir).is_absolute())
                    else {
                        return;
                    };
                    let mut command = Command::new("parec");
                    command
                        .arg(format!(
                            "--server=unix:{}/pulse/native",
                            std::path::Path::new(&runtime).display()
                        ))
                        .arg(format!("--device={monitor}"))
                        .arg(format!("--rate={rate}"))
                        .args([
                            "--raw",
                            "--format=s16le",
                            "--channels=2",
                            "--latency-msec=20",
                            "--property=node.dont-reconnect=true",
                            "--property=node.dont-fallback=true",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped());
                    let mut child = match command.spawn() {
                        Ok(child) => child,
                        Err(error) => {
                            eprintln!("cannot start parec: {error}");
                            return;
                        }
                    };
                    let result = stream(
                        child.stdout.take().expect("piped stdout"),
                        rate,
                        sender,
                        &writes,
                        &unconfirmed,
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    writes.close();
                    if let Err(error) = result {
                        eprintln!("RDP playback stopped: {error}");
                    }
                })
                .map_err(|error| Box::new(error) as Box<dyn RdpsndError>)?,
        );
        Ok(())
    }

    fn unconfirmed_waves_changed(&mut self, count: usize) {
        self.unconfirmed.store(count, Ordering::Relaxed);
    }

    fn stop(&mut self) {
        self.grant = None;
        self.writes.close();
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop();
    }
}

fn stream(
    mut pipe: std::process::ChildStdout,
    rate: u32,
    sender: UnboundedSender<ServerEvent>,
    writes: &Arc<Semaphore>,
    unconfirmed: &AtomicUsize,
) -> io::Result<()> {
    fcntl_setfl(&pipe, fcntl_getfl(&pipe)? | OFlags::NONBLOCK)?;
    let start = Instant::now();
    let mut wave = vec![0; rate as usize / 50 * 4];
    let mut filled = 0;
    while !writes.is_closed() && !sender.is_closed() {
        match pipe.read(&mut wave[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::park_timeout(Duration::from_millis(5));
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        if filled != wave.len() {
            continue;
        }
        filled = 0;
        // Drain at capture speed, dropping whole 20 ms waves rather than building latency.
        if unconfirmed.load(Ordering::Relaxed) >= 8 {
            continue;
        }
        let Ok(permit) = writes.clone().try_acquire_owned() else {
            continue;
        };
        let current = writes.clone();
        if sender
            .send(ServerEvent::RdpsndWithValidity {
                message: RdpsndServerMessage::Wave(
                    wave.clone(),
                    start.elapsed().as_millis() as u32,
                ),
                permit: Some(permit),
                is_current: Box::new(move || !current.is_closed()),
            })
            .is_err()
        {
            break;
        }
    }
    Ok(())
}
