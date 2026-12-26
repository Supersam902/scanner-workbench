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
