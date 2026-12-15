use clap::Parser;
use hub_core::{
    action_bus::{ActionDispatcher, ActionSource, DispatchError},
    ipc::{self, Reply, Request},
};
use hub_managers::Runtime;
use std::{
    io,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
};

#[derive(Parser)]
#[command(
    version,
    about = "Independent Flipper Zero management service and 256x144 UI"
)]
struct Options {
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(long, default_value = "./qflipper-hub-data")]
    data_dir: PathBuf,
    #[arg(long, help = "Do not connect to any Flipper Zero; panel-only tests")]
    offline: bool,
    #[arg(long, conflicts_with = "offline")]
    usb_serial: Option<String>,
    #[arg(long, conflicts_with_all = ["offline", "usb_serial"], help = "Use only this paired BLE address; never auto-switch between BLE and USB")]
    ble: Option<String>,
    #[arg(
        long,
        help = "Auto-detect the Flipper One DRM panel and physical buttons"
    )]
    panel: bool,
    #[arg(
        long,
        help = "Allow continuous mirror frames if DRM lacks DIRTYFB; hardware testing only"
    )]
    experimental_drm_mirror: bool,
    #[arg(
        long,
        help = "Log timing and bounded-queue diagnostics; no frame contents"
    )]
    diagnostics: bool,
    #[arg(
        long,
        help = "Report panel and input availability without claiming them"
    )]
    panel_check: bool,
    #[arg(long, requires = "input_device")]
    drm_card: Option<PathBuf>,
    #[arg(long, requires = "drm_card")]
    input_device: Option<PathBuf>,
    #[arg(long, default_value_t = 14)]
    back_code: u16,
    #[arg(long, default_value_t = 44)]
    escape_code: u16,
    #[arg(long)]
    render_demo: Option<PathBuf>,
    #[arg(
        long,
        help = "Allow the socket's group to issue commands as a trusted local operator"
    )]
    group_socket: bool,
}
struct SocketFile(PathBuf);
impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn listen(path: &Path, group: bool) -> io::Result<(UnixListener, SocketFile)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("Socket requires a private parent directory"))?;
    if !parent.exists() {
        use std::os::unix::fs::DirBuilderExt;
        let mode = if group { 0o750 } else { 0o700 };
        std::fs::DirBuilder::new()
            .mode(mode)
            .recursive(true)
            .create(parent)?;
    }
    let perm = std::fs::symlink_metadata(parent)?;
    if !perm.is_dir() || (perm.permissions().mode() & 0o022) != 0 {
        return Err(io::Error::other(
            "Socket parent must not be group/world writable",
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(io::Error::other("Refusing to overwrite a non-socket path"));
        }
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "Hub is already active",
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(path)?,
            Err(e) => return Err(e),
        }
    }
    let listener = UnixListener::bind(path)?;
    let guard = SocketFile(path.to_owned());
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(if group { 0o660 } else { 0o600 }),
    )?;
    Ok((listener, guard))
}
async fn handle(mut stream: UnixStream, bus: Arc<ActionDispatcher>) -> io::Result<()> {
    let mut line = Vec::new();
    let size = tokio::time::timeout(
        Duration::from_secs(3),
        BufReader::new((&mut stream).take(ipc::MAX_REQUEST as u64 + 1))
            .read_until(b'\n', &mut line),
    )
    .await??;
    if size == 0 || size > ipc::MAX_REQUEST || line.last() != Some(&b'\n') {
        return Err(io::Error::other("Invalid local request frame"));
    }
    let response = match serde_json::from_slice::<Request>(&line) {
        Ok(cmd) => {
            let response = match cmd {
                Request::Run { action } => bus.dispatch(ActionSource::Cli, action).await,
                Request::Decide { id, approve } => {
                    bus.decide(ActionSource::Cli, &id, approve).await
                }
            };
            match response {
                Ok(data) => Reply::Result { data },
                Err(DispatchError::RequiresConfirmation(id)) => Reply::Confirmation { id },
                Err(err) => Reply::Error {
                    message: err.to_string(),
                },
            }
        }
        Err(err) => Reply::Error {
            message: format!("Invalid action: {err}"),
        },
    };
    let mut bytes = serde_json::to_vec(&response)?;
    if bytes.len() > ipc::MAX_REPLY {
        bytes = b"{\"kind\":\"error\",\"message\":\"Response exceeds limit\"}".to_vec();
    }
    bytes.push(b'\n');
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(&bytes)).await??;
    Ok(())
}
async fn sockets(listener: UnixListener, bus: Arc<ActionDispatcher>) -> io::Result<()> {
    let slots = Arc::new(Semaphore::new(4));
    loop {
        let (stream, _) = listener.accept().await?;
        if let Ok(permit) = slots.clone().try_acquire_owned() {
            let bus = bus.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(e) = handle(stream, bus).await {
                    tracing::debug!(%e,"Local client ended");
                }
            });
        }
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

fn panel_paths(card: Option<PathBuf>, input: Option<PathBuf>) -> io::Result<(PathBuf, PathBuf)> {
    Ok((
        card.map_or_else(hub_ui_flipctl::find_panel, Ok)?,
        input.map_or_else(hub_ui_flipctl::find_buttons, Ok)?,
    ))
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let opts = Options::parse();
    if opts.panel_check {
        let (card, input) = panel_paths(opts.drm_card, opts.input_device)?;
        hub_ui_flipctl::check_panel(&card, &input, opts.back_code, opts.escape_code)?;
        return Ok(());
    }
    if let Some(file) = opts.render_demo {
        hub_ui_flipctl::write_preview(&file)?;
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_max_level(if opts.diagnostics {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        })
        .with_writer(std::io::stderr)
        .init();
    if !opts.data_dir.exists() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&opts.data_dir)?;
    }
    let meta = std::fs::symlink_metadata(&opts.data_dir)?;
    if !meta.is_dir() || (meta.permissions().mode() & 0o022) != 0 {
        return Err(io::Error::other("Data directory must not be group/world writable").into());
    }
    let path = opts.socket.unwrap_or_else(ipc::socket_path);
    let (listener, _guard) = listen(&path, opts.group_socket)?;
    let runtime = Runtime::new(
        opts.data_dir.clone(),
        opts.usb_serial,
        opts.ble,
        !opts.offline,
    );
    if !opts.offline {
        runtime.spawn_link_supervisor();
    }
    let frames = runtime.frames();
    let bus = Arc::new(ActionDispatcher::new(runtime));
    let (panel_stop, stop) = tokio::sync::watch::channel(false);
    let display = async {
        if opts.panel || opts.drm_card.is_some() {
            let paths =
                tokio::task::spawn_blocking(move || panel_paths(opts.drm_card, opts.input_device))
                    .await;
            let (card, input) = match paths {
                Ok(Ok(paths)) => paths,
                Ok(Err(error)) => {
                    tracing::error!(%error, "Panel discovery failed; running headless");
                    return;
                }
                Err(error) => {
                    tracing::error!(%error, "Panel discovery worker failed; running headless");
                    return;
                }
            };
            let result = hub_ui_flipctl::run(
                bus.clone(),
                frames,
                hub_ui_flipctl::PanelOptions {
                    card: &card,
                    event: &input,
                    data: &opts.data_dir,
                    back_code: opts.back_code,
                    esc_code: opts.escape_code,
                    experimental_drm_mirror: opts.experimental_drm_mirror,
                    stop,
                },
            )
            .await;
            if let Err(error) = result {
                tracing::error!(%error, "Panel unavailable; USB and local socket remain active");
            }
        }
    };
    tokio::pin!(display);
    let mut panel_done = false;
    let serve = sockets(listener, bus.clone());
    tokio::pin!(serve);
    let mut termination =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tracing::info!(socket=%path.display(),"qFlipper Hub is ready");
    let outcome = loop {
        tokio::select! {
          e=&mut serve=>break e,
          _=&mut display, if !panel_done=>panel_done = true,
          _=tokio::signal::ctrl_c()=>break Ok(()),
          _=termination.recv()=>break Ok(()),
        }
    };
    panel_stop.send_replace(true);
    if !panel_done {
        let _ = tokio::time::timeout(Duration::from_millis(500), &mut display).await;
    }
    outcome?;
    Ok(())
}
