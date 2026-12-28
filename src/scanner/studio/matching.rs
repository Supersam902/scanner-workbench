//! Passive comparison of the current, verified freeze frame with complete
//! live polls. All matching is in native units, all presentation uses the profile.
use super::*;
use crate::adapter::DiagnosticResponse;
use freeze_frames::{Frames, trigger_code};

const N: usize = 8;
// Each step is one adjustable unit of distance, never a diagnostic threshold.
const FIELDS: [(u8, &str, &str, f64); N] = [
    (12, "Engine speed", "rpm", 100.),
    (4, "Engine load", "percent", 1.),
    (13, "Speed", "kilometersPerHour", 1.),
    (5, "Coolant", "celsius", 1.),
    (17, "Throttle", "percent", 1.),
    (11, "MAP", "kilopascal", 1.),
    (15, "Intake air", "celsius", 1.),
    (16, "Airflow", "gramsPerSecond", 1.),
];

struct Reference {
    code: String,
    ecu: u32,
    frame: u8,
    at: u64,
    values: [Option<f64>; N],
}

pub(super) struct Matching {
    // Results can retain older rows across vehicle edits. Require the
    // corresponding trigger in this session, even after changing back.
    triggers: BTreeMap<(u32, u8), u64>,
    selected: [bool; N],
    steps: [f64; N],
    cached: Option<(Key, Search)>,
}

impl Default for Matching {
    fn default() -> Self {
        Self {
            triggers: BTreeMap::new(),
            selected: [true, true, true, false, false, false, false, false],
            steps: FIELDS.map(|f| f.3),
            cached: None,
        }
    }
}

fn request(pid: u8, frame: Option<u8>) -> Option<Query> {
    let mut q = if pid == 2 {
        Query {
            bytes: vec![1, 2],
            target: None,
            name: String::new(),
            signals: vec![],
            verified: false,
        }
    } else {
        generic_catalog()
            .iter()
            .find(|q| q.bytes == [1, pid] && q.target.is_none())?
            .clone()
    };
    if let Some(frame) = frame {
        q.bytes = vec![2, pid, frame];
    }
    Some(q)
}

// Check both the original bytes and decoded value. A numeric PID label in
// an old, edited or imported capture is insufficient on its own.
fn verified(row: &Reading, pid: u8, frame: Option<u8>) -> bool {
    if row.status != "ECU responded" || unavailable(row) || row.is_signal_failure() {
        return false;
    }
    let width = if matches!(pid, 2 | 12 | 16) { 2 } else { 1 };
    if row.raw.len() != 2 * (2 + usize::from(frame.is_some()) + width) {
        return false;
    }
    let Some(q) = request(pid, frame) else {
        return false;
    };
    let Ok(bytes) = decode_hex(&row.raw) else {
        return false;
    };
    let reply = DiagnosticResponse::new(row.source, bytes);
    diagnostics::decode(&q, &reply, true).is_ok_and(|rows| {
        rows.iter().any(|r| {
            let same_value = match (r.numeric, row.numeric) {
                (Some(a), Some(b)) => (a - b).abs() <= 2. * f64::EPSILON * a.abs().max(1.),
                (None, None) => true,
                _ => false,
            };
            r.name == row.name
                && r.value == row.value
                && r.request == row.request
                && r.unit == row.unit
                && same_value
        })
    })
}

impl Matching {
    pub(super) fn observe(&mut self, s: &Sample) {
        if s.clear_requested || s.rows.iter().any(|r| r.request == "04") {
            *self = Self::default();
            return;
        }
        let mut seen = BTreeSet::new();
        for r in &s.rows {
            let Some(frame) = r.freeze_frame_number() else {
                continue;
            };
            self.cached = None;
            if !r.request.starts_with("0202") {
                continue;
            }
            let Some(ecu) = r.source.filter(|id| *id <= 0x1fff_ffff) else {
                self.triggers.retain(|&(_, n), _| n != frame);
                continue;
            };
            let key = (ecu, frame);
            self.triggers.remove(&key);
            if seen.insert(key)
                && s.live_poll.is_none()
                && trigger_code(r).is_some()
                && verified(r, 2, Some(frame))
            {
                self.triggers.insert(key, s.at_ms);
            }
        }
    }

    fn reference(
        &self,
        results: &Results,
        ecu: u32,
        number: u8,
        now: u64,
    ) -> Result<Reference, &'static str> {
        let frames = Frames::from_results(results);
        let Some(frame) = frames.by_ecu.get(&(Some(ecu), number)) else {
            return Err("No freeze frame for the selected ECU.");
        };
        let trigger = frame
            .trigger
            .ok_or("Frame trigger missing or unavailable.")?;
        if trigger.reading.no_freeze_frame() {
            return Err("The ECU reported no stored frame.");
        }
        if self.triggers.get(&(ecu, number)) != Some(&trigger.at_ms)
            || results.evidence_issue(trigger).is_some()
            || trigger.at_ms > now
        {
            return Err("Frame trigger unverified or from an earlier session. Use a fresh frame.");
        }
        let code = trigger_code(&trigger.reading).ok_or("Frame trigger is not a valid code.")?;
        if frames
            .discovery
            .iter()
            .any(|(n, t)| *n == number && t.at_ms >= trigger.at_ms && unavailable(&t.reading))
        {
            return Err("Freeze-frame PID discovery was incomplete.");
        }
        let values = FIELDS.map(|(pid, _, unit, _)| {
            let req = format!("02{pid:02X}{number:02X}");
            let mut rows = frame
                .readings
                .iter()
                .filter(|v| v.reading.request == req && v.at_ms >= trigger.at_ms);
            let v = rows.next()?;
            if rows.next().is_some()
                || v.at_ms > now
                || results.evidence_issue(v).is_some()
                || v.reading.unit != unit
                || !verified(&v.reading, pid, Some(number))
            {
                return None;
            }
            v.reading.numeric
        });
        if values[0].is_none() {
            return Err("A current, verified frame RPM reading is required.");
        }
        Ok(Reference {
            code: code.into(),
            ecu,
            frame: number,
            at: trigger.at_ms,
            values,
        })
    }
}

#[derive(PartialEq)]
struct Key {
    ecu: u32,
    frame: u8,
    trigger: u64,
    values: [Option<f64>; N],
    steps: [f64; N],
    selected: [bool; N],
    end: u64,
    count: usize,
    replay: bool,
}

struct Point {
    at: u64,
    cursor: u64,
    values: [Option<f64>; N],
    distance: f64,
    skew: u64,
}
#[derive(Default)]
struct Search {
    used: usize,
    excluded: usize,
    best: Option<Point>,
}
impl Search {
    fn include(&mut self, key: &Key, samples: &[Sample], now: u64) {
        let Some(hit) = candidate(key, samples, now) else {
            self.excluded += 1;
            return;
        };
        self.used += 1;
        if self
            .best
            .as_ref()
            .is_none_or(|p| hit.distance <= p.distance)
        {
            self.best = Some(hit);
        }
    }
    // Search the prefix only. A gap, an abandoned poll, a clear or a
    // nonmonotonic worker timestamp cannot supply a partial comparison.
    fn replay(key: &Key, recording: &Capture, now: u64) -> Self {
        let mut result = Self::default();
        let mut start = 0;
        let mut last_id = None;
        let mut current = None;
        // The recording boundary is inclusive. Distinct completed polls
        // must advance worker time, as Feed::observe requires for traces.
        let mut earliest = recording.started_ms;
        let mut latest_completed_ms = 0;
        for (i, s) in recording
            .samples
            .iter()
            .take_while(|s| s.at_ms <= now)
            .enumerate()
        {
            if s.clear_requested || s.rows.iter().any(|r| r.request == "04") {
                result = Self::default();
                earliest = s.at_ms;
                latest_completed_ms = 0;
            }
            let Some(poll) = s.live_poll else {
                if let Some(id) = current.take() {
                    last_id = Some(id);
                }
                continue;
            };
            if current != Some(poll.id) {
                if let Some(id) = current.take() {
                    last_id = Some(id);
                }
                current = Some(poll.id);
                start = i;
            }
            if poll.finished {
                if last_id.is_none_or(|prior| poll.id > prior)
                    && recording.samples[start].live_poll.is_some_and(|p| {
                        p.received_ms >= earliest
                            && p.received_ms > latest_completed_ms
                            && p.received_ms <= poll.received_ms
                            && poll.received_ms <= s.at_ms
                    })
                {
                    result.include(key, &recording.samples[start..=i], now);
                    latest_completed_ms = poll.received_ms;
                } else {
                    result.excluded += 1;
                }
                last_id = Some(last_id.unwrap_or(0).max(poll.id));
                current = None;
            }
        }
        result
    }
}

fn candidate(key: &Key, samples: &[Sample], now: u64) -> Option<Point> {
    let last = samples.last()?;
    let id = last.live_poll?.id;
    let mut values = [None; N];
    let (mut first, mut at, mut prev) = (u64::MAX, 0, 0);
    for (i, s) in samples.iter().enumerate() {
        let p = s.live_poll?;
        if p.id != id
            || p.finished != (i + 1 == samples.len())
            || s.graph_break
            || s.clear_requested
            || p.received_ms == 0
            || p.received_ms < prev
            || p.received_ms > s.at_ms
            || s.at_ms > now
        {
            return None;
        }
        prev = p.received_ms;
        for r in &s.rows {
            if !r.request.starts_with("01") {
                return None;
            }
            if r.source.is_some_and(|src| src != key.ecu) {
                continue;
            }
            let Some(pid) = r
                .request
                .get(2..)
                .filter(|s| s.len() == 2)
                .and_then(|s| u8::from_str_radix(s, 16).ok())
            else {
                continue;
            };
            let Some(n) = FIELDS.iter().position(|v| v.0 == pid) else {
                continue;
            };
            if !key.selected[n] {
                continue;
            }
            if r.source.is_none()
                || values[n].is_some()
                || !verified(r, pid, None)
                || r.unit != FIELDS[n].2
            {
                return None;
            }
            values[n] = Some(r.numeric?);
            first = first.min(p.received_ms);
            at = at.max(p.received_ms);
        }
    }
    if values[0].is_none() || at.saturating_sub(first) > 100 {
        return None;
    }
    let mut sum = 0.;
    let mut count = 0;
    for (i, selected) in key.selected.iter().enumerate() {
        if *selected {
            let d = (values[i]? - key.values[i]?) / key.steps[i];
            sum += d * d;
            count += 1;
        }
    }
    if count < 2 || !sum.is_finite() {
        return None;
    }
    Some(Point {
        at,
        cursor: last.at_ms,
        values,
        distance: (sum / f64::from(count)).sqrt(),
        skew: at - first,
    })
}

impl Workbench {
    pub(super) fn matching_page(&mut self, ui: &mut Ui) {
        ui.heading("Freeze-frame matching");
        caption(
            ui,
            "Find the closest observed conditions. Similar readings do not show that the fault recurred.",
        );
        let replay = self.playback.is_some();
        if replay {
            self.replay_timeline(ui, "frame_match_timeline");
            if self.replay_playing {
                caption(
                    ui,
                    "Pause playback to compare all completed polls through the cursor.",
                );
                return;
            }
        }
        if self.vin_conflict
            || self.air.mixed_identity
            || self.connecting
            || self.scanning_emissions
            || self.clearing
        {
            ui.colored_label(
                AMBER,
                "Waiting for a finished capture with a consistent vehicle identity.",
            );
            return;
        }
        let frames = Frames::from_results(&self.results);
        let keys: Vec<_> = frames
            .by_ecu
            .keys()
            .filter_map(|&(id, n)| id.map(|e| (e, n)))
            .collect();
        ui.horizontal_wrapped(|ui| {
            if ui.button("Freeze frame").clicked() {
                self.frame_ecu = self.studio.source;
                self.page = Page::FreezeFrame;
            }
            ui.label("Frame");
            for n in keys.iter().map(|&(_, n)| n).collect::<BTreeSet<_>>() {
                ui.selectable_value(&mut self.frame, n, n.to_string());
            }
        });
        if keys.is_empty() {
            caption(
                ui,
                "This session needs a freeze frame and timed live data from the same identified ECU.",
            );
            return;
        }
        let ids = keys
            .iter()
            .filter_map(|&(id, n)| (n == self.frame).then_some(id))
            .collect();
        let Some(ecu) = self.pick_ecu(ui, ids) else {
            caption(ui, "Choose a frame and its reporting ECU.");
            return;
        };
        let now = self.view_time();
        let reference = match self
            .studio
            .matching
            .reference(&self.results, ecu, self.frame, now)
        {
            Ok(r) => r,
            Err(text) => {
                ui.colored_label(AMBER, text);
                return;
            }
        };
        let units = self.unit_preferences();
        ui.strong(format!(
            "{}  ·  ECU {:X}  ·  Frame {} read {:.1} s ago",
            reference.code,
            reference.ecu,
            reference.frame,
            now.saturating_sub(reference.at) as f64 / 1000.
        ));
        caption(
            ui,
            "Choose RPM plus at least one other reading. The search ranks polls by the root mean square of differences divided by the steps below. A larger step reduces that field’s weight. Steps are search settings only.",
        );
        let m = &mut self.studio.matching;
        let mut selected = [false; N];
        let mut fields = Vec::new();
        egui::Grid::new("match_fields")
            .striped(true)
            .show(ui, |ui| {
                for heading in ["Use", "PID", "Frame value", "Search step"] {
                    ui.strong(heading);
                }
                ui.end_row();
                for (i, &(pid, label, raw, _)) in FIELDS.iter().enumerate() {
                    let Some(v) = reference.values[i] else {
                        ui.weak(label);
                        ui.weak(format!("{pid:02X}"));
                        ui.weak("Missing or unverified");
                        ui.weak("—");
                        ui.end_row();
                        continue;
                    };
                    let conv = units.conversion(raw);
                    let unit = conv.unit(unit_label(raw));
                    ui.add_enabled(i != 0, egui::Checkbox::new(&mut m.selected[i], label));
                    ui.monospace(format!("{pid:02X}"));
                    ui.label(format!("{:.2} {unit}", conv.apply(v).unwrap()));
                    let factor = conv.apply(1.).unwrap() - conv.apply(0.).unwrap();
                    let mut step = m.steps[i] * factor;
                    if ui
                        .add_enabled(
                            m.selected[i],
                            egui::DragValue::new(&mut step)
                                .range(0.001..=100000.)
                                .speed(0.1)
                                .suffix(format!(" {unit}")),
                        )
                        .changed()
                    {
                        m.steps[i] = step / factor;
                    }
                    selected[i] = m.selected[i];
                    if selected[i] {
                        fields.push(pid);
                    }
                    ui.end_row();
                }
            });
        if fields.len() < 2 {
            ui.colored_label(AMBER, "Select a second available frame reading to compare.");
            return;
        }
        if !replay {
            if ui
                .add_enabled(
                    self.connected && !self.live && !self.busy && !self.poll_in_flight,
                    egui::Button::new("Select these live inputs"),
                )
                .on_hover_text("Only reported PIDs are selected. Polling stays off.")
                .clicked()
            {
                self.select_study(&fields);
            }
            caption(
                ui,
                "Last completed segment, up to 60 s. Only complete same-ECU polls with the selected readings within 100 ms are eligible.",
            );
        } else {
            caption(
                ui,
                "Completed same-ECU polls through the cursor after the most recent clear. Selected readings must be within 100 ms.",
            );
        }
        let batches = &self.studio.feed.window.batches;
        let (end, count) = if replay {
            (self.replay_at, self.replay_index)
        } else {
            (
                batches
                    .back()
                    .map_or(0, |b| b.samples.last().map_or(0, |s| s.at_ms))
                    .min(now),
                batches.len(),
            )
        };
        let m = &mut self.studio.matching;
        let key = Key {
            ecu,
            frame: self.frame,
            trigger: reference.at,
            values: reference.values,
            steps: m.steps,
            selected,
            end,
            count,
            replay,
        };
        if m.cached.as_ref().is_none_or(|(old, _)| old != &key) {
            let search = if let Some(c) = &self.playback {
                Search::replay(&key, c, now)
            } else {
                let mut r = Search::default();
                for b in batches {
                    r.include(&key, &b.samples, now);
                }
                r
            };
            m.cached = Some((key, search));
        }
        let (_, result) = m.cached.as_ref().unwrap();
        ui.label(format!(
            "{} comparable polls  ·  {} excluded",
            result.used, result.excluded
        ));
        let Some(hit) = &result.best else {
            caption(
                ui,
                "No comparable poll. Check missing inputs, failed or duplicate replies, timing, ECU and selected fields.",
            );
            return;
        };
        let mut jump = None;
        card(ui, |ui| {
            ui.colored_label(
                ACCENT,
                format!(
                    "Closest observation  ·  {:.2} steps  ·  {:.2} s ago  ·  {} ms spread",
                    hit.distance,
                    now.saturating_sub(hit.at) as f64 / 1000.,
                    hit.skew
                ),
            );
            egui::Grid::new("freeze_match_result")
                .striped(true)
                .show(ui, |ui| {
                    for h in ["Signal", "Freeze frame", "Observed", "Difference", "Unit"] {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for (i, &(_, label, raw, _)) in FIELDS.iter().enumerate() {
                        if let (Some(a), Some(b)) = (reference.values[i], hit.values[i]) {
                            let conv = units.conversion(raw);
                            let x = conv.apply(a).unwrap();
                            let y = conv.apply(b).unwrap();
                            ui.label(label);
                            ui.label(format!("{x:.2}"));
                            ui.label(format!("{y:.2}"));
                            ui.label(format!("{:+.2}", y - x));
                            ui.label(conv.unit(unit_label(raw)));
                            ui.end_row();
                        }
                    }
                });
            if let Some(recording) = &self.playback
                && ui
                    .button(format!(
                        "View readings at +{:.3} s",
                        hit.cursor.saturating_sub(recording.started_ms) as f64 / 1000.
                    ))
                    .clicked()
            {
                jump = Some(hit.cursor);
            }
        });
        if let Some(at) = jump {
            self.replay_playing = false;
            self.seek_replay(at);
            self.page = Page::Live;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ECU, base, frame, offline, render};
    use super::*;

    fn frozen(pid: u8, number: u8, bytes: &[u8]) -> Reading {
        let q = request(pid, Some(number)).unwrap();
        let mut payload = vec![0x42, pid, number];
        payload.extend(bytes);
        diagnostics::decode(&q, &DiagnosticResponse::new(Some(ECU), payload), true)
            .unwrap()
            .remove(0)
    }
    fn image(ms: u64) -> Sample {
        Sample {
            at_ms: ms,
            rows: vec![
                frozen(2, 0, &[4, 0x20]),
                frozen(12, 0, &[0x1c, 0x20]),
                frozen(4, 0, &[100]),
                frozen(13, 0, &[50]),
            ],
            ..Default::default()
        }
    }
    fn key() -> Key {
        Key {
            ecu: ECU,
            trigger: 100,
            frame: 0,
            selected: [true, true, false, false, false, false, false, false],
            values: [
                Some(1800.),
                Some(100. * 100. / 255.),
                None,
                None,
                None,
                None,
                None,
                None,
            ],
            steps: FIELDS.map(|f| f.3),
            end: 2000,
            count: 1,
            replay: false,
        }
    }

    #[test]
    fn matches_only_fresh_trigger_and_rows_for_the_same_vehicle() {
        let mut m = Matching::default();
        let mut results = Results::default();
        let s = image(100);
        results.apply(&s);
        assert!(m.reference(&results, ECU, 0, 200).is_err());
        m.observe(&s);
        let r = m.reference(&results, ECU, 0, 200).unwrap();
        assert_eq!(r.code, "P0420");
        assert_eq!(r.values[0], Some(1800.));
        assert!(m.reference(&results, ECU + 1, 0, 200).is_err());
        assert!(m.reference(&results, ECU, 1, 200).is_err());
        assert!(m.reference(&results, ECU, 0, 99).is_err());
        let mut refresh = image(150);
        refresh.rows.truncate(1);
        m.observe(&refresh);
        results.apply(&refresh);
        assert!(
            m.reference(&results, ECU, 0, 200).is_err(),
            "Old readings cannot seed a refreshed frame"
        );
        let s = image(160);
        m.observe(&s);
        results.apply(&s);
        let clear = Sample {
            at_ms: 170,
            clear_requested: true,
            ..Default::default()
        };
        m.observe(&clear);
        results.apply(&clear);
        assert!(m.reference(&results, ECU, 0, 200).is_err());
    }
    #[test]
    fn invalid_trigger_failed_refresh_and_edited_frame_rpm_are_ineligible() {
        for i in 0..5 {
            let mut m = Matching::default();
            let mut results = Results::default();
            let mut s = image(100);
            match i {
                0 => s.rows[0] = frozen(2, 0, &[0, 0]),
                1 => s.rows[0].value = "P0301".into(),
                2 => s.rows[1].numeric = Some(900.),
                3 => s.rows.push(frozen(2, 0, &[3, 1])),
                _ => {}
            };
            m.observe(&s);
            results.apply(&s);
            if i == 4 {
                s.rows.truncate(1);
                s.rows[0].value = "Unavailable".into();
                s.at_ms = 110;
                m.observe(&s);
                results.apply(&s);
            }
            assert!(m.reference(&results, ECU, 0, 120).is_err(), "case {i}");
        }
    }
    #[test]
    fn closest_poll_rejects_partial_mixed_duplicate_failed_and_future_evidence() {
        let mut k = key();
        let sample = base(1, 200);
        let good = candidate(&k, std::slice::from_ref(&sample), 200).unwrap();
        assert!(good.distance < 1e-8);
        for i in 0..7 {
            let mut s = sample.clone();
            match i {
                0 => s.rows[0].source = Some(ECU + 1),
                1 => s.live_poll.as_mut().unwrap().finished = false,
                2 => s.rows.push(s.rows[0].clone()),
                3 => s.rows[0].value = "Unavailable".into(),
                4 => s.rows[0].unit = "rpm".into(),
                5 => s.at_ms = 201,
                _ => s.live_poll.as_mut().unwrap().received_ms = 0,
            }
            assert!(candidate(&k, &[s], 200).is_none(), "case {i}");
        }
        k.selected[1] = false;
        assert!(candidate(&k, &[sample], 200).is_none());
    }
    #[test]
    fn match_window_stops_at_one_hundred_ms_and_uses_worker_time() {
        let mut a = frame(1, 1000, &[(12, &[0x1c, 0x20])]);
        a.live_poll.as_mut().unwrap().finished = false;
        for (delay, valid) in [(100, true), (101, false)] {
            let mut b = frame(1, 1000 + delay, &[(4, &[100])]);
            b.at_ms += 80;
            let hit = candidate(&key(), &[a.clone(), b], 1200);
            assert_eq!(hit.is_some(), valid);
            if let Some(hit) = hit {
                assert_eq!((hit.skew, hit.at, hit.cursor), (100, 1100, 1180));
            }
        }
    }
    #[test]
    fn replay_requires_strict_worker_time_between_distinct_completed_polls() {
        let mut capture = Capture::new(Vehicle::default(), true, 1000);
        // First observation is at the recording boundary. The two exact
        // matches arrive later at the UI but reuse the prior worker time.
        let first = frame(1, 1000, &[(4, &[120]), (12, &[0x1c, 0x20])]);
        let mut tied = base(2, 1000);
        tied.at_ms = 1001;
        let mut split = frame(3, 1000, &[(12, &[0x1c, 0x20])]);
        split.at_ms = 1002;
        split.live_poll.as_mut().unwrap().finished = false;
        capture.samples = vec![first, tied, split, frame(3, 1010, &[(4, &[100])])];
        let result = Search::replay(&key(), &capture, 1010);
        assert_eq!((result.used, result.excluded), (1, 2));
        assert_eq!(result.best.unwrap().cursor, 1000);
        capture.samples.push(base(4, 1020));
        let result = Search::replay(&key(), &capture, 1020);
        assert_eq!((result.used, result.excluded), (2, 2));
        assert_eq!(result.best.unwrap().cursor, 1020);
    }
    #[test]
    fn replay_accepts_tied_rows_within_one_poll_and_recovers_from_a_future_stamp() {
        let mut capture = Capture::new(Vehicle::default(), true, 1000);
        let mut a = frame(1, 1000, &[(12, &[0x1c, 0x20])]);
        a.live_poll.as_mut().unwrap().finished = false;
        let mut b = frame(1, 1000, &[(4, &[120])]);
        b.at_ms = 1001;
        let mut future = base(2, 9000);
        future.at_ms = 1002;
        capture.samples = vec![a, b, future, base(3, 1010)];
        let initial = Search::replay(&key(), &capture, 1001);
        assert_eq!(initial.used, 1);
        assert_eq!(initial.best.unwrap().skew, 0);
        let result = Search::replay(&key(), &capture, 1010);
        assert_eq!((result.used, result.excluded), (2, 1));
        assert_eq!(result.best.unwrap().cursor, 1010);
    }
    #[test]
    fn full_search_respects_playback_cursor_clear_and_worker_order() {
        let mut capture = Capture::new(Vehicle::default(), true, 10);
        capture.samples = vec![
            frame(1, 1000, &[(4, &[120]), (12, &[0x1c, 0x20])]),
            base(2, 2000),
            Sample {
                at_ms: 2100,
                clear_requested: true,
                ..Default::default()
            },
            frame(3, 2500, &[(4, &[110]), (12, &[0x1c, 0x20])]),
        ];
        let early = Search::replay(&key(), &capture, 1999);
        assert_eq!(early.used, 1);
        assert_eq!(early.best.unwrap().at, 1000);
        assert_eq!(
            Search::replay(&key(), &capture, 2000).best.unwrap().at,
            2000
        );
        assert_eq!(Search::replay(&key(), &capture, 2200).used, 0);
        assert_eq!(
            Search::replay(&key(), &capture, 2500).best.unwrap().at,
            2500
        );
    }
    #[test]
    fn matching_view_displays_converted_speed_and_never_requests_vehicle_data() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, inbox) = offline(dir.path());
        app.apply_sample(image(100));
        app.studio.feed.observe(&frame(
            1,
            200,
            &[(4, &[100]), (12, &[0x1c, 0x20]), (13, &[50])],
        ));
        app.studio.view = View::Match;
        let drawn = render(&mut app, Page::Studio);
        assert!(drawn.iter().any(|s| s.contains("P0420")), "{drawn:?}");
        assert!(drawn.iter().any(|s| s.contains("31.07 mph")), "{drawn:?}");
        assert!(
            drawn.iter().any(|s| s.contains("Closest observation")),
            "{drawn:?}"
        );
        assert!(inbox.try_recv().is_err());
    }
}
