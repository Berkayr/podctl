use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use podctl::{Request, Response, client::Client, exitcode};

const ADDRESS: &str = "AA:BB:CC:DD:EE:01";
const CARD: &str = "bluez_card.AA_BB_CC_DD_EE_01";
const OUTPUT: &str = "headphone-output";
const HANDS_FREE: &str = "headphone-hf-output";

struct TestAudio {
    dir: PathBuf,
    daemon: Option<Child>,
}

impl TestAudio {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("podctl-latency-{}-{name}", std::process::id()));
        fs::create_dir(&dir).expect("create test directory");
        let audio = Self { dir, daemon: None };
        audio.script(
            "bluetoothctl",
            &format!(
                r#"case "$*" in
    'devices Paired') printf '%s\n' 'Device {ADDRESS} AirPods Test' ;;
    'info {ADDRESS}') printf '%s\n' 'Name: AirPods Test' 'Paired: yes' 'Connected: no' ;;
    *) exit 1 ;;
esac"#
            ),
        );
        audio.script(
            "pactl",
            &format!(
                r#"case "$1 $2" in
    'list cards')
        printf '%s\n' 'Card #1' '    Name: bluez_card.FF_EE_DD_CC_BB_AA' \
            'Card #2' '    Name: {CARD}' '    Active Profile: a2dp-sink-aac' ;;
    'set-port-latency-offset '*)
        printf '%s\n' "$*" >> writes
        if [ ! -f "accept-$3" ]; then
            printf 'rejected %s\n' "$3" >&2
            exit 1
        fi ;;
    *) exit 1 ;;
esac"#
            ),
        );
        audio
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fixture");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("make executable");
    }

    fn command(&self, executable: &str) -> Command {
        let mut cmd = Command::new(executable);
        let bus = format!("unix:path={}/no-bus", self.dir.display());
        cmd.current_dir(&self.dir)
            .env("PATH", &self.dir)
            .env("XDG_RUNTIME_DIR", &self.dir)
            .env("XDG_CONFIG_HOME", &self.dir)
            .env("XDG_STATE_HOME", &self.dir)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &bus)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus);
        cmd
    }

    fn start_daemon(&mut self) -> PathBuf {
        self.daemon = Some(
            self.command(env!("CARGO_BIN_EXE_podctld"))
                .stdout(Stdio::null())
                .spawn()
                .expect("start daemon"),
        );
        let socket = self.dir.join("podctl.sock");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if Client::connect_at(&socket).is_some() {
                return socket;
            }
            assert!(Instant::now() < deadline, "daemon did not bind its socket");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn set_latency(&self, accepted: &[&str]) {
        for port in accepted {
            fs::write(self.dir.join(format!("accept-{port}")), "").expect("allow port");
        }
        let log = self.dir.join("writes");
        fs::write(&log, "").expect("clear write log");
        let mut cli = self.command(env!("CARGO_BIN_EXE_podctl"));
        if self.daemon.is_some() {
            // A standalone fallback must fail when this test expects IPC.
            cli.env("PATH", self.dir.join("no-tools"));
        }
        let out = cli
            .args(["latency", "+23"])
            .output()
            .expect("run podctl latency");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            fs::read_to_string(log).expect("read write log"),
            format!(
                "set-port-latency-offset {CARD} {OUTPUT} 23000\nset-port-latency-offset {CARD} {HANDS_FREE} 23000\n"
            ),
            "{stderr}"
        );
        if accepted.len() == 2 {
            assert_eq!(out.status.code(), Some(exitcode::OK), "{stderr}");
            assert_eq!(out.stdout, b"ok\n");
        } else {
            assert_eq!(out.status.code(), Some(exitcode::OSERR), "{stderr}");
            assert!(out.stdout.is_empty(), "{out:?}");
            for port in [OUTPUT, HANDS_FREE] {
                let expected = if accepted.contains(&port) {
                    format!("partial latency offset update. pactl accepted {port}")
                } else {
                    format!("rejected {port}")
                };
                assert!(stderr.contains(&expected), "{stderr}");
            }
        }
        for port in accepted {
            fs::remove_file(self.dir.join(format!("accept-{port}"))).expect("reset port");
        }
    }
}

impl Drop for TestAudio {
    fn drop(&mut self) {
        if let Some(child) = &mut self.daemon {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn daemon_latency(socket: &std::path::Path) -> i32 {
    let response = Client::connect_at(socket)
        .expect("connect to daemon")
        .request(&Request::Status, Duration::from_secs(5))
        .expect("read daemon state");
    let Response::State(state) = response else {
        panic!("expected state, got {response:?}");
    };
    assert_eq!(state.address.as_deref(), Some(ADDRESS));
    state.audio.latency_offset_ms
}

#[test]
fn latency_without_daemon_requires_both_ports() {
    let audio = TestAudio::new("standalone");
    for accepted in [&[][..], &[OUTPUT], &[HANDS_FREE], &[OUTPUT, HANDS_FREE]] {
        audio.set_latency(accepted);
    }
}

#[test]
fn latency_with_daemon_requires_both_ports() {
    let mut audio = TestAudio::new("daemon");
    let socket = audio.start_daemon();
    let before = daemon_latency(&socket);
    for accepted in [&[][..], &[OUTPUT], &[HANDS_FREE]] {
        audio.set_latency(accepted);
        assert_eq!(daemon_latency(&socket), before);
    }
    audio.set_latency(&[OUTPUT, HANDS_FREE]);
}
