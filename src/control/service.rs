//! The launchd process owns the socket and at most one engine child.
use super::{
    EngineExit, MAX_PENDING_MESSAGES, MAX_REQUEST_BYTES, Request, ServerFrame, Stage, Status,
    invalid_request, macos, read_frame, write_frame,
};
use anyhow::{Context, Result, bail, ensure};
use signal_hook::consts::{SIGINT, SIGTERM};
use std::io::{self, BufReader};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const STOP_GRACE: Duration = Duration::from_secs(2);
const ENGINE_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// Bind the launchd service. Its child invokes this same executable in engine mode.
pub fn run(path: &Path, requirement: &str, stage: Stage) -> Result<()> {
    let requirement = macos::Requirement::new(requirement)?;
    let (listener, _guard) = macos::bind(path)?;
    let stopping = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(SIGTERM, stopping.clone())?;
    signal_hook::flag::register(SIGINT, stopping.clone())?;
    let executable = std::env::current_exe()?;
    serve(
        listener,
        |socket| requirement.authorizes(socket),
        &stage,
        |control_fd, stage_fd, root, config| {
            let mut command = Command::new(&executable);
            command
                .arg("--control-fd")
                .arg(control_fd.to_string())
                .arg("--staged-dir-fd")
                .arg(stage_fd.to_string())
                .arg("--staged-dir")
                .arg(root)
                .arg("--cfg")
                .arg(config)
                .args(["--nodelay", "--no-wait"])
                .stdin(Stdio::null());
            command
        },
        &stopping,
    )
}

/// Run the service against a fixture engine and a rootless listener.
/// A supplied requirement uses the production admission check.
#[cfg(feature = "simulated_output")]
pub fn run_simulated(
    listener: UnixListener,
    requirement: Option<&str>,
    stage: Stage,
    command: impl Fn(RawFd, RawFd, &Path, &Path) -> Command,
    stopping: &AtomicBool,
) -> Result<()> {
    let requirement = requirement.map(macos::Requirement::new).transpose()?;
    serve(
        listener,
        |socket| {
            requirement
                .as_ref()
                .is_none_or(|req| req.authorizes(socket))
        },
        &stage,
        command,
        stopping,
    )
}

struct Connection {
    socket: UnixStream,
    incoming: Receiver<Vec<u8>>,
}

impl Connection {
    fn new(socket: UnixStream, limit: u64) -> Result<Self> {
        socket.set_write_timeout(Some(STOP_GRACE))?;
        let mut reader = BufReader::new(socket.try_clone()?);
        let (sender, incoming) = sync_channel(MAX_PENDING_MESSAGES);
        std::thread::spawn(move || {
            let mut line = Vec::new();
            while let Ok(true) = read_frame(&mut reader, &mut line, limit) {
                if sender.send(std::mem::take(&mut line)).is_err() {
                    break;
                }
            }
        });
        Ok(Self { socket, incoming })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

struct Engine {
    child: Child,
    channel: Connection,
    next_id: u64,
    generation: Option<u64>,
}

impl Engine {
    fn spawn(
        stage: &Stage,
        config: &Path,
        command: &impl Fn(RawFd, RawFd, &Path, &Path) -> Command,
    ) -> Result<Self> {
        let path = stage.relative(config)?;
        let (root, stage_fd) = stage.inherited_parts();
        let (socket, inherited) = UnixStream::pair()?;
        let control_fd = inherited.as_raw_fd();
        let channel = Connection::new(socket, u64::MAX)?;
        let mut command = command(control_fd, stage_fd, root, path);
        // Only the child copy loses close-on-exec. The parent keeps both
        // descriptors owned and CLOEXEC until spawn returns.
        unsafe {
            command.pre_exec(move || {
                for fd in [control_fd, stage_fd] {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = command.spawn().context("start Kanata engine")?;
        drop(inherited);
        Ok(Self {
            child,
            channel,
            next_id: 0,
            generation: None,
        })
    }

    fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        // An unreaped child keeps its PID reserved, even if it exits here.
        if unsafe { libc::kill(self.child.id() as libc::pid_t, SIGTERM) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error.into());
            }
        }
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        log::warn!("Kanata child did not exit after SIGTERM; sending SIGKILL");
        if let Err(error) = self.child.kill()
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            return Err(error.into());
        }
        self.child.wait()?;
        Ok(())
    }

    fn request(
        &mut self,
        mut request: Request,
        client: &mut Option<Connection>,
        stopping: &AtomicBool,
    ) -> Result<ServerFrame> {
        // A late reply from a timed-out request must not match an ID reused
        // by the client or a later client connection.
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let client_id = request.replace_id(id);
        write_frame(&mut self.channel.socket, &request).context("send to Kanata engine")?;
        let deadline = Instant::now() + ENGINE_REPLY_TIMEOUT;
        while Instant::now() < deadline && !stopping.load(Ordering::Relaxed) {
            match self.channel.incoming.recv_timeout(POLL_INTERVAL) {
                Ok(line) => match serde_json::from_slice::<ServerFrame>(&line)? {
                    ServerFrame::Ok { id: reply, status } if reply == id => {
                        if let Status::Running { generation, .. } = &status {
                            self.generation = *generation;
                        }
                        return Ok(ServerFrame::Ok {
                            id: client_id,
                            status,
                        });
                    }
                    ServerFrame::Error {
                        id: Some(reply),
                        error,
                    } if reply == id => {
                        return Ok(ServerFrame::Error {
                            id: Some(client_id),
                            error,
                        });
                    }
                    frame => relay_event(client, frame),
                },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("Kanata engine disconnected"),
            }
        }
        bail!("Kanata engine reply interrupted or timed out")
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            log::error!("stop Kanata child: {error:#}");
        }
    }
}

fn send_client(client: &mut Option<Connection>, frame: &ServerFrame) {
    if let Some(connection) = client
        && write_frame(&mut connection.socket, frame).is_err()
    {
        *client = None;
    }
}

fn relay_event(client: &mut Option<Connection>, frame: ServerFrame) {
    if matches!(
        frame,
        ServerFrame::MessagePush { .. } | ServerFrame::LayerChange { .. }
    ) {
        send_client(client, &frame);
    }
}

fn exited(status: ExitStatus, generation: Option<u64>) -> ServerFrame {
    ServerFrame::EngineExited {
        generation,
        status: match status.code() {
            Some(code) => EngineExit::Code(code),
            None => EngineExit::Signal(status.signal().expect("Unix exit status")),
        },
    }
}

fn serve(
    listener: UnixListener,
    authorize: impl Fn(&UnixStream) -> bool,
    stage: &Stage,
    command: impl Fn(RawFd, RawFd, &Path, &Path) -> Command,
    stopping: &AtomicBool,
) -> Result<()> {
    listener.set_nonblocking(true)?;
    let mut engine: Option<Engine> = None;
    let mut client: Option<Connection> = None;
    while !stopping.load(Ordering::Relaxed) {
        let mut active = false;
        match listener.accept() {
            Ok((socket, _)) => {
                active = true;
                if client.is_none() && authorize(&socket) {
                    socket.set_nonblocking(false)?;
                    client = Some(Connection::new(socket, MAX_REQUEST_BYTES as u64)?);
                } else {
                    let _ = socket.shutdown(Shutdown::Both);
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error).context("accept control connection"),
        }
        if let Some(running) = &mut engine {
            match running.channel.incoming.try_recv() {
                Ok(line) => {
                    active = true;
                    if let Ok(frame) = serde_json::from_slice(&line) {
                        relay_event(&mut client, frame);
                    }
                }
                // The read thread drains the socket before closing the queue.
                // Report exit after relaying those final events.
                Err(TryRecvError::Disconnected) => {
                    if let Some(status) = running.child.try_wait()? {
                        let exit = exited(status, running.generation);
                        engine = None;
                        send_client(&mut client, &exit);
                    }
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(connection) = &client {
            match connection.incoming.try_recv() {
                Ok(line) => {
                    active = true;
                    let response = match serde_json::from_slice::<Request>(&line) {
                        Ok(request) => {
                            let id = request.id();
                            dispatch(request, &mut engine, &mut client, stage, &command, stopping)
                                .unwrap_or_else(|error| ServerFrame::Error {
                                    id: Some(id),
                                    error: format!("{error:#}"),
                                })
                        }
                        Err(_) => invalid_request(&line),
                    };
                    send_client(&mut client, &response);
                }
                Err(TryRecvError::Disconnected) => client = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if !active {
            std::thread::sleep(POLL_INTERVAL);
        }
    }
    if let Some(mut running) = engine {
        running.stop()?;
    }
    Ok(())
}

fn dispatch(
    request: Request,
    engine: &mut Option<Engine>,
    client: &mut Option<Connection>,
    stage: &Stage,
    command: &impl Fn(RawFd, RawFd, &Path, &Path) -> Command,
    stopping: &AtomicBool,
) -> Result<ServerFrame> {
    let id = request.id();
    let parked = || ServerFrame::Ok {
        id,
        status: Status::Parked,
    };
    match request {
        Request::Park { .. } => {
            if let Some(running) = engine {
                running.stop()?;
                // Only the reaped child holds the remote endpoint, so the
                // reader can drain its final frames without waiting for input.
                for line in &running.channel.incoming {
                    if let Ok(frame) = serde_json::from_slice(&line) {
                        relay_event(client, frame);
                    }
                }
                *engine = None;
            }
            Ok(parked())
        }
        Request::Resume {
            path,
            build_id,
            generation,
            hold,
            ..
        } => {
            ensure!(!build_id.is_empty(), "build_id must not be empty");
            let starting = engine.is_none();
            if starting {
                *engine = Some(Engine::spawn(stage, &path, command)?);
            }
            let running = engine.as_mut().expect("engine started");
            let reply = running.request(
                Request::Install {
                    id,
                    path,
                    build_id,
                    generation,
                    hold,
                },
                client,
                stopping,
            );
            if starting && !matches!(reply, Ok(ServerFrame::Ok { .. })) {
                if let Some(status) = running.child.try_wait()? {
                    send_client(client, &exited(status, running.generation));
                }
                running.stop()?;
                *engine = None;
            }
            reply
        }
        Request::Status { .. } if engine.is_none() => Ok(parked()),
        request => engine
            .as_mut()
            .context("engine is parked")?
            .request(request, client, stopping),
    }
}
