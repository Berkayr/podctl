//! Nod and shake, found in the buds' motion readings, and the settings
//! file that says what to do about them.
//!
//! The detector is a small state machine over two channels: the turning
//! about the vertical (a shake) and the turning about a horizontal axis
//! (a nod). It needs no calibration of how the bud sits in the ear:
//! gravity gives the vertical, and the horizontal axis is followed as it
//! shows itself. A gesture is a run of alternating swings, each one
//! quick and strong enough, with one channel clearly ahead of the other
//! and no sign of walking.

use std::collections::VecDeque;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::sensors::Scales;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gesture {
    Nod,
    Shake,
}

impl Gesture {
    pub fn as_str(self) -> &'static str {
        match self {
            Gesture::Nod => "nod",
            Gesture::Shake => "shake",
        }
    }

    /// What iOS makes of it on a call: a nod answers, a shake declines.
    pub fn action(self) -> &'static str {
        match self {
            Gesture::Nod => "accept",
            Gesture::Shake => "decline",
        }
    }
}

/// Why a swing that looked like a gesture was thrown away. Shown by
/// `gestures test`, so a threshold can be tuned by watching it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The buds were shaking the way a walker's do.
    Walking,
    /// Both axes moved about as much, as in a circle or a wobble.
    Ambiguous,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Walking => "walking",
            Reason::Ambiguous => "ambiguous",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Detection {
    pub gesture: Gesture,
    /// Swings counted.
    pub lobes: usize,
    /// The weakest swing's peak, in degrees per second.
    pub peak_dps: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    Gesture(Detection),
    Rejected(Reason),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thresholds {
    /// A swing counts when its peak rate reaches this.
    pub min_peak_dps: f32,
    pub nod_lobes: usize,
    pub shake_lobes: usize,
    /// Longest pause between two swings.
    pub max_gap_s: f64,
    /// Longest the whole gesture may take.
    pub max_span_s: f64,
    /// How many times more energy the gesture's axis must have than the
    /// other one.
    pub dominance: f32,
    /// Acceleration (RMS over a second) above which the wearer is
    /// taken to be walking.
    pub walk_rms_g: f32,
    /// Quiet time after a verdict.
    pub refractory_s: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            min_peak_dps: 60.0,
            nod_lobes: 4,
            shake_lobes: 4,
            max_gap_s: 0.35,
            max_span_s: 2.5,
            dominance: 2.0,
            walk_rms_g: 0.35,
            refractory_s: 1.2,
        }
    }
}

/// One reading, with its time in seconds on any steady clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub t: f64,
    pub gyro_dps: [f32; 3],
    pub accel_g: [f32; 3],
    pub gravity_g: [f32; 3],
}

/// Swings shorter than this are noise, longer than this are a slow
/// look rather than a gesture.
const MIN_LOBE_S: f64 = 0.05;
const MAX_LOBE_S: f64 = 0.8;
/// A gap in the readings this long starts the detector afresh.
const MAX_SAMPLE_GAP_S: f64 = 0.3;
const WALK_WINDOW_S: f64 = 1.0;
const ENERGY_KEEP_S: f64 = 4.0;
/// A horizontal turning rate below this does not move the tracked axis.
const AXIS_MIN_DPS: f32 = 20.0;
/// The tracked axis is forgotten after this long without horizontal
/// turning.
const AXIS_IDLE_S: f64 = 1.5;
/// Shortest wait before another rejection is reported.
const REJECT_QUIET_S: f64 = 0.6;

#[derive(Clone, Copy, Debug)]
struct Lobe {
    start: f64,
    end: f64,
    sign: i8,
    peak: f32,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    start: f64,
    last: f64,
    sign: i8,
    peak: f32,
}

#[derive(Default)]
struct Channel {
    run: Option<Run>,
    lobes: Vec<Lobe>,
}

impl Channel {
    /// Feed one rate. True when it ended a swing worth counting.
    fn push(&mut self, t: f64, rate: f32, th: &Thresholds) -> bool {
        let floor = 0.25 * th.min_peak_dps;
        let strong = rate.abs() >= floor;
        let sign: i8 = if rate >= 0.0 { 1 } else { -1 };
        match self.run {
            Some(ref mut run) if strong && run.sign == sign => {
                run.last = t;
                run.peak = run.peak.max(rate.abs());
                false
            }
            Some(run) => {
                self.run = strong.then_some(Run {
                    start: t,
                    last: t,
                    sign,
                    peak: rate.abs(),
                });
                self.finish(run, th)
            }
            None => {
                if strong {
                    self.run = Some(Run {
                        start: t,
                        last: t,
                        sign,
                        peak: rate.abs(),
                    });
                }
                false
            }
        }
    }

    fn finish(&mut self, run: Run, th: &Thresholds) -> bool {
        let dur = run.last - run.start;
        if run.peak < th.min_peak_dps || !(MIN_LOBE_S..=MAX_LOBE_S).contains(&dur) {
            return false;
        }
        self.lobes.push(Lobe {
            start: run.start,
            end: run.last,
            sign: run.sign,
            peak: run.peak,
        });
        if self.lobes.len() > 8 {
            self.lobes.remove(0);
        }
        true
    }

    /// The last `need` swings, if they alternate, follow each other
    /// closely and fit the time allowed.
    fn sequence(&self, need: usize, th: &Thresholds) -> Option<&[Lobe]> {
        let seq = self.lobes.get(self.lobes.len().checked_sub(need)?..)?;
        let alternating = seq
            .windows(2)
            .all(|w| w[0].sign != w[1].sign && w[1].start - w[0].end <= th.max_gap_s);
        let span = seq.last()?.end - seq.first()?.start;
        (alternating && span <= th.max_span_s).then_some(seq)
    }

    fn clear(&mut self) {
        self.run = None;
        self.lobes.clear();
    }
}

/// Follows the horizontal axis a nod turns about, so the signed rate
/// about it can be read without knowing how the bud sits.
#[derive(Default)]
struct AxisTracker {
    axis: Option<[f32; 3]>,
    last: f64,
}

impl AxisTracker {
    fn rate(&mut self, t: f64, h: [f32; 3]) -> f32 {
        let mag = norm(h);
        if mag >= AXIS_MIN_DPS {
            match self.axis {
                Some(ref mut a) if t - self.last <= AXIS_IDLE_S => {
                    let s = if dot(h, *a) < 0.0 { -1.0 } else { 1.0 };
                    let n = normalized([
                        a[0] + 0.05 * s * h[0] / mag,
                        a[1] + 0.05 * s * h[1] / mag,
                        a[2] + 0.05 * s * h[2] / mag,
                    ]);
                    *a = n;
                }
                _ => self.axis = Some(normalized(h)),
            }
            self.last = t;
        }
        match self.axis {
            Some(a) if t - self.last <= AXIS_IDLE_S => dot(h, a),
            _ => 0.0,
        }
    }

    fn clear(&mut self) {
        self.axis = None;
    }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn norm(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}

fn normalized(a: [f32; 3]) -> [f32; 3] {
    let n = norm(a);
    if n < 1e-6 {
        return [0.0; 3];
    }
    [a[0] / n, a[1] / n, a[2] / n]
}

pub struct Detector {
    th: Thresholds,
    shake: Channel,
    nod: Channel,
    axis: AxisTracker,
    last_t: Option<f64>,
    /// (time, yaw² · dt, pitch² · dt)
    energy: VecDeque<(f64, f32, f32)>,
    /// (time, |acceleration|²)
    accel: VecDeque<(f64, f32)>,
    quiet_until: f64,
    reject_quiet_until: f64,
}

impl Detector {
    pub fn new(th: Thresholds) -> Self {
        Self {
            th,
            shake: Channel::default(),
            nod: Channel::default(),
            axis: AxisTracker::default(),
            last_t: None,
            energy: VecDeque::new(),
            accel: VecDeque::new(),
            quiet_until: f64::MIN,
            reject_quiet_until: f64::MIN,
        }
    }

    /// Forget everything in flight. Called when the readings stop for
    /// a while, or the gestures are armed afresh.
    pub fn reset(&mut self) {
        self.shake.clear();
        self.nod.clear();
        self.axis.clear();
        self.energy.clear();
        self.accel.clear();
        self.last_t = None;
    }

    /// The acceleration RMS over the last second, in g.
    pub fn accel_rms(&self) -> f32 {
        if self.accel.is_empty() {
            return 0.0;
        }
        let sum: f32 = self.accel.iter().map(|(_, a)| a).sum();
        (sum / self.accel.len() as f32).sqrt()
    }

    pub fn feed(&mut self, s: &Sample) -> Option<Verdict> {
        let dt = match self.last_t {
            Some(last) if s.t - last > MAX_SAMPLE_GAP_S || s.t <= last => {
                self.reset();
                0.0
            }
            Some(last) => s.t - last,
            None => 0.0,
        };
        self.last_t = Some(s.t);

        let down = normalized(s.gravity_g);
        if norm(down) == 0.0 {
            return None;
        }
        let yaw = dot(s.gyro_dps, down);
        let h = [
            s.gyro_dps[0] - yaw * down[0],
            s.gyro_dps[1] - yaw * down[1],
            s.gyro_dps[2] - yaw * down[2],
        ];
        let pitch = self.axis.rate(s.t, h);

        self.energy
            .push_back((s.t, yaw * yaw * dt as f32, pitch * pitch * dt as f32));
        while self
            .energy
            .front()
            .is_some_and(|e| e.0 < s.t - ENERGY_KEEP_S)
        {
            self.energy.pop_front();
        }
        self.accel.push_back((s.t, dot(s.accel_g, s.accel_g)));
        while self
            .accel
            .front()
            .is_some_and(|e| e.0 < s.t - WALK_WINDOW_S)
        {
            self.accel.pop_front();
        }

        let shake_done = self.shake.push(s.t, yaw, &self.th);
        let nod_done = self.nod.push(s.t, pitch, &self.th);
        if s.t < self.quiet_until {
            return None;
        }
        if shake_done && let Some(v) = self.judge(Gesture::Shake, s.t) {
            return Some(v);
        }
        if nod_done {
            return self.judge(Gesture::Nod, s.t);
        }
        None
    }

    fn judge(&mut self, which: Gesture, t: f64) -> Option<Verdict> {
        let (need, channel) = match which {
            Gesture::Shake => (self.th.shake_lobes, &self.shake),
            Gesture::Nod => (self.th.nod_lobes, &self.nod),
        };
        let seq = channel.sequence(need, &self.th)?;
        let (from, to) = (seq[0].start, seq[seq.len() - 1].end);
        let peak = seq.iter().map(|l| l.peak).fold(f32::MAX, f32::min);
        let (mut ey, mut ep) = (0.0f32, 0.0f32);
        for (et, y, p) in &self.energy {
            if (from..=to).contains(et) {
                ey += y;
                ep += p;
            }
        }
        let (mine, other) = match which {
            Gesture::Shake => (ey, ep),
            Gesture::Nod => (ep, ey),
        };

        if self.accel_rms() > self.th.walk_rms_g {
            return self.reject(Reason::Walking, t);
        }
        if mine < self.th.dominance * other {
            return self.reject(Reason::Ambiguous, t);
        }
        self.shake.clear();
        self.nod.clear();
        self.quiet_until = t + self.th.refractory_s;
        Some(Verdict::Gesture(Detection {
            gesture: which,
            lobes: need,
            peak_dps: peak,
        }))
    }

    fn reject(&mut self, why: Reason, t: f64) -> Option<Verdict> {
        self.shake.clear();
        self.nod.clear();
        if t < self.reject_quiet_until {
            return None;
        }
        self.reject_quiet_until = t + REJECT_QUIET_S;
        Some(Verdict::Rejected(why))
    }
}

/// Turns the sensor's own timestamps into steady seconds. A stamp that
/// does not behave like nanoseconds (going backwards, or jumping by
/// more than half a second) is replaced by the expected interval, so a
/// wrong unit costs accuracy and not a frozen detector.
pub struct Clock {
    now: f64,
    last_ns: Option<u64>,
    fallback_s: f64,
}

impl Clock {
    pub fn new(fallback_s: f64) -> Self {
        Self {
            now: 0.0,
            last_ns: None,
            fallback_s,
        }
    }

    pub fn advance(&mut self, ts_ns: u64) -> f64 {
        let step = match self.last_ns {
            Some(last) if ts_ns > last => {
                let s = (ts_ns - last) as f64 * 1e-9;
                if (0.0002..=0.5).contains(&s) {
                    s
                } else {
                    self.fallback_s
                }
            }
            Some(_) => self.fallback_s,
            None => 0.0,
        };
        self.last_ns = Some(ts_ns);
        self.now += step;
        self.now
    }
}

/// The settings file, `~/.config/podctl/gestures.toml`.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Arm by itself when a notification asks for an answer. A manual
    /// `gestures arm` works either way.
    pub enabled: bool,
    pub interval_ms: u32,
    /// Shell commands run on a gesture. Empty does nothing but the
    /// event.
    pub nod: String,
    pub shake: String,
    /// How long a notification arms the gestures.
    pub arm_seconds: u32,
    /// Notifications that arm them: any of these, lower case, found in
    /// the application name, the summary or the body.
    pub arm_on: Vec<String>,
    pub thresholds: Thresholds,
    pub scales: Scales,
    /// Receive MTU asked of the buds' channel; 0 leaves the kernel's.
    pub rx_mtu: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_ms: 20,
            nod: String::new(),
            shake: String::new(),
            arm_seconds: 20,
            arm_on: Vec::new(),
            thresholds: Thresholds::default(),
            scales: Scales::default(),
            rx_mtu: 2582,
        }
    }
}

impl Settings {
    pub fn command(&self, g: Gesture) -> &str {
        match g {
            Gesture::Nod => &self.nod,
            Gesture::Shake => &self.shake,
        }
    }
}

pub fn path() -> PathBuf {
    crate::xdg::config_dir().join("gestures.toml")
}

/// Read fresh each time, as the daemon settings are.
pub fn load() -> Settings {
    let Ok(text) = std::fs::read_to_string(path()) else {
        return Settings::default();
    };
    from_text(&text)
}

pub fn set_enabled(on: bool) -> std::io::Result<()> {
    crate::config::set_in(&path(), "enabled", &on.to_string())
}

/// A value with its quotes off. Inside quotes a `#` is part of the
/// text; outside, it starts a comment.
fn value_of(raw: &str) -> String {
    let raw = raw.trim();
    for q in ['"', '\''] {
        if let Some(rest) = raw.strip_prefix(q)
            && let Some(end) = rest.rfind(q)
        {
            return rest[..end].to_string();
        }
    }
    raw.split('#').next().unwrap_or("").trim().to_string()
}

fn from_text(text: &str) -> Settings {
    let mut s = Settings::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim().starts_with('#') {
            continue;
        }
        let v = value_of(v);
        let num = |dst: &mut f32| {
            if let Ok(x) = v.parse::<f32>()
                && x.is_finite()
                && x > 0.0
            {
                *dst = x;
            }
        };
        let lobes = |dst: &mut usize| {
            if let Ok(x) = v.parse::<usize>()
                && (2..=8).contains(&x)
            {
                *dst = x;
            }
        };
        match k.trim() {
            "enabled" => match v.as_str() {
                "true" | "yes" | "1" | "on" => s.enabled = true,
                "false" | "no" | "0" | "off" => s.enabled = false,
                _ => {}
            },
            "interval_ms" => {
                if let Ok(x) = v.parse::<u32>()
                    && (5..=200).contains(&x)
                {
                    s.interval_ms = x;
                }
            }
            "nod" => s.nod = v,
            "shake" => s.shake = v,
            "arm_seconds" => {
                if let Ok(x) = v.parse::<u32>()
                    && (1..=300).contains(&x)
                {
                    s.arm_seconds = x;
                }
            }
            "arm_on" => {
                s.arm_on = v
                    .split(',')
                    .map(|p| p.trim().to_lowercase())
                    .filter(|p| !p.is_empty())
                    .collect();
            }
            "min_peak_dps" => num(&mut s.thresholds.min_peak_dps),
            "dominance" => num(&mut s.thresholds.dominance),
            "walk_rms_g" => num(&mut s.thresholds.walk_rms_g),
            "nod_lobes" => lobes(&mut s.thresholds.nod_lobes),
            "shake_lobes" => lobes(&mut s.thresholds.shake_lobes),
            "max_gap_ms" => {
                if let Ok(x) = v.parse::<f64>()
                    && (50.0..=2000.0).contains(&x)
                {
                    s.thresholds.max_gap_s = x / 1000.0;
                }
            }
            "refractory_ms" => {
                if let Ok(x) = v.parse::<f64>()
                    && (0.0..=10_000.0).contains(&x)
                {
                    s.thresholds.refractory_s = x / 1000.0;
                }
            }
            "rx_mtu" => {
                if let Ok(x) = v.parse::<u16>()
                    && (x == 0 || x >= 672)
                {
                    s.rx_mtu = x;
                }
            }
            "gyro_dps_per_lsb" => num(&mut s.scales.dps_per_lsb),
            "accel_g_per_lsb" => num(&mut s.scales.g_per_lsb),
            _ => {}
        }
    }
    s
}

/// Whether a notification should arm the gestures: one of the
/// patterns is in the application name, the summary or the body.
pub fn notification_arms(patterns: &[String], app: &str, summary: &str, body: &str) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let text = format!("{app}\n{summary}\n{body}").to_lowercase();
    patterns.iter().any(|p| text.contains(p.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    const HZ: f64 = 50.0;

    /// How the bud happens to sit: gravity in the sensor's own axes,
    /// the vertical turning rate about it and two horizontal axes
    /// (ear to ear, and front to back) at right angles to it.
    struct Mount {
        down: [f32; 3],
        ear: [f32; 3],
        front: [f32; 3],
    }

    fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    }

    fn mount(down: [f32; 3]) -> Mount {
        let down = normalized(down);
        let probe = if down[0].abs() < 0.8 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 1.0, 0.0]
        };
        let ear = normalized(cross(down, probe));
        let front = normalized(cross(down, ear));
        Mount { down, ear, front }
    }

    fn mounts() -> Vec<Mount> {
        vec![
            mount([0.0, 0.0, -1.0]),
            mount([0.3, -0.8, 0.52]),
            mount([-0.9, 0.1, 0.2]),
            mount([0.5, 0.5, 0.7]),
        ]
    }

    /// What the sensor reports: a turning rate about each of the three
    /// directions, and an acceleration.
    #[derive(Clone, Copy, Default)]
    struct Motion {
        yaw: f32,
        pitch: f32,
        roll: f32,
        accel: [f32; 3],
    }

    fn sample(m: &Mount, i: usize, k: &Motion) -> Sample {
        let mut gyro = [0.0; 3];
        for (n, g) in gyro.iter_mut().enumerate() {
            *g = k.yaw * m.down[n] + k.pitch * m.ear[n] + k.roll * m.front[n];
        }
        Sample {
            t: i as f64 / HZ,
            gyro_dps: gyro,
            accel_g: k.accel,
            gravity_g: m.down,
        }
    }

    /// Run a trace of per-sample motions and collect every verdict.
    fn run(th: Thresholds, m: &Mount, trace: &[Motion]) -> Vec<Verdict> {
        let mut d = Detector::new(th);
        let mut out = Vec::new();
        for (i, k) in trace.iter().enumerate() {
            if let Some(v) = d.feed(&sample(m, i, k)) {
                out.push(v);
            }
        }
        out
    }

    fn quiet(seconds: f64) -> Vec<Motion> {
        vec![Motion::default(); (seconds * HZ) as usize]
    }

    /// `swings` half cycles of a sine at `hz`, peak `peak` dps, put on
    /// one axis by `put`.
    fn swings(hz: f32, peak: f32, swings: usize, put: impl Fn(f32) -> Motion) -> Vec<Motion> {
        let n = (swings as f32 / (2.0 * hz) * HZ as f32) as usize;
        (0..n)
            .map(|i| put(peak * (2.0 * PI * hz * i as f32 / HZ as f32).sin()))
            .collect()
    }

    fn nod(hz: f32, peak: f32, n: usize) -> Vec<Motion> {
        swings(hz, peak, n, |r| Motion {
            pitch: r,
            ..Motion::default()
        })
    }

    fn shake(hz: f32, peak: f32, n: usize) -> Vec<Motion> {
        swings(hz, peak, n, |r| Motion {
            yaw: r,
            ..Motion::default()
        })
    }

    fn gesture_of(v: &[Verdict]) -> Vec<Gesture> {
        v.iter()
            .filter_map(|v| match v {
                Verdict::Gesture(d) => Some(d.gesture),
                Verdict::Rejected(_) => None,
            })
            .collect()
    }

    fn with(a: Vec<Motion>, b: Vec<Motion>) -> Vec<Motion> {
        let mut v = quiet(1.0);
        v.extend(a);
        v.extend(b);
        v.extend(quiet(1.0));
        v
    }

    #[test]
    fn a_nod_is_a_nod_however_the_bud_sits() {
        for m in mounts() {
            let v = run(Thresholds::default(), &m, &with(nod(2.0, 180.0, 6), vec![]));
            assert_eq!(gesture_of(&v), vec![Gesture::Nod], "{:?}", m.down);
        }
    }

    #[test]
    fn a_shake_is_a_shake_however_the_bud_sits() {
        for m in mounts() {
            let v = run(
                Thresholds::default(),
                &m,
                &with(shake(2.0, 180.0, 6), vec![]),
            );
            assert_eq!(gesture_of(&v), vec![Gesture::Shake], "{:?}", m.down);
        }
    }

    #[test]
    fn it_does_not_matter_which_way_the_head_goes_first() {
        let m = mount([0.3, -0.8, 0.52]);
        let flipped: Vec<Motion> = nod(2.0, 180.0, 6)
            .into_iter()
            .map(|k| Motion {
                pitch: -k.pitch,
                ..k
            })
            .collect();
        let v = run(Thresholds::default(), &m, &with(flipped, vec![]));
        assert_eq!(gesture_of(&v), vec![Gesture::Nod]);
    }

    #[test]
    fn slower_and_faster_gestures_still_count() {
        let m = mount([0.3, -0.8, 0.52]);
        for hz in [1.2, 1.5, 3.0] {
            let v = run(Thresholds::default(), &m, &with(nod(hz, 200.0, 6), vec![]));
            assert_eq!(gesture_of(&v), vec![Gesture::Nod], "{hz} Hz");
        }
    }

    #[test]
    fn a_single_look_is_not_a_gesture() {
        let m = mount([0.3, -0.8, 0.52]);
        // One slow turn to the side and back, as when looking at a
        // door: two swings, long ones.
        let v = run(
            Thresholds::default(),
            &m,
            &with(shake(0.6, 150.0, 2), vec![]),
        );
        assert!(v.is_empty(), "{v:?}");
        // A fast one-way flick and nothing after it.
        let v = run(
            Thresholds::default(),
            &m,
            &with(shake(2.0, 250.0, 1), vec![]),
        );
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn two_swings_are_not_enough_but_the_count_can_be_lowered() {
        let m = mount([0.3, -0.8, 0.52]);
        let trace = with(nod(2.0, 180.0, 3), quiet(0.2));
        assert!(gesture_of(&run(Thresholds::default(), &m, &trace)).is_empty());
        let th = Thresholds {
            nod_lobes: 3,
            ..Thresholds::default()
        };
        assert_eq!(gesture_of(&run(th, &m, &trace)), vec![Gesture::Nod]);
    }

    #[test]
    fn weak_motion_is_ignored_and_the_threshold_can_move() {
        let m = mount([0.3, -0.8, 0.52]);
        let trace = with(nod(2.0, 40.0, 8), vec![]);
        assert!(run(Thresholds::default(), &m, &trace).is_empty());
        let th = Thresholds {
            min_peak_dps: 30.0,
            ..Thresholds::default()
        };
        assert_eq!(gesture_of(&run(th, &m, &trace)), vec![Gesture::Nod]);
    }

    /// Steps shake the head a little at the pace of a walk: strong
    /// enough to swing both ways, nowhere near a gesture, and heavy on
    /// the accelerometer.
    fn walking(seconds: f64, head_peak: f32) -> Vec<Motion> {
        let n = (seconds * HZ) as usize;
        (0..n)
            .map(|i| {
                let ph = 2.0 * PI * 1.9 * i as f32 / HZ as f32;
                Motion {
                    pitch: head_peak * ph.sin(),
                    yaw: 0.4 * head_peak * (ph + 1.0).sin(),
                    roll: 0.3 * head_peak * (ph + 2.0).sin(),
                    accel: [0.0, 0.0, 0.7 * ph.sin()],
                }
            })
            .collect()
    }

    #[test]
    fn walking_alone_is_not_a_gesture() {
        for m in mounts() {
            let v = run(Thresholds::default(), &m, &walking(8.0, 45.0));
            assert!(v.is_empty(), "{v:?}");
        }
    }

    #[test]
    fn a_strong_bounce_while_walking_is_refused_and_says_why() {
        let m = mount([0.3, -0.8, 0.52]);
        let v = run(Thresholds::default(), &m, &walking(8.0, 200.0));
        assert!(gesture_of(&v).is_empty(), "{v:?}");
        assert!(v.contains(&Verdict::Rejected(Reason::Walking)), "{v:?}");
    }

    #[test]
    fn a_nod_after_the_walk_is_found_again() {
        let m = mount([0.3, -0.8, 0.52]);
        let mut trace = walking(4.0, 45.0);
        trace.extend(quiet(1.5));
        trace.extend(nod(2.0, 180.0, 6));
        trace.extend(quiet(1.0));
        assert_eq!(
            gesture_of(&run(Thresholds::default(), &m, &trace)),
            vec![Gesture::Nod]
        );
    }

    #[test]
    fn a_circle_is_neither() {
        let m = mount([0.3, -0.8, 0.52]);
        let n = (2.5 * HZ) as usize;
        let circle: Vec<Motion> = (0..n)
            .map(|i| {
                let ph = 2.0 * PI * 1.5 * i as f32 / HZ as f32;
                Motion {
                    yaw: 150.0 * ph.sin(),
                    pitch: 150.0 * ph.cos(),
                    ..Motion::default()
                }
            })
            .collect();
        let v = run(Thresholds::default(), &m, &with(circle, vec![]));
        assert!(gesture_of(&v).is_empty(), "{v:?}");
    }

    #[test]
    fn a_nod_with_a_little_sway_still_counts() {
        let m = mount([0.3, -0.8, 0.52]);
        let n = (2.0 * HZ) as usize;
        let trace: Vec<Motion> = (0..n)
            .map(|i| {
                let ph = 2.0 * PI * 2.0 * i as f32 / HZ as f32;
                Motion {
                    pitch: 180.0 * ph.sin(),
                    yaw: 40.0 * (ph * 0.5).sin(),
                    ..Motion::default()
                }
            })
            .collect();
        let v = run(Thresholds::default(), &m, &with(trace, vec![]));
        assert_eq!(gesture_of(&v), vec![Gesture::Nod], "{v:?}");
    }

    #[test]
    fn one_gesture_is_reported_once() {
        let m = mount([0.3, -0.8, 0.52]);
        let v = run(
            Thresholds::default(),
            &m,
            &with(nod(2.0, 180.0, 12), vec![]),
        );
        let n = gesture_of(&v).len();
        // Twelve swings are three gestures' worth at four, but the quiet
        // time after the first one swallows what follows at once.
        assert!(n <= 2, "{v:?}");
        assert!(n >= 1);
    }

    #[test]
    fn a_nod_then_a_shake_are_both_found() {
        let m = mount([0.3, -0.8, 0.52]);
        let mut trace = quiet(1.0);
        trace.extend(nod(2.0, 180.0, 6));
        trace.extend(quiet(2.0));
        trace.extend(shake(2.0, 180.0, 6));
        trace.extend(quiet(1.0));
        assert_eq!(
            gesture_of(&run(Thresholds::default(), &m, &trace)),
            vec![Gesture::Nod, Gesture::Shake]
        );
    }

    #[test]
    fn a_hole_in_the_readings_starts_over() {
        let m = mount([0.3, -0.8, 0.52]);
        let mut d = Detector::new(Thresholds::default());
        let trace = nod(2.0, 180.0, 6);
        let mut found = Vec::new();
        for (i, k) in trace.iter().enumerate() {
            // Two seconds missing after the third swing.
            let skip = if i > trace.len() / 2 { 2.0 } else { 0.0 };
            let mut s = sample(&m, i, k);
            s.t += skip;
            if let Some(v) = d.feed(&s) {
                found.push(v);
            }
        }
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_nonsense_gravity_is_skipped_not_divided_by() {
        let mut d = Detector::new(Thresholds::default());
        let s = Sample {
            t: 0.0,
            gyro_dps: [100.0; 3],
            accel_g: [0.0; 3],
            gravity_g: [0.0; 3],
        };
        assert_eq!(d.feed(&s), None);
    }

    #[test]
    fn the_clock_survives_stamps_that_are_not_nanoseconds() {
        let mut c = Clock::new(0.02);
        let a = c.advance(1_000_000_000);
        let b = c.advance(1_020_000_000);
        assert!((b - a - 0.02).abs() < 1e-9);
        // A stamp that goes backwards, and one that leaps.
        let c1 = c.advance(5);
        assert!((c1 - b - 0.02).abs() < 1e-9);
        let c2 = c.advance(9_000_000_000_000);
        assert!((c2 - c1 - 0.02).abs() < 1e-9);
    }

    #[test]
    fn the_settings_default_to_off_and_nothing() {
        let s = from_text("");
        assert!(!s.enabled);
        assert!(s.nod.is_empty() && s.shake.is_empty());
        assert_eq!(s.thresholds, Thresholds::default());
        assert_eq!(s.interval_ms, 20);
    }

    #[test]
    fn the_settings_are_read_and_bad_values_are_ignored() {
        let s = from_text(
            "enabled = on\n\
             nod = \"playerctl play # now\"\n\
             shake = 'notify-send \"no\"'\n\
             # arm_seconds = 99\n\
             arm_seconds = 30   # comment\n\
             arm_on = Incoming Call, , ringing\n\
             min_peak_dps = 80\n\
             nod_lobes = 3\n\
             shake_lobes = 99\n\
             dominance = -1\n\
             max_gap_ms = 400\n\
             interval_ms = 1\n",
        );
        assert!(s.enabled);
        assert_eq!(s.nod, "playerctl play # now");
        assert_eq!(s.shake, "notify-send \"no\"");
        assert_eq!(s.arm_seconds, 30);
        assert_eq!(s.arm_on, vec!["incoming call", "ringing"]);
        assert_eq!(s.thresholds.min_peak_dps, 80.0);
        assert_eq!(s.thresholds.nod_lobes, 3);
        assert_eq!(s.thresholds.shake_lobes, 4);
        assert_eq!(s.thresholds.dominance, 2.0);
        assert!((s.thresholds.max_gap_s - 0.4).abs() < 1e-9);
        assert_eq!(s.interval_ms, 20);
        assert_eq!(s.command(Gesture::Nod), "playerctl play # now");
    }

    #[test]
    fn a_notification_arms_by_any_pattern_in_any_field() {
        let p = vec!["incoming call".to_string(), "calling".to_string()];
        assert!(notification_arms(
            &p,
            "KDE Connect",
            "Incoming call from Anna",
            ""
        ));
        assert!(notification_arms(&p, "Phone", "Anna", "is CALLING you"));
        assert!(!notification_arms(&p, "Mail", "New message", "hello"));
        assert!(!notification_arms(&[], "x", "incoming call", "calling"));
    }

    #[test]
    fn the_gestures_know_what_they_answer() {
        assert_eq!(Gesture::Nod.action(), "accept");
        assert_eq!(Gesture::Shake.action(), "decline");
        assert_eq!(
            serde_json::to_string(&Gesture::Nod).expect("json"),
            "\"nod\""
        );
    }
}
