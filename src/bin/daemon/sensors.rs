//! Head gestures and heart rate. The buds only send motion or a pulse
//! while they are asked to, and both cost battery, so the streams run
//! just as long as somebody holds a lease on them: `gestures arm` for
//! the motion, `heart` for the pulse. A lease that is not renewed runs
//! out, so a client that dies leaves nothing switched on.
//!
//! Frames are read on the AAP thread (`Sensors::on_raw`, no waiting
//! there); switching streams on and off is the loop's work.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use podctl::gestures::{self, Clock, Detection, Detector, Gesture, Reason, Sample, Verdict};
use podctl::ipc::ErrorCode;
use podctl::model::MovementStamp;
use podctl::sensors::{self as wire, Scales, hr, service};
use podctl::{Event, HeartRate, Response};

use super::Daemon;

const TICK: Duration = Duration::from_millis(250);
/// How long a control frame gets to be acknowledged.
const ACK_WAIT: Duration = Duration::from_secs(3);
const STOP_ACK_WAIT: Duration = Duration::from_secs(2);
const MAX_GESTURE_SECS: u32 = 300;
const MAX_HEART_SECS: u32 = 120;
/// No motion for this long on a stream that was started: the buds drop
/// their streams when the primary bud changes, so ask again.
const MOTION_SILENCE: Duration = Duration::from_secs(4);
/// The first motion service is started at a slow rate before the second
/// one, as the observed sequence does.
const ACTIVITY_START_US: u32 = 40_000;
const STATS_EVERY: Duration = Duration::from_secs(1);
/// A command run for a gesture is cut off after this long.
const COMMAND_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Default)]
struct Acks {
    stop_head: u32,
    connect4: u32,
    heart: u32,
}

#[derive(Clone, Copy)]
struct GestureLease {
    until: Instant,
    id: u64,
    test: bool,
}

struct Inner {
    gesture_lease: Option<GestureLease>,
    next_lease_id: u64,
    movement_seq: u64,
    heart_until: Option<Instant>,
    head_on: bool,
    heart_on: bool,
    seq: u8,
    detector: Detector,
    clock: Clock,
    scales: Scales,
    interval_us: u32,
    head_started: Instant,
    last_motion: Option<Instant>,
    acks: Acks,
    announced: (bool, bool),
    stats: Stats,
    stats_at: Instant,
    warned_busy: bool,
}

impl Inner {
    fn arm_gestures(&mut self, until: Instant, test: bool, settings: &gestures::Settings) {
        self.next_lease_id += 1;
        self.gesture_lease = Some(GestureLease {
            until,
            id: self.next_lease_id,
            test,
        });
        self.detector = Detector::new(settings.thresholds);
        self.clock = Clock::new(f64::from(settings.interval_ms) / 1000.0);
        self.scales = settings.scales;
        if !self.head_on {
            self.interval_us = settings.interval_ms * 1000;
        }
    }

    fn active_gesture_lease(&self, now: Instant) -> Option<GestureLease> {
        self.gesture_lease.filter(|lease| now < lease.until)
    }
}

#[derive(Default)]
struct Stats {
    samples: u32,
    peak_dps: f32,
    accel_sq: f32,
}

pub struct Sensors {
    inner: Mutex<Inner>,
}

impl Default for Sensors {
    fn default() -> Self {
        let s = gestures::Settings::default();
        Self {
            inner: Mutex::new(Inner {
                gesture_lease: None,
                next_lease_id: 0,
                movement_seq: 0,
                heart_until: None,
                head_on: false,
                heart_on: false,
                seq: 0,
                detector: Detector::new(s.thresholds),
                clock: Clock::new(0.02),
                scales: s.scales,
                interval_us: s.interval_ms * 1000,
                head_started: Instant::now(),
                last_motion: None,
                acks: Acks::default(),
                announced: (false, false),
                stats: Stats::default(),
                stats_at: Instant::now(),
                warned_busy: false,
            }),
        }
    }
}

/// What the AAP thread found in a frame.
pub enum Outcome {
    Heart(u8),
    Gesture {
        detection: Detection,
        test_session: Option<u64>,
    },
    Rejected(Reason),
}

impl Sensors {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// The streams are gone with the link; they start again when it
    /// does, if somebody still wants them.
    pub fn link_down(&self) {
        let mut i = self.lock();
        i.head_on = false;
        i.heart_on = false;
        i.last_motion = None;
    }

    /// Look at one frame off the AAP socket. Cheap for everything that
    /// is not a sensor frame.
    pub fn on_raw(&self, buf: &[u8]) -> Vec<Outcome> {
        if buf == hr::CONNECT4_ACK {
            self.lock().acks.connect4 += 1;
            return Vec::new();
        }
        if buf.get(4) != Some(&wire::OP_RTBUDDY) {
            return Vec::new();
        }
        let mut i = self.lock();
        if let Some(svc) = wire::ack_service(buf) {
            match svc {
                service::ACTIVITY => i.acks.stop_head += 1,
                service::HEART_RATE => i.acks.heart += 1,
                _ => {}
            }
            return Vec::new();
        }
        let now = Instant::now();
        let mut out = Vec::new();
        if i.heart_until.is_some_and(|u| now < u)
            && let Some(r) = wire::heart_rate_in(buf)
            // Zero is the sensor still looking for a pulse.
            && (1..=240).contains(&r.bpm)
        {
            out.push(Outcome::Heart(r.bpm));
        }
        if i.head_on
            && let Some(lease) = i.active_gesture_lease(now)
        {
            // The lease and detector share the lock. Dispatch must use this
            // origin even if another request changes the lease in the meantime.
            let test_session = lease.test.then_some(lease.id);
            let scales = i.scales;
            for m in wire::motion_in(buf, scales) {
                i.last_motion = Some(now);
                let t = i.clock.advance(m.timestamp_ns);
                i.stats.samples += 1;
                let mag = m.gyro_dps.iter().map(|v| v * v).sum::<f32>().sqrt();
                i.stats.peak_dps = i.stats.peak_dps.max(mag);
                i.stats.accel_sq += m.accel_g.iter().map(|v| v * v).sum::<f32>();
                let sample = Sample {
                    t,
                    gyro_dps: m.gyro_dps,
                    accel_g: m.accel_g,
                    gravity_g: m.gravity_g,
                };
                match i.detector.feed(&sample) {
                    Some(Verdict::Gesture(detection)) => {
                        out.push(Outcome::Gesture {
                            detection,
                            test_session,
                        });
                        if test_session.is_none() {
                            // One answer is all a call wants.
                            i.gesture_lease = None;
                            break;
                        }
                    }
                    Some(Verdict::Rejected(why)) if test_session.is_some() => {
                        out.push(Outcome::Rejected(why));
                    }
                    _ => {}
                }
            }
        }
        out
    }

    fn next_seq(&self) -> u8 {
        let mut i = self.lock();
        i.seq = (i.seq % 127) + 1;
        i.seq
    }

    fn acks(&self) -> Acks {
        self.lock().acks
    }
}

impl Daemon {
    pub(super) fn publish_movement(&self, event: impl FnOnce(MovementStamp) -> Event) {
        // Build and send under the lease lock so all watchers see the same order.
        let mut inner = self.sensors.lock();
        inner.movement_seq += 1;
        let stamp = MovementStamp {
            run_id: self.movement_run_id.clone(),
            seq: inner.movement_seq,
            ts: super::monotonic_seconds() - self.monotonic_start,
            monotonic_start: self.monotonic_start,
        };
        self.broadcast_event(event(stamp));
    }

    /// Called on the AAP thread with every frame; cheap unless it is a
    /// sensor frame.
    pub fn sensor_frame(&self, buf: &[u8]) -> Vec<Outcome> {
        self.sensors.on_raw(buf)
    }

    /// Refuse a sensor request the connected AirPods cannot serve.
    async fn sensor_ready(&self, heart: bool) -> Result<(), Response> {
        let s = self.state.read().await;
        if !s.connected || !s.aap_linked {
            return Err(Response::err("the AirPods are not connected."));
        }
        let model = s.capabilities.model;
        let (ok, what) = if heart {
            (
                wire::heart_rate_model(model),
                "heart rate is only in the AirPods Pro 3",
            )
        } else {
            (
                wire::head_motion_model(model),
                "head gestures need the AirPods Pro or the AirPods 4",
            )
        };
        if ok {
            Ok(())
        } else {
            Err(Response::err_code(
                ErrorCode::Unsupported,
                format!("{what} (these are: {}).", model.label()),
            ))
        }
    }

    pub async fn gestures_arm(&self, seconds: u32, test: bool) -> Response {
        if let Err(r) = self.sensor_ready(false).await {
            return r;
        }
        let settings = gestures::load();
        let secs = seconds.clamp(1, MAX_GESTURE_SECS);
        {
            let mut i = self.sensors.lock();
            i.arm_gestures(
                Instant::now() + Duration::from_secs(u64::from(secs)),
                test,
                &settings,
            );
        }
        info!(seconds = secs, test, "head gestures armed");
        self.sensor_tick().await;
        Response::ok_done()
    }

    pub async fn gestures_disarm(&self) -> Response {
        self.sensors.lock().gesture_lease = None;
        self.sensor_tick().await;
        Response::ok_done()
    }

    pub async fn heart_rate_lease(&self, seconds: u32) -> Response {
        if seconds == 0 {
            self.sensors.lock().heart_until = None;
            return Response::ok_done();
        }
        if let Err(r) = self.sensor_ready(true).await {
            return r;
        }
        let secs = seconds.min(MAX_HEART_SECS);
        self.sensors.lock().heart_until =
            Some(Instant::now() + Duration::from_secs(u64::from(secs)));
        Response::ok_done()
    }

    /// Switches the streams to match who wants them. Runs for the life
    /// of the daemon.
    pub async fn sensor_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(TICK).await;
            self.sensor_tick().await;
        }
    }

    async fn sensor_tick(&self) {
        let (linked, supported_head, supported_heart) = {
            let s = self.state.read().await;
            let m = s.capabilities.model;
            (
                s.connected && s.aap_linked,
                wire::head_motion_model(m),
                wire::heart_rate_model(m),
            )
        };
        let snap = {
            let mut i = self.sensors.lock();
            let now = Instant::now();
            i.gesture_lease = i.active_gesture_lease(now);
            if i.heart_until.is_some_and(|u| now >= u) {
                i.heart_until = None;
            }
            if !linked {
                i.head_on = false;
                i.heart_on = false;
            }
            let head_want = linked && supported_head && i.gesture_lease.is_some();
            let heart_want = linked && supported_heart && i.heart_until.is_some() && !head_want;
            if i.heart_until.is_some() && head_want && !i.warned_busy {
                i.warned_busy = true;
                info!("heart rate waits while the gestures are armed");
            }
            if !head_want {
                i.warned_busy = false;
            }
            let silent = i.head_on
                && now.duration_since(i.last_motion.unwrap_or(i.head_started)) > MOTION_SILENCE;
            let armed = (
                i.gesture_lease.is_some(),
                i.gesture_lease.is_some_and(|lease| lease.test),
            );
            let stats = (armed.1 && head_want && now.duration_since(i.stats_at) >= STATS_EVERY)
                .then(|| {
                    i.stats_at = now;
                    std::mem::take(&mut i.stats)
                });
            (
                head_want,
                heart_want,
                i.head_on,
                i.heart_on,
                i.interval_us,
                silent,
                armed,
                i.announced,
                i.gesture_lease,
                stats,
            )
        };
        let (
            head_want,
            heart_want,
            head_on,
            heart_on,
            interval_us,
            silent,
            armed,
            announced,
            lease,
            stats,
        ) = snap;

        if armed != announced {
            self.sensors.lock().announced = armed;
            {
                let mut s = self.state.write().await;
                s.gestures.armed = armed.0;
                s.gestures.test = armed.1;
                Self::touch(&mut s);
            }
            self.broadcast_event(Event::GesturesArmed {
                armed: armed.0,
                test: armed.1,
            });
        }
        if let Some(st) = stats {
            self.broadcast_event(Event::MotionStats {
                samples: st.samples,
                peak_dps: st.peak_dps,
                accel_rms_g: if st.samples > 0 {
                    (st.accel_sq / st.samples as f32).sqrt()
                } else {
                    0.0
                },
            });
        }

        if heart_on && !heart_want {
            self.stop_heart().await;
        }
        if head_on && !head_want {
            self.stop_head().await;
        }
        if head_want
            && (!head_on || silent)
            && let Err(e) = self.start_head(interval_us).await
        {
            self.sensor_failed("gestures", &e);
            let mut i = self.sensors.lock();
            if i.gesture_lease.map(|lease| lease.id) == lease.map(|lease| lease.id) {
                i.gesture_lease = None;
            }
        }
        if heart_want
            && !heart_on
            && let Err(e) = self.start_heart().await
        {
            self.sensor_failed("heart", &e);
            self.sensors.lock().heart_until = None;
        }
    }

    fn sensor_failed(&self, sensor: &str, message: &str) {
        warn!(sensor, message, "sensor stream failed");
        self.broadcast_event(Event::SensorError {
            sensor: sensor.into(),
            message: message.into(),
        });
    }

    async fn start_head(&self, interval_us: u32) -> Result<(), String> {
        let first = wire::service_setting(
            self.sensors.next_seq(),
            service::ACTIVITY,
            ACTIVITY_START_US,
        );
        self.aap_send(&first).await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let second =
            wire::service_setting(self.sensors.next_seq(), service::DEVMOTION6, interval_us);
        self.aap_send(&second).await?;
        let off = wire::service_setting(self.sensors.next_seq(), service::ACTIVITY, 0);
        self.aap_send(&off).await?;
        let mut i = self.sensors.lock();
        i.head_on = true;
        i.head_started = Instant::now();
        i.last_motion = None;
        info!(interval_us, "motion stream asked for");
        Ok(())
    }

    async fn stop_head(&self) {
        self.sensors.lock().head_on = false;
        for svc in [service::DEVMOTION6, service::ACTIVITY] {
            let frame = wire::service_setting(self.sensors.next_seq(), svc, 0);
            if let Err(e) = self.aap_send(&frame).await {
                debug!(error = %e, "motion stream stop not sent");
            }
        }
        info!("motion stream stopped");
    }

    async fn wait_ack(&self, what: &str, within: Duration, got: impl Fn(Acks) -> bool) -> bool {
        let end = Instant::now() + within;
        loop {
            if got(self.sensors.acks()) {
                return true;
            }
            if Instant::now() >= end {
                debug!(what, "no acknowledgement");
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The observed order: stop the head stream, open the control
    /// channels, switch the pulse on, wait for each acknowledgement.
    async fn start_heart(&self) -> Result<(), String> {
        let base = self.sensors.acks();
        let mut sent_on = false;
        let mut sent_start = false;
        let result: Result<(), String> = async {
            self.aap_send(hr::STOP_HEAD).await?;
            if !self
                .wait_ack("stop head", ACK_WAIT, |a| a.stop_head > base.stop_head)
                .await
            {
                return Err("the buds did not acknowledge the first step".into());
            }
            self.aap_send(hr::CONNECT0).await?;
            self.aap_send(hr::CAPS0).await?;
            self.aap_send(hr::CONNECT4).await?;
            if !self
                .wait_ack("connect", ACK_WAIT, |a| a.connect4 > base.connect4)
                .await
            {
                return Err("the buds did not open the control channel".into());
            }
            self.aap_send(hr::CAPS4).await?;
            self.aap_send(hr::HR_ON).await?;
            sent_on = true;
            self.aap_send(hr::START).await?;
            sent_start = true;
            if !self
                .wait_ack("start", ACK_WAIT, |a| a.heart > base.heart)
                .await
            {
                return Err("the buds did not start the heart-rate stream".into());
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                self.sensors.lock().heart_on = true;
                info!("heart-rate stream started");
                Ok(())
            }
            Err(e) => {
                if sent_start {
                    let _ = self.aap_send(hr::STOP).await;
                }
                if sent_on {
                    let _ = self.aap_send(hr::HR_OFF).await;
                }
                Err(e)
            }
        }
    }

    async fn stop_heart(&self) {
        self.sensors.lock().heart_on = false;
        let base = self.sensors.acks();
        if self.aap_send(hr::STOP).await.is_ok() {
            self.wait_ack("stop", STOP_ACK_WAIT, |a| a.heart > base.heart)
                .await;
        }
        let _ = self.aap_send(hr::HR_OFF).await;
        info!("heart-rate stream stopped");
    }

    /// On the way out: leave nothing running on the buds.
    pub async fn stop_sensors(&self) {
        let (head, heart) = {
            let mut i = self.sensors.lock();
            i.gesture_lease = None;
            i.heart_until = None;
            (i.head_on, i.heart_on)
        };
        if head {
            self.stop_head().await;
        }
        if heart {
            self.stop_heart().await;
        }
    }

    /// What the AAP thread found, applied.
    pub async fn apply_sensor(&self, out: Outcome) {
        match out {
            Outcome::Heart(bpm) => {
                {
                    let mut s = self.state.write().await;
                    s.heart_rate = Some(HeartRate {
                        bpm,
                        at: super::link::now_secs(),
                    });
                    Self::touch(&mut s);
                }
                self.broadcast_event(Event::HeartRate { bpm });
            }
            Outcome::Gesture {
                detection,
                test_session,
            } => {
                let g = detection.gesture;
                let test = test_session.is_some();
                info!(
                    gesture = g.as_str(),
                    peak = detection.peak_dps,
                    test,
                    "gesture"
                );
                self.publish_movement(|stamp| Event::Gesture {
                    gesture: g,
                    action: g.action().to_string(),
                    peak_dps: detection.peak_dps,
                    test: Some(test),
                    test_session: test_session.map(|id| id.to_string()),
                    stamp: Some(stamp),
                });
                // A test shows what is found and does nothing about it.
                if !test {
                    let cmd = gestures::load().command(g).to_string();
                    if !cmd.is_empty() {
                        run_command(g, cmd);
                    }
                }
            }
            Outcome::Rejected(reason) => {
                self.broadcast_event(Event::GestureRejected { reason });
            }
        }
    }
}

fn run_command(g: Gesture, cmd: String) {
    tokio::spawn(async move {
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .env("PODCTL_GESTURE", g.as_str())
            .env("PODCTL_ACTION", g.action())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "gesture command did not start");
                return;
            }
        };
        match tokio::time::timeout(COMMAND_LIMIT, child.wait()).await {
            Ok(Ok(status)) if !status.success() => {
                warn!(%status, gesture = g.as_str(), "gesture command failed");
            }
            Ok(_) => {}
            Err(_) => {
                warn!(
                    gesture = g.as_str(),
                    "gesture command ran too long — killed"
                );
                let _ = child.kill().await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use podctl::sensors::fixtures;

    fn motion_frame(gyro: [i16; 3], ts: u64) -> Vec<u8> {
        let mut b = fixtures::block(gyro, [0; 3], [0, 0, -1000]);
        b[1..9].copy_from_slice(&ts.to_le_bytes());
        fixtures::report_frame(&[(service::DEVMOTION6, b)])
    }

    fn armed(test: bool) -> Sensors {
        let s = Sensors::default();
        {
            let mut i = s.lock();
            i.head_on = true;
        }
        arm(&s, test);
        s
    }

    fn arm(s: &Sensors, test: bool) -> u64 {
        let mut i = s.lock();
        i.arm_gestures(
            Instant::now() + Duration::from_secs(60),
            test,
            &gestures::Settings::default(),
        );
        i.gesture_lease.unwrap().id
    }

    /// Encode a 2 Hz nod sampled at 50 Hz as AAP motion packets.
    fn nod_packets() -> impl Iterator<Item = Vec<u8>> {
        (0..250u64).map(|n| {
            let rate = if (50..170).contains(&n) {
                // Gravity is on the third axis, so the first one is
                // horizontal.
                (1400.0 * (2.0 * std::f32::consts::PI * 2.0 * n as f32 / 50.0).sin()) as i16
            } else {
                0
            };
            motion_frame([rate, 0, 0], 1_000_000_000 + n * 20_000_000)
        })
    }

    fn nod_through(s: &Sensors) -> Vec<Outcome> {
        nod_packets().flat_map(|packet| s.on_raw(&packet)).collect()
    }

    #[tokio::test]
    async fn aap_stem_and_head_packets_share_one_watch_stream() {
        use crate::daemon::{aap::handle_packet, server::handle_connection};
        use podctl::json::Envelope;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let daemon = Arc::new(Daemon {
            sensors: armed(true),
            ..Daemon::new()
        });
        let (client, server) = UnixStream::pair().unwrap();
        let watch = tokio::spawn(handle_connection(server, Arc::clone(&daemon)));
        let mut client = BufReader::new(client);
        client.write_all(b"{\"op\":\"watch\"}\n").await.unwrap();
        let mut responses = client.lines();
        let mut read_response = async || {
            let line = tokio::time::timeout(Duration::from_secs(2), responses.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str::<Response>(&line).unwrap()
        };
        assert!(matches!(read_response().await, Response::Done));
        assert!(matches!(read_response().await, Response::State(_)));

        let stem = [0x04, 0x00, 0x04, 0x00, 0x19, 0x00, 0x07, 0x02];
        handle_packet(&daemon, &stem).await;
        handle_packet(&daemon, &stem).await;
        for packet in nod_packets() {
            handle_packet(&daemon, &packet).await;
        }

        let Response::Event(press @ Event::Press { .. }) = read_response().await else {
            panic!("expected a press event after the watch snapshot");
        };
        let Response::Event(repeat @ Event::Press { .. }) = read_response().await else {
            panic!("expected a second press");
        };
        let Response::Event(head @ Event::Gesture { peak_dps, .. }) = read_response().await else {
            panic!("expected a head gesture after the stem presses");
        };
        assert!(peak_dps.is_finite() && peak_dps > 0.0);
        let data = |event| {
            let json: serde_json::Value =
                serde_json::from_str(&Envelope::ok("event", event).line()).unwrap();
            assert_eq!(json["schema"], 1);
            assert_eq!(json["kind"], "event");
            json["data"].clone()
        };
        let press = data(press);
        let head = data(head);
        let repeat = data(repeat);
        for event in [&press, &repeat] {
            assert_eq!(event["event"], "press");
            assert_eq!(event["side"], "right");
            assert_eq!(event["kind"], "triple");
            assert_eq!(event["test"], false);
        }
        assert_eq!(head["gesture"], "nod");
        assert_eq!(head["action"], "accept");
        assert_eq!(head["test"], true);
        assert_eq!(head["test_session"], "1");
        let mut previous_ts = 0.0;
        for (seq, event) in (1..).zip([&press, &repeat, &head]) {
            assert_eq!(event["run_id"], daemon.movement_run_id);
            assert_eq!(event["seq"].as_u64(), Some(seq));
            let ts = event["ts"].as_f64().unwrap();
            assert!(ts >= previous_ts);
            assert_eq!(event["monotonic_start"], press["monotonic_start"]);
            previous_ts = ts;
        }
        assert_eq!(daemon.snapshot().await.press_counts.right_triple, 2);

        drop(responses);
        watch.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_new_daemon_starts_a_new_movement_sequence() {
        use podctl::model::{PressKind, Side};

        let mut run_ids = Vec::new();
        for _ in 0..2 {
            let daemon = Daemon::new();
            let mut events = daemon.subscribe();
            daemon.record_press(Side::Right, PressKind::Triple).await;
            let Event::Press {
                stamp: Some(stamp), ..
            } = events.try_recv().unwrap()
            else {
                panic!("expected a stamped press");
            };
            assert_eq!(stamp.seq, 1);
            assert_eq!(stamp.run_id.len(), 32);
            assert!(stamp.run_id.bytes().all(|c| c.is_ascii_hexdigit()));
            run_ids.push(stamp.run_id);
        }
        assert_ne!(run_ids[0], run_ids[1]);
    }

    #[test]
    fn a_nod_in_frames_is_found_and_disarms() {
        let s = armed(false);
        let out = nod_through(&s);
        let found: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                Outcome::Gesture {
                    detection,
                    test_session,
                } => Some((detection.gesture, *test_session)),
                _ => None,
            })
            .collect();
        assert_eq!(found, vec![(Gesture::Nod, None)]);
        assert!(s.lock().gesture_lease.is_none(), "one answer, then quiet");
    }

    #[test]
    fn a_test_labels_detections_until_the_lease_expires() {
        let s = armed(true);
        let first = s.lock().gesture_lease.unwrap().id;
        let out = nod_through(&s);
        assert!(out.iter().any(|o| matches!(
            o,
            Outcome::Gesture { test_session: Some(id), .. } if *id == first
        )));
        assert_eq!(s.lock().gesture_lease.unwrap().id, first);

        let next = arm(&s, true);
        assert_ne!(first, next);
        assert!(nod_through(&s).iter().any(|o| matches!(
            o,
            Outcome::Gesture { test_session: Some(id), .. } if *id == next
        )));
        s.lock().gesture_lease.as_mut().unwrap().until = Instant::now();
        assert!(nod_through(&s).is_empty());

        arm(&s, false);
        assert!(matches!(
            nod_through(&s).as_slice(),
            [Outcome::Gesture {
                test_session: None,
                ..
            }]
        ));
    }

    #[tokio::test]
    async fn changing_the_lease_between_detection_and_dispatch_keeps_the_origin() {
        let daemon = Daemon {
            sensors: armed(false),
            ..Daemon::new()
        };
        let normal = nod_through(&daemon.sensors).pop().unwrap();
        let session = arm(&daemon.sensors, true);
        let test = nod_through(&daemon.sensors)
            .into_iter()
            .find(|o| matches!(o, Outcome::Gesture { .. }))
            .unwrap();

        // Even while a test is active, a detection from before its start is normal.
        assert!(matches!(
            normal,
            Outcome::Gesture {
                test_session: None,
                ..
            }
        ));
        assert!(matches!(daemon.gestures_disarm().await, Response::Done));
        let replacement = arm(&daemon.sensors, true);
        assert_ne!(session, replacement);
        let mut events = daemon.subscribe();
        daemon.apply_sensor(test).await;
        assert!(matches!(
            events.try_recv().unwrap(),
            Event::Gesture {
                test: Some(true),
                test_session: Some(id),
                ..
            } if id == session.to_string()
        ));
    }

    #[test]
    fn motion_is_ignored_unless_someone_listens() {
        let s = Sensors::default();
        assert!(nod_through(&s).is_empty());
        let s = armed(false);
        s.lock().head_on = false;
        assert!(nod_through(&s).is_empty());
    }

    #[test]
    fn the_pulse_is_taken_only_under_a_lease_and_only_if_it_is_one() {
        let frame =
            |bpm| fixtures::report_frame(&[(service::HEART_RATE, fixtures::hr_report(bpm, 1))]);
        let s = Sensors::default();
        assert!(s.on_raw(&frame(70)).is_empty());
        s.lock().heart_until = Some(Instant::now() + Duration::from_secs(10));
        assert!(matches!(
            s.on_raw(&frame(70)).as_slice(),
            [Outcome::Heart(70)]
        ));
        assert!(s.on_raw(&frame(0)).is_empty());
        assert!(s.on_raw(&frame(250)).is_empty());
    }

    #[test]
    fn acknowledgements_are_counted() {
        let s = Sensors::default();
        s.on_raw(hr::CONNECT4_ACK);
        s.on_raw(&fixtures::ack_frame(service::ACTIVITY));
        s.on_raw(&fixtures::ack_frame(service::HEART_RATE));
        s.on_raw(&fixtures::ack_frame(service::HEART_RATE));
        let a = s.acks();
        assert_eq!((a.connect4, a.stop_head, a.heart), (1, 1, 2));
    }

    #[test]
    fn a_link_that_goes_takes_the_streams_with_it() {
        let s = armed(false);
        s.lock().heart_on = true;
        s.link_down();
        let i = s.lock();
        assert!(!i.head_on && !i.heart_on);
    }

    #[test]
    fn the_counter_stays_a_one_byte_varint() {
        let s = Sensors::default();
        for _ in 0..300 {
            let n = s.next_seq();
            assert!((1..=127).contains(&n));
        }
    }
}
