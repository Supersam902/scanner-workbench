use super::*;
use crate::adapter::DiagnosticResponse;
use buffer::Batch;
use instruments::Series;

#[derive(Default)]
pub(super) struct EngineHistory {
    starts: BTreeMap<u32, Warmup>,
    monitors: BTreeMap<(u32, String), VecDeque<Stamped>>,
}
#[derive(Default)]
struct Warmup {
    points: Vec<StartSample>,
    closed: bool,
    segment: u64,
    until_ms: Option<u64>,
    last_runtime: Option<f64>,
}
struct StartSample {
    at: u64,
    seconds: f64,
    rpm: f64,
    coolant: f64,
    intake: f64,
    trim: Option<f64>,
    volts: Option<f64>,
}
impl Warmup {
    fn add(&mut self, ecu: u32, b: &Batch) {
        let Ok([seconds, rpm, coolant, intake]) = b.aligned(ecu, [31, 12, 5, 15]) else {
            return;
        };
        // The ECU counter can freeze or lag. Use the poll's recorded time
        // as an independent upper bound, including after a pause or gap.
        // A stop or a lower runtime can identify a fresh start.
        if rpm == 0. {
            self.closed = true;
            self.until_ms = None;
            self.last_runtime = None;
            return;
        }
        if self
            .last_runtime
            .replace(seconds)
            .is_some_and(|previous| seconds < previous)
        {
            self.closed = true;
            self.until_ms = None;
        }
        if seconds > 300. || self.until_ms.is_some_and(|end| b.at > end) {
            self.closed = true;
            return;
        }
        if self.points.is_empty() || self.closed {
            if seconds > 30. {
                self.closed = true;
                return;
            }
            self.until_ms
                .get_or_insert_with(|| b.at.saturating_add(((300. - seconds) * 1000.) as u64));
            self.points.clear();
            self.segment = b.segment;
            self.closed = false;
        }
        if self.segment != b.segment || self.points.len() >= 1501 {
            self.closed = true;
            return;
        }
        if self
            .points
            .last()
            .is_some_and(|p| b.at <= p.at || b.at - p.at > 10000)
        {
            self.closed = true;
            return;
        }
        let optional = |pid| b.aligned(ecu, [31, 12, 5, 15, pid]).ok().map(|a| a[4]);
        self.points.push(StartSample {
            at: b.at,
            seconds,
            rpm,
            coolant,
            intake,
            trim: optional(6),
            volts: optional(66),
        });
    }
    fn show(&self, ui: &mut Ui, units: Units) {
        let (Some(a), Some(z)) = (self.points.first(), self.points.last()) else {
            caption(
                ui,
                "No qualifying starting window. Requires 011F within 30 seconds of start plus positive RPM, coolant and intake temperature.",
            );
            return;
        };
        let unit = units.temperature.label();
        let temp = |n: f64| units.conversion("celsius").apply(n).unwrap_or(n);
        ui.heading(format!(
            "Engine runtime {:.0} – {:.0} s · {} samples",
            a.seconds,
            z.seconds,
            self.points.len()
        ));
        ui.label(format!("First coolant {:.1} {unit}   ·   First intake {:.1} {unit}   ·   Difference {:+.1} {unit}",temp(a.coolant),temp(a.intake),temp(a.coolant)-temp(a.intake)));
        ui.label(format!(
            "Latest coolant {:.1} {unit}  ·  Change {:+.1} {unit}   ·   RPM {:.0} to {:.0}",
            temp(z.coolant),
            temp(z.coolant) - temp(a.coolant),
            a.rpm,
            z.rpm
        ));
        caption(
            ui,
            if self.closed {
                "Completed or interrupted segment. A new start requires a fresh early runtime."
            } else {
                "Showing recorded history. Low runtime alone does not prove a cold soak."
            },
        );
        let mut lines = Vec::new();
        for (index, (name, unit)) in [
            ("Coolant", unit),
            ("Intake", unit),
            ("Speed", "RPM"),
            ("STFT 1", "%"),
            ("ECU voltage", "V"),
        ]
        .into_iter()
        .enumerate()
        {
            let points = self
                .points
                .iter()
                .map(|p| GraphPoint {
                    at_ms: p.at,
                    value: match index {
                        0 => Some(temp(p.coolant)),
                        1 => Some(temp(p.intake)),
                        2 => Some(p.rpm),
                        3 => p.trim,
                        _ => p.volts,
                    },
                })
                .collect();
            let line = Series {
                points,
                label: name.into(),
                unit: unit.into(),
                ..Default::default()
            };
            if line.span().is_some() {
                lines.push(line);
            } else {
                caption(ui, &format!("Missing · {name}"));
            }
        }
        instruments::plot(ui, &lines.iter().collect::<Vec<_>>(), false);
    }
}

fn cylinder(r: &Reading) -> Option<u8> {
    monitor_id(r)
        .filter(|m| (0xa2..=0xb1).contains(m))
        .map(|m| m - 0xa1)
}
pub(super) fn verified_monitor(row: &Reading) -> Option<Reading> {
    let mid = monitor_id(row)?;
    let raw = decode_hex(&row.raw).ok()?;
    let reply = DiagnosticResponse::new(row.source, raw);
    let query = Query {
        bytes: vec![6, mid],
        name: String::new(),
        target: None,
        signals: vec![],
        verified: false,
    };
    let decoded = diagnostics::monitor_rows(&query, &reply)
        .ok()?
        .into_iter()
        .find(|x| x.name == row.name)?;
    if decoded.numeric != row.numeric || decoded.unit != row.unit || decoded.status != row.status {
        return None;
    }
    Some(decoded)
}
impl EngineHistory {
    pub(super) fn cycle(&mut self, b: &Batch) {
        for id in b.ecus() {
            if self.starts.len() < 16 || self.starts.contains_key(&id) {
                self.starts.entry(id).or_default().add(id, b);
            }
        }
    }
    pub(super) fn pause(&mut self) {
        for s in self.starts.values_mut() {
            s.closed = true;
        }
    }
    pub(super) fn record(&mut self, s: &Sample) {
        for r in &s.rows {
            let Some(id) = r.source else {
                continue;
            };
            if cylinder(r).is_none() || !r.name.starts_with("MID ") {
                continue;
            }
            let key = (id, r.name.clone());
            if self.monitors.len() >= 256 && !self.monitors.contains_key(&key) {
                continue;
            }
            let history = self.monitors.entry(key).or_default();
            if let Some(d) = verified_monitor(r) {
                history.push_back(Stamped {
                    reading: d,
                    at_ms: s.at_ms,
                });
                while history.len() > 12 {
                    history.pop_front();
                }
            } else {
                history.clear();
            }
        }
    }
}
impl Workbench {
    pub(super) fn cold_page(&mut self, ui: &mut Ui) {
        ui.heading("Cold-start review · Experiment");
        caption(
            ui,
            "Start a live capture near startup. Only paired readings in the first five minutes with a common ECU and ≤100 ms skew are used. Verify the soak and ambient conditions separately.",
        );
        self.lab_controls(ui, &[5, 15, 12, 31, 6, 66]);
        if let Some(id) =
            self.pick_ecu(ui, self.studio.feed.engine.starts.keys().copied().collect())
        {
            self.studio.feed.engine.starts[&id].show(ui, self.unit_preferences());
        } else {
            caption(
                ui,
                "Waiting for timed RPM, runtime, coolant and intake temperature.",
            );
        }
    }
    pub(super) fn misfire_page(&mut self, ui: &mut Ui) {
        ui.heading("Cylinder monitor history · Experiment");
        caption(
            ui,
            "Stored Mode 06 tests by cylinder, ECU and test ID. Counts and limits refer to the ECU test period. A missing test cannot establish zero misfires.",
        );
        if ui.button("Open monitor tests").clicked() {
            self.page = Page::MonitorTests;
        }
        if self.playback.is_some() {
            self.replay_timeline(ui, "misfire-replay");
        }
        let units = self.unit_preferences();
        let mut found = 0;
        for v in self.results.rows.values() {
            let s = &v.latest;
            let r = &s.reading;
            let Some(num) = cylinder(r) else {
                continue;
            };
            found += 1;
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!(
                        "Cylinder {num} · ECU {} · {}",
                        ecu_label(r.source),
                        r.name
                    ));
                    if self.results.evidence_issue(s).is_some() {
                        ui.colored_label(AMBER, "Historical or refresh failed");
                        return;
                    }
                    let Some(decoded) = r.source.and_then(|_| verified_monitor(r)) else {
                        ui.colored_label(AMBER, "Unverified monitor record");
                        return;
                    };
                    let shown = units.reading(&decoded);
                    ui.colored_label(
                        if shown.status == "FAIL" { AMBER } else { INK },
                        &shown.status,
                    );
                    ui.label(format!("{} {}", shown.value, unit_label(&shown.unit)));
                });
                if let Some(id) = r.source
                    && let Some(rows) = self.studio.feed.engine.monitors.get(&(id, r.name.clone()))
                {
                    let mut points = Vec::new();
                    for previous in rows.iter().rev() {
                        let data = &previous.reading;
                        if data.unit != r.unit || !matches!(data.status.as_str(), "PASS" | "FAIL") {
                            break;
                        }
                        if let Some(n) = data
                            .numeric
                            .and_then(|n| units.conversion(&data.unit).apply(n))
                        {
                            points.push(n);
                        }
                    }
                    points.reverse();
                    if points.len() >= 2
                        && self.results.evidence_issue(s).is_none()
                        && rows.back().is_some_and(|v| v.at_ms == s.at_ms)
                    {
                        let u = units.conversion(&r.unit);
                        ui.label(format!(
                            "Recent results · {} {}",
                            points
                                .iter()
                                .map(|n| format!("{n:.2}"))
                                .collect::<Vec<_>>()
                                .join(" → "),
                            u.unit(unit_label(&r.unit))
                        ));
                        caption(
                            ui,
                            "Test windows may differ. A change does not establish a misfire rate.",
                        );
                    }
                }
                ui.collapsing(
                    format!("Raw {:02X} · {} · {}", num, ecu_label(r.source), r.name),
                    |ui| {
                        ui.monospace(&r.raw);
                    },
                );
            });
        }
        if found == 0 {
            caption(
                ui,
                "No decoded cylinder records. Read supported monitors where available.",
            );
        }
        for f in self
            .results
            .failures
            .values()
            .filter(|s| cylinder(&s.reading).is_some())
        {
            ui.colored_label(
                AMBER,
                format!(
                    "ECU {} · {} · {}",
                    ecu_label(f.reading.source),
                    f.reading.request,
                    f.reading.status
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ECU, frame, offline, render};
    use super::*;
    fn start(i: u64, secs: u8, temp: u8) -> Sample {
        frame(
            i,
            1000 + i * 1000,
            &[
                (31, &[0, secs]),
                (5, &[temp]),
                (15, &[60]),
                (12, &[0x10, 0x00]),
                (6, &[130]),
            ],
        )
    }
    #[test]
    fn cold_start_tracks_early_runtime_only_and_restarts_on_counter_reset() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(tmp.path());
        app.studio.feed.observe(&start(1, 100, 108));
        assert!(app.studio.feed.engine.starts[&ECU].points.is_empty());
        for i in 2..=5 {
            app.studio.feed.observe(&start(i, i as u8, 60 + i as u8));
        }
        let trace = &app.studio.feed.engine.starts[&ECU];
        assert_eq!(trace.points.len(), 4);
        assert_eq!(trace.points[0].coolant, 22.);
        assert_eq!(trace.points[0].intake, 20.);
        app.studio.view = View::Start;
        let labels = render(&mut app, Page::Studio);
        assert!(
            labels
                .iter()
                .any(|s| s.contains("71.6 °F") && s.contains("68.0 °F")),
            "{labels:?}"
        );
        app.studio.feed.observe(&start(6, 1, 100));
        assert_eq!(app.studio.feed.engine.starts[&ECU].points.len(), 1);
        app.studio.feed.interrupt();
        app.studio.feed.observe(&start(7, 55, 90));
        assert_eq!(app.studio.feed.engine.starts[&ECU].points.len(), 1);
        assert!(app.studio.feed.engine.starts[&ECU].closed);
    }
    #[test]
    fn cold_start_frozen_runtime_stops_at_the_recorded_five_minute_limit() {
        let mut feed = Feed::default();
        // Starting at 10 seconds allows 290 more seconds (291 points inclusive).
        for i in 1..=296 {
            feed.observe(&start(i, 10, 90));
        }
        let trace = &feed.engine.starts[&ECU];
        assert!(trace.closed);
        assert_eq!(trace.points.len(), 291);
        assert_eq!(
            trace.points.last().unwrap().at - trace.points[0].at,
            290_000
        );
        feed.interrupt();
        feed.observe(&start(297, 10, 90));
        assert_eq!(feed.engine.starts[&ECU].points.len(), 291);
        assert!(feed.engine.starts[&ECU].closed);
        feed.observe(&start(298, 1, 85));
        assert_eq!(feed.engine.starts[&ECU].points.len(), 1);
        assert!(!feed.engine.starts[&ECU].closed);
    }

    #[test]
    fn cold_start_pause_does_not_extend_a_frozen_counter() {
        let mut feed = Feed::default();
        feed.observe(&start(1, 30, 60));
        feed.interrupt();
        feed.observe(&start(270, 30, 60));
        feed.observe(&start(271, 30, 61));
        feed.observe(&start(272, 30, 62));
        let trace = &feed.engine.starts[&ECU];
        assert!(trace.closed);
        assert_eq!(trace.points.len(), 2);
        assert_eq!(trace.points.last().unwrap().at, 272_000);
        // A verified engine stop allows another start even at the same runtime.
        feed.observe(&frame(
            273,
            274_000,
            &[(31, &[0, 30]), (5, &[65]), (15, &[60]), (12, &[0, 0])],
        ));
        feed.observe(&start(274, 30, 70));
        assert_eq!(feed.engine.starts[&ECU].points.len(), 1);
        assert!(!feed.engine.starts[&ECU].closed);
    }
    fn monitor(n: u8, scale: u8) -> Reading {
        let reply =
            DiagnosticResponse::new(Some(ECU), vec![0x46, 0xa2, 11, scale, 0, n, 0, 0, 0, 10]);
        let q = Query {
            bytes: vec![6, 0xa2],
            target: None,
            signals: vec![],
            verified: false,
            name: "Test".into(),
        };
        diagnostics::monitor_rows(&q, &reply).unwrap().remove(0)
    }
    #[test]
    fn cylinder_trends_require_valid_tids_and_scale_and_are_revoked_after_clear() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(tmp.path());
        app.studio.view = View::Misfire;
        for i in [2, 15] {
            app.apply_sample(Sample {
                at_ms: app.now(),
                rows: vec![monitor(i, 0x24)],
                ..Default::default()
            });
        }
        let view = render(&mut app, Page::Studio);
        assert!(view.iter().any(|s| s.contains("Cylinder 1")), "{view:?}");
        assert!(view.iter().any(|s| s.contains("2.00 → 15.00 count")));
        assert!(view.iter().any(|s| s == "FAIL"));
        let mut forged = monitor(2, 0x24);
        forged.numeric = Some(1.);
        assert!(verified_monitor(&forged).is_none());
        app.apply_sample(Sample {
            at_ms: app.now(),
            rows: vec![monitor(15, 0xff)],
            ..Default::default()
        });
        let view = render(&mut app, Page::Studio);
        assert!(!view.iter().any(|s| s.contains("Recent results")));
        app.apply_sample(Sample {
            at_ms: app.now(),
            clear_requested: true,
            ..Default::default()
        });
        assert!(app.studio.feed.engine.monitors.is_empty());
    }
}
