//! `podctl gestures` and `podctl heart`: leases on the buds' sensors.
//! The daemon switches a stream on while a lease runs and off when it
//! ends, so nothing here has to clean up after itself beyond saying so.

use std::time::{Duration, Instant};

use podctl::client::{self, Client};
use podctl::exitcode;
use podctl::{Event, Request, Response, WatchRole};

use super::{CliError, Output, PROG, exit_code_for, fmt, print_json, with_verb};

const TEST_SECONDS: u32 = 60;
const HEART_LEASE: u32 = 20;
const HEART_RENEW: Duration = Duration::from_secs(5);
/// Starting the stream takes a few seconds, and a pulse needs a few
/// more before the sensor has one.
const HEART_FIRST: Duration = Duration::from_secs(45);

fn connect(verb: &str) -> Result<Client, CliError> {
    Client::connect().ok_or_else(|| {
        CliError::unavailable(format!(
            "{verb} needs the daemon (no socket at {}). install it with 'podctl install'.",
            podctl::socket_path().display()
        ))
    })
}

fn ask(client: &mut Client, verb: &str, req: &Request) -> Result<(), CliError> {
    match client.request(req, client::timeout_for(req)) {
        Ok(Response::Err(info)) => Err(CliError::new(
            exit_code_for(info.code),
            with_verb(verb, &info.message),
        )),
        Ok(_) => Ok(()),
        Err(e) => Err(CliError::unavailable(with_verb(verb, &e.to_string()))),
    }
}

/// A second connection that only listens, subscribed before anything
/// is asked for so that no answer is missed.
fn listener(verb: &str) -> Result<Client, CliError> {
    let mut c = connect(verb)?;
    ask(
        &mut c,
        verb,
        &Request::Watch {
            role: WatchRole::Observer,
        },
    )?;
    Ok(c)
}

fn show(verb: &str, resp: &Response, out: Output) {
    if out.json {
        print_json(verb, resp, out.pretty);
    } else if let Response::Event(e) = resp {
        fmt::print_event(e);
    }
}

pub fn gestures(args: &[String], out: Output) -> Result<i32, CliError> {
    let verb = "gestures";
    let seconds = |i: usize, default: u32| -> Result<u32, CliError> {
        match args.get(i).filter(|a| !a.starts_with('-')) {
            None => Ok(default),
            Some(raw) => raw
                .parse::<u32>()
                .ok()
                .filter(|s| (1..=300).contains(s))
                .ok_or_else(|| {
                    CliError::usage(format!(
                        "{verb}: '{raw}' is not a number of seconds (1-300)"
                    ))
                }),
        }
    };
    match args.first().map(String::as_str) {
        None | Some("status") => status(out),
        Some(w @ ("on" | "off")) => {
            let on = w == "on";
            podctl::gestures::set_enabled(on).map_err(|e| {
                CliError::unavailable(format!("could not write the settings file: {e}"))
            })?;
            if out.json {
                podctl::json::Envelope::ok("gestures", serde_json::json!({ "enabled": on }))
                    .print(out.pretty);
            } else {
                println!("gestures  {}", if on { "on" } else { "off" });
            }
            Ok(exitcode::OK)
        }
        Some("arm") => {
            let secs = seconds(1, podctl::gestures::load().arm_seconds)?;
            let mut c = connect(verb)?;
            ask(
                &mut c,
                verb,
                &Request::GesturesArm {
                    seconds: secs,
                    test: false,
                },
            )?;
            if out.json {
                podctl::json::Envelope::ok("gestures", serde_json::json!({ "armed_for": secs }))
                    .print(out.pretty);
            } else {
                println!("gestures  listening for {secs}s (one nod or shake, then it stops)");
            }
            Ok(exitcode::OK)
        }
        Some("test") => test(seconds(1, TEST_SECONDS)?, out),
        Some(other) => Err(CliError::usage(format!(
            "{verb}: unknown action '{other}' (on, off, status, arm, test)"
        ))
        .with_hint("see 'podctl help gestures'")),
    }
}

fn status(out: Output) -> Result<i32, CliError> {
    let s = podctl::gestures::load();
    let armed = match client::Client::connect() {
        Some(mut c) => match c.request(&Request::Status, Duration::from_secs(5)) {
            Ok(Response::State(st)) => Some(st.gestures.armed),
            _ => None,
        },
        None => None,
    };
    if out.json {
        podctl::json::Envelope::ok(
            "gestures",
            serde_json::json!({
                "enabled": s.enabled,
                "armed": armed,
                "nod": s.nod,
                "shake": s.shake,
                "arm_seconds": s.arm_seconds,
            }),
        )
        .print(out.pretty);
        return Ok(exitcode::OK);
    }
    println!("gestures  {}", if s.enabled { "on" } else { "off" });
    match armed {
        Some(true) => println!("listening yes"),
        Some(false) => println!("listening no"),
        None => println!("listening unknown (no daemon)"),
    }
    let cmd = |c: &str| {
        if c.is_empty() {
            "nothing".to_string()
        } else {
            c.to_string()
        }
    };
    println!("nod       runs {}", cmd(&s.nod));
    println!("shake     runs {}", cmd(&s.shake));
    println!("file      {}", podctl::gestures::path().display());
    Ok(exitcode::OK)
}

fn test(secs: u32, out: Output) -> Result<i32, CliError> {
    let verb = "gestures";
    let mut events = listener(verb)?;
    ask(
        &mut connect(verb)?,
        verb,
        &Request::GesturesArm {
            seconds: secs,
            test: true,
        },
    )?;
    if !out.json {
        eprintln!(
            "{PROG}: nod and shake for {secs}s; detections are shown and nothing is run (Ctrl-C to stop)…"
        );
    }
    let end = Instant::now() + Duration::from_secs(u64::from(secs));
    let mut result = Ok(exitcode::OK);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match events.next_line(Some(left)) {
            Ok(resp @ Response::Event(_)) => {
                let wanted = matches!(
                    &resp,
                    Response::Event(
                        Event::Gesture {
                            test: Some(true) | None,
                            ..
                        } | Event::GestureRejected { .. }
                            | Event::GesturesArmed { .. }
                            | Event::MotionStats { .. }
                            | Event::SensorError { .. }
                    )
                );
                if wanted {
                    show(verb, &resp, out);
                }
                if let Response::Event(Event::SensorError { message, .. }) = &resp {
                    result = Err(CliError::unavailable(with_verb(verb, message)));
                    break;
                }
            }
            Ok(_) => {}
            Err(client::Error::Timeout(_)) => break,
            Err(client::Error::Closed) => break,
            Err(client::Error::Malformed(_)) => {}
            Err(e) => {
                result = Err(CliError::oserr(e.to_string()));
                break;
            }
        }
    }
    // The test lease expires on the daemon; a global disarm could end a newer lease.
    result
}

pub fn heart(args: &[String], out: Output) -> Result<i32, CliError> {
    let verb = "heart";
    let watch = args.iter().any(|a| a == "--watch");
    let mut events = listener(verb)?;
    let mut c = connect(verb)?;
    ask(
        &mut c,
        verb,
        &Request::HeartRate {
            seconds: HEART_LEASE,
        },
    )?;
    if !out.json {
        eprintln!(
            "{PROG}: reading the pulse; this takes several seconds{}…",
            if watch { " (Ctrl-C to stop)" } else { "" }
        );
    }
    let first = Instant::now() + HEART_FIRST;
    let mut renewed = Instant::now();
    let mut result = Ok(exitcode::OK);
    loop {
        if renewed.elapsed() >= HEART_RENEW {
            renewed = Instant::now();
            if let Err(e) = ask(
                &mut c,
                verb,
                &Request::HeartRate {
                    seconds: HEART_LEASE,
                },
            ) {
                result = Err(e);
                break;
            }
        }
        match events.next_line(Some(Duration::from_secs(1))) {
            Ok(resp @ Response::Event(Event::HeartRate { .. })) => {
                if out.json {
                    print_json(verb, &resp, out.pretty);
                } else if let Response::Event(Event::HeartRate { bpm }) = &resp {
                    println!("{bpm} bpm");
                }
                if !watch {
                    break;
                }
            }
            Ok(Response::Event(Event::SensorError { message, .. })) => {
                result = Err(CliError::unavailable(with_verb(verb, &message)));
                break;
            }
            Ok(_) => {}
            Err(client::Error::Timeout(_) | client::Error::Malformed(_)) => {}
            Err(client::Error::Closed) => break,
            Err(e) => {
                result = Err(CliError::oserr(e.to_string()));
                break;
            }
        }
        if !watch && Instant::now() >= first {
            result = Err(CliError::unavailable(with_verb(
                verb,
                "no pulse came in (are both buds in your ears?)",
            )));
            break;
        }
    }
    let _ = c.request(&Request::HeartRate { seconds: 0 }, Duration::from_secs(5));
    result
}
