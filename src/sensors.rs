//! The AirPods' motion and heart-rate streams, as they ride in AAP's
//! RTBuddy opcode (0x17). Frames only: no sockets, no timing.
//!
//! Every frame is `04 00 04 00 17 00`, a 32-bit descriptor, a 16-bit
//! length and a protobuf body. Services are switched on and off with a
//! setting message (`ServiceSetting`: service, 2, then `01` and an
//! interval in microseconds) and answer with field 7 messages that carry
//! the service id and a report. Layouts come from the permissively
//! licensed notes and code credited in NOTICE.md; nothing here was
//! checked against a capture of this daemon's own session.

use crate::caps::Model;

/// Opcode of the RTBuddy channel.
pub const OP_RTBUDDY: u8 = 0x17;

/// `04 00 04 00 17 00`, descriptor `0x00100000` (little endian).
const PREFIX: [u8; 10] = [0x04, 0x00, 0x04, 0x00, 0x17, 0x00, 0x00, 0x00, 0x10, 0x00];

/// Services in the field 7 reports and in the setting message.
pub mod service {
    /// Activity: also carries the 58-byte motion block.
    pub const ACTIVITY: u8 = 0x0e;
    pub const DEVMOTION6: u8 = 0x10;
    /// Seen alongside the other two in motion reports.
    pub const MOTION_ALT: u8 = 0x0f;
    pub const HEART_RATE: u8 = 0x13;
}

/// Models whose buds speak the protobuf sensor service. The AirPods 3
/// use a different channel (RemoteHID on descriptor 0x800) that podctl
/// does not implement.
pub fn head_motion_model(model: Model) -> bool {
    matches!(
        model,
        Model::Pro2 | Model::Pro2UsbC | Model::Pro3 | Model::Gen4 | Model::Gen4Anc
    )
}

/// Heart rate is in the AirPods Pro 3 only.
pub fn heart_rate_model(model: Model) -> bool {
    model == Model::Pro3
}

/// Switch a service on (`interval_us` > 0) or off (0). `seq` is a small
/// counter the buds do not seem to care about; it is a one-byte varint.
pub fn service_setting(seq: u8, service: u8, interval_us: u32) -> Vec<u8> {
    let seq = seq & 0x7f;
    let mut body = vec![
        0x08, seq, 0x42, 0x0b, 0x08, service, 0x10, 0x02, 0x1a, 0x05, 0x01,
    ];
    body.extend_from_slice(&interval_us.to_le_bytes());
    wrap(&body)
}

fn wrap(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(PREFIX.len() + 2 + body.len());
    out.extend_from_slice(&PREFIX);
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// The control frames the heart-rate service needs, in the order they
/// were observed to work on an AirPods Pro 3. The message ids inside
/// them are fixed values from that observation, not a counter.
pub mod hr {
    /// Stops the head-motion service first: the observed sequence
    /// always does, and waits for its acknowledgement.
    pub const STOP_HEAD: &[u8] = &[
        0x04, 0x00, 0x04, 0x00, 0x17, 0x00, 0x00, 0x00, 0x10, 0x00, 0x10, 0x00, 0x08, 0x86, 0x01,
        0x42, 0x0b, 0x08, 0x0e, 0x10, 0x02, 0x1a, 0x05, 0x01, 0x00, 0x00, 0x00, 0x00,
    ];
    pub const CONNECT0: &[u8] = &[
        0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];
    pub const CAPS0: &[u8] = &[0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00];
    pub const CONNECT4: &[u8] = &[
        0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];
    /// What the buds answer to `CONNECT4`.
    pub const CONNECT4_ACK: &[u8] = &[
        0x01, 0x00, 0x04, 0x00, 0x85, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00,
    ];
    pub const CAPS4: &[u8] = &[0x04, 0x00, 0x04, 0x00, 0x01, 0x00, 0x00];
    /// A settings message (0x09), setting 0x30 = 1.
    pub const HR_ON: &[u8] = &[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x30, 0x01, 0x00, 0x00, 0x00,
    ];
    /// Start, with a one-second report interval (`40 42 0f 00`).
    pub const START: &[u8] = &[
        0x04, 0x00, 0x04, 0x00, 0x17, 0x00, 0x00, 0x00, 0x10, 0x00, 0x10, 0x00, 0x08, 0xe3, 0x46,
        0x42, 0x0b, 0x08, 0x13, 0x10, 0x02, 0x1a, 0x05, 0x01, 0x40, 0x42, 0x0f, 0x00,
    ];
    pub const STOP: &[u8] = &[
        0x04, 0x00, 0x04, 0x00, 0x17, 0x00, 0x00, 0x00, 0x10, 0x00, 0x10, 0x00, 0x08, 0xe2, 0x46,
        0x42, 0x0b, 0x08, 0x13, 0x10, 0x02, 0x1a, 0x05, 0x01, 0x00, 0x00, 0x00, 0x00,
    ];
    pub const HR_OFF: &[u8] = &[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x30, 0x00, 0x00, 0x00, 0x00,
    ];
}

/// One protobuf field of a message, only as far as these frames need.
#[derive(Debug, PartialEq, Eq)]
enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn varint(buf: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *buf.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// The fields of one message, or `None` where it does not parse.
fn fields(buf: &[u8]) -> Option<Vec<(u64, Value<'_>)>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < buf.len() {
        let tag = varint(buf, &mut at)?;
        let value = match tag & 7 {
            0 => Value::Varint(varint(buf, &mut at)?),
            1 => {
                at = at.checked_add(8).filter(|e| *e <= buf.len())?;
                continue;
            }
            2 => {
                let len = usize::try_from(varint(buf, &mut at)?).ok()?;
                let end = at.checked_add(len).filter(|e| *e <= buf.len())?;
                let v = Value::Bytes(&buf[at..end]);
                at = end;
                v
            }
            5 => {
                at = at.checked_add(4).filter(|e| *e <= buf.len())?;
                continue;
            }
            _ => return None,
        };
        out.push((tag >> 3, value));
    }
    Some(out)
}

/// The protobuf body of an RTBuddy frame on the sensor descriptor.
fn body(frame: &[u8]) -> Option<&[u8]> {
    if frame.len() < 12 || frame[..PREFIX.len()] != PREFIX {
        return None;
    }
    let len = usize::from(u16::from_le_bytes([frame[10], frame[11]]));
    frame.get(12..12usize.checked_add(len)?)
}

/// A report carried by one field 7 message: the service and its bytes.
fn reports(frame: &[u8]) -> Vec<(u8, &[u8])> {
    let Some(top) = body(frame).and_then(fields) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (num, value) in top {
        let (7, Value::Bytes(inner)) = (num, value) else {
            continue;
        };
        let Some(inner) = fields(inner) else {
            continue;
        };
        let mut service = None;
        let mut blob = None;
        for (n, v) in inner {
            match (n, v) {
                (1, Value::Varint(s)) => service = u8::try_from(s).ok(),
                (3, Value::Bytes(b)) => blob = Some(b),
                _ => {}
            }
        }
        if let (Some(s), Some(b)) = (service, blob) {
            out.push((s, b));
        }
    }
    out
}

/// The service a control frame acknowledges: a field 9 message whose
/// field 1 is the service id. `None` for anything else.
pub fn ack_service(frame: &[u8]) -> Option<u8> {
    for (num, value) in body(frame).and_then(fields)? {
        let (9, Value::Bytes(inner)) = (num, value) else {
            continue;
        };
        for (n, v) in fields(inner)? {
            if let (1, Value::Varint(s)) = (n, v) {
                return u8::try_from(s).ok();
            }
        }
    }
    None
}

/// Scales of the raw block. Measured on AirPods 3 (the gyro against
/// the attitude, the gravity at rest); not measured on the Pro 3.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scales {
    pub dps_per_lsb: f32,
    pub g_per_lsb: f32,
}

impl Default for Scales {
    fn default() -> Self {
        Self {
            dps_per_lsb: 0.122,
            g_per_lsb: 0.001,
        }
    }
}

/// One reading of the buds' motion sensor, in the sensor's own axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Motion {
    pub timestamp_ns: u64,
    /// Rotation rate in degrees per second.
    pub gyro_dps: [f32; 3],
    /// Acceleration without gravity, in g.
    pub accel_g: [f32; 3],
    /// Gravity as the sensor sees it, in g.
    pub gravity_g: [f32; 3],
}

/// Decode the 58-byte block: `[1..9]` timestamp (ns), `[26..32]`
/// rotation rate, `[38..44]` user acceleration, `[44..50]` gravity, each
/// three little-endian i16.
pub fn parse_block(block: &[u8], scales: Scales) -> Option<Motion> {
    if block.len() < 50 || block[0] != 1 {
        return None;
    }
    let ts = u64::from_le_bytes(block[1..9].try_into().ok()?);
    let triple = |at: usize, k: f32| -> [f32; 3] {
        let v = |i: usize| {
            f32::from(i16::from_le_bytes([
                block[at + 2 * i],
                block[at + 2 * i + 1],
            ]))
        };
        [v(0) * k, v(1) * k, v(2) * k]
    };
    Some(Motion {
        timestamp_ns: ts,
        gyro_dps: triple(26, scales.dps_per_lsb),
        accel_g: triple(38, scales.g_per_lsb),
        gravity_g: triple(44, scales.g_per_lsb),
    })
}

/// Every motion reading in a frame (a packet often holds several).
pub fn motion_in(frame: &[u8], scales: Scales) -> Vec<Motion> {
    reports(frame)
        .into_iter()
        .filter(|(s, _)| {
            matches!(
                *s,
                service::ACTIVITY | service::DEVMOTION6 | service::MOTION_ALT
            )
        })
        .filter_map(|(_, blob)| parse_block(blob, scales))
        .collect()
}

/// A heart-rate report: 18 bytes, report id 1, then the beats per
/// minute. The other fields are kept for `podctl debug`, their meaning
/// is not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeartReport {
    pub bpm: u8,
    pub sequence: u16,
}

pub fn heart_rate_in(frame: &[u8]) -> Option<HeartReport> {
    reports(frame)
        .into_iter()
        .filter(|(s, _)| *s == service::HEART_RATE)
        .find_map(|(_, blob)| {
            if blob.len() < 18 || blob[0] != 1 {
                return None;
            }
            Some(HeartReport {
                bpm: blob[1],
                sequence: u16::from_le_bytes([blob[3], blob[4]]),
            })
        })
}

/// Frames as the buds send them, for tests here and in the daemon.
#[doc(hidden)]
pub mod fixtures {
    use super::*;

    fn pb_len(tag: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![tag, payload.len() as u8];
        v.extend_from_slice(payload);
        v
    }

    /// A field 7 report, wrapped the way the buds send it.
    pub fn report_frame(reports: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut body = vec![0x08, 0x05];
        for (svc, blob) in reports {
            let mut inner = vec![0x08, *svc];
            inner.extend(pb_len(0x1a, blob));
            body.extend(pb_len(0x3a, &inner));
        }
        wrap(&body)
    }

    pub fn ack_frame(svc: u8) -> Vec<u8> {
        let mut body = vec![0x08, 0x01, 0x10, 0x01];
        body.extend(pb_len(0x4a, &[0x08, svc]));
        wrap(&body)
    }

    /// A 58-byte block with the given rate and gravity (raw units).
    pub fn block(gyro: [i16; 3], accel: [i16; 3], gravity: [i16; 3]) -> Vec<u8> {
        let mut b = vec![0u8; 58];
        b[0] = 1;
        b[1..9].copy_from_slice(&123_456u64.to_le_bytes());
        for (at, v) in [(26, gyro), (38, accel), (44, gravity)] {
            for (i, x) in v.iter().enumerate() {
                b[at + 2 * i..at + 2 * i + 2].copy_from_slice(&x.to_le_bytes());
            }
        }
        b
    }

    pub fn hr_report(bpm: u8, seq: u16) -> Vec<u8> {
        let mut r = vec![0u8; 18];
        r[0] = 1;
        r[1] = bpm;
        r[3..5].copy_from_slice(&seq.to_le_bytes());
        r
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn a_setting_frame_has_the_observed_shape() {
        // The same bytes the observed head-motion starts used: service,
        // 2, then 01 and the interval, 20 ms here.
        assert_eq!(
            service_setting(3, service::DEVMOTION6, 20_000),
            vec![
                0x04, 0x00, 0x04, 0x00, 0x17, 0x00, 0x00, 0x00, 0x10, 0x00, 0x0f, 0x00, 0x08, 0x03,
                0x42, 0x0b, 0x08, 0x10, 0x10, 0x02, 0x1a, 0x05, 0x01, 0x20, 0x4e, 0x00, 0x00
            ]
        );
    }

    /// The fixed heart-rate frames are the setting frame with their own
    /// ids; a transcription slip in the table would be silent on the
    /// wire.
    #[test]
    fn the_heart_rate_frames_are_settings_in_disguise() {
        assert_eq!(ack_service(hr::START), None);
        for frame in [hr::START, hr::STOP, hr::STOP_HEAD] {
            let len = u16::from_le_bytes([frame[10], frame[11]]) as usize;
            assert_eq!(frame.len(), 12 + len, "length field");
            assert!(body(frame).and_then(fields).is_some());
        }
        assert_eq!(
            &hr::START[hr::START.len() - 4..],
            &1_000_000u32.to_le_bytes()
        );
        assert_eq!(&hr::STOP[hr::STOP.len() - 4..], &[0, 0, 0, 0]);
        assert_eq!(hr::START[18], service::HEART_RATE);
        assert_eq!(hr::STOP_HEAD[18], service::ACTIVITY);
        assert_eq!(crate::aap::write_setting(0x30, 1).encode(), hr::HR_ON);
        assert_eq!(crate::aap::write_setting(0x30, 0).encode(), hr::HR_OFF);
    }

    #[test]
    fn motion_blocks_are_read_out_of_a_report() {
        let b = block([100, -200, 300], [10, 20, 30], [0, 0, -1000]);
        let frame = report_frame(&[(service::DEVMOTION6, b.clone()), (service::DEVMOTION6, b)]);
        let m = motion_in(&frame, Scales::default());
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].timestamp_ns, 123_456);
        assert!((m[0].gyro_dps[1] - (-200.0 * 0.122)).abs() < 1e-3);
        assert!((m[0].gravity_g[2] + 1.0).abs() < 1e-6);
        assert!((m[0].accel_g[2] - 0.03).abs() < 1e-6);
    }

    #[test]
    fn a_short_or_foreign_block_is_not_motion() {
        let frame = report_frame(&[(service::DEVMOTION6, vec![1; 20])]);
        assert!(motion_in(&frame, Scales::default()).is_empty());
        let mut b = block([0; 3], [0; 3], [0; 3]);
        b[0] = 2;
        let frame = report_frame(&[(service::DEVMOTION6, b)]);
        assert!(motion_in(&frame, Scales::default()).is_empty());
        let heart = report_frame(&[(service::HEART_RATE, hr_report(70, 1))]);
        assert!(motion_in(&heart, Scales::default()).is_empty());
    }

    #[test]
    fn heart_rate_is_read_by_service_not_by_offset() {
        let frame = report_frame(&[(service::HEART_RATE, hr_report(72, 0x0102))]);
        assert_eq!(
            heart_rate_in(&frame),
            Some(HeartReport {
                bpm: 72,
                sequence: 0x0102
            })
        );
        let mut bad = hr_report(72, 1);
        bad[0] = 2;
        assert_eq!(
            heart_rate_in(&report_frame(&[(service::HEART_RATE, bad)])),
            None
        );
        assert_eq!(
            heart_rate_in(&report_frame(&[(service::HEART_RATE, vec![1; 5])])),
            None
        );
    }

    #[test]
    fn an_acknowledgement_names_its_service() {
        assert_eq!(ack_service(&ack_frame(service::ACTIVITY)), Some(0x0e));
        assert_eq!(ack_service(&ack_frame(service::HEART_RATE)), Some(0x13));
        let data = report_frame(&[(service::HEART_RATE, hr_report(60, 1))]);
        assert_eq!(ack_service(&data), None);
    }

    /// Frames come off the air: nothing in them may panic the reader.
    #[test]
    fn garbage_is_ignored() {
        let good = report_frame(&[(service::HEART_RATE, hr_report(60, 1))]);
        for cut in 0..good.len() {
            let _ = heart_rate_in(&good[..cut]);
            let _ = motion_in(&good[..cut], Scales::default());
            let _ = ack_service(&good[..cut]);
        }
        let mut huge = good.clone();
        huge[10] = 0xff;
        huge[11] = 0xff;
        assert_eq!(heart_rate_in(&huge), None);
        let mut deep = good;
        deep[12..].fill(0xff);
        assert_eq!(heart_rate_in(&deep), None);
    }

    #[test]
    fn only_the_models_that_have_it_are_listed() {
        assert!(heart_rate_model(Model::Pro3));
        assert!(!heart_rate_model(Model::Pro2UsbC));
        assert!(head_motion_model(Model::Pro3));
        assert!(head_motion_model(Model::Pro2UsbC));
        assert!(!head_motion_model(Model::Gen3));
        assert!(!head_motion_model(Model::Unknown));
    }
}
