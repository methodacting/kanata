//! Vimputer's restricted local protocol. See docs/vimputer-control.md.
mod capture;
pub(crate) use capture::CaptureEnd;
use capture::{Capture, CapturePhase, HeldKeys};
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub mod service;
mod stage;

pub use stage::Stage;

use crate::oskbd::{KeyEvent, KeyValue};
use crate::{Kanata, OsCode};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::net::Shutdown;
#[cfg(unix)]
use std::os::fd::{FromRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
#[cfg(unix)]
use std::time::Duration;

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_PENDING_MESSAGES: usize = 256;
#[derive(Deserialize)]
struct Envelope {
    id: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "verb", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Install {
        id: u64,
        path: PathBuf,
        build_id: String,
        generation: u64,
        hold: Vec<String>,
        #[serde(default)]
        desktop_facts: Vec<String>,
    },
    Park {
        id: u64,
    },
    Resume {
        id: u64,
        path: PathBuf,
        build_id: String,
        generation: u64,
        hold: Vec<String>,
        #[serde(default)]
        desktop_facts: Vec<String>,
    },
    Status {
        id: u64,
    },
    CaptureStart {
        id: u64,
        session: u64,
        idle_ms: u64,
    },
    CaptureStop {
        id: u64,
        session: u64,
    },
    FinishHudEdit {
        id: u64,
        generation: u64,
        ticket: u64,
    },
    SetDesktopFacts {
        id: u64,
        generation: u64,
        desktop_facts: Vec<String>,
    },
}

impl Request {
    fn id(&self) -> u64 {
        match *self {
            Self::Install { id, .. }
            | Self::Status { id }
            | Self::Park { id }
            | Self::CaptureStart { id, .. }
            | Self::CaptureStop { id, .. }
            | Self::FinishHudEdit { id, .. }
            | Self::SetDesktopFacts { id, .. }
            | Self::Resume { id, .. } => id,
        }
    }

    #[cfg(target_os = "macos")]
    fn replace_id(&mut self, new_id: u64) -> u64 {
        let id = match self {
            Self::Install { id, .. }
            | Self::Status { id }
            | Self::Park { id }
            | Self::CaptureStart { id, .. }
            | Self::CaptureStop { id, .. }
            | Self::FinishHudEdit { id, .. }
            | Self::SetDesktopFacts { id, .. }
            | Self::Resume { id, .. } => id,
        };
        std::mem::replace(id, new_id)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Status {
    Running {
        pid: u32,
        build_id: String,
        generation: Option<u64>,
        active_layer: String,
    },
    #[cfg(target_os = "macos")]
    Parked,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngineExit {
    Code(i32),
    Signal(i32),
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ServerFrame {
    Ok {
        id: u64,
        status: Status,
    },
    Error {
        id: Option<u64>,
        error: String,
    },
    MessagePush {
        generation: Option<u64>,
        message: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edit_ticket: Option<u64>,
    },
    LayerChange {
        generation: Option<u64>,
        active_layer: String,
    },
    CaptureKey {
        session: u64,
        generation: u64,
        key: String,
        code: u32,
        phase: CapturePhase,
    },
    CaptureEnded {
        session: u64,
        generation: u64,
        reason: CaptureEnd,
    },
    EngineExited {
        generation: Option<u64>,
        status: EngineExit,
    },
}

fn invalid_request(line: &[u8]) -> ServerFrame {
    ServerFrame::Error {
        id: serde_json::from_slice::<Envelope>(line)
            .ok()
            .map(|frame| frame.id),
        error: "invalid or unsupported request".into(),
    }
}

fn read_frame(reader: &mut impl BufRead, line: &mut Vec<u8>, limit: u64) -> std::io::Result<bool> {
    line.clear();
    let count = reader.take(limit).read_until(b'\n', line)?;
    if count != 0 && !line.ends_with(b"\n") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "incomplete control frame",
        ));
    }
    Ok(count != 0)
}

fn write_frame(writer: &mut impl Write, frame: &impl Serialize) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(frame)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

struct Client {
    messages: SyncSender<ServerFrame>,
    disconnect: Disconnect,
}

impl Client {
    fn send(&self, message: ServerFrame) -> bool {
        if self.messages.try_send(message).is_err() {
            // Never block the input loop on a slow client or silently skip events.
            (self.disconnect)();
            return false;
        }
        true
    }
}

pub(crate) struct Control {
    pub(crate) stage: Stage,
    pub(crate) build_id: String,
    pub(crate) generation: Option<u64>,
    client: Option<Client>,
    install_events: Option<Vec<ServerFrame>>,
    capture: Option<Capture>,
    held_keys: HeldKeys,
    next_edit_ticket: u64,
    pub(crate) edit_ticket: Option<u64>,
}

impl Control {
    pub(crate) fn new(stage: Stage, build_id: String) -> Self {
        Self {
            stage,
            build_id,
            generation: None,
            client: None,
            install_events: None,
            capture: None,
            held_keys: HeldKeys::default(),
            next_edit_ticket: 0,
            edit_ticket: None,
        }
    }

    pub(crate) fn status(&self, active_layer: String) -> Status {
        Status::Running {
            pid: std::process::id(),
            build_id: self.build_id.clone(),
            generation: self.generation,
            active_layer,
        }
    }

    pub(crate) fn emit(&mut self, message: ServerFrame) {
        if let Some(events) = &mut self.install_events {
            events.push(message);
        } else if let Some(client) = &self.client {
            client.send(message);
        }
    }

    pub(crate) fn begin_install(&mut self, build_id: String, generation: u64) {
        self.end_capture(CaptureEnd::Stopped);
        self.edit_ticket = None;
        self.build_id = build_id;
        self.generation = Some(generation);
        self.install_events = Some(Vec::new());
    }

    pub(crate) fn push_message(&mut self, mut message: Value) {
        let edit_ticket = match message.as_array_mut() {
            Some(parts) if parts.len() == 2 && parts[1] == "vimputer-hud-edit" => {
                parts.pop();
                self.next_edit_ticket += 1;
                self.edit_ticket = Some(self.next_edit_ticket);
                self.edit_ticket
            }
            _ => None,
        };
        self.emit(ServerFrame::MessagePush {
            generation: self.generation,
            message,
            edit_ticket,
        });
    }

    fn send_reply(&mut self, reply: ServerFrame) -> bool {
        let events = self.install_events.take();
        let client = self.client.as_ref().expect("control client");
        client.send(reply) && events.into_iter().flatten().all(|event| client.send(event))
    }
}

/// Takes ownership of an explicitly inherited, connected AF_UNIX socket.
///
/// # Safety
/// The caller must own the descriptor and must not close or reuse it.
#[cfg(unix)]
pub unsafe fn inherited_socket(fd: RawFd) -> Result<UnixStream> {
    ensure!(fd >= 3, "control fd must be at least 3");
    // Unnamed sockets have a padded sockaddr on Darwin and just a family
    // on Linux. A Linux abstract socket has a name after the leading NUL.
    for name in [libc::getpeername, libc::getsockname] {
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of_val(&address) as libc::socklen_t;
        let result = unsafe { name(fd, (&raw mut address).cast(), &mut length) };
        ensure!(
            result == 0 && i32::from(address.sun_family) == libc::AF_UNIX,
            "control fd must be a connected Unix socket"
        );
        #[cfg(target_vendor = "apple")]
        let unnamed = address.sun_path[0] == 0;
        #[cfg(not(target_vendor = "apple"))]
        let unnamed = length as usize == std::mem::offset_of!(libc::sockaddr_un, sun_path);
        ensure!(unnamed, "control fd must be a socketpair endpoint");
    }
    let mut kind: libc::c_int = 0;
    let mut length = std::mem::size_of_val(&kind) as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut kind as *mut libc::c_int).cast(),
            &mut length,
        )
    };
    ensure!(
        result == 0 && kind == libc::SOCK_STREAM,
        "control fd must be a stream socket"
    );
    close_on_exec(fd)?;
    Ok(unsafe { UnixStream::from_raw_fd(fd) })
}

#[cfg(unix)]
fn close_on_exec(fd: RawFd) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    ensure!(
        flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == 0,
        "set close-on-exec on inherited descriptor"
    );
    Ok(())
}

/// Release synthesized outputs on SIGTERM without interrupting DriverKit's input pipe.
#[cfg(target_os = "macos")]
pub fn install_engine_shutdown(engine: Arc<Mutex<Kanata>>) -> Result<()> {
    use signal_hook::{consts::SIGTERM, iterator::Signals};

    let mut signals = Signals::new([SIGTERM])?;
    std::thread::spawn(move || {
        if signals.forever().next().is_some() {
            // Hold the engine lock until exit so no input can reassert a held key.
            let engine = engine.lock();
            #[cfg(not(any(feature = "simulated_output", feature = "passthru_ahk")))]
            {
                let mut engine = engine;
                engine.kbd_out.release_control_output("shutdown");
                // DriverKit enqueues reports on its dispatcher. Give it time to send
                // the releases before the process closes its connection.
                std::thread::sleep(Duration::from_millis(100));
                // Skip the stock C++ teardown race, as with the emergency chord.
                unsafe { libc::_exit(0) }
            }
            #[cfg(any(feature = "simulated_output", feature = "passthru_ahk"))]
            {
                let _engine = engine;
                unsafe { libc::_exit(0) }
            }
        }
    });
    Ok(())
}

/// Start a session on a delegated socketpair endpoint.
/// The receiver signals when the first successful install reply has been queued.
#[cfg(unix)]
pub fn serve_inherited(
    socket: UnixStream,
    kanata: Arc<Mutex<Kanata>>,
    wakeup: SyncSender<KeyEvent>,
) -> Result<Receiver<()>> {
    let reader = socket.try_clone()?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let disconnect_socket = socket.try_clone()?;
    let disconnect = Arc::new(move || {
        let _ = disconnect_socket.shutdown(Shutdown::Both);
    });
    serve(reader, socket, disconnect, kanata, wakeup)
}

#[cfg(windows)]
pub fn serve_stdio(
    kanata: Arc<Mutex<Kanata>>,
    wakeup: SyncSender<KeyEvent>,
) -> Result<Receiver<()>> {
    use std::io::IsTerminal;

    let input = std::io::stdin();
    let output = std::io::stdout();
    ensure!(
        !input.is_terminal() && !output.is_terminal(),
        "control stdio requires inherited pipes"
    );
    let (closed, shutdown) = sync_channel(1);
    let engine = kanata.clone();
    std::thread::spawn(move || {
        let _ = shutdown.recv();
        // Keep the lock until exit so the processing loop cannot reassert keys.
        let mut engine = engine.lock();
        engine.clear_control_transients();
        std::process::exit(0);
    });
    let disconnect = Arc::new(move || {
        let _ = closed.try_send(());
    });
    serve(input, output, disconnect, kanata, wakeup)
}

type Disconnect = Arc<dyn Fn() + Send + Sync>;

fn serve(
    reader: impl Read + Send + 'static,
    mut writer: impl Write + Send + 'static,
    disconnect: Disconnect,
    kanata: Arc<Mutex<Kanata>>,
    wakeup: SyncSender<KeyEvent>,
) -> Result<Receiver<()>> {
    let (messages, outgoing) = sync_channel(MAX_PENDING_MESSAGES);
    let (installed, first_install) = sync_channel(1);
    let mut reader = BufReader::new(reader);
    let client = Client {
        messages,
        disconnect: disconnect.clone(),
    };

    {
        let mut engine = kanata.lock();
        let control = engine
            .control
            .as_mut()
            .context("control runtime is disabled")?;
        ensure!(
            control.client.is_none(),
            "control client is already connected"
        );
        control.client = Some(client);
    }
    let writer_disconnect = disconnect.clone();
    std::thread::spawn(move || {
        for message in outgoing {
            if write_frame(&mut writer, &message).is_err() {
                break;
            }
        }
        writer_disconnect();
    });
    std::thread::spawn(move || {
        let wake = || {
            // A full queue is already runnable. An empty one needs a signal.
            let _ = wakeup.try_send(KeyEvent::new(OsCode::KEY_RESERVED, KeyValue::WakeUp));
        };
        let mut installed = Some(installed);
        let mut line = Vec::new();
        while let Ok(true) = read_frame(&mut reader, &mut line, MAX_REQUEST_BYTES as u64) {
            let request = serde_json::from_slice::<Request>(&line);
            let install = matches!(&request, Ok(Request::Install { .. }));
            let wake_after_reply = matches!(
                &request,
                Ok(Request::CaptureStart { .. }
                    | Request::CaptureStop { .. }
                    | Request::FinishHudEdit { .. })
            );
            let mut engine = kanata.lock();
            let reply = match request {
                Ok(request) => dispatch(&mut engine, request),
                Err(_) => invalid_request(&line),
            };
            let success = matches!(reply, ServerFrame::Ok { .. });
            let sent = engine
                .control
                .as_mut()
                .expect("control runtime")
                .send_reply(reply);
            drop(engine);
            if (install || wake_after_reply) && success {
                wake();
            }
            if !sent {
                break;
            }
            if install
                && success
                && let Some(installed) = installed.take()
            {
                let _ = installed.try_send(());
            }
        }
        {
            let mut engine = kanata.lock();
            let control = engine.control.as_mut().expect("control runtime");
            control.end_capture(CaptureEnd::Disconnected);
            control.edit_ticket = None;
            control.client = None;
        }
        wake();
        disconnect();
    });
    Ok(first_install)
}

fn dispatch(engine: &mut Kanata, request: Request) -> ServerFrame {
    #[cfg(windows)]
    if matches!(
        request,
        Request::CaptureStart { .. } | Request::CaptureStop { .. }
    ) {
        return ServerFrame::Error {
            id: Some(request.id()),
            error: "keyboard recording is unavailable on Windows".into(),
        };
    }
    let (id, result) = match request {
        Request::Install {
            id,
            path,
            build_id,
            generation,
            hold,
            desktop_facts,
        } => (
            id,
            engine.install_control_build(&path, build_id, generation, &hold, &desktop_facts),
        ),
        Request::Park { .. } | Request::Resume { .. } => {
            return ServerFrame::Error {
                id: Some(request.id()),
                error: "verb is only available on the service".into(),
            };
        }
        Request::Status { id } => (id, Ok(())),
        Request::CaptureStart {
            id,
            session,
            idle_ms,
        } => (
            id,
            engine
                .control
                .as_mut()
                .expect("control runtime")
                .start_capture(session, idle_ms),
        ),
        Request::CaptureStop { id, session } => (
            id,
            engine
                .control
                .as_mut()
                .expect("control runtime")
                .stop_capture(session),
        ),
        Request::FinishHudEdit {
            id,
            generation,
            ticket,
        } => (id, engine.finish_hud_edit(generation, ticket)),
        Request::SetDesktopFacts {
            id,
            generation,
            desktop_facts,
        } => (id, engine.set_desktop_facts(generation, &desktop_facts)),
    };
    if let Err(error) = result {
        return ServerFrame::Error {
            id: Some(id),
            error: format!("{error:#}"),
        };
    }

    ServerFrame::Ok {
        id,
        status: engine.control_status(),
    }
}
