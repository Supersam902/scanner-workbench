use super::*;

#[derive(Clone)]
pub(super) struct Guide {
    code: String,
    source: Option<u32>,
    service: String,
}

struct Plan {
    title: &'static str,
    pids: &'static [u8],
    questions: &'static [&'static str],
    possibilities: &'static str,
}

fn misfire_code(code: &str) -> bool {
    matches!(
        code.as_bytes(),
        [b'P', b'0', b'3', b'0', b'0'..=b'9'] | [b'P', b'0', b'3', b'1', b'0'..=b'2']
    )
}

// Destination, button label and optional zero-based bank.
fn destination(code: &str, service: &str) -> Option<(View, &'static str, Option<usize>)> {
    match code {
        // The pattern analyzer only interprets a stored or pending bank 1 P0420.
        "P0420" if matches!(service, "03" | "07") => {
            Some((View::Patterns, "Catalyst & response", None))
        }
        "P0171" | "P0172" => Some((View::Trims, "Fuel trims · Bank 1", Some(0))),
        "P0174" | "P0175" => Some((View::Trims, "Fuel trims · Bank 2", Some(1))),
        "P0115" | "P0116" | "P0117" | "P0118" | "P0119" | "P0128" => {
            Some((View::Start, "Cold start", None))
        }
        c if misfire_code(c) => Some((View::Misfire, "Cylinder tests", None)),
        _ => None,
    }
}

fn matching_trigger(results: &Results, g: &Guide) -> Option<u8> {
    let ecu = g.source?;
    freeze_frames::Frames::from_results(results)
        .by_ecu
        .into_iter()
        .filter_map(|((source, number), frame)| {
            let t = frame.trigger?;
            (source == Some(ecu)
                && freeze_frames::trigger_code(&t.reading) == Some(g.code.as_str())
                && t.reading.status == "ECU responded"
                && !t.reading.is_signal_failure()
                && results.evidence_issue(t).is_none()
                && results
                    .emissions_scan
                    .as_ref()
                    .is_none_or(|scan| t.at_ms >= scan.started_ms))
            .then_some((t.at_ms, number))
        })
        .max()
        .map(|(_, n)| n)
}

fn plan(code: &str) -> Plan {
    match code {
        "P0420" | "P0430" => Plan {
            title: "Catalyst and mixture evidence",
            pids: if code == "P0420" {
                &[3, 5, 12, 4, 6, 7, 0x14, 0x15, 0x24, 0x25, 0x34, 0x35, 0x3c]
            } else {
                &[3, 5, 12, 4, 8, 9, 0x18, 0x19, 0x28, 0x29, 0x38, 0x39, 0x3d]
            },
            questions: &[
                "Check stored and pending mixture or misfire codes and the matching freeze frame.",
                "Verify the actual sensor locations. Compare upstream and downstream traces in similar closed-loop conditions.",
                "Review completed catalyst and sensor monitor tests and their ECU-reported limits.",
            ],
            possibilities: "Exhaust leaks, mixture control, sensor signal problems and catalyst performance can produce related evidence. Sensor response alone cannot identify the cause.",
        },
        "P0171" | "P0172" | "P0174" | "P0175" => Plan {
            title: "Fuel correction by bank",
            pids: &[3, 4, 5, 6, 7, 8, 9, 11, 12, 16, 17, 0x87],
            questions: &[
                "Open Fuel trims and compare populated cells from similar operating conditions.",
                "Compare bank 1 with bank 2 when reported. Check temperature, measured airflow and fuel system state.",
            ],
            possibilities: "Unmetered air, airflow measurement, mixture feedback and fuel delivery are possibilities. A trim value alone cannot isolate them.",
        },
        c if misfire_code(c) => Plan {
            title: "Misfire context",
            pids: &[3, 4, 5, 6, 7, 8, 9, 12, 13, 16, 17, 66],
            questions: &[
                "Check the freeze frame for load, RPM and coolant temperature.",
                "Compare supported cylinder monitor results. Missing cylinder data cannot establish zero misfires.",
            ],
            possibilities: "Ignition, fuel delivery and compression may contribute. A cylinder code does not identify the failed part.",
        },
        c if c.starts_with("P01") && c[3..].parse::<u8>().is_ok_and(|n| (30..=67).contains(&n)) => {
            Plan {
                title: "Oxygen sensor response",
                pids: &[
                    3, 5, 6, 7, 8, 9, 12, 0x14, 0x15, 0x18, 0x19, 0x24, 0x25, 0x28, 0x29, 0x34,
                    0x35, 0x38, 0x39,
                ],
                questions: &[
                    "Identify the bank, sensor and measurement type using vehicle-specific information.",
                    "Inspect oxygen test results and compare available traces without treating lambda as voltage.",
                ],
                possibilities: "Sensor electronics, wiring and mixture changes need separate checks.",
            }
        }
        "P0100" | "P0101" | "P0102" | "P0103" | "P0104" | "P0105" | "P0106" | "P0107" | "P0108"
        | "P0109" | "P0068" => Plan {
            title: "Airflow and throttle",
            pids: &[4, 11, 12, 15, 16, 17, 0x33, 0x49, 0x4c, 0x87],
            questions: &[
                "Review pedal, throttle, pressure and airflow changes together.",
                "Check the active pressure source. Use Airflow by throttle if MAP is unavailable.",
            ],
            possibilities: "Intake restrictions, leaks, wiring and sensor bias can affect these readings. Check the relevant service data.",
        },
        "P0115" | "P0116" | "P0117" | "P0118" | "P0119" | "P0128" => Plan {
            title: "Warm-up and temperature",
            pids: &[5, 12, 13, 15, 31, 70],
            questions: &[
                "Compare starting coolant and intake temperatures after a documented soak.",
                "Review temperature change against time since engine start.",
            ],
            possibilities: "Temperature measurement, ambient conditions and cooling-system behavior can affect warm-up.",
        },
        _ => Plan {
            title: "General evidence review",
            pids: &[4, 5, 12, 13, 16, 17, 66],
            questions: &[
                "Check the code description and ECU-specific freeze frame.",
                "Review other current codes and the relevant manufacturer test procedure.",
            ],
            possibilities: "No code-specific rule is available. These inputs provide operating context only.",
        },
    }
}

impl Workbench {
    pub(in crate::scanner) fn open_guide(
        &mut self,
        code: String,
        source: Option<u32>,
        service: String,
    ) {
        self.studio.guide = Some(Guide {
            code,
            source,
            service,
        });
        self.studio.source = source;
        self.studio.view = View::Guide;
        self.page = Page::Studio;
    }
    pub(super) fn guide_page(&mut self, ui: &mut Ui) {
        // Apply a changed replay cursor before choosing code and signal evidence.
        if self.playback.is_some() {
            self.replay_timeline(ui, "guided_replay");
            if self.vin_conflict || self.air.mixed_identity {
                ui.colored_label(AMBER, "The recording contains conflicting vehicle identities. Guided checks are unavailable.");
                return;
            }
        }
        let mut choices = Vec::new();
        for v in self
            .results
            .rows
            .values()
            .filter(|v| evidence::current_code(&self.results, &v.latest))
        {
            let r = &v.latest.reading;
            for code in codes::identifiers(&r.value) {
                choices.push((code.to_owned(), r.source, r.request.clone()));
            }
        }
        ui.horizontal_wrapped(|ui| {
            for (c, id, svc) in &choices {
                let cat = codes::Category::from_request(svc).unwrap().label();
                if ui
                    .selectable_label(
                        self.studio
                            .guide
                            .as_ref()
                            .is_some_and(|g| g.code == *c && g.service == *svc && g.source == *id),
                        format!("{c} · {} · {cat}", ecu_label(*id)),
                    )
                    .clicked()
                {
                    self.open_guide(c.clone(), *id, svc.clone());
                }
            }
        });
        let Some(g) = self.studio.guide.clone() else {
            caption(
                ui,
                "Choose a current code here or click its number on Trouble codes. The guide prepares a read-only selection and never starts polling automatically.",
            );
            if ui.button("Trouble codes").clicked() {
                self.page = Page::Codes;
            }
            return;
        };
        if !choices.contains(&(g.code.clone(), g.source, g.service.clone())) {
            ui.colored_label(
                AMBER,
                "This code is no longer verified in the current results. Review Trouble codes.",
            );
            return;
        }
        let p = plan(&g.code);
        card(ui, |ui| {
            ui.heading(format!("{}   ·   {}", g.code, p.title));
            ui.label(self.description(&g.code));
            if !g
                .source
                .is_some_and(|id| evidence::complete_codes(&self.results, id))
            {
                ui.colored_label(AMBER,"Incomplete code evidence. Additional faults may be unknown. These checks cannot confirm a failed part.");
            }
            if g.service == "0A" {
                ui.colored_label(AMBER,"Permanent code. It can remain after a repair and does not confirm a current fault.");
            }
            if g.code == "P0430" {
                caption(
                    ui,
                    "Bank 2 review uses the recorded signals and monitor results. Automatic catalyst timing analysis supports P0420 on bank 1 only.",
                );
            }
            for (i, q) in p.questions.iter().enumerate() {
                ui.label(format!("{}   {q}", i + 1));
            }
            caption(ui, p.possibilities);
        });
        let Some(id) = g.source else {
            caption(
                ui,
                "The replying ECU was not identified. Cross-signal checks are unavailable.",
            );
            return;
        };
        let mut available = Vec::new();
        let mut missing = Vec::new();
        for &pid in p.pids {
            if pid == 0x87 && !self.pid_support.allows_map87(id) {
                continue;
            }
            if self
                .pid_support
                .sources_by_pid
                .get(&pid)
                .is_some_and(|ids| ids.contains(&Some(id)))
                && self.generic.iter().any(|q| q.bytes == [1, pid])
            {
                available.push(pid);
            } else {
                missing.push(format!("01{pid:02X}"));
            }
        }
        if self.playback.is_none() {
            if available.is_empty() {
                caption(
                    ui,
                    "Per-ECU support has not been established for these inputs.",
                );
            } else {
                ui.label(format!(
                    "Reported for {}   ·   {}",
                    ecu_label(Some(id)),
                    available
                        .iter()
                        .map(|p| format!("01{p:02X}"))
                        .collect::<Vec<_>>()
                        .join("  ")
                ));
            }
            if !missing.is_empty() {
                caption(
                    ui,
                    &format!("Unchecked or unavailable   ·   {}", missing.join("  ")),
                );
            }
        }
        if self.playback.is_none() {
            self.lab_controls(ui, &available);
        }
        let units = self.unit_preferences();
        let now = self.view_time();
        let mut keys = Vec::new();
        ui.add_space(5.);
        egui::Grid::new("guided_data").striped(true).show(ui, |ui| {
            for (key, v) in &self.results.rows {
                let r = &v.latest.reading;
                if r.source != g.source
                    || !p.pids.iter().any(|pid| r.request == format!("01{pid:02X}"))
                {
                    continue;
                }
                let value = units.reading(r);
                ui.monospace(&r.request);
                ui.label(&r.name);
                if self.results.evidence_issue(&v.latest).is_some()
                    || unavailable(r)
                    || r.is_signal_failure()
                {
                    ui.colored_label(AMBER, "Unverified");
                } else {
                    ui.label(format!("{} {}", value.value, unit_label(&value.unit)));
                    if r.numeric.is_some() {
                        keys.push(key.clone());
                    }
                }
                ui.small(format!(
                    "{:.1} s ago",
                    now.saturating_sub(v.latest.at_ms) as f64 / 1000.
                ));
                ui.end_row();
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!keys.is_empty(), egui::Button::new("Graph these readings"))
                .clicked()
            {
                self.graph_signals = Some(keys);
                self.graphs = true;
                self.page = Page::Live;
            }
            if let Some((view, label, bank)) = destination(&g.code, &g.service)
                && ui.button(label).clicked()
            {
                self.studio.source = g.source;
                if let Some(b) = bank {
                    self.studio.bank = b;
                }
                self.studio.view = view;
            }
            let matching = matching_trigger(&self.results, &g);
            if let Some(frame) = matching
                && ui.button(format!("Match frame {frame}")).clicked()
            {
                self.frame = frame;
                self.show_match(g.source);
            }
            if ui
                .button(if matching.is_some() {
                    "Freeze frame"
                } else {
                    "Browse frames"
                })
                .on_hover_text(if matching.is_some() {
                    "Open the matching trigger for this ECU."
                } else {
                    "No verified frame for this code and ECU."
                })
                .clicked()
            {
                if let Some(frame) = matching {
                    self.frame = frame;
                }
                self.frame_ecu = g.source;
                self.page = Page::FreezeFrame;
            }
            if ui.button("Monitor tests").clicked() {
                self.page = Page::MonitorTests;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ECU, offline, render};
    use super::*;
    use crate::adapter::DiagnosticResponse;

    fn reply(ecu: u32, request: &[u8], data: &[u8]) -> Reading {
        let query = Query {
            bytes: request.to_vec(),
            target: None,
            name: "Test data".into(),
            signals: vec![],
            verified: false,
        };
        diagnostics::decode(
            &query,
            &DiagnosticResponse::new(Some(ecu), data.to_vec()),
            true,
        )
        .unwrap()
        .remove(0)
    }

    #[test]
    fn destinations_match_the_code_bank_and_analyzer_scope() {
        for code in ["P0171", "P0172"] {
            assert!(matches!(
                destination(code, "03"),
                Some((View::Trims, _, Some(0)))
            ));
        }
        for code in ["P0174", "P0175"] {
            assert!(matches!(
                destination(code, "07"),
                Some((View::Trims, _, Some(1)))
            ));
        }
        assert!(matches!(
            destination("P0420", "07"),
            Some((View::Patterns, _, None))
        ));
        assert!(destination("P0420", "0A").is_none());
        assert!(destination("P0430", "03").is_none());
        assert!(matches!(
            destination("P0128", "03"),
            Some((View::Start, _, None))
        ));
        for code in ["P0300", "P0309", "P0310", "P0312"] {
            assert!(matches!(
                destination(code, "03"),
                Some((View::Misfire, _, None))
            ));
            assert_eq!(plan(code).title, "Misfire context");
        }
        for code in ["P0313", "P0340", "P03AF", "P0100", "P0135", "U0100"] {
            assert!(destination(code, "03").is_none());
            assert_ne!(plan(code).title, "Misfire context");
        }
    }
    #[test]
    fn incomplete_code_evidence_is_labeled_and_an_interrupted_new_sweep_excludes_old_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, inbox) = offline(dir.path());
        app.apply_sample(Sample {
            at_ms: 100,
            rows: vec![reply(ECU, &[3], &[0x43, 1, 4, 0x20])],
            ..Default::default()
        });
        app.open_guide("P0420".into(), Some(ECU), "03".into());
        let initial = render(&mut app, Page::Studio);
        assert!(
            initial
                .iter()
                .any(|s| s.contains("Incomplete code evidence")),
            "{initial:?}"
        );
        assert!(
            initial.iter().any(|s| s.contains("Catalyst and mixture")),
            "{initial:?}"
        );
        for event in [ScanEvent::Started, ScanEvent::Interrupted] {
            app.apply_sample(Sample {
                at_ms: 200,
                emissions_scan: Some(event),
                ..Default::default()
            });
            let after = render(&mut app, Page::Studio);
            assert!(
                !after.iter().any(|s| s.contains("Catalyst and mixture")),
                "{after:?}"
            );
            assert!(!after.iter().any(|s| s.contains("P0420")), "{after:?}");
        }
        assert!(inbox.try_recv().is_err());
    }
    #[test]
    fn permanent_codes_warn_and_malformed_lists_do_not_launch_guides() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, inbox) = offline(dir.path());
        let mut row = reply(ECU, &[0x0a], &[0x4a, 1, 4, 0x20]);
        app.apply_sample(Sample {
            at_ms: 100,
            rows: vec![row.clone()],
            ..Default::default()
        });
        app.open_guide("P0420".into(), Some(ECU), "0A".into());
        let initial = render(&mut app, Page::Studio);
        assert!(
            initial
                .iter()
                .any(|s| s.contains("does not confirm a current fault")),
            "{initial:?}"
        );
        row.value = "P0420, P0420".into();
        app.apply_sample(Sample {
            at_ms: 200,
            rows: vec![row],
            ..Default::default()
        });
        let after = render(&mut app, Page::Studio);
        assert!(
            after.iter().any(|s| s.contains("no longer verified")),
            "{after:?}"
        );
        assert!(!after.iter().any(|s| s.contains("Catalyst and mixture")));
        assert!(inbox.try_recv().is_err());
    }
    #[test]
    fn frame_link_follows_matching_ecu_code_and_scan_only() {
        let mut results = Results::default();
        let g = Guide {
            code: "P0420".into(),
            source: Some(ECU),
            service: "03".into(),
        };
        results.apply(&Sample {
            at_ms: 100,
            rows: vec![
                reply(ECU + 1, &[2, 2, 0], &[0x42, 2, 0, 4, 0x20]),
                reply(ECU, &[2, 2, 1], &[0x42, 2, 1, 3, 1]),
            ],
            ..Default::default()
        });
        assert_eq!(matching_trigger(&results, &g), None);
        results.apply(&Sample {
            at_ms: 200,
            rows: vec![reply(ECU, &[2, 2, 2], &[0x42, 2, 2, 4, 0x20])],
            ..Default::default()
        });
        assert_eq!(matching_trigger(&results, &g), Some(2));
        results.apply(&Sample {
            at_ms: 201,
            emissions_scan: Some(ScanEvent::Started),
            ..Default::default()
        });
        assert_eq!(matching_trigger(&results, &g), None);
    }
}
