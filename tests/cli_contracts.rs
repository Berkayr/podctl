//! Promises of the command line that are easy to break from the inside:
//! `--help` prints a page instead of doing the work, and a command that
//! needs the daemon fails when there is none.

use std::path::PathBuf;
use std::process::{Command, Output};

/// A directory that does not exist, so there is no socket to find and
/// the CLI falls back to running in-process. Nothing is created, so
/// nothing is left behind either.
fn without_daemon() -> PathBuf {
    std::env::temp_dir().join(format!("podctl-no-daemon-{}", std::process::id()))
}

fn podctl(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_podctl"))
        .args(args)
        .env("XDG_RUNTIME_DIR", without_daemon())
        .output()
        .expect("run podctl")
}

/// `debug --help` used to print a full diagnostic report, `meter --help`
/// went looking for a sink and exited 69, and `completion --help`
/// answered "unknown shell '--help'".
#[test]
fn help_prints_a_page_instead_of_running_the_command() {
    for verb in [
        "status",
        "ping",
        "meter",
        "debug",
        "completion",
        "version",
        "ble",
        "watch",
    ] {
        let out = podctl(&[verb, "--help"]);
        let first = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        assert_eq!(out.status.code(), Some(0), "{verb} --help exit status");
        assert!(
            first.starts_with(&format!("podctl {verb} —")),
            "{verb} --help printed {first:?}"
        );
    }
}

#[test]
fn ping_without_a_daemon_reports_it() {
    let out = podctl(&["ping"]);
    assert_eq!(out.status.code(), Some(69), "sysexits EX_UNAVAILABLE");
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("daemon is not running"), "{text:?}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("pong"),
        "answered pong without a daemon"
    );
}

/// Surplus arguments used to be dropped without a word, so
/// `podctl rename Test AirPods` renamed the buds to "Test".
#[test]
fn surplus_arguments_are_a_usage_error() {
    for args in [
        &["status", "foo"][..],
        &["mode", "anc", "extra"][..],
        &["volume", "50", "60"][..],
        &["rename", "Test", "AirPods"][..],
    ] {
        let out = podctl(args);
        assert_eq!(out.status.code(), Some(64), "{args:?} exit status");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("takes"), "{args:?}: {err}");
    }
}

#[test]
fn an_option_the_verb_does_not_take_is_refused() {
    let out = podctl(&["mode", "--bogus"]);
    assert_eq!(out.status.code(), Some(64));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown option '--bogus'"), "{err}");
}

/// A typo should point at the command that was meant.
#[test]
fn a_typo_gets_a_suggestion() {
    let out = podctl(&["stauts"]);
    assert_eq!(out.status.code(), Some(64));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown command 'stauts'"), "{err}");
    assert!(err.contains("did you mean 'status'"), "{err}");
}

/// `podctl help nope` wrote to stderr and still exited 0.
#[test]
fn help_for_an_unknown_topic_is_a_usage_error() {
    let out = podctl(&["help", "nope"]);
    assert_eq!(out.status.code(), Some(64));
}

/// Every verb in the table has a help page of its own; a missing one
/// would fall through to the "no help for" branch and exit 64.
#[test]
fn every_command_has_a_help_page() {
    for c in podctl::commands::COMMANDS {
        let out = podctl(&["help", c.name]);
        assert_eq!(out.status.code(), Some(0), "help {}", c.name);
        let first = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        assert!(
            first.starts_with(&format!("podctl {}", c.name)) || c.name == "help",
            "help {} starts with {first:?}",
            c.name
        );
    }
}

/// The overview must name every command, including the ones whose
/// settings are not implemented yet — marked as such.
#[test]
fn the_overview_lists_every_command() {
    let out = podctl(&["help"]);
    let text = String::from_utf8_lossy(&out.stdout);
    for c in podctl::commands::COMMANDS {
        assert!(
            text.contains(c.name),
            "'{}' missing from the overview",
            c.name
        );
    }
    assert_eq!(
        text.matches("(not implemented yet)").count(),
        4,
        "four commands are not implemented; the overview should say so four times"
    );
}

fn auto_anc_exchange(
    mode: podctl::model::Mode,
    replies: &[(&str, Option<podctl::ipc::Response>)],
) -> (Output, serde_json::Value) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    let dir = std::env::temp_dir().join(format!(
        "podctl-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap()
    ));
    std::fs::create_dir(&dir).unwrap();
    let socket = UnixListener::bind(dir.join("podctl.sock")).unwrap();
    socket.set_nonblocking(true).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_podctl"))
        .args(["--json", "auto-anc", "50"])
        .env("XDG_RUNTIME_DIR", &dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut state = podctl::model::DeviceState {
        aap_linked: true,
        ..podctl::model::DeviceState::default()
    };
    state.capabilities.has_adaptive = true;
    state.settings.mode = Some(mode);
    let status = ("status", Some(podctl::ipc::Response::State(state)));
    for (op, reply) in std::iter::once(&status).chain(replies) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stream = loop {
            match socket.accept() {
                Ok((stream, _)) => break stream,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("waiting for {op}: {err}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["op"], *op);
        match *op {
            "set_mode" => assert_eq!(request["mode"], "adaptive"),
            "set_auto_anc_level" => assert_eq!(request["level"], 50),
            _ => {}
        }
        if let Some(reply) = reply {
            writeln!(stream, "{}", serde_json::to_string(reply).unwrap()).unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "unexpected extra request"
    );
    std::fs::remove_dir_all(dir).unwrap();
    let json = serde_json::from_slice(&out.stdout).unwrap();
    (out, json)
}

#[test]
fn auto_anc_reports_a_confirmed_switch_when_adjustment_fails() {
    use podctl::ipc::{ErrorCode, Response};
    use podctl::model::Mode;

    let (out, json) = auto_anc_exchange(
        Mode::Transparency,
        &[
            ("set_mode", Some(Response::Done)),
            (
                "set_auto_anc_level",
                Some(Response::err_code(ErrorCode::Backend, "send failed")),
            ),
        ],
    );
    assert_eq!(out.status.code(), Some(71));
    assert_eq!(json["data"]["code"], "backend");
    let message = json["data"]["message"].as_str().unwrap();
    assert!(
        message.contains("Adaptive mode was confirmed"),
        "FAILED: {json}"
    );
    assert!(message.contains("send failed"), "{json}");
}

#[test]
fn auto_anc_stops_if_the_switch_fails() {
    use podctl::ipc::{ErrorCode, Response};
    use podctl::model::Mode;

    let (out, json) = auto_anc_exchange(
        Mode::Transparency,
        &[(
            "set_mode",
            Some(Response::err_code(ErrorCode::Backend, "mode failed")),
        )],
    );
    assert_eq!(out.status.code(), Some(71));
    assert_eq!(json["data"]["message"], "auto-anc: mode failed");
}

#[test]
fn auto_anc_does_not_claim_a_switch_if_already_adaptive() {
    use podctl::ipc::{ErrorCode, Response};
    use podctl::model::Mode;

    let (out, json) = auto_anc_exchange(
        Mode::Adaptive,
        &[(
            "set_auto_anc_level",
            Some(Response::err_code(ErrorCode::Backend, "send failed")),
        )],
    );
    assert_eq!(out.status.code(), Some(71));
    assert_eq!(json["data"]["message"], "send failed");
}

#[test]
fn auto_anc_reports_an_unknown_result_if_the_second_reply_is_lost() {
    use podctl::ipc::Response;
    use podctl::model::Mode;

    let (out, json) = auto_anc_exchange(
        Mode::Transparency,
        &[
            ("set_mode", Some(Response::Done)),
            ("set_auto_anc_level", None),
        ],
    );
    assert_eq!(out.status.code(), Some(69));
    let message = json["data"]["message"].as_str().unwrap();
    assert!(
        message.contains("Adaptive mode was confirmed"),
        "FAILED: {json}"
    );
    assert!(message.contains("adjustment result unknown"), "{json}");
}

#[test]
fn auto_anc_keeps_the_success_envelope() {
    use podctl::ipc::Response;
    use podctl::model::Mode;

    let (out, json) = auto_anc_exchange(
        Mode::Transparency,
        &[
            ("set_mode", Some(Response::Done)),
            ("set_auto_anc_level", Some(Response::Done)),
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        json,
        serde_json::json!({"schema": 1, "ok": true, "kind": "done", "data": {}})
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("switched to adaptive").count(), 1);
}
