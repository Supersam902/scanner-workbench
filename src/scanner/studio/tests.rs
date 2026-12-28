use super::*;
use crate::adapter::DiagnosticResponse;

pub(super) const ECU: u32 = 0x7e8;
pub(super) fn offline(root: &Path) -> (Workbench, mpsc::Receiver<Command>) {
    let (tx, rx) = CommandSender::test_channel();
    let (_, events) = mpsc::channel();
    let mut app = Workbench::with_worker(root.into(), |_, _| (tx, events));
    app.demo = true;
    app.connected = true;
    (app, rx)
}
pub(super) fn query(pid: u8) -> Query {
    generic_catalog()
        .iter()
        .find(|q| q.bytes == [1, pid])
        .unwrap()
        .clone()
}
pub(super) fn read(id: u32, pid: u8, bytes: &[u8]) -> Vec<Reading> {
    let mut data = vec![0x41, pid];
    data.extend_from_slice(bytes);
    diagnostics::decode(&query(pid), &DiagnosticResponse::new(Some(id), data), true).unwrap()
}
pub(super) fn frame(id: u64, ms: u64, values: &[(u8, &[u8])]) -> Sample {
    let rows = values
        .iter()
        .flat_map(|&(pid, b)| read(ECU, pid, b))
        .collect();
    Sample {
        at_ms: ms,
        live_poll: Some(LivePoll {
            id,
            received_ms: ms,
            finished: true,
        }),
        rows,
        ..Default::default()
    }
}
pub(super) fn base(id: u64, ms: u64) -> Sample {
    frame(
        id,
        ms,
        &[
            (4, &[100]),
            (6, &[144]),
            (7, &[120]),
            (12, &[0x1c, 0x20]),
            (16, &[0x05, 0x78]),
            (17, &[51]),
        ],
    )
}
pub(super) fn render(app: &mut Workbench, page: Page) -> Vec<String> {
    let ctx = super::super::tests::render_context();
    app.page = page;
    let output = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1550., 1200.),
            )),
            ..Default::default()
        },
        |ctx| app.draw(ctx),
    );
    output
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
            _ => None,
        })
        .collect()
}
#[test]
fn smart_rotation_preserves_selection_and_fast_group_and_visits_every_slow_pid() {
    let mut s = Scheduler::default();
    let items: Vec<_> = [5, 12, 11, 16, 17, 15, 13, 31, 33, 47, 49, 66, 70, 92]
        .into_iter()
        .map(query)
        .collect();
    assert_eq!(s.plan(items.clone()).len(), items.len());
    s.smart = true;
    s.pins.insert(66);
    let mut seen = BTreeSet::new();
    for _ in 0..4 {
        let q = s.plan(items.clone());
        let p: Vec<_> = q.into_iter().map(|q| q.bytes[1]).collect();
        assert_eq!(p[..7], [12, 16, 11, 15, 17, 13, 66]);
        assert_eq!(p.len(), 11);
        assert_eq!(p.iter().collect::<BTreeSet<_>>().len(), 11);
        seen.extend(p);
    }
    assert_eq!(seen.len(), items.len());
    assert_eq!(s.plan(vec![query(5)]).len(), 1);
    assert!(s.plan(Vec::new()).is_empty());
}
#[test]
fn maps_use_paired_readings_without_pressure_in_replay() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, rx) = offline(dir.path());
    let s = base(1, 1000);
    Workbench::studio_replay(&mut app.studio, &s, 1000, false);
    app.studio.view = View::Trims;
    let t = render(&mut app, Page::Studio);
    assert!(t.iter().any(|v| v == "1 used"), "{t:?}");
    assert!(t.iter().any(|v| v == "+6.2" || v == "+6.3"), "{t:?}");
    app.studio.view = View::Throttle;
    let t = render(&mut app, Page::Studio);
    assert!(t.iter().any(|v| v == "14.00"), "{t:?}");
    assert_eq!(app.air.table.grid(ECU, Some(2.)).accepted, 0);
    assert!(rx.try_recv().is_err());
}
#[test]
fn maps_exclude_partial_failed_duplicate_skewed_and_cross_module_inputs() {
    for fault in 0..6 {
        let mut feed = Feed::default();
        let mut s = base(1, 1000);
        let rpm = s.rows.iter().position(|r| r.request == "010C").unwrap();
        match fault {
            0 => s.rows[rpm].source = Some(ECU + 1),
            1 => s.rows[rpm].value = "Unavailable".into(),
            2 => s.rows.push(s.rows[rpm].clone()),
            3 => {
                let mut second = s.clone();
                second.at_ms = 1101;
                second.live_poll.as_mut().unwrap().received_ms = 1101;
                second.rows = vec![s.rows.remove(rpm)];
                s.live_poll.as_mut().unwrap().finished = false;
                feed.observe(&s);
                s = second;
            }
            4 => s.live_poll.as_mut().unwrap().finished = false,
            _ => s.rows[rpm].unit = "percent".into(),
        }
        feed.observe(&s);
        if let Some(m) = feed.maps.get(&ECU) {
            assert_eq!(m.counts(), (0, 0, 0), "fault {fault}");
        }
    }
}
#[test]
fn event_uses_complete_bounded_polls_marker_original_vehicle_and_post_period() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut app, _) = offline(tmp.path());
    app.vehicle.registration = "SYNTH".into();
    app.live = true;
    let now = app.now();
    for id in 1..=70 {
        let mut s = base(id, now - 70000 + id * 1000);
        s.live_poll.as_mut().unwrap().finished = false;
        app.apply_sample(s);
        app.studio_end(id);
    }
    assert_eq!(app.studio.feed.window.batches.len(), 61);
    app.capture_event("hesitation", now);
    assert!(app.event_pending());
    for id in 71..=80 {
        let mut s = base(id, now + (id - 70) * 1000);
        s.live_poll.as_mut().unwrap().finished = false;
        app.apply_sample(s);
        app.studio_end(id);
    }
    assert!(!app.event_pending());
    let c: Capture = load_json(app.last_export.as_ref().unwrap()).unwrap();
    c.validate().unwrap();
    assert_eq!(c.vehicle.registration, "SYNTH");
    assert!(c.demo);
    assert_eq!(c.samples.len(), 71);
    assert_eq!(c.started_ms, now - 60000);
    assert_eq!(c.markers[0].at_ms, now);
    assert_eq!(c.markers[0].note, "hesitation");
    assert!(c.samples.iter().all(|s| s.live_poll.unwrap().finished));
}
#[test]
fn interrupted_event_retries_without_replacing_a_good_file_or_crossing_vehicles() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut app, _) = offline(tmp.path());
    app.live = true;
    let now = app.now();
    app.vehicle.registration = "PREVIOUS".into();
    app.studio.feed.observe(&base(1, now));
    app.capture_event("event", now);
    let blocked = tmp.path().join("recordings");
    std::fs::write(&blocked, b"blocked").unwrap();
    app.reset_studio();
    assert!(app.event_pending());
    app.vehicle.registration = "NEW".into();
    assert!(app.studio.feed.window.batches.is_empty());
    let dest = tmp.path().join("retry");
    std::fs::create_dir(&dest).unwrap();
    let existing = dest.join(format!("event-practice-{now}-00.json"));
    std::fs::write(&existing, b"keep").unwrap();
    app.save_event(&dest);
    assert!(!app.event_pending());
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep");
    let c: Capture = load_json(app.last_export.as_ref().unwrap()).unwrap();
    assert_eq!(c.vehicle.registration, "PREVIOUS");
    assert_eq!(c.markers.len(), 2);
}
#[test]
fn guided_checks_cannot_send_commands_or_reuse_cleared_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut app, rx) = offline(tmp.path());
    let mut r = read(ECU, 12, &[8, 0]).remove(0);
    r.request = "03".into();
    r.value = "P0420".into();
    r.numeric = None;
    app.apply_sample(Sample {
        at_ms: app.now(),
        rows: vec![r],
        ..Default::default()
    });
    app.open_guide("P0420".into(), Some(ECU), "03".into());
    let t = render(&mut app, Page::Studio);
    assert!(
        t.iter().any(|v| v.contains("Catalyst and mixture")),
        "{t:?}"
    );
    assert!(!app.live);
    assert!(rx.try_recv().is_err());
    app.apply_sample(Sample {
        at_ms: app.now(),
        clear_requested: true,
        ..Default::default()
    });
    assert!(app.studio.guide.is_none());
    assert!(
        !render(&mut app, Page::Studio)
            .iter()
            .any(|v| v.contains("Catalyst and mixture"))
    );
}

#[test]
fn experiment_guard_response_reset_revokes_the_steady_load_check() {
    for issue in 0..4 {
        let mut session = Feed::default();
        for i in 0..4 {
            let mut sample = data_analysis::guard_sample(i);
            let poll = sample.live_poll.as_mut().unwrap();
            poll.finished = true;
            if i == 2 {
                session.steady = Some(ECU);
            }
            if i == 3 {
                match issue {
                    0 => sample.rows.retain(|r| r.request != "0111"),
                    1 => {
                        sample.at_ms += 1000;
                        poll.received_ms = sample.at_ms;
                    }
                    2 => poll.received_ms -= 200,
                    _ => {}
                }
            }
            session.observe(&sample);
        }
        assert_eq!(session.steady == Some(ECU), issue == 3);
    }
}

#[test]
fn batch_retries_end_the_event_without_bridging_ve_across_a_gap() {
    let d = tempfile::tempdir().unwrap();
    let (mut app, _) = offline(d.path());
    app.start_live();
    let start = app.now();
    let feed = |app: &mut Workbench, i: u64| {
        let mut s = frame(
            i,
            start + i * 250,
            &[
                (12, &[0x1c, 0x20]),
                (11, &[50]),
                (15, &[61]),
                (16, &[5, 0x78]),
            ],
        );
        s.live_poll.as_mut().unwrap().finished = false;
        app.apply_sample(s);
        app.studio_end(i);
    };
    feed(&mut app, 1);
    feed(&mut app, 2);
    app.capture_event("interrupted", start + 500);
    assert!(app.event_pending());
    app.studio_interrupt();
    assert!(!app.event_pending());
    feed(&mut app, 4);
    let c: Capture = load_json(app.last_export.as_ref().unwrap()).unwrap();
    let mut air = airflow_page::Session::default();
    for s in &c.samples {
        air.replay(s, "", c.started_ms);
    }
    assert_eq!(c.samples.len(), 2);
    assert_eq!(air.table.grid(ECU, None).accepted, 2);
    assert_eq!(air.table.grid(ECU, Some(2.)).accepted, 0);
    assert!(c.markers.last().unwrap().note.contains("early"));
}
#[test]
fn maps_reject_repeated_times_across_polls_but_accept_grouped_equal_times() {
    let mut feed = Feed::default();
    feed.observe(&base(1, 1000));
    feed.observe(&base(2, 1000));
    feed.observe(&base(3, 995));
    assert_eq!(feed.maps[&ECU].counts(), (1, 1, 0));
    let mut first = base(4, 1200);
    let mut end = first.clone();
    end.rows = first.rows.split_off(3);
    first.live_poll.as_mut().unwrap().finished = false;
    feed.observe(&first);
    feed.observe(&end);
    assert_eq!(feed.maps[&ECU].counts(), (2, 2, 0));
}
#[test]
fn catalyst_inputs_stay_in_every_priority_poll_and_preset_changes_release_them() {
    let mut s = Scheduler {
        smart: true,
        focus: vec![3, 5, 12, 0x24, 0x15, 6, 7],
        ..Default::default()
    };
    let items: Vec<_> = [3, 4, 5, 6, 7, 12, 0x24, 0x15, 31, 33, 47, 49, 66, 70, 92]
        .into_iter()
        .map(query)
        .collect();
    for _ in 0..6 {
        let q = s.plan(items.clone());
        let p: Vec<_> = q.iter().map(|q| q.bytes[1]).collect();
        assert_eq!(p[..7], s.focus);
    }
    let tmp = tempfile::tempdir().unwrap();
    let (mut app, _) = offline(tmp.path());
    app.studio.scheduler = s;
    app.preset("Engine");
    assert!(app.studio.scheduler.focus.is_empty());
}

#[test]
fn narrow_live_sections_keep_the_active_view_label_on_the_title_row() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, rx) = offline(dir.path());
    let ctx = super::super::tests::render_context();
    for &(page, label) in Page::Live.tabs() {
        app.page = page;
        let draw = |app: &mut Workbench| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(680., 1000.),
                    )),
                    ..Default::default()
                },
                |ctx| app.draw(ctx),
            )
        };
        draw(&mut app);
        let output = draw(&mut app);
        let bounds = |name: &str| {
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(t)
                        if t.galley.job.text == name
                            && !t.galley.elided
                            && shape
                                .clip_rect
                                .expand(1.)
                                .contains_rect(t.visual_bounding_rect()) =>
                    {
                        Some(t.visual_bounding_rect())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let headings = bounds("Live data");
        let active = bounds(label);
        assert!(
            headings
                .iter()
                .any(|title| active.iter().any(|v| v.left() >= title.right()
                    && v.top() < title.bottom()
                    && v.bottom() > title.top())),
            "Expected {label} beside the title, got {headings:?} and {active:?}"
        );
    }
    assert!(rx.try_recv().is_err());
}

// These use the same worker events and replay boundaries as the preview.
// No adapter worker is spawned.
#[test]
fn interrupted_or_prestart_poll_tail_cannot_become_a_complete_batch() {
    for prestart in [false, true] {
        let mut state = Studio::default();
        let mut start = base(1, 1000);
        start.live_poll.as_mut().unwrap().finished = false;
        let boundary = if prestart { 1050 } else { 1000 };
        Workbench::studio_replay(&mut state, &start, boundary, false);
        if !prestart {
            Workbench::studio_replay(
                &mut state,
                &Sample {
                    at_ms: 1050,
                    graph_break: true,
                    ..Default::default()
                },
                boundary,
                false,
            );
        }
        Workbench::studio_replay(&mut state, &base(1, 1100), boundary, false);
        assert!(state.feed.window.batches.is_empty());
        assert!(state.feed.maps.is_empty());
        Workbench::studio_replay(&mut state, &base(2, 1200), boundary, false);
        assert_eq!(state.feed.window.batches.len(), 1);
        assert_eq!(state.feed.maps[&ECU].counts(), (1, 1, 0));
    }
}

#[test]
fn ambiguous_request_is_a_gap_in_maps_gauges_and_response_in_both_orders() {
    for first in [true, false] {
        for scope in [None, Some(ECU), Some(ECU + 1)] {
            let mut f = Feed::default();
            let mut key = String::new();
            for i in 0..3 {
                let mut sample = data_analysis::guard_sample(i);
                sample.live_poll.as_mut().unwrap().finished = true;
                sample.rows.extend(read(ECU, 16, &[3, 44]));
                if i == 2 {
                    let mut bad = sample
                        .rows
                        .iter()
                        .find(|r| r.request == "010C")
                        .unwrap()
                        .clone();
                    key = row_key(&bad);
                    bad.source = scope;
                    bad.name = "Request".into();
                    bad.value = "Unavailable".into();
                    bad.status = "Timeout: missing response".into();
                    bad.numeric = None;
                    if first {
                        sample.rows.insert(0, bad);
                    } else {
                        sample.rows.push(bad);
                    }
                }
                f.observe(&sample);
            }
            let valid = scope == Some(ECU + 1);
            let lines = f.series(Units::default());
            assert_eq!(lines[&key].latest().is_some(), valid);
            assert_eq!(f.analysis.motion_continues(ECU), valid);
            assert_eq!(f.maps[&ECU].counts().0, if valid { 3 } else { 2 });
        }
    }
}

fn fixture_code(app: &mut Workbench) {
    let (cap, _) = super::walkthrough::exercise(false);
    let mut s = cap.samples[1].clone();
    s.rows.retain(|r| r.request != "0902");
    s.at_ms = app.now();
    app.apply_sample(s);
    app.open_guide("P0420".into(), Some(ECU), "03".into());
    assert!(
        render(app, Page::Studio)
            .iter()
            .any(|v| v.contains("Catalyst and mixture"))
    );
}
#[test]
fn first_vin_keeps_current_scan_but_a_changed_vin_cannot_inherit_codes_or_mileage() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, rx) = offline(dir.path());
    app.demo = false;
    fixture_code(&mut app);
    let (cap, _) = super::walkthrough::exercise(false);
    let mut id = cap.samples[1].clone();
    id.rows.retain(|r| r.request == "0902");
    id.at_ms = app.now();
    app.apply_sample(id.clone());
    assert_eq!(app.vehicle.vin, cap.vehicle.vin);
    app.open_guide("P0420".into(), Some(ECU), "03".into());
    assert!(
        render(&mut app, Page::Studio)
            .iter()
            .any(|v| v.contains("Catalyst and mixture"))
    );
    app.vehicle.odometer = "101 km".into();
    app.vehicle.registration = "EXAMPLE".into();
    app.start_recording();
    fixture_code(&mut app);
    id.rows[0].value = "TESTB000000000002".into();
    id.rows[0].raw.clear();
    id.at_ms = app.now();
    app.apply_sample(id);
    assert_eq!(app.vehicle.vin, "TESTB000000000002");
    assert!(app.vehicle.odometer.is_empty() && app.vehicle.registration.is_empty());
    assert!(
        app.results
            .rows
            .values()
            .all(|v| v.latest.reading.request == "0902")
    );
    assert!(app.recording.is_none() && app.studio.guide.is_none());
    app.open_guide("P0420".into(), Some(ECU), "03".into());
    assert!(
        !render(&mut app, Page::Studio)
            .iter()
            .any(|v| v.contains("Catalyst and mixture"))
    );
    let mut clips = std::fs::read_dir(dir.path().join("recordings")).unwrap();
    let old: Capture = load_json(&clips.next().unwrap().unwrap().path()).unwrap();
    assert_eq!(old.vehicle.vin, cap.vehicle.vin);
    assert_eq!(old.vehicle.odometer, "101 km");
    assert!(clips.next().is_none());
    assert!(rx.try_recv().is_err());
}
#[test]
fn applying_notes_keeps_same_plate_but_a_new_garage_entry_starts_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, rx) = offline(dir.path());
    app.demo = false;
    app.vehicle = Vehicle {
        registration: "FIRST".into(),
        model: "Training".into(),
        year: "2024".into(),
        odometer: "100 mi".into(),
        ..Default::default()
    };
    app.draft = app.vehicle.clone();
    app.draft.odometer.clear();
    app.draft.notes = "Before".into();
    fixture_code(&mut app);
    app.apply_vehicle();
    assert!(app.studio.guide.is_some());
    assert_eq!(app.vehicle.odometer, "100 mi");
    app.draft.registration = "SECOND".into();
    app.apply_vehicle();
    assert_eq!(app.vehicle.registration, "SECOND");
    assert!(app.vehicle.odometer.is_empty());
    assert!(app.results.rows.is_empty() && app.studio.guide.is_none());
    assert!(rx.try_recv().is_err());
}
