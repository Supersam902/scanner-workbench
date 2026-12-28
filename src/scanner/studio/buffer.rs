use super::*;

const HISTORY_MS: u64 = 60_000;
const ROW_BUDGET: usize = 25_000;
const BYTE_BUDGET: usize = 12 * 1024 * 1024;

pub(super) struct Batch {
    pub samples: Vec<Sample>,
    pub at: u64,
    pub segment: u64,
    rows: usize,
    bytes: usize,
}
impl Batch {
    pub fn new(samples: Vec<Sample>, segment: u64) -> Self {
        let at = samples
            .last()
            .and_then(|s| s.live_poll)
            .unwrap()
            .received_ms;
        let rows = samples.iter().map(|s| s.rows.len()).sum();
        let bytes = samples
            .iter()
            .map(|s| {
                160 + s
                    .rows
                    .iter()
                    .map(|r| {
                        256 + r.name.len()
                            + r.status.len()
                            + r.unit.len()
                            + r.request.len()
                            + r.raw.len()
                            + r.value.len()
                    })
                    .sum::<usize>()
            })
            .sum();
        Self {
            samples,
            at,
            segment,
            rows,
            bytes,
        }
    }
    pub fn readings(&self) -> impl Iterator<Item = (u64, &Reading)> {
        self.samples.iter().flat_map(|s| {
            let at = s.live_poll.unwrap().received_ms;
            s.rows.iter().map(move |r| (at, r))
        })
    }
    pub fn ecus(&self) -> BTreeSet<u32> {
        self.readings()
            .filter_map(|(_, r)| r.source.filter(|id| *id <= 0x1fffffff))
            .collect()
    }
    pub fn start(&self) -> u64 {
        self.samples[0].live_poll.unwrap().received_ms
    }
}

#[derive(Default)]
pub(super) struct Window {
    pub batches: VecDeque<Batch>,
    rows: usize,
    bytes: usize,
}
impl Window {
    pub fn push(&mut self, b: Batch) {
        let at = b.at;
        if self
            .batches
            .back()
            .is_some_and(|prev| prev.at >= at || prev.segment != b.segment)
        {
            self.boundary();
        }
        self.rows += b.rows;
        self.bytes += b.bytes;
        self.batches.push_back(b);
        while self
            .batches
            .front()
            .is_some_and(|b| at.saturating_sub(b.start()) > HISTORY_MS)
            || self.rows > ROW_BUDGET
            || self.bytes > BYTE_BUDGET
            || self.batches.len() > 600
        {
            let old = self.batches.pop_front().unwrap();
            self.rows -= old.rows;
            self.bytes -= old.bytes;
        }
    }
    pub fn boundary(&mut self) {
        *self = Self::default();
    }
}

struct Clip {
    data: Capture,
    rows: usize,
    bytes: usize,
    until: u64,
    triggered: u64,
    segment: u64,
    error: Option<String>,
    ended: bool,
}
impl Clip {
    fn push(&mut self, b: &Batch) {
        if self.ended {
            return;
        }
        if self.rows + b.rows > MAX_CAPTURE_ROWS
            || self.data.samples.len() + b.samples.len() > MAX_CAPTURE_ROWS
            || self.bytes + b.bytes > 2 * BYTE_BUDGET
        {
            let _ = self
                .data
                .add_marker(b.at, "Capture stopped at the memory limit");
            self.ended = true;
            return;
        }
        self.data.samples.extend_from_slice(&b.samples);
        self.rows += b.rows;
        self.bytes += b.bytes;
    }
    fn save(&self, dir: &Path) -> Result<PathBuf, String> {
        self.data.validate()?;
        let kind = if self.data.demo {
            "practice"
        } else {
            "vehicle"
        };
        for i in 0..100 {
            let path = dir.join(format!("event-{kind}-{}-{i:02}.json", self.triggered));
            match write_json(&path, &self.data, false) {
                Ok(()) => return Ok(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("Choose another folder or retry after moving previous event files.".into())
    }
}
pub(super) struct Recorder {
    clip: Option<Clip>,
    after: u32,
    message: String,
    folder: String,
}
impl Default for Recorder {
    fn default() -> Self {
        Self {
            clip: None,
            after: 10,
            message: String::new(),
            folder: String::new(),
        }
    }
}
impl Recorder {
    pub fn reset(&mut self) {
        if self.clip.is_none() {
            self.message.clear();
        }
    }
}
impl Workbench {
    pub(in crate::scanner) fn event_pending(&self) -> bool {
        self.studio.flight.clip.is_some()
    }
    pub(super) fn capture_event(&mut self, note: &str, now: u64) {
        self.capture_event_at(note, now, None);
    }
    // Time limits and filenames follow the worker receipt. During automatic
    // capture the matching row can have a later, normalized replay cursor.
    pub(super) fn capture_event_at(
        &mut self,
        note: &str,
        now: u64,
        replay_at: Option<u64>,
    ) -> bool {
        if !self.live
            || !self.connected
            || self.playback.is_some()
            || self.vin_conflict
            || self.event_pending()
        {
            return false;
        }
        let buf = &self.studio.feed.window;
        let mut batches = buf
            .batches
            .iter()
            .filter(|b| {
                b.segment == self.studio.feed.breaks && now.saturating_sub(b.start()) <= HISTORY_MS
            })
            .peekable();
        let Some(first) = batches.peek() else {
            self.status = "Waiting for a completed live poll.".into();
            return false;
        };
        let mut clip = Clip {
            data: Capture::new(self.vehicle.clone(), self.demo, first.start()),
            rows: 0,
            bytes: 0,
            until: now.saturating_add(u64::from(self.studio.flight.after) * 1000),
            triggered: now,
            segment: self.studio.feed.breaks,
            error: None,
            ended: false,
        };
        let label = if note.trim().is_empty() {
            "Symptom"
        } else {
            note
        };
        // add_marker clamps to the last sample. Place an automatic marker
        // before copying the poll so slower replies cannot move it forward.
        let marker_at = replay_at.unwrap_or_else(|| {
            buf.batches
                .back()
                .and_then(|b| b.samples.last())
                .map_or(now, |s| now.max(s.at_ms))
        });
        if let Err(e) = clip.data.add_marker(marker_at, label) {
            self.status = e.into();
            return false;
        }
        for b in batches {
            clip.push(b);
        }
        // Always retain the complete triggering poll, even when a trailing
        // reply has already used the full requested post-event interval.
        let finished =
            self.studio.flight.after == 0 || buf.batches.back().is_some_and(|b| b.at >= clip.until);
        self.studio.flight.clip = Some(clip);
        self.studio.flight.message.clear();
        self.status = "Event marked. Capturing the remaining live data.".into();
        if finished {
            self.flush_event(false);
        }
        true
    }
    pub(super) fn after_batch(&mut self) {
        if let Some(clip) = &mut self.studio.flight.clip
            && let Some(b) = self.studio.feed.window.batches.back()
            && !clip.ended
        {
            if b.segment != clip.segment {
                self.flush_event(true);
                return;
            }
            if b.at <= clip.until {
                clip.push(b);
            }
            if b.at >= clip.until || clip.ended {
                self.flush_event(false);
            }
        }
    }
    pub(in crate::scanner) fn check_event_time(&mut self) {
        if self
            .studio
            .flight
            .clip
            .as_ref()
            .is_some_and(|c| !c.ended && self.now() >= c.until)
            && !self.poll_in_flight
        {
            self.flush_event(false);
        }
    }
    pub(in crate::scanner) fn flush_event(&mut self, early: bool) {
        let now = self.now();
        let dir = self.root.join("recordings");
        let Some(clip) = &mut self.studio.flight.clip else {
            return;
        };
        if clip.error.is_some() {
            return;
        }
        if early && !clip.ended && now < clip.until {
            let _ = clip.data.add_marker(now, "Post-event capture ended early");
        }
        clip.ended = true;
        self.save_event(&dir);
    }
    pub(super) fn save_event(&mut self, dir: &Path) {
        let Some(clip) = &mut self.studio.flight.clip else {
            return;
        };
        match clip.save(dir) {
            Ok(path) => {
                self.studio.flight.message = format!(
                    "Event saved · {} readings · {}",
                    clip.rows,
                    path.file_name().unwrap().to_string_lossy()
                );
                self.status = self.studio.flight.message.clone();
                self.last_export = Some(path);
                self.studio.flight.clip = None;
                self.studio.flight.folder.clear();
                self.refresh_files();
            }
            Err(e) => {
                self.status = format!("Event still in memory. Retry on Flight recorder. {e}");
                clip.ended = true;
                clip.error = Some(e);
            }
        }
    }
    pub(in crate::scanner) fn event_button(&mut self, ui: &mut Ui) {
        if let Some(clip) = &self.studio.flight.clip {
            if clip.error.is_some() {
                if ui
                    .button(RichText::new("Retry event save").color(AMBER))
                    .clicked()
                {
                    self.page = Page::Flight;
                }
            } else if ui
                .button(format!(
                    "Finish event · {:.0} s",
                    clip.until.saturating_sub(self.now()) as f64 / 1000.
                ))
                .clicked()
            {
                self.flush_event(true);
            }
        } else if ui
            .add_enabled(
                self.live
                    && !self.vin_conflict
                    && self
                        .studio
                        .feed
                        .window
                        .batches
                        .back()
                        .is_some_and(|b| b.segment == self.studio.feed.breaks),
                egui::Button::new("Capture event"),
            )
            .on_hover_text(
                "Keep up to 60 seconds of prior live data plus the chosen follow-up time.",
            )
            .clicked()
        {
            let note = std::mem::take(&mut self.studio.note);
            self.capture_event(&note, self.now());
        }
    }
    pub(in crate::scanner) fn flight_page(&mut self, ui: &mut Ui) {
        if let Some(error) = self
            .studio
            .flight
            .clip
            .as_ref()
            .and_then(|c| c.error.clone())
        {
            ui.colored_label(AMBER, format!("Event retained in memory · {error}"));
            ui.horizontal_wrapped(|ui| {
                if ui.button("Retry save").clicked() {
                    self.save_event(&self.root.join("recordings"));
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.studio.flight.folder)
                        .hint_text("Alternate folder"),
                );
                let target = PathBuf::from(self.studio.flight.folder.trim());
                if ui
                    .add_enabled(target.is_absolute(), egui::Button::new("Save there"))
                    .clicked()
                {
                    self.save_event(&target);
                }
            });
        }
        if self.playback.is_some() {
            caption(
                ui,
                "Offline replay. Event capture is available in live sessions.",
            );
            self.replay_timeline(ui, "flight_replay");
        } else {
            card(ui, |ui| {
                ui.heading("Flight recorder");
                let buf = &self.studio.feed.window;
                let seconds = buf
                    .batches
                    .front()
                    .zip(buf.batches.back())
                    .map_or(0., |(a, b)| b.at.saturating_sub(a.start()) as f64 / 1000.);
                ui.colored_label(
                    ACCENT,
                    format!("{seconds:.1} s buffered   ·   {} readings", buf.rows),
                );
                caption(
                    ui,
                    "Completed live polls stay in memory for up to 60 seconds. An interruption resets the buffer. Saved events appear in Recordings.",
                );
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.studio.note)
                            .hint_text("Symptom or note")
                            .char_limit(120),
                    );
                    ui.label("Keep after event");
                    ui.add_enabled(
                        !self.event_pending(),
                        egui::DragValue::new(&mut self.studio.flight.after)
                            .range(0..=60)
                            .suffix(" s"),
                    );
                });
                self.lab_controls(ui, &[]);
                if !self.studio.flight.message.is_empty() {
                    ui.label(&self.studio.flight.message);
                }
            });
            ui.add_space(8.);
            self.trigger_controls(ui);
            ui.add_space(8.);
            ui.collapsing("Polling priorities",|ui|{
                caption(ui,"Smart polling keeps selected engine speed, airflow, pressure, throttle, load, trims, temperature (IAT), pedal and speed inputs together. Other selected requests rotate four at a time. Pin any extra inputs below. Read once still reads the entire selection.");
                let ids=self.selected_live_queries().filter_map(|q|match q.bytes.as_slice(){[1,p]=>Some((*p,q.name.clone())),_=>None}).collect::<Vec<_>>();
                for (pid,name) in ids{
                    let mut pinned=self.studio.scheduler.pins.contains(&pid);
                    if ui.checkbox(&mut pinned,format!("01{pid:02X}   {name}")).changed(){
                        if pinned{self.studio.scheduler.pins.insert(pid);}else{self.studio.scheduler.pins.remove(&pid);}
                    }
                }
            });
        }
    }
}
