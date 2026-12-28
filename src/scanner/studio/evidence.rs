use super::*;
use codes::Category;
use emissions_scan::{Check, State};
use readiness::{MonitorState, Period};

struct Evidence {
    active: bool,
    complete: bool,
    monitors_ready: bool,
    lines: Vec<String>,
    caveats: Vec<&'static str>,
}

impl Evidence {
    fn usable_for_pattern(&self) -> bool {
        self.complete && (!self.active || self.monitors_ready)
    }

    fn show_caveats(&self, ui: &mut Ui) {
        for message in &self.caveats {
            ui.colored_label(AMBER, *message);
        }
    }
}

fn current_reply(results: &Results, s: &Stamped) -> bool {
    results
        .emissions_scan
        .as_ref()
        .is_none_or(|scan| s.at_ms >= scan.started_ms)
        && results.evidence_issue(s).is_none()
        && !unavailable(&s.reading)
        && !s.reading.is_signal_failure()
        && s.reading.status == "ECU responded"
}

// An individual reply can still be worth reviewing if the rest of the scan
// was interrupted. Its presence alone never certifies a complete code sweep.
pub(super) fn current_code(results: &Results, s: &Stamped) -> bool {
    current_reply(results, s) && codes::verified_list(&s.reading)
}

pub(super) fn complete_codes(results: &Results, ecu: u32) -> bool {
    code_evidence(results, ecu).complete
}

fn code_evidence(results: &Results, ecu: u32) -> Evidence {
    let mut info = Evidence {
        active: false,
        complete: true,
        monitors_ready: false,
        lines: vec![],
        caveats: vec![],
    };
    let scan = results.emissions_scan.as_ref();
    let end = match scan.map(|s| s.state) {
        Some(State::Interrupted) => {
            info.caveats
                .push("Scan interrupted. Only individual replies are available.");
            None
        }
        Some(State::Running) => {
            info.caveats
                .push("Scan in progress. Other replies may still be missing.");
            None
        }
        // The automatic connection read has no start/finish markers. A mixture
        // of quick reads cannot prove all three lists came from one sweep.
        None => None,
        Some(State::Finished) => scan
            .filter(|s| {
                s.checks().all(|(check, result)| {
                    !matches!(
                        check,
                        Check::Readiness | Check::Stored | Check::Pending | Check::Permanent
                    ) || result.is_some()
                })
            })
            .and_then(|s| s.ended_ms.filter(|&end| end >= s.started_ms)),
    };
    let mut stored = None;
    for category in Category::ALL {
        let mut rows = results
            .rows
            .values()
            .map(|state| &state.latest)
            .filter(|s| s.reading.request == category.request() && s.reading.source == Some(ecu));
        let Some(value) = rows.next().filter(|s| current_code(results, s)) else {
            info.complete = false;
            info.lines
                .push(format!("{} · Unverified", category.label()));
            continue;
        };
        if rows.next().is_some() {
            info.complete = false;
            info.lines.push(format!("{} · Ambiguous", category.label()));
            continue;
        }
        if end.is_none_or(|end| value.at_ms > end) {
            info.complete = false;
        }
        let ids: Vec<_> = codes::identifiers(&value.reading.value).collect();
        if category == Category::Stored {
            stored = Some(ids.len());
        }
        info.active |= category != Category::Permanent && ids.contains(&"P0420");
        let summary = if ids.is_empty() {
            "None reported".to_string()
        } else {
            ids.join(", ")
        };
        info.lines.push(format!("{} · {summary}", category.label()));
    }

    // Count confirmed codes only. Pending and permanent entries do not
    // contribute to PID 01's count. Never borrow another ECU's readiness.
    let report = readiness::ecu_reports(results, Period::SinceClear)
        .into_iter()
        .find(|row| row.source == Some(ecu))
        .filter(|row| !row.historical && !row.refresh_failed)
        .filter(|row| {
            row.latest.is_some_and(|latest| {
                // A single good field cannot vouch for a failed sibling in a
                // recorded reply. Check the fields from that exact PID 01 reply.
                results
                    .rows
                    .values()
                    .map(|v| &v.latest)
                    .filter(|s| {
                        s.reading.source == Some(ecu)
                            && s.reading.request == "0101"
                            && s.at_ms == latest.at_ms
                            && s.reading.raw == latest.reading.raw
                    })
                    .all(|s| {
                        current_reply(results, s)
                            && (s.reading.name != "Number of DTCs stored in this ECU"
                                || s.reading.numeric.is_none_or(|n| {
                                    s.reading.value.parse::<u8>().ok().map(f64::from) == Some(n)
                                }))
                    })
            })
        });
    let count = report
        .as_ref()
        .and_then(|r| r.dtc_count)
        .and_then(|text| text.parse::<u8>().ok())
        .filter(|&n| n <= 127);
    match count {
        None => {
            info.complete = false;
            info.caveats
                .push("0101 stored-code count unavailable or unverified for this ECU.");
        }
        Some(n) => {
            info.lines.push(format!("0101 · {n} stored"));
            if stored.is_some_and(|actual| actual != usize::from(n)) {
                info.complete = false;
                info.caveats
                    .push("0101 stored-code count disagrees with the 03 list. Verify the scan.");
            }
        }
    }
    if !info.complete && scan.is_none_or(|s| s.state == State::Finished) {
        info.caveats.push("Cannot verify one complete code sweep. On Overview, choose Run emissions scan to refresh this ECU’s evidence.");
    }
    if info.active {
        let status = |name: &str| {
            report
                .as_ref()?
                .monitors
                .iter()
                .find(|m| m.name == name)
                .map(|m| m.state)
        };
        let catalyst = status("Catalyst monitoring");
        let oxygen = status("Oxygen sensor monitoring");
        let label = |state: Option<MonitorState>| state.map_or("Unknown", |s| s.completion_label());
        info.lines.push(format!(
            "Since clear · Catalyst {} · Oxygen sensor {}",
            label(catalyst),
            label(oxygen)
        ));
        info.monitors_ready = report.as_ref().is_some_and(|r| r.ignition == Some("Spark"))
            && catalyst == Some(MonitorState::Ready)
            && oxygen == Some(MonitorState::Ready);
        if !info.monitors_ready {
            info.caveats.push("P0420 pattern unavailable. Verify spark ignition and completed catalyst and oxygen sensor monitors since clear. The traces are still available to review.");
        }
    }
    info
}

impl Workbench {
    fn evidence_ecu(&mut self, ui: &mut Ui) -> Option<u32> {
        let ids = self
            .studio
            .feed
            .analysis
            .ecus()
            .chain(self.studio.feed.maps.keys().copied())
            .chain(
                self.results
                    .rows
                    .values()
                    .filter_map(|v| v.latest.reading.source),
            )
            .collect();
        let chosen = self.pick_ecu(ui, ids);
        if chosen != self.studio.feed.steady {
            self.studio.feed.steady = None;
        }
        chosen
    }
    pub(super) fn summary_page(&mut self, ui: &mut Ui) {
        ui.heading("Diagnostic dashboard");
        caption(
            ui,
            "Use these observations to choose the next check. Missing, incomplete and unsupported inputs cannot establish a healthy system.",
        );
        self.lab_controls(ui, &[]);
        let Some(id) = self.evidence_ecu(ui) else {
            caption(ui, "Start with a code scan or recorded session.");
            if ui.button("Review trouble codes").clicked() {
                self.page = Page::Codes;
            }
            return;
        };
        let evidence = code_evidence(&self.results, id);
        for line in &evidence.lines {
            ui.label(line);
        }
        evidence.show_caveats(ui);
        let feed = &self.studio.feed;
        let [oxygen, movement] = feed.analysis.review(
            id,
            evidence.active,
            evidence.usable_for_pattern(),
            feed.steady == Some(id),
        );
        let grid = self.air.table.grid(id, None);
        let airflow = grid.map_source.map_or_else(
            || "MAP unavailable · measured MAF may still be available".into(),
            |s| format!("MAP {} · {} accepted samples", s.label(), grid.accepted),
        );
        let count = self
            .results
            .rows
            .values()
            .filter(|v| {
                let r = &v.latest.reading;
                r.source == Some(id)
                    && monitor_id(r).is_some_and(|m| (0xa2..=0xb1).contains(&m))
                    && self.results.evidence_issue(&v.latest).is_none()
                    && matches!(r.status.as_str(), "PASS" | "FAIL")
                    && engine::verified_monitor(r).is_some()
            })
            .count();
        let misfire = if count > 0 {
            format!("{count} interpretable cylinder tests · check individual results")
        } else {
            "No verified cylinder tests".into()
        };
        let latest = feed.window.batches.back();
        if let Some(b) = latest {
            ui.label(format!(
                "Last completed segment · {:.1} s since final poll",
                self.view_time().saturating_sub(b.at) as f64 / 1000.
            ));
        }
        let trims = latest.and_then(|b| b.aligned(id, [6, 7]).ok()).map_or_else(
            || "No paired trims in latest poll".into(),
            |[s, l]| format!("B1 short {s:+.1}% · long {l:+.1}%"),
        );
        let volts = latest.and_then(|b| b.signal(id, 66)).map_or_else(
            || "No ECU voltage in latest poll".into(),
            |(_, n)| format!("{n:.2} V reported"),
        );
        let mut link = None;
        for (label, detail, v) in [
            ("Fuel trims", trims, Some(View::Trims)),
            ("Airflow", airflow, Some(View::Throttle)),
            ("Catalyst", oxygen, Some(View::Patterns)),
            ("Throttle", movement, Some(View::Patterns)),
            ("Misfires", misfire, Some(View::Misfire)),
            ("Voltage", volts, None),
        ] {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_sized([125., 30.], egui::Button::new(label))
                    .clicked()
                {
                    link = Some(v);
                }
                ui.colored_label(
                    if detail.starts_with("Review") {
                        AMBER
                    } else {
                        INK
                    },
                    detail,
                );
            });
        }
        match link {
            Some(Some(v)) => self.studio.view = v,
            Some(None) => {
                self.show_charging();
            }
            _ => {}
        }
        if ui.button("Review trouble codes").clicked() {
            self.page = Page::Codes;
        }
    }
    pub(super) fn patterns_page(&mut self, ui: &mut Ui) {
        ui.heading("Catalyst and response · Experiment");
        caption(
            ui,
            "Pattern checks use sampling heuristics, not manufacturer specifications. Verify actual sensor positions and compare the freeze frame and monitor results.",
        );
        if self.playback.is_none() {
            ui.horizontal_wrapped(|ui| {
                let ready = self.connected && !self.busy && !self.live && !self.poll_in_flight;
                if ui
                    .add_enabled(ready, egui::Button::new("Select P0420 inputs"))
                    .clicked()
                {
                    self.select_study(&[3, 5, 12, 0x24, 0x15, 6, 7]);
                    self.studio.feed.steady = None;
                }
                if ui
                    .add_enabled(ready, egui::Button::new("Select response inputs"))
                    .clicked()
                {
                    self.select_study(&[5, 12, 17, 0x49, 0x4c, 16, 11, 0x87]);
                    self.studio.feed.steady = None;
                }
                if ui.button("Monitor tests").clicked() {
                    self.page = Page::MonitorTests;
                }
            });
        }
        self.lab_controls(ui, &[]);
        if !self.connected || self.demo {
            ui.collapsing("Simulated example", data_analysis::show_example);
        }
        let Some(id) = self.evidence_ecu(ui) else {
            caption(ui, "Waiting for an identified ECU.");
            return;
        };
        let ev = code_evidence(&self.results, id);
        ui.label(ev.lines.join("   |   "));
        ev.show_caveats(ui);
        let mut stable = self.studio.feed.steady == Some(id);
        if ui
            .checkbox(
                &mut stable,
                "I verified a steady load during the recorded throttle change",
            )
            .changed()
        {
            self.studio.feed.steady = stable.then_some(id);
        }
        let feed = &self.studio.feed;
        if let Some(last) = feed.window.batches.back() {
            ui.label(format!(
                "Recorded segment · last sample {:.1} s ago",
                self.view_time().saturating_sub(last.at) as f64 / 1000.
            ));
        }
        feed.analysis
            .show(ui, id, ev.active, ev.usable_for_pattern(), stable);
        let units = self.unit_preferences();
        ui.add_space(6.);
        ui.strong("Measured response across the selected segment");
        caption(
            ui,
            "Compare simultaneous changes with RPM. Only pairs from the same ECU within 100 ms are included. A trend cannot isolate a fault.",
        );
        egui::Grid::new("rpm_pairs").striped(true).show(ui, |ui| {
            for h in ["Input", "Pairs", "First → last", "RPM change", "Elapsed"] {
                ui.strong(h);
            }
            ui.end_row();
            for (pid, name, unit) in [
                (73, "Pedal D", "percent"),
                (76, "Command", "percent"),
                (17, "Throttle", "percent"),
                (16, "MAF", "gramsPerSecond"),
                (11, "MAP 010B", "kilopascal"),
                (135, "MAP 0187", "kilopascal"),
                (6, "STFT 1", "percent"),
                (7, "LTFT 1", "percent"),
            ] {
                let mut data = Vec::new();
                for b in &feed.window.batches {
                    if pid == 135 {
                        if let Some((rpm, map, channel)) = b.paired_alternate(id) {
                            data.push((b.at, rpm, map, channel));
                        }
                    } else if let Ok([rpm, x]) = b.aligned(id, [12, pid]) {
                        data.push((b.at, rpm, x, 0));
                    }
                }
                ui.label(name);
                ui.label(data.len().to_string());
                if let (Some(a), Some(z)) = (data.first(), data.last())
                    && a.0 < z.0
                    && data.iter().all(|v| v.3 == a.3)
                {
                    let c = units.conversion(unit);
                    ui.label(format!(
                        "{:.2} → {:.2} {}",
                        c.apply(a.2).unwrap(),
                        c.apply(z.2).unwrap(),
                        c.unit(unit_label(unit))
                    ));
                    ui.label(format!("{:+.0}", z.1 - a.1));
                    ui.label(format!("{:.1} s", (z.0 - a.0) as f64 / 1000.));
                } else {
                    ui.small("Insufficient or mixed");
                }
                ui.end_row();
            }
        });
    }
}

impl buffer::Batch {
    fn paired_alternate(&self, id: u32) -> Option<(f64, f64, u8)> {
        let (at, rpm) = self.signal(id, 12)?;
        let mut found = None;
        for sample in &self.samples {
            for r in sample.rows.iter().filter(|r| r.source == Some(id)) {
                if r.request == "010B" {
                    return None;
                }
                if r.request != "0187" {
                    continue;
                }
                if !sample.map_0187_only.contains(&id)
                    || found.is_some()
                    || unavailable(r)
                    || r.is_signal_failure()
                    || r.status != "ECU responded"
                    || sample.live_poll?.received_ms.abs_diff(at) > 100
                {
                    return None;
                }
                let bytes = decode_hex(&r.raw).ok()?;
                let (name, n) = diagnostics::map_0187(&bytes).ok()?;
                if r.unit != "kilopascal" || n <= 0.0 || r.numeric != Some(n) || name != r.name {
                    return None;
                }
                found = Some((rpm, n, bytes[2]));
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::ECU;
    use super::*;
    use crate::adapter::DiagnosticResponse;

    fn decode(ecu: u32, bytes: &[u8], payload: &[u8]) -> Vec<Reading> {
        diagnostics::decode(
            &Query {
                bytes: bytes.to_vec(),
                target: None,
                name: "Synthetic".into(),
                signals: vec![],
                verified: false,
            },
            &DiagnosticResponse::new(Some(ecu), payload.to_vec()),
            true,
        )
        .unwrap()
    }
    fn lists(which: u8) -> Vec<Reading> {
        [3, 7, 10]
            .into_iter()
            .flat_map(|mode| {
                if mode == which {
                    decode(ECU, &[mode], &[0x40 + mode, 1, 4, 0x20])
                } else {
                    decode(ECU, &[mode], &[0x40 + mode, 0])
                }
            })
            .collect()
    }
    fn readiness_rows(ecu: u32, count: u8, supported: u8, incomplete: u8) -> Vec<Reading> {
        decode(ecu, &[1, 1], &[0x41, 1, count, 7, supported, incomplete])
    }
    fn sweep(rows: Vec<Reading>, finish: ScanEvent) -> Results {
        let mut r = Results::default();
        r.apply(&Sample {
            at_ms: 100,
            emissions_scan: Some(ScanEvent::Started),
            ..Default::default()
        });
        r.apply(&Sample {
            at_ms: 101,
            rows,
            ..Default::default()
        });
        r.apply(&Sample {
            at_ms: 102,
            emissions_scan: Some(finish),
            ..Default::default()
        });
        r
    }
    #[test]
    fn p0420_requires_a_same_ecu_count_for_stored_codes_only() {
        for mode in [3, 7, 10] {
            let mut rows = lists(mode);
            rows.extend(readiness_rows(ECU, u8::from(mode == 3), 0x21, 0));
            let r = sweep(rows, ScanEvent::Finished);
            let ev = code_evidence(&r, ECU);
            assert!(complete_codes(&r, ECU));
            assert_eq!(ev.active, mode != 10);
            assert!(ev.usable_for_pattern());
            assert!(!complete_codes(&r, ECU + 1));
        }
        let mut rows = lists(3);
        rows.extend(readiness_rows(ECU + 1, 1, 0x21, 0));
        let missing = code_evidence(&sweep(rows.clone(), ScanEvent::Finished), ECU);
        assert!(!missing.usable_for_pattern());
        assert!(
            missing
                .caveats
                .iter()
                .any(|s| s.contains("count unavailable"))
        );
        rows.extend(readiness_rows(ECU, 0, 0x21, 0));
        let mismatch = code_evidence(&sweep(rows, ScanEvent::Finished), ECU);
        assert!(mismatch.active);
        assert!(!mismatch.complete && !mismatch.usable_for_pattern());
        assert!(mismatch.caveats.iter().any(|s| s.contains("disagrees")));
    }
    #[test]
    fn p0420_withholds_the_pattern_when_monitor_context_is_missing() {
        for (support, incomplete) in [(1, 0), (0x20, 0), (0x21, 1), (0x21, 0x20)] {
            let mut rows = lists(3);
            rows.extend(readiness_rows(ECU, 1, support, incomplete));
            rows.extend(readiness_rows(ECU + 1, 1, 0x21, 0));
            let ev = code_evidence(&sweep(rows, ScanEvent::Finished), ECU);
            assert!(ev.active && ev.complete && !ev.usable_for_pattern());
            assert!(
                ev.caveats
                    .iter()
                    .any(|s| s.contains("P0420 pattern unavailable"))
            );
        }
    }
    #[test]
    fn failed_or_contradictory_readiness_fields_cannot_be_used_for_a_pattern() {
        for failure in [true, false] {
            let mut rows = lists(3);
            let mut readiness = readiness_rows(ECU, 1, 0x21, 0);
            if failure {
                readiness
                    .iter_mut()
                    .find(|r| r.name == "Oxygen sensor monitoring")
                    .unwrap()
                    .status = "No verified response".into();
            } else {
                readiness
                    .iter_mut()
                    .find(|r| r.name == "Number of DTCs stored in this ECU")
                    .unwrap()
                    .numeric = Some(0.);
            }
            rows.extend(readiness);
            let ev = code_evidence(&sweep(rows, ScanEvent::Finished), ECU);
            assert!(!ev.usable_for_pattern());
        }
    }
    #[test]
    fn current_code_validates_the_whole_list_and_the_latest_sweep() {
        let mut results = Results::default();
        let mut s = Stamped {
            reading: lists(3).remove(0),
            at_ms: 10,
        };
        assert!(current_code(&results, &s));
        for value in [
            "",
            "P0420, bad",
            "Noise, P0420",
            "P0420, P0420",
            "P0420, ",
            "P0420, P0a00",
            "P0420,P0300",
        ] {
            s.reading.value = value.into();
            assert!(!current_code(&results, &s), "{value}");
        }
        s.reading.value = "P0420, P0300".into();
        assert!(current_code(&results, &s));
        s.reading.status = "Unverified".into();
        assert!(!current_code(&results, &s));
        s.reading.status = "ECU responded".into();
        results.apply(&Sample {
            at_ms: 11,
            emissions_scan: Some(ScanEvent::Started),
            ..Default::default()
        });
        assert!(!current_code(&results, &s));
        s.at_ms = 12;
        assert!(current_code(&results, &s));
        results.apply(&Sample {
            at_ms: 13,
            clear_requested: true,
            ..Default::default()
        });
        assert!(!current_code(&results, &s));
    }
    #[test]
    fn interrupted_mixed_and_unbounded_reads_keep_individual_codes_only() {
        let mut rows = lists(3);
        rows.extend(readiness_rows(ECU, 1, 0x21, 0));
        let mut r = Results::default();
        r.apply(&Sample {
            at_ms: 1,
            rows: rows.clone(),
            ..Default::default()
        });
        let unbounded = code_evidence(&r, ECU);
        assert!(unbounded.active && !unbounded.complete);
        let interrupted = code_evidence(&sweep(rows.clone(), ScanEvent::Interrupted), ECU);
        assert!(interrupted.active && !interrupted.complete);
        assert!(
            interrupted
                .caveats
                .iter()
                .any(|s| s.contains("interrupted"))
        );
        let mut r = sweep(rows, ScanEvent::Finished);
        assert!(complete_codes(&r, ECU));
        r.apply(&Sample {
            at_ms: 103,
            rows: decode(ECU, &[7], &[0x47, 0]),
            ..Default::default()
        });
        assert!(!complete_codes(&r, ECU));
        r.apply(&Sample {
            at_ms: 104,
            emissions_scan: Some(ScanEvent::Started),
            ..Default::default()
        });
        r.apply(&Sample {
            at_ms: 105,
            emissions_scan: Some(ScanEvent::Finished),
            ..Default::default()
        });
        let ev = code_evidence(&r, ECU);
        assert!(!ev.active && !ev.complete);
    }
}
