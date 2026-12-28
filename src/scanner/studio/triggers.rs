use super::*;
use buffer::Batch;

// User-defined capture conditions. Crossing one never changes vehicle state
// and does not establish a fault.
pub(super) struct Triggers {
    pub armed: bool,
    loss: bool,
    drop: bool,
    rpm_drop: f64,
    high: bool,
    rpm_max: f64,
    seconds: u32,
    last: Option<u64>,
}
impl Default for Triggers {
    fn default() -> Self {
        Self {
            armed: false,
            loss: false,
            drop: true,
            rpm_drop: 500.,
            high: false,
            rpm_max: 3500.,
            seconds: 60,
            last: None,
        }
    }
}
struct Trigger {
    received: u64,
    cursor: u64,
    note: String,
}

impl Triggers {
    // Called once per completed poll. History is newest first. The first
    // reply of the current poll bounds the search even if its tail was slow.
    fn detect<'a>(
        &self,
        previous: impl IntoIterator<Item = &'a Batch>,
        next: &Batch,
    ) -> Option<Trigger> {
        if !self.armed || !(self.high || self.drop || self.loss) {
            return None;
        }
        let start = next.start();
        let history: Vec<_> = previous
            .into_iter()
            .take_while(|b| b.segment == next.segment && b.at < start && start - b.at <= 2000)
            .collect();
        if history.is_empty() {
            return None;
        }
        let mut failures = BTreeMap::<&str, Vec<(&Sample, &Reading)>>::new();
        let mut event = None;
        for sample in &next.samples {
            let received = sample.live_poll.unwrap().received_ms;
            if self
                .last
                .is_some_and(|ms| received.saturating_sub(ms) < 1000 * u64::from(self.seconds))
            {
                continue;
            }
            for r in &sample.rows {
                if self.loss && r.request.starts_with("01") && unavailable(r) {
                    failures.entry(&r.request).or_default().push((sample, r));
                }
                if (self.drop || self.high)
                    && event.is_none()
                    && r.request == "010C"
                    && let Some(id) = r.source.filter(|id| *id <= 0x1fffffff)
                    && let Some((stamp, rpm)) = next.signal(id, 12)
                    && received == stamp
                    && let Some(note) = self.rpm_transition(&history, id, received, rpm)
                {
                    event = Some(Trigger {
                        received,
                        cursor: sample.at_ms,
                        note,
                    });
                }
            }
        }
        // A slow PID may rotate out for several polls. Resolve each failed
        // request against its last attempt only, never through another failure
        // or a missing ECU in that attempt. Scan each prior batch at most once.
        for batch in history {
            if failures.is_empty() {
                break;
            }
            let mut attempted = BTreeSet::new();
            for (at, prior) in batch.readings() {
                let Some(missing) = failures.get(prior.request.as_str()) else {
                    continue;
                };
                attempted.insert(prior.request.as_str());
                if unavailable(prior) || !prior.numeric.is_some_and(f64::is_finite) {
                    continue;
                }
                for &(sample, r) in missing {
                    let received = sample.live_poll.unwrap().received_ms;
                    if received - at <= 2000
                        && r.source.is_none_or(|id| prior.source == Some(id))
                        && (!r.is_signal_failure() || prior.name == r.name)
                        && event.as_ref().is_none_or(|e| e.cursor > sample.at_ms)
                    {
                        event = Some(Trigger {
                            received,
                            cursor: sample.at_ms,
                            note: format!(
                                "{} · {} reply unavailable · {} ms since numeric reply",
                                ecu_label(r.source),
                                r.request,
                                received - at
                            ),
                        });
                    }
                }
            }
            for request in attempted {
                failures.remove(request);
            }
        }
        event
    }

    fn rpm_transition(&self, history: &[&Batch], id: u32, now: u64, rpm: f64) -> Option<String> {
        for (index, previous) in history.iter().enumerate() {
            // Missing, ambiguous or failed RPM breaks continuity for this ECU.
            let (at, prior) = previous.signal(id, 12)?;
            let elapsed = now.checked_sub(at)?;
            if !(1..=1000).contains(&elapsed) {
                break;
            }
            if self.drop && prior - rpm >= self.rpm_drop {
                return Some(format!(
                    "{id:X} · RPM drop {prior:.0} to {rpm:.0} in {elapsed} ms"
                ));
            }
            if index == 0 && self.high && prior <= self.rpm_max && rpm > self.rpm_max {
                return Some(format!(
                    "{id:X} · RPM crossed {:.0} at {rpm:.0}",
                    self.rpm_max
                ));
            }
        }
        None
    }
}
impl Workbench {
    pub(super) fn auto_mark(&mut self) {
        if self.event_pending()
            || !self.studio.triggers.armed
            || self.playback.is_some()
            || self.vin_conflict
        {
            return;
        }
        let mut it = self.studio.feed.window.batches.iter().rev();
        let Some(new) = it.next() else {
            return;
        };
        if let Some(event) = self.studio.triggers.detect(it, new)
            && self.capture_event_at(&event.note, event.received, Some(event.cursor))
        {
            self.studio.triggers.last = Some(event.received);
        }
    }
    pub(super) fn trigger_controls(&mut self, ui: &mut Ui) {
        let t = &mut self.studio.triggers;
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading("Automatic events");
                ui.checkbox(&mut t.armed, "Arm for this session");
            });
            caption(
                ui,
                "These are recording preferences. An event does not mean a component failed. Saved clips include current vehicle details.",
            );
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut t.drop, "RPM falls by");
                ui.add(
                    egui::DragValue::new(&mut t.rpm_drop)
                        .range(1.0..=16000.)
                        .suffix(" RPM"),
                );
                ui.label("within 1 s");
                ui.checkbox(&mut t.high, "Crosses above");
                ui.add(
                    egui::DragValue::new(&mut t.rpm_max)
                        .range(1.0..=16000.)
                        .suffix(" RPM"),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut t.loss, "A previously numeric reply fails");
                ui.label("Cooldown");
                ui.add(
                    egui::DragValue::new(&mut t.seconds)
                        .range(10..=3600)
                        .suffix(" s"),
                );
            });
            caption(
                ui,
                "Reply loss checks the last attempt within 2 seconds. Timing starts at the triggering reply. The clip keeps its complete poll, including any slower replies.",
            );
            if t.armed && !(t.drop || t.high || t.loss) {
                ui.colored_label(AMBER, "No event conditions selected.");
            }
        });
    }
}
#[cfg(test)]
mod tests {
    use super::super::tests::{ECU, base, frame, offline, query};
    use super::*;

    fn rpm_poll(id: u64, at: u64, rpm: u16) -> Batch {
        Batch::new(vec![frame(id, at, &[(12, &(rpm * 4).to_be_bytes())])], 1)
    }

    #[test]
    fn rolling_rpm_fall_uses_contiguous_same_ecu_readings_in_the_last_second() {
        let t = Triggers {
            armed: true,
            ..Default::default()
        };
        let a = rpm_poll(1, 1000, 2000);
        let b = rpm_poll(2, 1200, 1800);
        let mut c = rpm_poll(3, 1400, 1600);
        let d = rpm_poll(4, 1600, 1400);
        assert!(t.detect([&b, &a], &c).is_none());
        let hit = t.detect([&c, &b, &a], &d).unwrap();
        assert!(hit.note.contains("2000 to 1400 in 600 ms"));
        assert_eq!(hit.received, 1600);
        let boundary = rpm_poll(4, 2000, 1400);
        assert!(t.detect([&c, &b, &a], &boundary).is_some());
        let stale = rpm_poll(4, 2001, 1400);
        assert!(t.detect([&c, &b, &a], &stale).is_none());
        c.segment = 2;
        assert!(t.detect([&c, &b, &a], &d).is_none());
        c.segment = 1;
        c.samples[0].rows[0].source = Some(ECU + 1);
        assert!(t.detect([&c, &b, &a], &d).is_none());
        c.samples[0].rows[0].source = Some(ECU);
        c.samples[0].rows[0].value = "Unavailable".into();
        assert!(t.detect([&c, &b, &a], &d).is_none());
    }

    #[test]
    fn rpm_crossing_requires_an_edge_and_uses_receipt_time_for_cooldown() {
        let mut t = Triggers {
            armed: true,
            drop: false,
            high: true,
            last: Some(1000),
            seconds: 10,
            ..Default::default()
        };
        let a = rpm_poll(1, 10_500, 3400);
        let mut samples = rpm_poll(2, 10_900, 3600).samples;
        samples[0].live_poll.as_mut().unwrap().finished = false;
        samples.push(frame(2, 11_900, &[(5, &[85])]));
        let b = Batch::new(samples, 1);
        assert!(t.detect([&a], &b).is_none());
        t.last = Some(900);
        assert_eq!(t.detect([&a], &b).unwrap().received, 10_900);
        let c = rpm_poll(3, 11_901, 3800);
        assert!(t.detect([&b, &a], &c).is_none());
        let still_high = rpm_poll(2, 10_700, 3600);
        let higher = rpm_poll(3, 10_950, 3800);
        assert!(t.detect([&still_high, &a], &higher).is_none());
    }

    #[test]
    fn smart_rotation_recovers_a_failed_reply_only_from_the_last_fresh_attempt() {
        let t = Triggers {
            armed: true,
            loss: true,
            drop: false,
            ..Default::default()
        };
        let mut scheduler = Scheduler {
            smart: true,
            ..Default::default()
        };
        let selection: Vec<_> = [12, 5, 31, 33, 47, 49, 66, 70, 92]
            .into_iter()
            .map(query)
            .collect();
        let mut poll = |id, at, fail| {
            let plan = scheduler.plan(selection.clone());
            let mut sample = frame(id, at, &[(12, &[0x1c, 0x20])]);
            if plan.iter().any(|q| q.bytes == [1, 5]) {
                let mut coolant = frame(id, at, &[(5, &[90])]).rows.remove(0);
                if fail {
                    coolant.value = "Unavailable".into();
                    coolant.numeric = None;
                }
                sample.rows.push(coolant);
            }
            Batch::new(vec![sample], 1)
        };
        let a = poll(1, 1000, false);
        let b = poll(2, 1300, false);
        let mut c = poll(3, 1600, true);
        assert!(t.detect([&b], &c).is_none());
        let hit = t.detect([&b, &a], &c).unwrap();
        assert!(hit.note.contains("0105"));
        assert!(hit.note.contains("600 ms"));
        let d = poll(4, 1800, false);
        let e = poll(5, 2000, true);
        assert!(t.detect([&d, &c, &b, &a], &e).is_none());
        c.samples[0].rows[1].source = Some(ECU + 1);
        assert!(t.detect([&b, &a], &c).is_none());
        c.segment = 2;
        assert!(t.detect([&c, &b, &a], &e).is_none());
        let f = poll(6, 2600, false);
        let g = poll(7, 3001, true);
        assert!(t.detect([&f, &a], &g).is_none());
    }

    #[test]
    fn saved_event_tracks_the_trigger_row_and_keeps_the_full_poll_with_a_slow_tail() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(dir.path());
        app.start_live();
        app.studio.triggers.armed = true;
        let start = app.now() + 1000;
        let feed = |app: &mut Workbench, mut sample: Sample, done: bool| {
            let poll = sample.live_poll.as_mut().unwrap();
            poll.finished = false;
            let id = poll.id;
            app.apply_sample(sample);
            if done {
                app.studio_end(id);
            }
        };
        feed(&mut app, rpm_poll(1, start, 2000).samples.remove(0), true);
        let mut drop = rpm_poll(2, start + 300, 1300).samples.remove(0);
        drop.at_ms += 5;
        feed(&mut app, drop, false);
        assert!(!app.event_pending());
        feed(&mut app, frame(2, start + 2700, &[(5, &[90])]), true);
        assert!(app.event_pending());
        assert_eq!(app.studio.triggers.last, Some(start + 300));
        // One millisecond past the default 10 s, measured from the RPM.
        feed(
            &mut app,
            rpm_poll(3, start + 10_301, 1300).samples.remove(0),
            true,
        );
        assert!(!app.event_pending());
        let saved: Capture = load_json(app.last_export.as_ref().unwrap()).unwrap();
        assert!(saved.validate().is_ok());
        assert_eq!(saved.samples.len(), 3);
        assert_eq!(saved.markers.len(), 1);
        assert_eq!(saved.markers[0].at_ms, start + 305);
        assert_eq!(saved.markers[0].at_ms, saved.samples[1].at_ms);
        assert_eq!(saved.samples[1].live_poll.unwrap().received_ms, start + 300);
        assert_eq!(saved.samples[2].at_ms, start + 2700);
        assert!(saved.samples[2].live_poll.unwrap().finished);
    }
    #[test]
    fn only_armed_transitions_from_the_same_session_create_events() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(dir.path());
        app.live = true;
        let now = app.now();
        let a = Batch::new(vec![base(1, now)], 1);
        let b = Batch::new(vec![frame(2, now + 500, &[(12, &[0x0c, 0x80])])], 1);
        assert!(app.studio.triggers.detect([&a], &b).is_none());
        app.studio.triggers.armed = true;
        let bad = Batch::new(b.samples.clone(), 2);
        assert!(app.studio.triggers.detect([&a], &bad).is_none());
        let mut missing = base(3, now + 200);
        missing.rows[0].value = "Unavailable".into();
        let c = Batch::new(vec![missing], 1);
        assert!(app.studio.triggers.detect([&a], &c).is_none());
        app.studio.triggers.loss = true;
        assert!(
            app.studio
                .triggers
                .detect([&a], &c)
                .unwrap()
                .note
                .contains("0104")
        );
        let mut other = b.samples.clone();
        other[0].rows[0].source = Some(ECU + 1);
        assert!(
            app.studio
                .triggers
                .detect([&a], &Batch::new(other, 1))
                .is_none()
        );
        app.start_live();
        app.break_graphs();
        for mut s in a.samples.into_iter().chain(b.samples) {
            let poll = s.live_poll.as_mut().unwrap();
            poll.finished = false;
            let id = poll.id;
            app.apply_sample(s);
            app.studio_end(id);
        }
        assert!(app.event_pending());
        app.flush_event(true);
        let cap: Capture = load_json(app.last_export.as_ref().unwrap()).unwrap();
        assert_eq!(cap.samples.len(), 2);
        assert!(cap.markers[0].note.contains("RPM drop"));
        app.auto_mark();
        assert!(!app.event_pending());
        app.reset_studio();
        assert!(!app.studio.triggers.armed);
    }
}
