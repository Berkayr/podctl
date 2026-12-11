use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use podctl::exitcode;
use serde_json::Value;

const ADDRESS: &str = "AA:BB:CC:DD:EE:01";
const CARD: &str = "bluez_card.AA_BB_CC_DD_EE_01";
const SINK: &str = "bluez_output.AA_BB_CC_DD_EE_01.1";

struct AudioFixture {
    dir: PathBuf,
    daemon: Option<Child>,
}

impl AudioFixture {
    fn new(daemon: bool, profile: &str, codec: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "podctl-codec-{}-{daemon}-{codec}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        let mut fixture = Self { dir, daemon: None };
        fixture.script(
            "bluetoothctl",
            &format!(
                r#"case "$*" in
    'devices Paired') printf '%s\n' 'Device {ADDRESS} AirPods Test' ;;
    'info {ADDRESS}') printf '%s\n' 'Name: AirPods Test' 'Paired: yes' 'Connected: no' ;;
    *) exit 1 ;;
esac"#
            ),
        );
        fixture.script(
            "pactl",
            &format!(
                r#"case "$*" in
    'list cards')
        printf '%s\n' 'Card #1' '    Name: {CARD}' '    Profiles:' \
            '        a2dp-sink: A2DP' '        a2dp-sink-aac: AAC' \
            '        headset-head-unit-msbc: HFP' '    Active Profile: {profile}' ;;
    'list sinks') printf '%s\n' 'Sink #1' '    Name: {SINK}' '        api.bluez5.codec = "{codec}"' ;;
    'get-default-sink') printf '%s\n' '{SINK}' ;;
    'list sinks short') printf '1\t%s\tIDLE\n' '{SINK}' ;;
    'get-sink-volume {SINK}') printf '%s\n' 'Volume: 42%' ;;
    'get-sink-mute {SINK}') printf '%s\n' 'Mute: no' ;;
    'set-card-profile '*)
        printf '%s\n' "$*" >> writes
        if [ -f reject ]; then printf '%s\n' 'profile refused' >&2; exit 1; fi ;;
    *) exit 1 ;;
esac"#
            ),
        );
        fs::write(fixture.dir.join("writes"), "").unwrap();
        if daemon {
            fixture.daemon = Some(
                fixture
                    .command(env!("CARGO_BIN_EXE_podctld"))
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let socket = fixture.dir.join("podctl.sock");
            let deadline = Instant::now() + Duration::from_secs(3);
            while UnixStream::connect(&socket).is_err() {
                assert!(Instant::now() < deadline, "daemon did not bind socket");
                std::thread::sleep(Duration::from_millis(10));
            }
            // The socket binds before the first device poll; wait until the paired address is known.
            while fixture.cli(&["status"]).1["data"]["address"] != ADDRESS {
                assert!(Instant::now() < deadline, "daemon did not see the device");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        fixture
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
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

    fn cli(&self, args: &[&str]) -> (i32, Value) {
        let mut cli = self.command(env!("CARGO_BIN_EXE_podctl"));
        if self.daemon.is_some() {
            cli.env("PATH", self.dir.join("no-tools"));
        }
        let out = cli.arg("--json").args(args).output().unwrap();
        let json = serde_json::from_slice(&out.stdout).unwrap();
        (out.status.code().unwrap(), json)
    }

    fn available(&self) -> Value {
        let (code, json) = self.cli(&["status"]);
        assert_eq!(code, exitcode::OK, "{json}");
        assert_eq!(json["data"]["address"], ADDRESS);
        json["data"]["audio"]["available_codecs"].clone()
    }

    fn writes(&self) -> String {
        fs::read_to_string(self.dir.join("writes")).unwrap()
    }
}

impl Drop for AudioFixture {
    fn drop(&mut self) {
        if let Some(child) = &mut self.daemon {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn codec_contract(daemon: bool) {
    let hfp = AudioFixture::new(daemon, "headset-head-unit-msbc", "msbc");
    let (code, json) = hfp.cli(&["codec", "msbc"]);
    let options = hfp.available();
    assert_eq!(
        (code, &options),
        (exitcode::UNAVAILABLE, &serde_json::json!(["aac"])),
        "FAILED: daemon={daemon}, response={json}, options={options}"
    );
    assert_eq!(json["kind"], "err");
    assert_eq!(json["data"]["code"], "unavailable");
    assert!(json["data"]["message"].as_str().unwrap().ends_with("aac)"));
    assert!(hfp.writes().is_empty());

    let a2dp = AudioFixture::new(daemon, "a2dp-sink", "sbc");
    let (code, json) = a2dp.cli(&["codec", "sbc"]);
    assert_eq!(code, exitcode::OK, "{json}");
    assert_eq!(json["kind"], "done");
    assert_eq!(a2dp.available(), serde_json::json!(["aac", "sbc"]));
    assert!(a2dp.writes().is_empty());

    let write = format!("set-card-profile {CARD} a2dp-sink-aac\n");
    let (code, json) = hfp.cli(&["codec", "aac"]);
    assert_eq!(code, exitcode::OK, "{json}");
    assert_eq!(json["kind"], "done");
    assert_eq!(hfp.writes(), write);

    fs::write(hfp.dir.join("writes"), "").unwrap();
    fs::write(hfp.dir.join("reject"), "").unwrap();
    let (code, json) = hfp.cli(&["codec", "aac"]);
    assert_eq!(code, exitcode::OSERR, "{json}");
    assert_eq!(json["kind"], "err");
    assert_eq!(json["data"]["code"], "backend");
    assert!(
        json["data"]["message"]
            .as_str()
            .unwrap()
            .contains("profile refused")
    );
    assert_eq!(hfp.writes(), write);
}

#[test]
fn codec_contract_without_daemon() {
    codec_contract(false);
}

#[test]
fn codec_contract_with_daemon() {
    codec_contract(true);
}
