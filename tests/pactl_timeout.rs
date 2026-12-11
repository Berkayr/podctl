use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use podctl::{Request, Response, client::Client, model::DeviceState};

const ADDRESS: &str = "AA:BB:CC:DD:EE:01";
const CARD: &str = "bluez_card.AA_BB_CC_DD_EE_01";
const SINK: &str = "bluez_output.AA_BB_CC_DD_EE_01.1";

struct Fixture {
    dir: PathBuf,
    daemon: Option<Child>,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("podctl-pactl-timeout-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut fixture = Self { dir, daemon: None };
        fixture.script(
            "bluetoothctl",
            &format!(
                r#"case "$*" in
    'devices Paired') printf '%s\n' 'Device {ADDRESS} AirPods Test' ;;
    'info {ADDRESS}')
        printf '%s\n' 'Name: AirPods Test' 'Paired: yes' 'Connected: no'
        if [ -f hang ]; then printf '%s\n' 'Trusted: yes'; fi ;;
    *) exit 1 ;;
esac"#
            ),
        );
        fixture.script(
            "pactl",
            &format!(
                r#"case "$*" in
    'get-default-sink') printf '%s\n' '{SINK}' ;;
    'list sinks short')
        if [ -f hang ] && [ ! -f hung ]; then
            printf '%s\n' "$$" > hung
            exec /bin/sleep 20
        fi
        printf '1\t%s\tIDLE\n' '{SINK}' ;;
    'list cards') printf '%s\n' 'Card #1' '    Name: {CARD}' '    Active Profile: a2dp-sink-aac' ;;
    'get-sink-volume {SINK}')
        if [ -f hang ]; then printf '%s\n' 'Volume: 63%'; else printf '%s\n' 'Volume: 42%'; fi ;;
    'get-sink-mute {SINK}') printf '%s\n' 'Mute: no' ;;
    *) exit 1 ;;
esac"#
            ),
        );
        let bus = format!("unix:path={}/no-bus", fixture.dir.display());
        fixture.daemon = Some(
            Command::new(env!("CARGO_BIN_EXE_podctld"))
                .current_dir(&fixture.dir)
                .env("PATH", &fixture.dir)
                .env("XDG_RUNTIME_DIR", &fixture.dir)
                .env("XDG_CONFIG_HOME", &fixture.dir)
                .env("XDG_STATE_HOME", &fixture.dir)
                .env("DBUS_SYSTEM_BUS_ADDRESS", &bus)
                .env("DBUS_SESSION_BUS_ADDRESS", &bus)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        fixture
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn ask(&self, request: &Request) -> Response {
        let socket = self.dir.join("podctl.sock");
        until(Duration::from_secs(2), || Client::connect_at(&socket))
            .expect("daemon did not bind socket")
            .request(request, Duration::from_secs(2))
            .unwrap()
    }

    fn status(&self) -> DeviceState {
        let Response::State(state) = self.ask(&Request::Status) else {
            panic!("expected state");
        };
        state
    }

    fn hung_pid(&self) -> Option<u32> {
        fs::read_to_string(self.dir.join("hung"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(pid) = self.hung_pid()
            && fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == self.dir)
        {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
        if let Some(child) = &mut self.daemon {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn until<T>(limit: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(result) = check() {
            return Some(result);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn hung_pactl_is_reaped_without_caching_a_failed_snapshot() {
    let fixture = Fixture::new();
    let before = fixture.status();
    assert_eq!(before.address.as_deref(), Some(ADDRESS));
    assert_eq!(before.audio.volume_percent, Some(42));
    assert!(!before.bluetooth.trusted);

    fs::write(fixture.dir.join("hang"), "").unwrap();
    let pid = until(Duration::from_secs(4), || fixture.hung_pid()).expect("pactl did not hang");
    assert!(matches!(fixture.ask(&Request::Hello), Response::Hello(_)));
    assert_eq!(fixture.status().audio.volume_percent, Some(42));
    let after_timeout = until(Duration::from_millis(1800), || {
        let state = fixture.status();
        state.bluetooth.trusted.then_some(state)
    })
    .expect("FAILED: hung pactl held up publication of the new BlueZ state");
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    assert_eq!(after_timeout.audio.volume_percent, Some(42));

    let after_recovery = until(Duration::from_secs(4), || {
        let state = fixture.status();
        (state.audio.volume_percent == Some(63)).then_some(state)
    })
    .expect("next healthy query did not refresh the audio state");
    assert_eq!(after_recovery.address.as_deref(), Some(ADDRESS));
}
