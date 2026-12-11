//! The daemon's settings file, `~/.config/podctl/daemon.toml`.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::model::{MicSelection, PodSettings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Listen for the case's Bluetooth LE advertisement while the buds
    /// are disconnected.
    pub ble: bool,
    /// Pause on a bud leaving the ear. The buds have a switch for this
    /// too, but the Pro 2 leave it out of their settings dump, so this
    /// file is what podctl goes by.
    pub ear_detection: bool,
    /// Which bud's microphone to use. Also absent from the dump.
    pub mic: MicSelection,
    /// Hand the battery to BlueZ, so the desktop's own battery list
    /// shows the AirPods.
    pub battery_provider: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ble: true,
            ear_detection: true,
            mic: MicSelection::Auto,
            battery_provider: true,
        }
    }
}

impl Config {
    /// The settings podctl answers for itself. The rest of `PodSettings`
    /// stays unknown until the device reports it.
    pub fn pod_settings(&self) -> PodSettings {
        PodSettings {
            ear_detection: Some(self.ear_detection),
            mic_selection: Some(self.mic),
            ..PodSettings::default()
        }
    }
}

pub fn path() -> PathBuf {
    crate::xdg::config_dir().join("daemon.toml")
}

/// Read fresh every time it is needed: the file is small, and a change
/// then takes effect without restarting the daemon.
pub fn load() -> Config {
    let Ok(text) = std::fs::read_to_string(path()) else {
        return Config::default();
    };
    from_text(&text)
}

fn from_text(text: &str) -> Config {
    let mut cfg = Config::default();
    for raw in text.lines() {
        let trimmed = raw.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let v = v.trim().trim_matches('"').trim_matches('\'');
        match k.trim() {
            "ble" => {
                if let Some(on) = parse_bool(v) {
                    cfg.ble = on;
                }
            }
            "ear_detection" => {
                if let Some(on) = parse_bool(v) {
                    cfg.ear_detection = on;
                }
            }
            "mic" => {
                if let Ok(mic) = v.parse() {
                    cfg.mic = mic;
                }
            }
            "battery_provider" => {
                if let Some(on) = parse_bool(v) {
                    cfg.battery_provider = on;
                }
            }
            _ => {}
        }
    }
    cfg
}

pub fn set_ble(on: bool) -> std::io::Result<()> {
    set("ble", &on.to_string())
}

pub fn set_ear_detection(on: bool) -> std::io::Result<()> {
    set("ear_detection", &on.to_string())
}

pub fn set_mic(mic: MicSelection) -> std::io::Result<()> {
    set("mic", mic.as_str())
}

/// Write one key, keeping whatever else the file holds.
fn set(key: &str, value: &str) -> std::io::Result<()> {
    set_in(&path(), key, value, || {})
}

fn set_in(p: &Path, key: &str, value: &str, after_read: impl FnOnce()) -> std::io::Result<()> {
    let resolved;
    let p = if fs::symlink_metadata(p).is_ok_and(|meta| meta.is_symlink()) {
        resolved = fs::canonicalize(p)?;
        resolved.as_path()
    } else {
        p
    };
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    // Keep the lock on a separate inode so it survives replacement of the config.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(p.with_extension("toml.lock"))?;
    lock.lock()?;
    let (old, permissions) = match File::open(p) {
        Ok(file) => {
            let permissions = file.metadata()?.permissions();
            (std::io::read_to_string(file)?, Some(permissions))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => (String::new(), None),
        Err(err) => return Err(err),
    };
    after_read();
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for line in old.lines() {
        let line_key = line
            .split('#')
            .next()
            .unwrap_or("")
            .split('=')
            .next()
            .unwrap_or("")
            .trim();
        if line_key == key {
            lines.push(format!("{key} = {value}"));
            replaced = true;
        } else {
            lines.push(line.to_string());
        }
    }
    if !replaced {
        lines.push(format!("{key} = {value}"));
    }
    let temp = p.with_extension("toml.tmp");
    // Only the lock holder owns the temporary file, including after a crash.
    match fs::remove_file(&temp) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        for line in lines {
            writeln!(file, "{line}")?;
        }
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        fs::rename(&temp, p)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "true" | "yes" | "1" | "on" => Some(true),
        "false" | "no" | "0" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, from_text};
    use crate::model::MicSelection;

    #[test]
    fn listens_unless_told_otherwise() {
        assert!(Config::default().ble);
        assert!(from_text("").ble);
        assert!(from_text("ble = maybe").ble);
        assert!(from_text("other = false").ble);
    }

    #[test]
    fn reads_the_switch() {
        assert!(!from_text("ble = false").ble);
        assert!(!from_text("  ble=off  # no scanning").ble);
        assert!(!from_text("ble = \"no\"").ble);
        assert!(from_text("ble = on").ble);
    }

    /// The buds don't report these two, so the file has to answer — and
    /// an answer the file doesn't give is "on" and "auto", never unknown.
    #[test]
    fn ear_detection_and_mic_default_to_on_and_auto() {
        let cfg = from_text("");
        assert!(cfg.ear_detection);
        assert_eq!(cfg.mic, MicSelection::Auto);
        let s = cfg.pod_settings();
        assert_eq!(s.ear_detection, Some(true));
        assert_eq!(s.mic_selection, Some(MicSelection::Auto));
    }

    #[test]
    fn reads_ear_detection_and_mic() {
        let cfg = from_text("ear_detection = false\nmic = left\nble = false\n");
        assert!(!cfg.ear_detection);
        assert_eq!(cfg.mic, MicSelection::AlwaysLeft);
        assert!(!cfg.ble);
        assert_eq!(from_text("mic = nonsense").mic, MicSelection::Auto);
        assert!(from_text("ear_detection = nonsense").ear_detection);
    }

    fn with_temp_config(name: &str, test: impl FnOnce(&std::path::Path)) {
        let home =
            std::env::temp_dir().join(format!("podctl-config-{}-{name}", std::process::id()));
        let path = home.join("podctl/daemon.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&path)));
        std::fs::remove_dir_all(&home).unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn concurrent_config_writers_keep_both_preferences() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let preferences = [("ble", "false"), ("mic", "left")];
        let mut results = Vec::new();
        for first in [0, 1] {
            with_temp_config(&format!("concurrent-{first}"), |path| {
                std::fs::write(path, "ble = true\nmic = auto\nother = 42\n").unwrap();
                let home = path.parent().unwrap().parent().unwrap();
                let started = home.join("writer-started");
                let (key, value) = preferences[first];
                let mut other = None;
                super::set_in(path, key, value, || {
                    let mut child = Command::new(std::env::current_exe().unwrap())
                        .args(["--exact", "config::tests::config_writer_test_child"])
                        .env("XDG_CONFIG_HOME", home)
                        .env("PODCTL_TEST_CONFIG_KEY", preferences[1 - first].0)
                        .stdout(Stdio::piped())
                        .spawn()
                        .unwrap();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !started.exists() {
                        assert!(Instant::now() < deadline, "second writer never started");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let deadline = Instant::now() + Duration::from_millis(300);
                    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    other = Some(child);
                })
                .unwrap();
                let out = other.unwrap().wait_with_output().unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stdout)
                );
                results.push(std::fs::read_to_string(path).unwrap());
            });
        }
        for text in results {
            let config = from_text(&text);
            assert!(!config.ble, "FAILED: BLE preference lost in {text:?}");
            assert_eq!(config.mic, MicSelection::AlwaysLeft, "FAILED: {text:?}");
            assert!(text.contains("other = 42"));
        }
    }

    #[test]
    fn config_writer_test_child() {
        let Ok(key) = std::env::var("PODCTL_TEST_CONFIG_KEY") else {
            return;
        };
        std::fs::write(crate::xdg::config_home().join("writer-started"), "").unwrap();
        match key.as_str() {
            "ble" => super::set_ble(false).unwrap(),
            "mic" => super::set_mic(MicSelection::AlwaysLeft).unwrap(),
            _ => panic!("unexpected test key"),
        }
    }

    #[test]
    fn config_updates_preserve_unreadable_bytes() {
        with_temp_config("invalid", |path| {
            let invalid = b"mic = \xff\n";
            std::fs::write(path, invalid).unwrap();
            let result = super::set_in(path, "ble", "false", || {});
            assert!(result.is_err(), "FAILED: unreadable config overwritten");
            assert_eq!(std::fs::read(path).unwrap(), invalid);
        });
    }

    #[test]
    fn config_updates_preserve_original_if_temp_file_cannot_be_created() {
        with_temp_config("temp-error", |path| {
            let old = "mic = auto\n";
            std::fs::write(path, old).unwrap();
            std::fs::create_dir(path.with_extension("toml.tmp")).unwrap();
            let result = super::set_in(path, "ble", "false", || {});
            assert!(
                result.is_err(),
                "FAILED: write succeeded with blocked temp path"
            );
            assert_eq!(std::fs::read_to_string(path).unwrap(), old);
        });
    }

    #[test]
    fn config_updates_can_create_a_missing_file() {
        with_temp_config("missing", |path| {
            super::set_in(path, "ble", "false", || {}).unwrap();
            assert!(!from_text(&std::fs::read_to_string(path).unwrap()).ble);
        });
    }
}
