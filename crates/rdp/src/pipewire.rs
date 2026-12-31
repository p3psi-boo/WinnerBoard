use anyhow::{Context, Result, anyhow, bail, ensure};
use ironrdp_server::BitmapUpdate;
use pipewire::{
    self as pw,
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{Pod, Value, serialize::PodSerializer},
        support::system::IoFlags,
        utils::{Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{StreamBox, StreamFlags, StreamState},
};
use std::{
    cell::Cell,
    io::Cursor,
    os::{fd::OwnedFd, unix::net::UnixStream},
    rc::Rc,
};
use tokio::sync::watch;

pub async fn capture(
    fd: OwnedFd,
    node: u32,
    frames: watch::Sender<Option<crate::DesktopFrame>>,
) -> Result<()> {
    ensure!(
        node != 0 && node != pw::constants::ID_ANY,
        "invalid Portal node"
    );
    // Dropping this future closes the peer, waking the loop even on an idle desktop.
    let (_guard, cancel) = UnixStream::pair()?;
    tokio::task::spawn_blocking(move || run(fd, node, frames, cancel)).await?
}

fn run(
    fd: OwnedFd,
    node: u32,
    frames: watch::Sender<Option<crate::DesktopFrame>>,
    cancel: UnixStream,
) -> Result<()> {
    pw::init();
    let main = pw::main_loop::MainLoopRc::new(None)?;
    let quit = main.clone();
    let _cancel = main
        .loop_()
        .add_io(cancel, IoFlags::IN | IoFlags::HUP, move |_| quit.quit());
    let context = pw::context::ContextRc::new(&main, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let error = Rc::new(Cell::new(None));
    let fail = {
        let main = main.clone();
        let error = error.clone();
        move |cause| {
            error.set(Some(cause));
            main.quit();
        }
    };
    let on_error = fail.clone();
    let _core = core
        .add_listener_local()
        .error(move |_, _, code, message| {
            on_error(anyhow!("PipeWire error {code}: {message}"));
        })
        .register();
    let registry = core.get_registry_rc()?;
    let removed = fail.clone();
    let _registry = registry
        .add_listener_local()
        .global_remove(move |id| {
            if id == node {
                removed(anyhow!("Portal node removed"));
            }
        })
        .register();

    let stream = StreamBox::new(
        &core,
        "WinnerBoard",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;
    let state_error = fail.clone();
    let format_error = fail.clone();
    let _listener = stream
        .add_local_listener_with_user_data(None)
        .state_changed(move |_, _, _, state| match state {
            StreamState::Error(message) => state_error(anyhow!("PipeWire stream: {message}")),
            StreamState::Unconnected => state_error(anyhow!("PipeWire stream disconnected")),
            _ => {}
        })
        .param_changed(move |_, size, id, param| {
            if id == ParamType::Format.as_raw() {
                *size = None;
                if let Some(param) = param {
                    match video_size(param) {
                        Ok(next) => *size = Some(next),
                        Err(err) => format_error(err),
                    }
                }
            }
        })
        .process(move |stream, size| {
            let (Some(size), Some(mut buffer)) = (*size, stream.dequeue_buffer()) else {
                return;
            };
            match bitmap(buffer.datas_mut(), size) {
                Ok(Some(bitmap)) => {
                    frames.send_replace(Some(crate::DesktopFrame {
                        pixels: crate::Pixels::Bitmap(bitmap),
                        damage: None,
                        monitors: Vec::new(),
                    }));
                }
                Ok(None) => {}
                Err(err) => fail(err),
            }
        })
        .register()?;

    let format = spa::pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 320,
                height: 240
            },
            Rectangle {
                width: 4096,
                height: 4096
            }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction {
                num: crate::encoder::MAX_FPS,
                denom: 1
            },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: crate::encoder::MAX_FPS,
                denom: 1
            }
        ),
    );
    let bytes = PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(format))
        .map_err(|err| anyhow!("PipeWire format: {err:?}"))?
        .0
        .into_inner();
    stream.connect(
        Direction::Input,
        Some(node),
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::DONT_RECONNECT,
        &mut [Pod::from_bytes(&bytes).context("invalid PipeWire format pod")?],
    )?;
    if let Some(err) = error.take() {
        return Err(err);
    }
    main.run();
    match error.take() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn video_size(param: &Pod) -> Result<Rectangle> {
    ensure!(
        spa::param::format_utils::parse_format(param)? == (MediaType::Video, MediaSubtype::Raw),
        "expected raw PipeWire video"
    );
    let mut video = VideoInfoRaw::default();
    video.parse(param)?;
    ensure!(
        matches!(video.format(), VideoFormat::BGRx | VideoFormat::BGRA),
        "unsupported PipeWire format"
    );
    let size = video.size();
    ensure!(
        (320..=4096).contains(&size.width) && (240..=4096).contains(&size.height),
        "invalid PipeWire dimensions"
    );
    Ok(size)
}

fn bitmap(planes: &mut [spa::buffer::Data], size: Rectangle) -> Result<Option<BitmapUpdate>> {
    let [plane] = planes else {
        bail!("expected one PipeWire image plane")
    };
    ensure!(!plane.as_raw().chunk.is_null(), "missing PipeWire chunk");
    let chunk = plane.chunk();
    let len = chunk.size() as usize;
    if len == 0 || chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED) {
        return Ok(None);
    }
    let offset = chunk.offset() as usize;
    let stride = usize::try_from(chunk.stride())?;
    let row = size.width as usize * 4;
    let height = size.height as usize;
    ensure!((row..=65536).contains(&stride), "invalid PipeWire stride");
    ensure!(len >= stride * (height - 1) + row, "short PipeWire frame");
    let bytes = plane
        .data()
        .context("unmapped PipeWire buffer")?
        .get(offset..)
        .and_then(|data| data.get(..len))
        .context("invalid PipeWire chunk")?;
    let mut pixels = Vec::with_capacity(row * height + crate::INPUT_PADDING);
    for line in bytes.chunks(stride).take(height) {
        pixels.extend_from_slice(&line[..row]);
    }
    pixels.resize(row * height + crate::INPUT_PADDING, 0);
    Ok(Some(crate::bgrx(
        size.width.try_into()?,
        size.height.try_into()?,
        pixels.into(),
    )))
}
