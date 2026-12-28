//! Synthetic simulator walkthrough. No hardware, transport, GUI or network.
use super::tests::{ECU, offline, query, read, render};
use super::*;
use crate::adapter::DiagnosticResponse;

const VIN: &str = "TESTA000000000001";
const FIRST: u64 = 1_735_819_200_000;
fn response(bytes: &[u8], data: &[u8]) -> Vec<Reading> {
    let mut q = if bytes[0] == 2 && bytes[1] != 2 {
        query(bytes[1])
    } else {
        Query {
            bytes: vec![],
            name: "Synthetic exercise".into(),
            target: None,
            signals: vec![],
            verified: false,
        }
    };
    q.bytes = bytes.to_vec();
    let mut raw = vec![bytes[0] + 64];
    raw.extend(&bytes[1..]);
    raw.extend(data);
    diagnostics::decode(&q, &DiagnosticResponse::new(Some(ECU), raw), true).unwrap()
}
pub(super) fn exercise(after: bool) -> (Capture, Snapshot) {
    let at = FIRST + if after { 86_400_000 } else { 0 };
    let vehicle = Vehicle {
        vin: VIN.into(),
        year: "2024".into(),
        make: "Practice".into(),
        model: "Training 2.0".into(),
        registration: "EXAMPLE".into(),
        ..Default::default()
    };
    let mut cap = Capture::new(vehicle, true, at);
    let mut vin = vec![1];
    vin.extend(VIN.as_bytes());
    let mut data = response(&[9, 2], &vin);
    for (mode, has_code) in [(3, !after), (7, false), (10, true)] {
        data.extend(response(
            &[mode],
            if has_code { &[1, 4, 0x20] } else { &[0] },
        ));
    }
    data.extend(response(
        &[1, 1],
        &[
            if after { 0 } else { 129 },
            7,
            0x25,
            if after { 0 } else { 4 },
        ],
    ));
    data.extend(response(
        &[1, 0x41],
        &[0, 7, 0x25, if after { 0 } else { 4 }],
    ));
    if after {
        data.extend(response(&[2, 2, 0], &[0, 0]));
    } else {
        data.extend(response(&[2, 2, 0], &[4, 0x20]));
        data.extend(response(&[2, 12, 0], &[0x0e, 0x10]));
        data.extend(response(&[2, 4, 0], &[100]));
        data.extend(response(&[2, 13, 0], &[0]));
        data.extend(response(&[2, 5, 0], &[125]));
    }
    cap.samples.extend([
        Sample {
            at_ms: at,
            emissions_scan: Some(ScanEvent::Started),
            ..Default::default()
        },
        Sample {
            at_ms: at + 25,
            rows: data,
            ..Default::default()
        },
        Sample {
            at_ms: at + 50,
            emissions_scan: Some(ScanEvent::Finished),
            ..Default::default()
        },
    ]);
    let snap = Snapshot::from_results(&cap.vehicle, true, at + 50, &cap.replay(at + 50));
    for (i, count) in [2, if after { 1 } else { 7 }].into_iter().enumerate() {
        cap.samples.push(Sample {
            at_ms: at + 100 + 100 * i as u64,
            rows: response(&[6, 0xa2], &[11, 0x24, 0, count, 0, 0, 0, 10]),
            ..Default::default()
        });
    }
    for i in 0..=75 {
        let mut s = data_analysis::guard_sample(i);
        s.at_ms += at;
        let poll = s.live_poll.as_mut().unwrap();
        poll.received_ms = s.at_ms;
        poll.finished = true;
        if !after {
            s.rows.retain(|r| r.request != "010C");
            s.rows.extend(read(ECU, 12, &[0x0e, 0x10]));
        }
        let high = i >= 6;
        let maf: u16 = match (high, after) {
            (false, false) => 220,
            (false, true) => 230,
            (true, false) => 470,
            (true, true) => 740,
        };
        let map: u16 = if high { 42 } else { 18 };
        let pressure = (map * 32).to_be_bytes();
        s.map_0187_only = vec![ECU];
        s.rows
            .extend(read(ECU, 0x87, &[1, pressure[0], pressure[1], 0, 0]));
        s.rows.extend(read(ECU, 16, &maf.to_be_bytes()));
        s.rows.extend(read(ECU, 15, &[66]));
        s.rows.extend(read(ECU, 4, &[if high { 100 } else { 45 }]));
        s.rows.extend(read(ECU, 13, &[0]));
        s.rows.extend(read(
            ECU,
            6,
            &[if after { 131 } else { 146 + (i % 4) as u8 }],
        ));
        s.rows
            .extend(read(ECU, 7, &[if after { 130 } else { 136 }]));
        s.rows.extend(read(ECU, 31, &[0, (10 + i / 5) as u8]));
        s.rows.extend(read(
            ECU,
            66,
            &(13800u16 + (i % 9) as u16 * 25).to_be_bytes(),
        ));
        cap.samples.push(s);
    }
    cap.markers.push(RecordingMarker {
        at_ms: at + 2200,
        note: if after {
            "Second visit · RPM increases".into()
        } else {
            "Symptom · RPM stays flat".into()
        },
    });
    cap.markers.push(RecordingMarker {
        at_ms: at + 16000,
        note: "Review the completed trace".into(),
    });
    (cap, snap)
}

#[test]
fn synthetic_walkthrough_loads_through_history_and_replay_without_a_transport() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, inbox) = offline(dir.path());
    let mut exports = Vec::new();
    for after in [false, true] {
        let (cap, snap) = exercise(after);
        cap.validate().unwrap();
        let name = format!("practice-{}.json", cap.started_ms);
        let file = dir.path().join("recordings").join(&name);
        write_json(&file, &cap, false).unwrap();
        let path = dir
            .path()
            .join("scans")
            .join(format!("scan-{}-1-0.json", cap.started_ms));
        write_json(&path, &snap, false).unwrap();
        exports.push((name, cap.clone(), snap));
        app.scan_history.refresh(&dir.path().join("scans"));
        app.scan_history.select(path).unwrap();
        assert!(app.open_recording(file));
        app.seek_replay(cap.end_ms());
        assert_eq!(app.studio.feed.window.batches.len(), 76);
        assert_eq!(app.air.table.grid(ECU, None).accepted, 76);
        assert_eq!(app.air.table.grid(ECU, None).cells[8][0].n, 6);
        assert!(app.air.table.grid(ECU, Some(2.)).accepted > 0);
        for (v, text) in [
            (View::Patterns, "P0420 and oxygen"),
            (View::Misfire, "Cylinder 1"),
            (View::Start, "First coolant"),
            (View::Throttle, "76 used"),
            (View::Trims, "76 used"),
        ] {
            app.studio.view = v;
            let t = render(&mut app, Page::Studio);
            assert!(
                t.iter().any(|s| s.contains(text)),
                "{text} missing in {t:?}"
            );
        }
        if !after {
            app.studio.view = View::Patterns;
            app.studio.feed.steady = Some(ECU);
            let t = render(&mut app, Page::Studio);
            assert!(
                t.iter()
                    .any(|s| s.contains("Rear sensor repeatedly followed")),
                "{t:?}"
            );
            assert!(
                t.iter().any(|s| s.contains("RPM did not clearly rise")),
                "{t:?}"
            );
            app.show_match(Some(ECU));
            let t = render(&mut app, Page::Studio);
            assert!(t.iter().any(|s| s.contains("Closest observation")), "{t:?}");
        }
        app.seek_replay(cap.started_ms + 2100);
        assert_eq!(app.air.table.grid(ECU, None).accepted, 6);
        app.seek_replay(cap.end_ms());
        assert_eq!(app.air.table.grid(ECU, None).accepted, 76);
        assert!(
            inbox
                .try_iter()
                .all(|cmd| matches!(cmd, Command::Disconnect { .. }))
        );
    }
    assert_eq!(app.scan_history.entries.as_ref().unwrap().len(), 2);
    if let Some(folder) = std::env::var_os("SCANNER_STUDIO_EXAMPLES") {
        let folder = PathBuf::from(folder);
        // Developer opt-in only. Never replace existing files or a data directory.
        std::fs::create_dir(&folder).unwrap();
        for (name, c, s) in exports {
            write_json(&folder.join("recordings").join(name), &c, false).unwrap();
            write_json(
                &folder
                    .join("scans")
                    .join(format!("scan-{}-1-0.json", c.started_ms)),
                &s,
                false,
            )
            .unwrap();
            scan_file::write(
                &folder
                    .join("portable-scans")
                    .join(format!("{}.obdscan", c.started_ms)),
                &s,
                &scan_notes::Notes::default(),
                false,
            )
            .unwrap();
        }
    }
}
