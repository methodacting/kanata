#![cfg(all(
    target_os = "macos",
    feature = "vimputer_control",
    feature = "simulated_output",
))]

use kanata_state_machine::oskbd::{KeyEvent, KeyValue};
use kanata_state_machine::{Kanata, OsCode, ValidatedArgs, control};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FIXTURE_CHILD: &str = "KANATA_CONTROL_FIXTURE_CHILD";

fn run_fixture_child() -> ! {
    let fd = |key| std::env::var(key).unwrap().parse().unwrap();
    let root = PathBuf::from(std::env::var_os("KANATA_FIXTURE_STAGED_DIR").unwrap());
    let stage =
        unsafe { control::Stage::from_inherited(root.clone(), fd("KANATA_FIXTURE_STAGE_FD")) }
            .unwrap();
    let socket = unsafe { control::inherited_socket(fd("KANATA_FIXTURE_CONTROL_FD")) }.unwrap();
    let args = ValidatedArgs {
        paths: vec![std::env::var_os("KANATA_FIXTURE_CONFIG").unwrap().into()],
        #[cfg(feature = "tcp_server")]
        tcp_server_address: None,
        nodelay: true,
    };
    let engine = Arc::new(Mutex::new(Kanata::new_controlled(&args, stage).unwrap()));
    let (keys, input) = sync_channel(16);
    let stopping = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(libc::SIGTERM, stopping.clone()).unwrap();
    Kanata::start_processing_loop(engine.clone(), input, None, true);
    let _ = control::serve_inherited(socket, engine, keys.clone()).unwrap();

    let press = root.join(format!("press-{}", std::process::id()));
    while !stopping.load(Ordering::Relaxed) {
        if std::fs::remove_file(&press).is_ok() {
            for code in [OsCode::KEY_A, OsCode::KEY_B] {
                for value in [KeyValue::Press, KeyValue::Release] {
                    keys.send(KeyEvent::new(code, value)).unwrap();
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    // A child that exits instantly would hide a reply sent before reaping.
    thread::sleep(Duration::from_millis(250));
    std::process::exit(0)
}

struct TestService {
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    fn start(path: &Path, stage: &Path, requirement: Option<&'static str>) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        let stage = control::Stage::open(stage).unwrap();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let thread = thread::spawn(move || {
            let executable = std::env::current_exe().unwrap();
            control::service::run_simulated(
                listener,
                requirement,
                stage,
                |control_fd, stage_fd, root, path| {
                    let mut command = Command::new(&executable);
                    command
                        .args(["--exact", "restricted_control_stream"])
                        .env(FIXTURE_CHILD, "1")
                        .env("KANATA_FIXTURE_STAGED_DIR", root)
                        .env("KANATA_FIXTURE_CONFIG", path)
                        .env("KANATA_FIXTURE_STAGE_FD", stage_fd.to_string())
                        .env("KANATA_FIXTURE_CONTROL_FD", control_fd.to_string())
                        .stdout(Stdio::null());
                    command
                },
                &stop,
            )
            .unwrap();
        });
        Self {
            stopping,
            thread: Some(thread),
        }
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn send(writer: &mut UnixStream, message: Value) {
    writeln!(writer, "{message}").unwrap();
}

fn receive(reader: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn response(reader: &mut BufReader<UnixStream>, id: u64) -> Value {
    loop {
        let frame = receive(reader);
        if frame["id"] == id {
            return frame;
        }
    }
}

fn connect(path: &Path) -> (UnixStream, BufReader<UnixStream>) {
    let writer = UnixStream::connect(path).unwrap();
    writer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let reader = BufReader::new(writer.try_clone().unwrap());
    (writer, reader)
}

fn assert_gone(pid: i32) {
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "park replied before reaping PID {pid}"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[test]
fn desktop_facts_change_predicates_without_ending_the_hud_edit() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let stage = temp.path().join("stage");
    std::fs::create_dir(&stage).unwrap();
    std::fs::write(
        stage.join("app.kbd"),
        r"
(defsrc a b)
(defvirtualkeys app.browser nop0 touch.one nop0 state.marker nop0 vimputer-hud-exit (layer-switch base))
(deflayer base (multi (layer-switch edit.layer) (push-msg edited vimputer-hud-edit)) b)
(deflayer edit.layer XX (switch
  ((and (input virtual app.browser) (input virtual touch.one))) (push-msg browser-and-touch) break
  ((input virtual touch.one)) (push-msg touch) break
  ((input virtual app.browser)) (push-msg browser) break
  () (push-msg other) break))
",
    )
    .unwrap();
    let path = temp.path().join("control.sock");
    let _service = TestService::start(&path, &stage, None);
    let (mut writer, mut reader) = connect(&path);
    send(
        &mut writer,
        json!({"id":1,"verb":"resume","path":"app.kbd","build_id":"app",
        "generation":7,"hold":[],"desktop_facts":["app.browser"]}),
    );
    let started = response(&mut reader, 1);
    let pid = started["status"]["pid"].as_i64().unwrap();
    let press = || std::fs::write(stage.join(format!("press-{pid}")), "").unwrap();
    press();
    let entered = receive(&mut reader);
    assert_eq!(entered["message"], json!(["edited"]));
    let ticket = entered["edit_ticket"].as_u64().unwrap();
    assert_eq!(receive(&mut reader)["active_layer"], "edit.layer");
    assert_eq!(receive(&mut reader)["message"], json!(["browser"]));

    for (id, generation, desktop_facts, kind, matched) in [
        (2, 7, json!([]), "ok", "other"),
        (3, 6, json!(["app.browser"]), "error", "other"),
        (
            4,
            7,
            json!(["app.browser", "state.marker"]),
            "error",
            "other",
        ),
        (
            5,
            7,
            json!(["app.browser", "app.unknown"]),
            "error",
            "other",
        ),
        (6, 7, json!(["touch.one"]), "ok", "touch"),
        (
            7,
            7,
            json!(["app.browser", "touch.one"]),
            "ok",
            "browser-and-touch",
        ),
        (8, 7, json!(["app.browser"]), "ok", "browser"),
        (9, 7, json!(["touch.unknown"]), "error", "browser"),
    ] {
        send(
            &mut writer,
            json!({"id":id,"verb":"set_desktop_facts","generation":generation,"desktop_facts":desktop_facts}),
        );
        let reply = response(&mut reader, id);
        assert_eq!(reply["type"], kind);
        if kind == "ok" {
            assert_eq!(reply["status"]["active_layer"], "edit.layer");
        }
        press();
        assert_eq!(receive(&mut reader)["message"], json!([matched]));
    }

    send(
        &mut writer,
        json!({"id":10,"verb":"finish_hud_edit","generation":7,"ticket":ticket}),
    );
    assert_eq!(response(&mut reader, 10)["status"]["active_layer"], "base");
}

#[test]
fn finish_hud_edit_rejects_a_previous_ticket_in_the_same_layer() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let stage = temp.path().join("stage");
    std::fs::create_dir(&stage).unwrap();
    std::fs::write(
        stage.join("edit.kbd"),
        r"
(defsrc a b)
(defvirtualkeys vimputer-hud-exit (multi (layer-switch base) (push-msg ended)))
(deflayer base (multi (layer-switch edit.layer) (push-msg edited vimputer-hud-edit)) b)
(deflayer edit.layer XX XX)
",
    )
    .unwrap();
    let path = temp.path().join("control.sock");
    let _service = TestService::start(&path, &stage, None);
    let (mut writer, mut reader) = connect(&path);
    send(
        &mut writer,
        json!({"id":1,"verb":"resume","path":"edit.kbd","build_id":"edit","generation":7,"hold":[]}),
    );
    let first = response(&mut reader, 1);
    let pid = first["status"]["pid"].as_i64().unwrap();
    let edit = |reader: &mut BufReader<UnixStream>| {
        std::fs::write(stage.join(format!("press-{pid}")), "").unwrap();
        let pushed = receive(reader);
        assert_eq!(pushed["message"], json!(["edited"]));
        assert_eq!(pushed["generation"], 7);
        assert_eq!(receive(reader)["active_layer"], "edit.layer");
        pushed["edit_ticket"].as_u64().unwrap()
    };
    let first = edit(&mut reader);
    let finish = |writer: &mut UnixStream, id, generation, ticket| {
        send(
            writer,
            json!({"id":id,"verb":"finish_hud_edit","generation":generation,"ticket":ticket}),
        );
    };
    finish(&mut writer, 2, 7, first);
    assert_eq!(receive(&mut reader)["message"], json!(["ended"]));
    assert_eq!(receive(&mut reader)["active_layer"], "base");
    assert_eq!(response(&mut reader, 2)["status"]["active_layer"], "base");
    let next = edit(&mut reader);
    assert_ne!(first, next);
    finish(&mut writer, 3, 7, first);
    assert_eq!(response(&mut reader, 3)["type"], "error");
    finish(&mut writer, 4, 6, next);
    assert_eq!(response(&mut reader, 4)["type"], "error");
    finish(&mut writer, 5, 7, next);
    assert_eq!(receive(&mut reader)["message"], json!(["ended"]));
    assert_eq!(receive(&mut reader)["active_layer"], "base");
    assert_eq!(response(&mut reader, 5)["status"]["active_layer"], "base");
}

#[test]
fn restricted_control_stream() {
    if std::env::var_os(FIXTURE_CHILD).is_some() {
        run_fixture_child();
    }

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let stage = temp.path().join("stage");
    std::fs::create_dir(&stage).unwrap();
    std::fs::write(
        stage.join("next.kbd"),
        r"
(defcfg concurrent-tap-hold yes)
(defsrc a b d e)
(deflayer base (push-msg token (nested value)) (layer-switch other) d e)
(deflayer other a b d e)
(defchordsv2 (d e) c 100 all-released ())
",
    )
    .unwrap();
    std::fs::write(
        stage.join("escape.kbd"),
        "(include ../other.kbd) (defsrc a b) (deflayer base a b)",
    )
    .unwrap();
    std::fs::write(temp.path().join("other.kbd"), "(defvar outside yes)").unwrap();
    std::os::unix::fs::symlink(temp.path().join("other.kbd"), stage.join("symlink.kbd")).unwrap();
    let outside_chords = temp.path().join("outside-chords.txt");
    std::fs::write(&outside_chords, "OUTSIDE_STAGE_SENTINEL").unwrap();
    std::fs::write(
        stage.join("chord-escape.kbd"),
        format!(
            "(defcfg concurrent-tap-hold yes) (defsrc a b) (deflayer base a b) (defchordsv2 (include {}) () 100 all-released ())",
            outside_chords.display()
        ),
    )
    .unwrap();

    let reject_path = temp.path().join("denied.sock");
    {
        let _service = TestService::start(
            &reject_path,
            &stage,
            Some(r#"identifier "com.vimputer.requirement.fixture.mismatch""#),
        );
        let (mut refused, _) = connect(&reject_path);
        let _ = writeln!(
            refused,
            r#"{{"id":1,"verb":"resume","path":"next.kbd","build_id":"intruder","generation":1,"hold":[]}}"#
        );
        match refused.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("peer without the signing requirement was not refused: {other:?}"),
        }
    }

    let path = temp.path().join("control.sock");
    let service = TestService::start(&path, &stage, None);
    let (mut writer, mut reader) = connect(&path);
    send(&mut writer, json!({"id":1,"verb":"status"}));
    assert_eq!(
        response(&mut reader, 1),
        json!({"type":"ok","id":1,"status":{"state":"parked"}})
    );
    send(
        &mut writer,
        json!({"id":2,"verb":"resume","path":"next.kbd","build_id":"published","generation":7,"hold":[]}),
    );
    let first = response(&mut reader, 2);
    assert_eq!(first["status"]["build_id"], "published");
    let first_pid = first["status"]["pid"].as_i64().unwrap() as i32;
    std::fs::write(stage.join(format!("press-{first_pid}")), "").unwrap();
    assert_eq!(
        receive(&mut reader),
        json!({"type":"message_push","generation":7,"message":["token",["nested","value"]]})
    );
    assert_eq!(
        receive(&mut reader),
        json!({"type":"layer_change","generation":7,"active_layer":"other"})
    );

    for (id, path) in [
        (3, "escape.kbd"),
        (4, "../other.kbd"),
        (5, "symlink.kbd"),
        (6, "chord-escape.kbd"),
    ] {
        send(
            &mut writer,
            json!({"id":id,"verb":"install","path":path,"build_id":"invalid","generation":8,"hold":[]}),
        );
        let reply = response(&mut reader, id);
        assert_eq!(reply["type"], "error");
        if id == 6 {
            let error = reply["error"].as_str().unwrap();
            assert!(error.contains("Chord-file includes are disabled"));
            assert!(!error.contains("OUTSIDE_STAGE_SENTINEL"));
        }
    }
    send(&mut writer, json!({"id":7,"verb":"SetMouse","x":1,"y":2}));
    assert_eq!(response(&mut reader, 7)["type"], "error");

    send(&mut writer, json!({"id":8,"verb":"park"}));
    assert_eq!(response(&mut reader, 8)["status"]["state"], "parked");
    assert_gone(first_pid);

    send(
        &mut writer,
        json!({"id":9,"verb":"resume","path":"next.kbd","build_id":"published","generation":7,"hold":[]}),
    );
    let second = response(&mut reader, 9);
    let second_pid = second["status"]["pid"].as_i64().unwrap() as i32;
    assert_ne!(first_pid, second_pid);
    assert_eq!(second["status"]["build_id"], "published");

    // Losing the service client does not stop the engine.
    drop((writer, reader));
    let reconnect_deadline = Instant::now() + Duration::from_secs(5);
    let (mut writer, mut reader) = loop {
        assert!(
            Instant::now() < reconnect_deadline,
            "service did not accept reconnection"
        );
        let (mut writer, mut reader) = connect(&path);
        if writeln!(writer, "{{\"id\":10,\"verb\":\"status\"}}").is_ok() {
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && !line.is_empty() {
                let reply: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(reply["status"]["pid"], second_pid);
                break (writer, reader);
            }
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(unsafe { libc::kill(second_pid, libc::SIGKILL) }, 0);
    assert_eq!(
        receive(&mut reader),
        json!({"type":"engine_exited","generation":7,"status":{"signal":libc::SIGKILL}})
    );
    assert_gone(second_pid);
    send(&mut writer, json!({"id":11,"verb":"status"}));
    assert_eq!(response(&mut reader, 11)["status"]["state"], "parked");

    send(
        &mut writer,
        json!({"id":12,"verb":"resume","path":"next.kbd","build_id":"published","generation":7,"hold":[]}),
    );
    let last = response(&mut reader, 12);
    let last_pid = last["status"]["pid"].as_i64().unwrap() as i32;
    // A stopped child cannot run its SIGTERM handler. Shutdown must escalate
    // and reap it before the service returns.
    assert_eq!(unsafe { libc::kill(last_pid, libc::SIGSTOP) }, 0);
    drop(service);
    assert_gone(last_pid);
}

#[test]
fn atomic_install_keeps_assigned_virtual_keys() {
    let temp = tempfile::tempdir().unwrap();
    let config_a = r"
(defsrc a s)
(defvirtualkeys assigned nop0 safari nop1)
(deflayer base
  (switch ((input virtual assigned)) (push-msg a-assigned) break
          () (push-msg a-default) break)
  (on-press press-vkey assigned))
";
    let config_b = r"
(defsrc a s)
(defvirtualkeys assigned nop0 safari nop1)
(deflayer base
  (switch ((and (input virtual assigned) (input virtual safari))) (push-msg b-assigned-safari) break
          ((input virtual assigned)) (push-msg b-assigned) break
          () (push-msg b-default) break)
  (on-press press-vkey assigned))
";
    std::fs::write(temp.path().join("a.kbd"), config_a).unwrap();
    // Give the input producer a chance to observe lock contention while the real
    // stage is being read and parsed, without adding a hook to the engine.
    let mut candidate = ";; staged build comment
"
    .repeat(64 * 1024);
    candidate.push_str(config_b);
    std::fs::write(temp.path().join("b.kbd"), candidate).unwrap();
    std::fs::write(temp.path().join("broken.kbd"), "(defsrc").unwrap();

    let args = ValidatedArgs {
        paths: vec!["a.kbd".into()],
        #[cfg(any(target_os = "linux", target_os = "android"))]
        symlink_path: None,
        #[cfg(feature = "tcp_server")]
        tcp_server_address: None,
        nodelay: true,
    };
    let engine = Arc::new(Mutex::new(
        Kanata::new_controlled(&args, control::Stage::open(temp.path()).unwrap()).unwrap(),
    ));
    let (keys, _input) = sync_channel(16);
    let (mut writer, socket) = UnixStream::pair().unwrap();
    let socket = unsafe { control::inherited_socket(socket.into_raw_fd()) }.unwrap();
    let _ = control::serve_inherited(socket, engine.clone(), keys).unwrap();
    writer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(writer.try_clone().unwrap());
    let press = |code| {
        let mut engine = engine.lock();
        for value in [KeyValue::Press, KeyValue::Release] {
            engine
                .handle_input_event(&KeyEvent::new(code, value))
                .unwrap();
            engine.tick_ms(4, &None).unwrap();
        }
    };
    let install = |writer: &mut UnixStream, id, path: &str, generation, hold: &[&str]| {
        send(
            writer,
            json!({"id":id,"verb":"install","path":path,"build_id":path,"generation":generation,"hold":hold}),
        );
    };

    install(&mut writer, 1, "a.kbd", 7, &[]);
    assert_eq!(response(&mut reader, 1)["status"]["generation"], 7);
    press(OsCode::KEY_A);
    assert_eq!(receive(&mut reader)["message"], json!(["a-default"]));
    press(OsCode::KEY_S);
    press(OsCode::KEY_A);
    assert_eq!(receive(&mut reader)["message"], json!(["a-assigned"]));

    install(&mut writer, 2, "b.kbd", 8, &["assigned", "safari"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.try_lock().is_some() {
        assert!(
            Instant::now() < deadline,
            "did not observe the install holding the input lock"
        );
        thread::yield_now();
    }
    press(OsCode::KEY_A);
    let first = receive(&mut reader);
    let second = receive(&mut reader);
    let event = if first["type"] == "message_push" {
        &first
    } else {
        &second
    };
    assert_eq!(
        *event,
        json!({"type":"message_push","generation":8,"message":["b-assigned-safari"]}),
        "the first input behind install must see both restored flags",
    );
    assert_eq!(
        first["status"]["generation"], 8,
        "install ack precedes events from the new generation"
    );

    install(&mut writer, 3, "b.kbd", 9, &[]);
    assert_eq!(response(&mut reader, 3)["status"]["generation"], 9);
    press(OsCode::KEY_A);
    assert_eq!(
        receive(&mut reader),
        json!({"type":"message_push","generation":9,"message":["b-default"]})
    );

    install(&mut writer, 4, "a.kbd", 10, &["assigned", "unknown"]);
    let rejected = response(&mut reader, 4);
    assert_eq!(rejected["type"], "error");
    assert!(
        rejected["error"]
            .as_str()
            .unwrap()
            .contains("unknown virtual key")
    );
    install(&mut writer, 5, "broken.kbd", 11, &[]);
    assert_eq!(response(&mut reader, 5)["type"], "error");
    press(OsCode::KEY_A);
    assert_eq!(
        receive(&mut reader),
        json!({"type":"message_push","generation":9,"message":["b-default"]})
    );
}

#[test]
fn capture_swallows_keys_and_returns_input() {
    let stage = tempfile::tempdir().unwrap();
    std::fs::write(
        stage.path().join("capture.kbd"),
        "(defsrc lmet tab a) (deflayer base lmet tab a)",
    )
    .unwrap();
    let args = ValidatedArgs {
        paths: vec!["capture.kbd".into()],
        #[cfg(feature = "tcp_server")]
        tcp_server_address: None,
        nodelay: true,
    };
    let engine = Arc::new(Mutex::new(
        Kanata::new_controlled(&args, control::Stage::open(stage.path()).unwrap()).unwrap(),
    ));
    let (keys, input) = sync_channel(16);
    let (mut writer, socket) = UnixStream::pair().unwrap();
    writer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(writer.try_clone().unwrap());
    Kanata::start_processing_loop(engine.clone(), input, None, true);
    let _installed = control::serve_inherited(socket, engine.clone(), keys.clone()).unwrap();
    let input = |code, phase| keys.send(KeyEvent::new(code, phase)).unwrap();
    let wait_for_output = |count| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let output: Vec<_> = engine
                .lock()
                .kbd_out
                .outputs
                .events
                .iter()
                .filter(|event| !event.starts_with("t:"))
                .cloned()
                .collect();
            if output.len() >= count {
                return output;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} outputs, saw {output:?}"
            );
            thread::sleep(Duration::from_millis(1));
        }
    };

    send(
        &mut writer,
        json!({"id":1,"verb":"install","path":"capture.kbd","build_id":"capture","generation":7,"hold":[]}),
    );
    assert_eq!(response(&mut reader, 1)["type"], "ok");
    input(OsCode::KEY_LEFTMETA, KeyValue::Press);
    assert_eq!(wait_for_output(1), ["out:↓LGui"]);

    send(
        &mut writer,
        json!({"id":2,"verb":"capture_start","session":12,"idle_ms":30000}),
    );
    assert_eq!(receive(&mut reader)["type"], "ok");
    input(OsCode::KEY_TAB, KeyValue::Press);
    input(OsCode::KEY_TAB, KeyValue::Release);
    for phase in ["down", "up"] {
        assert_eq!(
            receive(&mut reader),
            json!({"type":"capture_key","session":12,"generation":7,"key":"tab","code":OsCode::KEY_TAB.as_u16(),"phase":phase})
        );
    }
    input(OsCode::KEY_LEFTMETA, KeyValue::Release);
    assert_eq!(
        wait_for_output(2),
        ["out:↓LGui", "out:↑LGui"],
        "captured Tab reached the layout or the pre-capture modifier did not release"
    );
    send(
        &mut writer,
        json!({"id":3,"verb":"capture_stop","session":12}),
    );
    assert_eq!(
        receive(&mut reader),
        json!({"type":"capture_ended","session":12,"generation":7,"reason":"stopped"})
    );
    assert_eq!(receive(&mut reader)["type"], "ok");

    send(
        &mut writer,
        json!({"id":4,"verb":"capture_start","session":13,"idle_ms":60}),
    );
    assert_eq!(receive(&mut reader)["type"], "ok");
    assert_eq!(
        receive(&mut reader),
        json!({"type":"capture_ended","session":13,"generation":7,"reason":"expired"})
    );
    input(OsCode::KEY_A, KeyValue::Press);
    input(OsCode::KEY_A, KeyValue::Release);
    assert_eq!(wait_for_output(4)[2..], ["out:↓A", "out:↑A"]);

    send(
        &mut writer,
        json!({"id":5,"verb":"capture_start","session":14,"idle_ms":30000}),
    );
    assert_eq!(receive(&mut reader)["type"], "ok");
    drop((writer, reader));
    // Admission of a new connection synchronizes with teardown of the old one.
    let (replacement, socket) = UnixStream::pair().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let _installed = loop {
        match control::serve_inherited(socket.try_clone().unwrap(), engine.clone(), keys.clone()) {
            Ok(installed) => break installed,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "previous client did not disconnect: {error:#}"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
    };
    input(OsCode::KEY_A, KeyValue::Press);
    input(OsCode::KEY_A, KeyValue::Release);
    assert_eq!(wait_for_output(6)[4..], ["out:↓A", "out:↑A"]);
    drop(replacement);
}
