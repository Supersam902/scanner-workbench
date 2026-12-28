//! Synthetic Workbench events only. The command receiver has no worker behind it.
use super::*;
use crate::adapter::DiagnosticResponse;

const ECU: u32 = 0x7e8;
const FIRST: &str = "TESTA000000000001";
const SECOND: &str = "TESTB000000000002";

fn offline(root: &Path) -> (Workbench, mpsc::Sender<Event>, mpsc::Receiver<Command>) {
    let (commands, inbox) = CommandSender::test_channel();
    let (events, rx) = mpsc::channel();
    let app = Workbench::with_worker(root.to_owned(), |_, _| (commands, rx));
    (app, events, inbox)
}

fn pid(source: u32, id: u8) -> Vec<Reading> {
    let query = generic_catalog()
        .iter()
        .find(|query| query.bytes == [1, id])
        .unwrap();
    // 50 kPa, 1800 RPM, 25 °C, 14 g/s.
    let data: &[u8] = match id {
        0x0b => &[50],
        0x0c => &[0x1c, 0x20],
        0x0f => &[65],
        0x10 => &[0x05, 0x78],
        0x87 => &[1, 0x02, 0x40, 0, 0], // MAP A only, 576 / 32 = 18 kPa.
        _ => unreachable!(),
    };
    let mut bytes = vec![0x41, id];
    bytes.extend_from_slice(data);
    diagnostics::decode(query, &DiagnosticResponse::new(Some(source), bytes), true).unwrap()
}

fn vin(source: u32, id: &str) -> Reading {
    Reading {
        source: Some(source),
        request: "0902".into(),
        name: "Vehicle identification number".into(),
        value: id.into(),
        unit: String::new(),
        numeric: None,
        raw: String::new(),
        status: "ECU responded".into(),
        signal_failure: false,
    }
}

fn identify(app: &mut Workbench, rows: Vec<Reading>) {
    app.apply_sample(Sample {
        at_ms: app.now(),
        rows,
        ..Default::default()
    });
}

fn confirm(app: &mut Workbench) {
    app.engine.name = "Synthetic four".into();
    app.engine.liters = "2.0".into();
    app.engine.four_stroke = true;
    assert!(app.engine.confirm());
    assert_eq!(app.engine.confirmed_liters(), Some(2.0));
    app.air.ve = true;
}

fn connected(app: &mut Workbench, events: &mpsc::Sender<Event>, demo: bool) {
    if demo {
        app.start_demo();
    }
    events
        .send(Event::Connected {
            id: app.epoch,
            driver: None,
            protocol: "Synthetic".into(),
            demo,
            pid_support: PidSupport {
                reported: [0x0b, 0x0c, 0x0f, 0x10].into_iter().collect(),
                ..Default::default()
            },
        })
        .unwrap();
    app.tick();
    assert!(app.connected);
    assert_eq!(app.demo, demo);
}

const GROUP: [(u32, u8); 4] = [(ECU, 0x0b), (ECU, 0x0c), (ECU, 0x0f), (ECU, 0x10)];

// Exercise support discovery, preset selection and the actual outbound query list
// against the test channel. No adapter worker is attached to this channel.
fn map_session(
    app: &mut Workbench,
    events: &mpsc::Sender<Event>,
    inbox: &mpsc::Receiver<Command>,
    has_0b: bool,
) {
    let mut scan = diagnostics::SupportScan::new(1, 0);
    for (base, bitmap) in [
        (0x00, [0, if has_0b { 0x33 } else { 0x13 }, 0, 1]),
        (0x20, [0, 0, 0, 1]),
        (0x40, [0, 0, 0, 1]),
        (0x60, [0, 0, 0, 1]),
        (0x80, [2, 0, 0, 0]),
    ] {
        let mut bytes = vec![0x41, base];
        bytes.extend(bitmap);
        scan.accept(Ok(vec![DiagnosticResponse::new(Some(ECU), bytes)]));
    }
    assert!(scan.support.problem.is_none());
    assert_eq!(scan.support.checked_through, u8::MAX);
    events
        .send(Event::Connected {
            id: app.epoch,
            driver: None,
            protocol: "Synthetic CAN".into(),
            demo: false,
            pid_support: scan.support,
        })
        .unwrap();
    app.tick();
    assert!(matches!(
        inbox.try_recv(),
        Ok(Command::Read {
            mode: ReadMode::Identify,
            ..
        })
    ));
    app.preset("Airflow & VE · Experiment");
    app.start_recording();
    app.start_live();
    let start = Instant::now() + Duration::from_secs(1);
    for i in 0..4 {
        app.next_live = Instant::now();
        app.tick();
        let Ok(Command::Read {
            id,
            queries,
            mode: ReadMode::Poll { .. },
            ..
        }) = inbox.try_recv()
        else {
            panic!("Expected a live poll");
        };
        let at = start + Duration::from_millis(i * 250);
        app.last_live_start = Some(at);
        let mut requests: Vec<_> = queries.iter().map(|q| q.bytes.clone()).collect();
        requests.sort_unstable();
        let expected = if has_0b {
            [0x0b, 0x0c, 0x0f, 0x10]
        } else {
            [0x0c, 0x0f, 0x10, 0x87]
        };
        // Mode 21 is deliberately excluded even when 010B is absent.
        assert_eq!(requests, expected.map(|pid| vec![1, pid]));
        for q in &queries {
            events
                .send(Event::LiveRows(id, at, pid(ECU, q.bytes[1])))
                .unwrap();
        }
        events.send(Event::Finished(id, String::new())).unwrap();
        app.tick();
        assert!(!app.poll_in_flight);
    }
}

fn check_map_labels(app: &mut Workbench, source: &str, unit: &str, edge: &str) {
    let ctx = super::tests::render_context();
    for ve in [false, true] {
        app.air.ve = ve;
        let frame = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1360., 1100.),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.airflow_page(ui));
            },
        );
        let visible: Vec<_> = frame
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t)
                    if shape.clip_rect.contains(t.visual_bounding_rect().center()) =>
                {
                    Some(t.galley.job.text.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(
            visible.iter().any(|s| s.contains(source)),
            "Missing {source} in {visible:?}"
        );
        assert!(
            !visible
                .iter()
                .any(|s| s.contains("Not selected or unavailable"))
        );
        for label in [unit, edge, if ve { "n=2" } else { "n=4" }] {
            assert!(visible.contains(&label), "Missing {label} in {visible:?}");
        }
    }
}

#[test]
fn map_0187_channel_change_replaces_only_the_same_ecu_data_list_row() {
    let mut results = Results::default();
    let query = generic_catalog()
        .iter()
        .find(|query| query.bytes == [1, 0x87])
        .unwrap();
    let reading = |source, flags| {
        let raw = vec![0x41, 0x87, flags, 2, 0x40, 2, 0x60];
        diagnostics::decode(query, &DiagnosticResponse::new(Some(source), raw), true).unwrap()
    };
    for (at_ms, source, flags) in [(1, ECU, 1), (2, ECU + 1, 1), (3, ECU, 3), (4, ECU, 2)] {
        results.apply(&Sample {
            at_ms,
            rows: reading(source, flags),
            ..Default::default()
        });
        if flags == 3 {
            assert_eq!(results.failures.len(), 1);
            assert_eq!(results.rows.len(), 2);
        }
    }
    assert!(results.failures.is_empty());
    assert_eq!(results.rows.len(), 2);
    for v in results.rows.values() {
        let row = &v.latest.reading;
        if row.source == Some(ECU) {
            assert!(row.name.ends_with(" B"));
            assert_eq!(row.numeric, Some(19.0));
        } else {
            assert_eq!(row.source, Some(ECU + 1));
            assert!(row.name.ends_with(" A"));
        }
    }
}

#[test]
fn map_0187_manual_selection_warns_when_the_ecu_requires_010b() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, inbox) = offline(dir.path());
    map_session(&mut app, &events, &inbox, true);
    app.stop_live();
    app.manual_live_selection();
    assert!(app.selected.remove("OBD:010B"));
    app.selected.insert("OBD:0187".into());
    let ctx = super::tests::render_context();
    let frame = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| app.airflow_page(ui));
    });
    assert!(frame.shapes.iter().any(|s| match &s.shape {
        egui::Shape::Text(t) => {
            let text = &t.galley.job.text;
            text.contains("Not selected or unavailable") && text.contains("Absolute MAP")
        }
        _ => false,
    }));
}

#[test]
fn both_map_pids_advertised_prefer_010b_for_airflow_and_ve() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, inbox) = offline(dir.path());
    map_session(&mut app, &events, &inbox, true);
    confirm(&mut app);
    check_map_labels(&mut app, "010B", "psi", "5.80");
    assert_eq!(app.air.table.grid(ECU, None).cells[6][2].n, 4);
    assert_eq!(app.air.table.grid(ECU, Some(2.0)).cells[6][2].n, 2);
}

#[test]
fn map_0187_only_keeps_18_kpa_samples_and_source_across_profile_edits_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, inbox) = offline(dir.path());
    map_session(&mut app, &events, &inbox, false);
    confirm(&mut app);
    check_map_labels(&mut app, "0187 A", "psi", "2.61");
    let profile = profiles::UserProfile {
        id: "metric".into(),
        name: "Metric".into(),
        units: units::Units {
            pressure: units::Pressure::Kpa,
            ..Default::default()
        },
        ..Default::default()
    };
    app.save_profile(&profile, None).unwrap();
    check_map_labels(&mut app, "0187 A", "kPa", "18");
    let maf = app.air.table.grid(ECU, None);
    let ve = app.air.table.grid(ECU, Some(2.0));
    assert_eq!((maf.accepted, maf.excluded, maf.cells[8][2].n), (4, 0, 4));
    assert_eq!((ve.accepted, ve.excluded, ve.cells[8][2].n), (2, 2, 2));
    assert_eq!(maf.cells[7][2].n, 0);
    let expected = 100.0 * 14.0 * 287.05 * 298.15 * 120.0 / (18_000.0 * 1800.0 * 2.0);
    assert!((ve.cells[8][2].mean.unwrap() - expected).abs() < 1e-8);
    app.stop_live();
    app.finish_recording();
    let path = app.last_export.clone().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mut capture: Capture = load_json(&path).unwrap();
    capture.validate().unwrap();
    let maps: Vec<_> = capture
        .samples
        .iter()
        .flat_map(|s| &s.rows)
        .filter(|r| r.request == "0187")
        .collect();
    assert_eq!(maps.len(), 4);
    assert!(maps.iter().all(|r| r.source == Some(ECU)
        && r.raw == "41870102400000"
        && r.numeric == Some(18.)
        && r.unit == "kilopascal"));
    let end = capture
        .samples
        .iter()
        .rev()
        .find(|s| s.live_poll.is_some_and(|p| p.finished))
        .unwrap()
        .at_ms;
    app.recording_preview = None;
    assert!(app.open_recording(path.clone()), "{}", app.status);
    app.seek_replay(end - 1);
    assert_eq!(app.air.table.grid(ECU, None).cells[8][2].n, 3);
    app.seek_replay(end);
    confirm(&mut app);
    check_map_labels(&mut app, "0187 A", "kPa", "18");
    assert_eq!(
        app.air.table.grid(ECU, Some(2.0)).cells[8][2].mean,
        ve.cells[8][2].mean
    );
    assert_eq!(std::fs::read(path).unwrap(), bytes);

    // Raw pressure alone cannot establish fallback eligibility in a replay.
    let mut unverified = airflow_page::Session::default();
    for sample in &mut capture.samples {
        sample.map_0187_only.clear();
        unverified.replay(sample, "", capture.started_ms);
    }
    assert_eq!(unverified.table.grid(ECU, None).accepted, 0);
    assert_eq!(unverified.table.grid(ECU, Some(2.0)).accepted, 0);
}

fn poll(app: &mut Workbench, events: &mpsc::Sender<Event>, at: Instant, group: &[(u32, u8)]) {
    // Model one grouped poll. The worker publishes each PID separately at the same time.
    app.air.begin_request();
    app.epoch += 1;
    app.poll_in_flight = true;
    app.last_live_start = Some(at);
    for &(source, id) in group {
        events
            .send(Event::LiveRows(app.epoch, at, pid(source, id)))
            .unwrap();
    }
    events
        .send(Event::Finished(app.epoch, String::new()))
        .unwrap();
    app.tick();
    assert!(!app.poll_in_flight);
}

#[test]
fn grouped_live_polls_survive_recording_and_replay_without_future_or_duplicate_cells() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, _inbox) = offline(dir.path());
    connected(&mut app, &events, false);
    identify(&mut app, vec![vin(ECU, FIRST)]);
    assert!(!app.air.ve);
    confirm(&mut app);
    app.start_recording();
    app.start_live();
    let start = Instant::now() + Duration::from_secs(1);
    for i in 0..4 {
        let at = start + Duration::from_millis(i * 250);
        poll(&mut app, &events, at, &GROUP);
    }
    let measured = app.air.table.grid(ECU, None);
    assert_eq!((measured.accepted, measured.excluded), (4, 0));
    let cell = measured.cells.iter().flatten().find(|c| c.n > 0).unwrap();
    assert_eq!((cell.n, cell.mean), (4, Some(14.0)));
    let ve = app.air.table.grid(ECU, Some(2.0));
    assert_eq!((ve.accepted, ve.excluded), (2, 2));
    app.stop_live();
    app.finish_recording();
    let path = app.last_export.clone().unwrap();
    let capture: Capture = load_json(&path).unwrap();
    capture.validate().unwrap();
    let polls: Vec<_> = capture.samples.iter().filter_map(|s| s.live_poll).collect();
    assert_eq!(polls.len(), 16);
    assert_eq!(polls.iter().filter(|p| p.finished).count(), 4);
    for group in polls.chunks_exact(4) {
        assert!(
            group
                .iter()
                .all(|p| { p.id == group[0].id && p.received_ms == group[0].received_ms })
        );
        assert!(group[3].finished);
    }
    app.recording_preview = None; // Force the disk path, including metadata deserialization.
    assert!(app.open_recording(path), "{}", app.status);
    assert!(!app.air.ve);
    assert_eq!(app.engine.confirmed_liters(), None);
    assert_eq!(app.air.table.grid(ECU, None).accepted, 0);
    app.seek_replay(capture.end_ms());
    assert_eq!(app.air.table.grid(ECU, None).accepted, 4);
    assert_eq!(app.air.table.grid(ECU, Some(2.0)).accepted, ve.accepted);
    app.seek_replay(capture.started_ms);
    assert_eq!(app.air.table.grid(ECU, None).accepted, 0);
    app.seek_replay(capture.end_ms());
    assert_eq!(app.air.table.grid(ECU, None).accepted, 4);
}

#[test]
fn practice_polls_never_borrow_from_another_epoch_cycle_or_ecu() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, _inbox) = offline(dir.path());
    connected(&mut app, &events, true);
    app.start_live();
    let at = Instant::now() + Duration::from_secs(1);
    for &(source, id) in &GROUP {
        events
            .send(Event::LiveRows(app.epoch, at, pid(source, id)))
            .unwrap();
    }
    // poll advances the epoch before tick drains the old events.
    poll(&mut app, &events, at, &GROUP[..2]);
    poll(
        &mut app,
        &events,
        at + Duration::from_millis(30),
        &GROUP[2..],
    );
    let mut mixed = GROUP;
    mixed[3].0 = ECU + 1;
    poll(&mut app, &events, at + Duration::from_millis(60), &mixed);
    for ecu in [ECU, ECU + 1] {
        assert_eq!(app.air.table.grid(ecu, None).accepted, 0);
    }
    poll(&mut app, &events, at + Duration::from_millis(300), &GROUP);
    assert_eq!(app.air.table.grid(ECU, None).accepted, 1);
}

#[test]
fn cancelling_an_unfinished_poll_keeps_the_rows_but_never_commits_a_grid_cell() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, _inbox) = offline(dir.path());
    connected(&mut app, &events, true);
    app.start_recording();
    app.start_live();
    app.air.begin_request();
    app.epoch += 1;
    app.poll_in_flight = true;
    let at = Instant::now() + Duration::from_secs(1);
    for (source, id) in GROUP {
        events
            .send(Event::LiveRows(app.epoch, at, pid(source, id)))
            .unwrap();
    }
    app.tick();
    assert_eq!(app.air.table.grid(ECU, None).accepted, 0);
    app.stop_live();
    events
        .send(Event::Finished(app.epoch, String::new()))
        .unwrap();
    app.tick();
    assert_eq!(app.air.table.grid(ECU, None).accepted, 0);
    app.finish_recording();
    let path = app.last_export.clone().unwrap();
    let capture: Capture = load_json(&path).unwrap();
    assert_eq!(capture.row_count(), GROUP.len());
    assert!(app.open_recording(path), "{}", app.status);
    app.seek_replay(capture.end_ms());
    assert!(!app.results.rows.is_empty());
    assert_eq!(app.air.table.grid(ECU, None).accepted, 0);
}

#[test]
fn legacy_recording_still_replays_readings_without_claiming_they_were_synchronized() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _events, _inbox) = offline(dir.path());
    let mut capture = Capture::new(Vehicle::default(), true, 1000);
    capture.samples.push(Sample {
        at_ms: 1250,
        rows: GROUP
            .into_iter()
            .flat_map(|(source, id)| pid(source, id))
            .collect(),
        ..Default::default()
    });
    let path = dir.path().join("old.json");
    save_json(&path, &capture).unwrap();
    assert!(app.open_recording(path), "{}", app.status);
    app.seek_replay(1250);
    assert!(app.results.rows.values().any(|v| {
        v.latest.reading.request == "010C" && v.latest.reading.numeric == Some(1800.0)
    }));
    assert_eq!(app.air.table.grid(ECU, None).accepted, 0);
}

#[test]
fn experiment_guard_untimed_fallback_breaks_the_steady_window_in_replay() {
    let mut session = airflow_page::Session::default();
    for (i, ms) in [200, 400, 500, 600, 800, 1000].into_iter().enumerate() {
        let sample = Sample {
            at_ms: ms,
            live_poll: (i != 2).then_some(LivePoll {
                id: 1 + i as u64,
                received_ms: ms,
                finished: true,
            }),
            rows: GROUP
                .into_iter()
                .flat_map(|(source, id)| pid(source, id))
                .collect(),
            ..Default::default()
        };
        session.replay(&sample, "", 100);
        assert_eq!(
            session.table.grid(ECU, Some(2.0)).accepted,
            if i == 5 { 1 } else { 0 }
        );
    }
    assert_eq!(session.table.grid(ECU, None).accepted, 5);
}

#[test]
fn experiment_guard_keeps_disagreeing_vins_with_the_same_or_unknown_source() {
    for source in [Some(ECU), None] {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, events, _inbox) = offline(dir.path());
        connected(&mut app, &events, false);
        let first = Reading {
            source,
            ..vin(ECU, FIRST)
        };
        let second = Reading {
            source,
            ..vin(ECU, SECOND)
        };
        identify(&mut app, vec![first.clone(), first.clone()]);
        assert_eq!(app.results.reported_vin(), (Some(FIRST.to_owned()), false));
        confirm(&mut app);
        identify(&mut app, vec![first.clone(), second, first.clone()]);
        assert_eq!(app.results.reported_vin(), (None, true));
        assert!(app.vin_conflict && app.observed_vin.is_none());
        assert!(app.vehicle.vin.is_empty());
        assert!(!app.air.ve && app.engine.confirmed_liters().is_none());
        let mut missing = Reading {
            source,
            ..vin(ECU, "Unavailable")
        };
        missing.status = "Timeout".into();
        identify(&mut app, vec![missing]);
        assert!(app.vin_conflict);
        identify(&mut app, vec![first]);
        assert!(!app.vin_conflict);
        assert_eq!(app.results.reported_vin(), (Some(FIRST.to_owned()), false));
        assert!(app.engine.confirmed_liters().is_none());
    }
}

#[test]
fn conflicting_or_changed_vin_retires_engine_confirmation_and_ve() {
    for conflict in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, events, _inbox) = offline(dir.path());
        connected(&mut app, &events, false);
        identify(&mut app, vec![vin(ECU, FIRST)]);
        confirm(&mut app);
        let source = if conflict { ECU + 1 } else { ECU };
        identify(&mut app, vec![vin(source, SECOND)]);
        assert_eq!(app.vin_conflict, conflict);
        assert_eq!(app.engine.confirmed_liters(), None);
        assert!(!app.air.ve);
    }
}

#[test]
fn a_failed_vin_refresh_invalidates_confirmation_even_if_the_old_vin_is_still_visible() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, _inbox) = offline(dir.path());
    connected(&mut app, &events, false);
    identify(&mut app, vec![vin(ECU, FIRST)]);
    confirm(&mut app);
    identify(&mut app, vec![vin(ECU, FIRST)]);
    assert_eq!(app.engine.confirmed_liters(), Some(2.0));
    let mut missing = vin(ECU, "Unavailable");
    missing.status = "Timeout".into();
    identify(&mut app, vec![missing]);
    assert_eq!(app.results.reported_vin().0, None);
    assert_eq!(app.engine.confirmed_liters(), None);
    assert!(!app.air.ve);
}

#[test]
fn disconnect_and_connection_failure_do_not_leave_a_confirmed_engine_for_the_next_session() {
    for failure in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, events, _inbox) = offline(dir.path());
        connected(&mut app, &events, false);
        identify(&mut app, vec![vin(ECU, FIRST)]);
        confirm(&mut app);
        if failure {
            app.connection_failed("Simulated link loss".into());
        } else {
            app.disconnect();
            events.send(Event::Disconnected(app.epoch)).unwrap();
            app.tick();
        }
        assert_eq!(app.engine.confirmed_liters(), None);
        assert!(!app.air.ve);
        connected(&mut app, &events, false);
        identify(&mut app, vec![vin(ECU, FIRST)]);
        assert_eq!(app.engine.confirmed_liters(), None);
        assert!(!app.air.ve);
    }
}

#[test]
fn airflow_and_engine_pages_render_offline_without_requesting_vehicle_data() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _events, inbox) = offline(dir.path());
    let ctx = super::tests::render_context();
    for (editing, label) in [(false, "airflow"), (true, "engine")] {
        let page = Page::Airflow;
        app.engine.editing = editing;
        app.page = page;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1100.0, 720.0),
                )),
                ..Default::default()
            },
            |ctx| app.draw(ctx),
        );
        assert_eq!(app.page, page);
        assert!(output.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(t)
                if t.galley.job.text.to_ascii_lowercase().contains(label))
        }));
        assert!(matches!(inbox.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }
}

#[test]
fn rejected_group_retry_and_partial_poll_do_not_seed_the_next_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, _inbox) = offline(dir.path());
    connected(&mut app, &events, true);
    app.start_live();
    let at = Instant::now() + Duration::from_secs(1);
    app.air.begin_request();
    app.epoch += 1;
    app.poll_in_flight = true;
    app.last_live_start = Some(at);
    for (source, id) in GROUP {
        if id == 0x0c {
            events.send(Event::LiveGroupingFallback(app.epoch)).unwrap();
        }
        events
            .send(Event::LiveRows(app.epoch, at, pid(source, id)))
            .unwrap();
    }
    events
        .send(Event::Finished(app.epoch, String::new()))
        .unwrap();
    app.tick();
    assert_eq!(app.air.table.grid(ECU, None).accepted, 0);
    poll(&mut app, &events, at + Duration::from_millis(300), &GROUP);
    assert_eq!(app.air.table.grid(ECU, None).accepted, 1);
}

#[test]
fn a_conflicting_recording_does_not_reuse_earlier_samples_or_engine_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _, _) = offline(dir.path());
    let mut capture = Capture::new(
        Vehicle {
            vin: FIRST.into(),
            ..Default::default()
        },
        false,
        100,
    );
    for (i, ms) in [200, 400, 600].into_iter().enumerate() {
        capture.samples.push(Sample {
            at_ms: ms,
            live_poll: Some(LivePoll {
                id: 1 + i as u64,
                received_ms: ms,
                finished: true,
            }),
            rows: GROUP
                .into_iter()
                .flat_map(|(source, id)| pid(source, id))
                .collect(),
            ..Default::default()
        });
    }
    capture.samples.push(Sample {
        at_ms: 700,
        rows: vec![vin(ECU, SECOND)],
        ..Default::default()
    });
    let file = dir.path().join("mismatch.json");
    save_json(&file, &capture).unwrap();
    assert!(app.open_recording(file));
    app.seek_replay(600);
    assert_eq!(app.air.table.grid(ECU, None).accepted, 3);
    confirm(&mut app);
    app.seek_replay(700);
    assert!(app.air.mixed_identity);
    assert_eq!(app.engine.confirmed_liters(), None);
    assert_eq!(app.air.table.grid(ECU, None).accepted, 0);
    assert!(!app.air.ve);
    confirm(&mut app);
    app.seek_replay(400);
    assert!(!app.air.mixed_identity);
    assert!(!app.air.ve);
    assert_eq!(app.engine.confirmed_liters(), None);
    assert_eq!(app.air.table.grid(ECU, None).accepted, 2);
}

#[test]
fn experimental_presets_match_the_visible_view_and_do_not_start_polling() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _events, inbox) = offline(dir.path());
    {
        let label = "Airflow & VE · Experiment";
        let pids = vec![11, 12, 15, 16];
        app.preset(label);
        let mut got = app
            .selected_queries()
            .into_iter()
            .map(|q| q.bytes[1])
            .collect::<Vec<_>>();
        got.sort_unstable();
        assert_eq!(got, pids);
        assert!(!app.live);
        assert!(matches!(inbox.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }
}

#[test]
fn both_airflow_modes_keep_the_experiment_label() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _events, inbox) = offline(dir.path());
    let ctx = super::tests::render_context();
    confirm(&mut app);
    for (show_ve, expected) in [
        (false, "Measured airflow"),
        (true, "Estimated volumetric efficiency"),
    ] {
        app.air.ve = show_ve;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960., 640.),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.airflow_page(ui));
            },
        );
        for label in ["Experiment", expected] {
            assert!(out.shapes.iter().any(|shape|matches!(&shape.shape,egui::Shape::Text(t)
                if t.galley.job.text.contains(label) && shape.clip_rect.contains(t.visual_bounding_rect().center()))),"missing {label}");
        }
    }
    assert!(!app.live && app.results.rows.is_empty());
    assert!(matches!(inbox.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn session_displacement_is_explicit_and_rechecks_on_edits() {
    let mut engine = airflow_page::Engine::default();
    engine.name = "Practice four".into();
    engine.liters = "1,998".into();
    assert!(!engine.confirm());
    engine.four_stroke = true;
    assert!(engine.confirm());
    assert_eq!(engine.confirmed_liters(), Some(1.998));
    engine.liters = "2.4".into();
    assert!(engine.confirmed_liters().is_none());
    for invalid in ["", "-1", "0", "NaN", "inf", "1998", "2L"] {
        engine.liters = invalid.into();
        assert!(!engine.confirm());
    }
}

#[test]
fn profile_edits_redraw_existing_airflow_cells_and_readings_without_repolling() {
    use units::{MassFlow, Pressure, Temperature, Units};
    let dir = tempfile::tempdir().unwrap();
    let (mut app, events, _inbox) = offline(dir.path());
    let original = profiles::UserProfile {
        id: "metric".into(),
        name: "Metric".into(),
        units: Units {
            pressure: Pressure::Kpa,
            ..Default::default()
        },
        ..Default::default()
    };
    app.save_profile(&original, None).unwrap();
    connected(&mut app, &events, false);
    app.preset("Airflow & VE · Experiment");
    app.start_recording();
    app.start_live();
    // The four grouped replies share a receive time but get unique display
    // timestamps. End the last completed poll at exactly 1,753 ms.
    let origin = app.recording.as_ref().unwrap().started_ms;
    let start = app.clock + Duration::from_millis(origin - app.base_ms + 1000);
    for i in 0..4 {
        poll(
            &mut app,
            &events,
            start + Duration::from_millis(i * 250),
            &GROUP,
        );
    }
    confirm(&mut app);
    app.air.ve = false;
    let ctx = super::tests::render_context();
    let render = |app: &mut Workbench, page| {
        app.page = page;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1360., 1100.),
                )),
                ..Default::default()
            },
            |ctx| app.draw(ctx),
        );
        output
            .shapes
            .into_iter()
            .filter_map(|s| match s.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let expect = |drawn: &[String], text: &[&str]| {
        for wanted in text {
            assert!(
                drawn.iter().any(|s| s == wanted),
                "missing {wanted:?} in {drawn:?}"
            );
        }
    };
    render(&mut app, Page::Airflow);
    let measured = render(&mut app, Page::Airflow);
    expect(
        &measured,
        &["kPa", "40", "Measured airflow  ·  g/s", "14.00", "n=4"],
    );
    let mut edited = original.clone();
    edited.units.pressure = Pressure::Psi;
    app.save_profile(&edited, Some(&original)).unwrap();
    let psi = render(&mut app, Page::Airflow);
    expect(
        &psi,
        &["psi", "5.80", "Measured airflow  ·  g/s", "14.00", "n=4"],
    );
    assert!(!psi.iter().any(|s| s.contains("kPa")));
    let mut mass = edited.clone();
    mass.units.mass_flow = MassFlow::KilogramsPerHour;
    mass.units.temperature = Temperature::Celsius;
    app.save_profile(&mass, Some(&edited)).unwrap();
    let converted = render(&mut app, Page::Airflow);
    expect(
        &converted,
        &["psi", "Measured airflow  ·  kg/h", "50.40", "n=4"],
    );
    let ve = app.air.table.grid(ECU, Some(2.0));
    assert_eq!((ve.accepted, ve.excluded), (2, 2));
    let estimate = format!("{:.1}%", ve.cells[6][2].mean.unwrap());
    app.air.ve = true;
    expect(
        &render(&mut app, Page::Airflow),
        &[
            "psi",
            "Estimated volumetric efficiency  ·  %",
            &estimate,
            "n=2",
        ],
    );
    render(&mut app, Page::Live);
    expect(
        &render(&mut app, Page::Live),
        &["7.25", "psi", "50.40", "kg/h", "25.00", "°C"],
    );
    let other = profiles::UserProfile {
        id: "other".into(),
        name: "Other".into(),
        units: Units {
            pressure: Pressure::Bar,
            mass_flow: MassFlow::PoundsPerMinute,
            ..Default::default()
        },
        ..Default::default()
    };
    app.save_profile(&other, None).unwrap();
    app.switch_profile(&mass.id).unwrap();
    app.switch_profile(&other.id).unwrap();
    expect(
        &render(&mut app, Page::Live),
        &["0.50", "bar", "1.85", "lb/min", "77.00", "°F"],
    );
    expect(
        &render(&mut app, Page::Airflow),
        &["bar", "0.40", &estimate, "n=2"],
    );
    app.air.ve = false;
    expect(
        &render(&mut app, Page::Airflow),
        &["Measured airflow  ·  lb/min", "1.85", "n=4"],
    );
    app.switch_profile(&mass.id).unwrap();
    expect(
        &render(&mut app, Page::Airflow),
        &["psi", "5.80", "Measured airflow  ·  kg/h", "50.40", "n=4"],
    );
    assert_eq!(app.air.table.grid(ECU, None).cells[6][2].mean, Some(14.));
    assert!(app.live);
    app.stop_live();
    app.finish_recording();
    let path = app.last_export.clone().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let capture: Capture = load_json(&path).unwrap();
    for (id, unit, value) in [
        ("010B", "kilopascal", 50.),
        ("0110", "gramsPerSecond", 14.),
        ("010F", "celsius", 25.),
    ] {
        let rows: Vec<_> = capture
            .samples
            .iter()
            .flat_map(|s| &s.rows)
            .filter(|r| r.request == id)
            .collect();
        assert_eq!(rows.len(), 4);
        assert!(
            rows.iter()
                .all(|r| r.unit == unit && r.numeric == Some(value))
        );
    }
    app.recording_preview = None;
    assert!(app.open_recording(path.clone()));
    let completions: Vec<_> = capture
        .samples
        .iter()
        .filter(|sample| sample.live_poll.is_some_and(|poll| poll.finished))
        .map(|sample| sample.at_ms - origin)
        .collect();
    assert_eq!(completions, [1003, 1253, 1503, 1753]);
    // Seeking into an incomplete poll must neither borrow its future samples
    // nor drop the completed one when the timeline is merely painted.
    app.seek_replay(origin + 1750);
    assert_eq!(app.air.table.grid(ECU, None).cells[6][2].n, 3);
    // Stop live adds a graph break after the last poll. Test both the exact
    // last reply and the end of the capture, independently of wall time.
    let stop = capture.samples.last().unwrap();
    assert!(stop.graph_break && stop.at_ms > origin + 1753);
    assert_eq!(stop.at_ms, capture.end_ms());
    app.seek_replay(origin + 1753);
    assert_eq!(app.replay_at - origin, 1753);
    assert_eq!(app.air.table.grid(ECU, None).cells[6][2].n, 4);
    let painted = render(&mut app, Page::Airflow);
    assert_eq!(
        app.replay_at,
        origin + 1753,
        "drawing moved the replay cursor"
    );
    expect(&painted, &["psi", "5.80", "50.40", "n=4"]);
    app.seek_replay(capture.end_ms());
    app.switch_profile(&other.id).unwrap();
    expect(
        &render(&mut app, Page::Airflow),
        &["bar", "0.40", "1.85", "n=4"],
    );
    assert_eq!(app.replay_at, capture.end_ms());
    render(&mut app, Page::Live);
    assert_eq!(app.replay_at, capture.end_ms());
    assert_eq!(app.air.table.grid(ECU, None).cells[6][2].n, 4);
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}
