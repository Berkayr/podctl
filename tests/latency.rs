use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use podctl::{Request, Response, client::Client, exitcode};
use serde_json::{Value, json};

const ADDRESS: &str = "AA:BB:CC:DD:EE:01";
const OTHER_ADDRESS: &str = "FF:EE:DD:CC:BB:AA";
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
                r#"address='{ADDRESS}'
if [ -f target-audio ]; then read -r address rest < target-audio; fi
case "$*" in
    'devices Paired') printf 'Device %s AirPods Test\n' "$address" ;;
    'info '*)
        printf '%s\n' 'Name: AirPods Test' 'Paired: yes' 'Connected: no'
        if [ -f trusted ]; then printf '%s\n' 'Trusted: yes'; fi ;;
    *) exit 1 ;;
esac"#
            ),
        );
        audio.script(
            "pactl",
            &format!(
                r#"card='{CARD}'
profile='a2dp-sink-aac'
if [ -f target-audio ]; then read -r address card sink profile < target-audio; fi
case "$*" in
    'list cards')
        other='bluez_card.FF_EE_DD_CC_BB_AA'
        if [ "$card" = "$other" ]; then other='{CARD}'; fi
        printf 'Card #1\n    Name: %s\nCard #2\n    Name: %s\n    Active Profile: %s\n' \
            "$other" "$card" "$profile" ;;
    '--format=json list cards')
        [ -f cards-json ] || exit 1
        IFS= read -r data < cards-json; printf '%s\n' "$data" ;;
    '--format=json list sinks')
        [ -f sinks-json ] || exit 1
        IFS= read -r data < sinks-json; printf '%s\n' "$data" ;;
    'get-default-sink') printf '%s\n' "$sink" ;;
    'list sinks short')
        if [ -n "$sink" ]; then printf '1\t%s\tIDLE\n' "$sink"; fi ;;
    'get-sink-volume '*) printf '%s\n' 'Volume: 42%' ;;
    'get-sink-mute '*) printf '%s\n' 'Mute: no' ;;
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

    fn set_readback(
        &self,
        address: &str,
        profile: &str,
        sink_port: Option<&str>,
        offsets: &[(&str, i64)],
    ) {
        let suffix = address.replace(':', "_");
        let card = format!("bluez_card.{suffix}");
        let sink = format!("bluez_output.{suffix}.1");
        let ports: serde_json::Map<String, Value> = offsets
            .iter()
            .map(|(port, usec)| {
                (
                    (*port).to_string(),
                    json!({"latency_offset": format!("{usec} usec")}),
                )
            })
            .collect();
        let other_address = if address == ADDRESS {
            OTHER_ADDRESS
        } else {
            ADDRESS
        };
        let other_card = format!("bluez_card.{}", other_address.replace(':', "_"));
        let cards = json!([
            {
                "name": other_card,
                "active_profile": "a2dp-sink-aac",
                "ports": {"headphone-output": {"latency_offset": "91000 usec"}}
            },
            {"name": card, "active_profile": profile, "ports": ports}
        ]);
        let sinks = json!([{"name": sink, "active_port": sink_port}]);
        fs::write(self.dir.join("cards-json"), format!("{cards}\n")).unwrap();
        fs::write(self.dir.join("sinks-json"), format!("{sinks}\n")).unwrap();
        fs::write(
            self.dir.join("target-audio"),
            format!("{address} {card} {sink} {profile}\n"),
        )
        .unwrap();
    }

    fn status_json(&self) -> Value {
        let mut cli = self.command(env!("CARGO_BIN_EXE_podctl"));
        if self.daemon.is_some() {
            cli.env("PATH", self.dir.join("no-tools"));
        }
        let out = cli.args(["--json", "status"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].clone()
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

fn assert_readback(state: &Value, expected_ms: i32, expected_source: Value) {
    let audio = &state["audio"];
    assert_eq!(audio["latency_offset_ms"], expected_ms, "FAILED: {audio}");
    assert_eq!(
        audio["latency_offset_status"], expected_source,
        "FAILED: {audio}"
    );
}

fn measured(port: &str, usec: i64) -> Value {
    json!({"source": "active_port", "port": port, "offset_usec": usec})
}

#[test]
fn latency_status_reads_the_active_port_without_daemon() {
    let audio = TestAudio::new("standalone-readback");
    let offsets = [(OUTPUT, 23000), (HANDS_FREE, 0)];
    audio.set_readback(ADDRESS, "a2dp-sink-aac", Some(OUTPUT), &offsets);
    assert_readback(&audio.status_json(), 23, measured(OUTPUT, 23000));

    audio.set_readback(
        ADDRESS,
        "headset-head-unit-msbc",
        Some(HANDS_FREE),
        &offsets,
    );
    assert_readback(&audio.status_json(), 0, measured(HANDS_FREE, 0));

    audio.set_readback(
        OTHER_ADDRESS,
        "headset-head-unit-msbc",
        Some(HANDS_FREE),
        &[(HANDS_FREE, -12000)],
    );
    let second = audio.status_json();
    assert_eq!(second["address"], OTHER_ADDRESS);
    assert_readback(&second, -12, measured(HANDS_FREE, -12000));

    let unavailable = json!({"source": "unavailable"});
    audio.set_readback(ADDRESS, "a2dp-sink-aac", Some(OUTPUT), &[(HANDS_FREE, 0)]);
    assert_readback(&audio.status_json(), 0, unavailable.clone());

    audio.set_readback(ADDRESS, "a2dp-sink-aac", None, &offsets);
    assert_readback(&audio.status_json(), 0, unavailable.clone());

    audio.set_readback(ADDRESS, "a2dp-sink-aac", Some(OUTPUT), &offsets);
    fs::remove_file(audio.dir.join("cards-json")).unwrap();
    assert_readback(&audio.status_json(), 0, unavailable);
}

fn status_when(audio: &TestAudio, accept: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = audio.status_json();
        if accept(&state) {
            return state;
        }
        assert!(Instant::now() < deadline, "daemon did not refresh: {state}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn latency_status_keeps_readback_after_a_daemon_refresh() {
    let mut audio = TestAudio::new("daemon-readback");
    audio.set_readback(ADDRESS, "a2dp-sink-aac", Some(OUTPUT), &[(OUTPUT, 0)]);
    audio.start_daemon();
    let initial = audio.status_json();
    assert_eq!(initial["audio"]["volume_percent"], 42);
    audio.set_latency(&[OUTPUT, HANDS_FREE]);
    let after_write = audio.status_json();
    assert_eq!(after_write["audio"]["latency_offset_ms"], 23);
    audio.set_readback(
        ADDRESS,
        "a2dp-sink-aac",
        Some(OUTPUT),
        &[(OUTPUT, 23000), (HANDS_FREE, 23000)],
    );
    fs::write(audio.dir.join("trusted"), "").unwrap();
    let refreshed = status_when(&audio, |state| state["bluetooth"]["trusted"] == true);
    assert_readback(&refreshed, 23, measured(OUTPUT, 23000));
    assert_eq!(
        after_write["audio"]["latency_offset_status"],
        json!({"source": "requested"})
    );

    audio.set_readback(OTHER_ADDRESS, "a2dp-sink-aac", Some(OUTPUT), &[]);
    let changed = status_when(&audio, |state| state["address"] == OTHER_ADDRESS);
    assert_readback(&changed, 0, json!({"source": "unavailable"}));
}
