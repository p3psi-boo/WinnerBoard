use std::os::unix::net::UnixDatagram;

use anyhow::{Context, Result, bail, ensure};
use ashpd::desktop::{
    Session, SessionPortal,
    remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions},
    screencast::{Screencast, SelectSourcesOptions, SourceType, Stream},
};
use futures_util::StreamExt;
use ironrdp_server::BitmapUpdate;
use tokio::sync::watch;

async fn supervise(
    session: &Session<impl SessionPortal>,
    work: impl Future<Output = Result<()>>,
) -> Result<()> {
    let closed = session.receive_closed().await?;
    tokio::pin!(closed);
    let result = tokio::select! {
        biased;
        _ = closed.next() => return Ok(()),
        result = work => result,
    };
    result.and(session.close().await.context("closing portal session"))
}

fn selected(streams: &[Stream], source: SourceType) -> Result<&Stream> {
    let [stream] = streams else {
        bail!("expected exactly one portal stream");
    };
    ensure!(
        stream.source_type() == Some(source)
            || (source == SourceType::MONITOR && stream.source_type().is_none()),
        "portal did not confirm the requested source type: {source:?}"
    );
    Ok(stream)
}

pub async fn run(
    virtual_output: bool,
    input: Option<(String, UnixDatagram)>,
    frames: watch::Sender<Option<BitmapUpdate>>,
) -> Result<()> {
    // A private connection also ends pending portal requests if run is cancelled.
    let connection = ashpd::zbus::Connection::session().await?;
    let cast = Screencast::with_connection(connection.clone()).await?;
    let source = if virtual_output {
        SourceType::VIRTUAL
    } else {
        SourceType::MONITOR
    };
    ensure!(
        cast.available_source_types().await?.contains(source),
        "ScreenCast does not support {source:?}"
    );
    let sources = SelectSourcesOptions::default()
        .set_sources(source)
        .set_multiple(false);

    let Some((grants, socket)) = input else {
        let session = cast.create_session(Default::default()).await?;
        return supervise(&session, async {
            cast.select_sources(&session, sources).await?.response()?;
            let response = cast
                .start(&session, None, Default::default())
                .await?
                .response()?;
            let stream = selected(response.streams(), source)?;
            let fd = cast
                .open_pipe_wire_remote(&session, Default::default())
                .await?;
            crate::pipewire::capture(fd, stream.pipe_wire_node_id(), frames).await
        })
        .await;
    };

    let mut devices = DeviceType::empty();
    for grant in grants.split(',') {
        devices |= match grant {
            "keyboard" => DeviceType::KEYBOARD,
            "pointer" => DeviceType::POINTER,
            "touch" => DeviceType::TOUCHSCREEN,
            _ => bail!("unsupported portal device: {grant}"),
        };
    }
    let remote = RemoteDesktop::with_connection(connection).await?;
    ensure!(remote.version() >= 2, "RemoteDesktop lacks ConnectToEIS");
    ensure!(
        remote.available_device_types().await?.contains(devices),
        "RemoteDesktop does not support all requested devices: {grants}"
    );
    let session = remote.create_session(Default::default()).await?;
    supervise(&session, async {
        remote.select_devices(&session, SelectDevicesOptions::default().set_devices(devices))
            .await?.response()?;
        cast.select_sources(&session, sources).await?.response()?;
        let response = remote.start(&session, None, Default::default()).await?.response()?;
        ensure!(response.devices() == devices, "portal granted {:?}, requested {devices:?}", response.devices());
        let stream = selected(response.streams(), source)?;
        let eis = remote.connect_to_eis(&session, Default::default()).await.context("RemoteDesktop ConnectToEIS failed")?;
        let fd = cast.open_pipe_wire_remote(&session, Default::default()).await?;
        let receiver = frames.subscribe();
        tokio::select! {
            result = crate::pipewire::capture(fd, stream.pipe_wire_node_id(), frames) => result,
            result = crate::ei::control(eis, socket, &grants, stream.mapping_id(), receiver) => result,
        }
    }).await
}
