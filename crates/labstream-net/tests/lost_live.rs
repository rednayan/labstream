//! Disconnection behavior for inlets with recovery off or no source identifier.
//!
//! This file runs in its own test process with a short watchdog threshold of
//! 0.5 s so quiet-stream survival can be measured quickly.

mod resume_common;

use labstream_net::{Inlet, Outlet, StreamInfo};
use labstream_wire::{Format, PackedSample, Sample, Value};
use std::io::ErrorKind;
use std::sync::Once;
use std::time::{Duration, Instant};

static INIT: Once = Once::new();

fn init_cfg() {
    INIT.call_once(|| {
        resume_common::use_configuration("lost-live", "[tuning]\nWatchdogTimeThreshold = 0.5\n");
    });
}

#[test]
fn recover_false_tcp_and_shm_return_lost_on_outlet_drop() {
    init_cfg();

    // Part 1: string stream over TCP with recover = false.
    let mut sinfo = StreamInfo::new("LostLiveStr", "Markers", 1, Format::String, 0.0);
    sinfo.source_id = "lost-live-str".to_string();
    let Ok(sout) = Outlet::new(sinfo) else {
        eprintln!("no local network; skipping");
        return;
    };
    let mut sinlet = Inlet::open(sout.info(), Duration::from_secs(5)).expect("string inlet");
    assert!(sout.wait_for_consumers(Duration::from_secs(5)));

    sout.push(&Sample {
        timestamp: 0.0,
        values: vec![Value::Str(b"M0".to_vec())],
    });
    let s = sinlet
        .pull(Duration::from_secs(2))
        .expect("initial pull")
        .expect("initial marker");
    assert_eq!(s.values, vec![Value::Str(b"M0".to_vec())]);

    drop(sout);
    std::thread::sleep(Duration::from_millis(50));

    let t0 = Instant::now();
    let err = sinlet
        .pull(Duration::from_secs(1))
        .expect_err("pull must report lost");
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    assert!(t0.elapsed() < Duration::from_millis(500));
    assert!(sinlet.is_lost());
    assert!(sinlet.is_finished());
    assert!(!sinlet.health().connected);
    assert!(!sinlet.on_udp());

    let mut chunk = Vec::new();
    let t1 = Instant::now();
    let err = sinlet
        .pull_chunk(&mut chunk, 16, Duration::from_secs(1))
        .expect_err("pull_chunk must report lost");
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    assert!(t1.elapsed() < Duration::from_millis(500));

    // Part 2: numeric stream over SHM with recover = false.
    let mut ninfo = StreamInfo::new("LostLiveNum", "EEG", 1, Format::Float32, 100.0);
    ninfo.source_id = "lost-live-num".to_string();
    let nout = Outlet::new(ninfo).expect("numeric outlet");
    let mut ninlet = Inlet::open(nout.info(), Duration::from_secs(5)).expect("numeric inlet");
    assert!(ninlet.on_shm(), "expected SHM on local numeric stream");
    assert!(nout.wait_for_consumers(Duration::from_secs(5)));

    nout.push_packed(PackedSample::from_f32(10.0, &[3.5]));
    let mut raw = [0u8; 4];
    let ts = ninlet
        .pull_numeric_into(Format::Float32, &mut raw, Duration::from_secs(2))
        .expect("initial numeric pull")
        .expect("initial numeric sample");
    assert_eq!(ts, 10.0);
    assert_eq!(f32::from_ne_bytes(raw), 3.5);

    drop(nout);
    std::thread::sleep(Duration::from_millis(50));

    let t0 = Instant::now();
    let err = ninlet
        .pull_numeric_into(Format::Float32, &mut raw, Duration::from_secs(1))
        .expect_err("pull_numeric_into must report lost");
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    assert!(t0.elapsed() < Duration::from_millis(500));
    assert!(ninlet.is_lost());

    let t1 = Instant::now();
    let err = ninlet
        .pull_packed(Duration::from_secs(1))
        .expect_err("pull_packed must report lost");
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    assert!(t1.elapsed() < Duration::from_millis(500));

    let mut packed = Vec::new();
    let t2 = Instant::now();
    let err = ninlet
        .pull_chunk_packed(&mut packed, 16, Duration::from_secs(1))
        .expect_err("pull_chunk_packed must report lost");
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    assert!(t2.elapsed() < Duration::from_millis(500));
}

#[test]
fn quiet_non_recovering_stream_survives_past_watchdog_then_reports_lost() {
    init_cfg();

    // Stream 1: non-empty source_id, explicit recover = false.
    let mut info1 = StreamInfo::new("QuietNoRec1", "Markers", 1, Format::String, 0.0);
    info1.source_id = "quiet-no-rec-1".to_string();
    let Ok(out1) = Outlet::new(info1) else {
        eprintln!("no local network; skipping");
        return;
    };
    let mut in1 = Inlet::open(out1.info(), Duration::from_secs(5)).expect("inlet 1");
    assert!(out1.wait_for_consumers(Duration::from_secs(5)));

    // Stream 2: empty source_id, open_recovering disables recovery per liblsl.
    let info2 = StreamInfo::new("QuietNoRec2", "Markers", 1, Format::String, 0.0);
    let out2 = Outlet::new(info2).expect("outlet 2");
    let mut in2 =
        Inlet::open_recovering(out2.info(), Duration::from_secs(5), 360).expect("inlet 2");
    assert!(out2.wait_for_consumers(Duration::from_secs(5)));

    // Wait twice the 0.5 s watchdog threshold with no traffic.
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!in1.is_lost());
    assert!(!in2.is_lost());

    let marker = Sample {
        timestamp: 0.0,
        values: vec![Value::Str(b"AfterSilence".to_vec())],
    };
    out1.push(&marker);
    out2.push(&marker);

    let s1 = in1
        .pull(Duration::from_secs(2))
        .expect("inlet 1 still alive")
        .expect("marker 1");
    assert_eq!(s1.values, vec![Value::Str(b"AfterSilence".to_vec())]);
    let s2 = in2
        .pull(Duration::from_secs(2))
        .expect("inlet 2 still alive")
        .expect("marker 2");
    assert_eq!(s2.values, vec![Value::Str(b"AfterSilence".to_vec())]);

    drop(out1);
    drop(out2);
    std::thread::sleep(Duration::from_millis(50));

    let e1 = in1
        .pull(Duration::from_secs(1))
        .expect_err("inlet 1 must report lost");
    assert_eq!(e1.kind(), ErrorKind::ConnectionReset);
    let e2 = in2
        .pull(Duration::from_secs(1))
        .expect_err("inlet 2 must report lost");
    assert_eq!(e2.kind(), ErrorKind::ConnectionReset);
}
