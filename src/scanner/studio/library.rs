//! Technician-designated local references. Imported files are data only. They do not
//! change engine confirmation or re-label a live session.
use super::*;
use airflow::{MAP_BINS, RPM_BINS};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone)]
struct VePoint {
    rpm: u16,
    kpa: u16,
    n: u64,
    value: f64,
    origin: String,
}

#[derive(Serialize, Deserialize, Clone)]
struct Reference {
    version: u8,
    at: u64,
    title: String,
    known: bool,
    condition: String,
    engine: String,
    liters: Option<f64>,
    ecu: u32,
    values: Vec<VePoint>,
    trace: Capture,
    #[serde(skip)]
    metrics: std::sync::OnceLock<BTreeMap<(u16, u16, u8), (f64, usize)>>,
}
#[derive(Default)]
pub(super) struct Library {
    paths: Vec<PathBuf>,
    indexed: bool,
    name: String,
    note: String,
    known: bool,
    compatible: bool,
    left: Option<Reference>,
    right: Option<Reference>,
    session_b: bool,
    // Other Studio pages can change the shared selector while this page is closed.
    observed_ecu: Option<u32>,
    error: String,
}
impl Library {
    pub(super) fn session_reset(&mut self) {
        self.known = false;
        self.name.clear();
        self.note.clear();
        self.compatible = false;
        self.right = None;
        self.session_b = false;
        self.observed_ecu = None;
        self.error.clear();
    }
    fn change_source(&mut self, ecu: Option<u32>) {
        self.observed_ecu = ecu;
        self.compatible = false;
        self.known = false;
        if self.session_b {
            self.right = None;
            self.session_b = false;
        }
    }
    fn replace_session(&mut self, save: bool, result: Result<Reference, String>) {
        self.compatible = false;
        // Never show an old comparison underneath an error for a failed
        // replacement. Keep the unsaved form available for correction.
        if save {
            self.left = None;
        } else {
            self.right = None;
            self.session_b = false;
        }
        match result {
            Ok(r) => {
                if save {
                    self.indexed = false;
                    self.left = Some(r);
                    self.known = false;
                    self.note.clear();
                    self.name.clear();
                } else {
                    self.right = Some(r);
                    self.session_b = true;
                }
                self.error.clear();
            }
            Err(e) => self.error = e,
        }
    }
    fn list(&mut self, root: &Path) {
        self.paths = std::fs::read_dir(root.join("references"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "wbref"))
            .collect();
        self.paths.sort_unstable_by(|a, b| b.cmp(a));
        self.indexed = true;
    }
}
impl Reference {
    fn isolate(trace: &mut Capture, ecu: u32) {
        // Keep every poll boundary, including a final reply from another ECU.
        // An empty timed event closes the poll at its true original time.
        let mut any = false;
        for sample in &mut trace.samples {
            sample.rows.retain(|r| r.source == Some(ecu));
            sample.map_0187_only.retain(|source| *source == ecu);
            any |= !sample.rows.is_empty();
        }
        if !any {
            trace.samples.clear();
        }
    }
    fn load(path: &Path) -> Result<Self, String> {
        let mut r = load_json::<Self>(path)?;
        // Older local previews saved every ECU. Narrow those copies in
        // memory only, leaving the user's original reference untouched.
        r.validate()?;
        Self::isolate(&mut r.trace, r.ecu);
        r.validate()?;
        Ok(r)
    }
    fn validate(&self) -> Result<(), String> {
        if self.version != 1
            || self.ecu > 0x1fff_ffff
            || self.title.trim().is_empty()
            || self.title.len() > 500
            || self.condition.len() > 2000
            || self.engine.len() > 500
            || self.known && self.condition.trim().is_empty()
            || self.values.len() > RPM_BINS.len() * MAP_BINS.len()
        {
            return Err("Missing or invalid reference details.".into());
        }
        self.trace.validate()?;
        if self.trace.samples.iter().any(|s| {
            s.live_poll
                .is_none_or(|p| p.received_ms < self.trace.started_ms || p.received_ms > s.at_ms)
                || s.graph_break
                || s.clear_requested
                || s.emissions_scan.is_some()
                || s.replace.is_some()
        }) {
            return Err("Unexpected untimed or unrelated data in this reference.".into());
        }
        if self.values.is_empty() && self.trace.samples.is_empty() {
            return Err("No timed data to save.".into());
        }
        if !self.values.is_empty() && (self.engine.trim().is_empty() || self.liters.is_none()) {
            return Err("VE needs a confirmed engine and displacement.".into());
        }
        if self.liters.is_some_and(|v| !(0.05..=100.).contains(&v)) {
            return Err("Invalid displacement.".into());
        }
        let mut cells = BTreeSet::new();
        for v in &self.values {
            if !RPM_BINS.contains(&v.rpm)
                || !MAP_BINS.contains(&v.kpa)
                || !cells.insert((v.rpm, v.kpa))
                || v.n == 0
                || !v.value.is_finite()
                || v.value <= 0.
                || v.origin
                    .split(", ")
                    .any(|s| !matches!(s, "010B" | "0187 A" | "0187 B"))
            {
                return Err("Invalid VE table. No comparison made.".into());
            }
        }
        if self
            .trace
            .samples
            .iter()
            .flat_map(|s| &s.rows)
            .any(|r| !r.request.starts_with("01"))
        {
            return Err("Unexpected data in the reference recording.".into());
        }
        Ok(())
    }
    fn save(&self, dir: &Path) -> Result<PathBuf, String> {
        self.validate()?;
        let slug: String = self
            .title
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == ' ' || *c == '-')
            .take(40)
            .collect();
        for i in 0..100 {
            let p = dir.join(format!(
                "{}-{}-{}-{i:02}.wbref",
                self.at,
                if self.known { "reference" } else { "sample" },
                slug.trim()
            ));
            match write_json(&p, self, false) {
                Ok(()) => return Ok(p),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("Choose another name.".into())
    }
    fn label(&self) -> String {
        format!(
            "{} · {} · {} · ECU {:X} · {} · {} · {}",
            self.title,
            self.trace.vehicle.label(),
            self.trace.vehicle.registration,
            self.ecu,
            self.liters.map_or_else(
                || "Unconfirmed engine".to_owned(),
                |l| format!("{} {l} L", self.engine)
            ),
            if self.trace.demo {
                "Practice"
            } else {
                "Vehicle"
            },
            if self.known {
                "User-verified reference"
            } else {
                "Sample"
            }
        )
    }
    fn comparable(&self, other: &Reference, confirmed: bool) -> Result<(), &'static str> {
        if self.trace.demo != other.trace.demo {
            return Err("Practice data cannot be compared with vehicle data.");
        }
        if self
            .liters
            .zip(other.liters)
            .is_some_and(|(a, b)| (a - b).abs() > 0.0005)
        {
            return Err("Displacements differ. Choose a comparable engine.");
        }
        if !confirmed {
            return Err("Confirm the engines, ECU roles and operating conditions are comparable.");
        }
        Ok(())
    }
    fn paired(&self) -> BTreeMap<(u16, u16, u8), (f64, usize)> {
        let mut f = Feed::default();
        for s in &self.trace.samples {
            Workbench::reference_step(&mut f, s, self.trace.started_ms);
        }
        let mut result = BTreeMap::new();
        for b in &f.window.batches {
            for pid in [5, 6, 7, 8, 9, 11, 15, 16, 17] {
                if let Ok([rpm, load, n]) = b.aligned(self.ecu, [12, 4, pid])
                    && (500.0..6500.).contains(&rpm)
                {
                    let key = (
                        ((rpm / 500.) as u16) * 500,
                        ((load / 10.) as u16).min(9) * 10,
                        pid,
                    );
                    let e = result.entry(key).or_insert((0., 0));
                    e.1 += 1;
                    e.0 += (n - e.0) / (e.1 as f64);
                }
            }
        }
        result
    }
}

impl Workbench {
    pub(in crate::scanner) fn compare_airflow(&mut self, id: Option<u32>) {
        self.studio.source = id;
        self.studio.library.change_source(id);
        self.page = Page::Library;
    }
    fn reference_step(f: &mut Feed, s: &Sample, start: u64) {
        if s.live_poll.is_some_and(|p| p.received_ms < start) {
            f.interrupt();
            return;
        }
        f.observe(s);
    }
    fn benchmark(&self, id: u32, save: bool) -> Result<Reference, String> {
        if self.vin_conflict || self.air.mixed_identity || self.connecting {
            return Err("Verify the session identity first.".into());
        }
        let lib = &self.studio.library;
        if save && lib.known && lib.observed_ecu != Some(id) {
            return Err("Verify the known-good designation for the selected ECU.".into());
        }
        let liters = self.engine.confirmed_liters();
        let now = self.view_time();
        let batches = &self.studio.feed.window.batches;
        let mut trace = Capture::new(
            self.vehicle.clone(),
            self.demo,
            batches.front().map_or(now, buffer::Batch::start),
        );
        for b in batches {
            trace.samples.extend_from_slice(&b.samples);
        }
        Reference::isolate(&mut trace, id);
        let mut values = Vec::new();
        if let Some(l) = liters {
            let g = self.air.table.grid(id, Some(l));
            for (y, &kpa) in MAP_BINS.iter().enumerate() {
                for (x, &rpm) in RPM_BINS.iter().enumerate() {
                    let c = g.cells[y][x];
                    if let Some(v) = c.mean {
                        values.push(VePoint {
                            rpm,
                            kpa,
                            value: v,
                            n: c.n,
                            origin: c.map_sources(),
                        });
                    }
                }
            }
        }
        let record = Reference {
            version: 1,
            at: now,
            title: if save {
                lib.name.trim().to_string()
            } else {
                "Session snapshot".into()
            },
            known: save && lib.known,
            condition: if save {
                lib.note.trim().into()
            } else {
                String::new()
            },
            engine: if liters.is_some() {
                self.engine.name.trim().into()
            } else {
                String::new()
            },
            liters,
            ecu: id,
            values,
            trace,
            metrics: Default::default(),
        };
        record.validate()?;
        Ok(record)
    }
    pub(in crate::scanner) fn library_page(&mut self, ui: &mut Ui) {
        ui.heading("Reference library · Experiment");
        caption(
            ui,
            "Save the selected ECU’s session VE table and latest completed segment (up to 60 s). The local file includes vehicle details and raw replies. Known good is a technician designation.",
        );
        let ids: Vec<_> = self
            .air
            .table
            .ecus()
            .chain(self.studio.feed.maps.keys().copied())
            .collect();
        let id = self.pick_ecu(ui, ids);
        if self.studio.library.observed_ecu != id {
            self.studio.library.change_source(id);
        }
        let mut save = false;
        let mut current = false;
        {
            let lib = &mut self.studio.library;
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut lib.name)
                        .hint_text("Reference name")
                        .char_limit(100),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut lib.note)
                        .hint_text("Conditions and verification notes")
                        .char_limit(400),
                );
                ui.add_enabled_ui(id.is_some(), |ui| {
                    ui.checkbox(&mut lib.known, "I verified this known-good example");
                });
            });
            ui.horizontal_wrapped(|ui| {
                save = action(
                    ui,
                    "Save reference",
                    id.is_some()
                        && !lib.name.trim().is_empty()
                        && (!lib.known || !lib.note.trim().is_empty()),
                );
                current = ui
                    .add_enabled(id.is_some(), egui::Button::new("Snapshot session as B"))
                    .clicked();
                if ui.button("Refresh list").clicked() {
                    lib.indexed = false;
                }
                if ui.button("Airflow & VE").clicked() {
                    self.page = Page::Airflow;
                }
            });
        }
        let dir = self.root.join("references");
        if let Some(ecu) = id
            && (save || current)
        {
            let result = self.benchmark(ecu, save).and_then(|r| {
                if save {
                    r.save(&dir)?;
                }
                Ok(r)
            });
            if save && result.is_ok() {
                self.status = "Reference saved and selected as A.".into();
            }
            self.studio.library.replace_session(save, result);
        }
        let copy_at = self.now();
        let units = self.unit_preferences();
        let lib = &mut self.studio.library;
        if !lib.indexed {
            lib.list(&self.root);
        }
        let mut load = None;
        egui::ScrollArea::vertical()
            .id_salt("ref_list")
            .max_height(155.)
            .show(ui, |ui| {
                for path in &lib.paths {
                    ui.horizontal_wrapped(|ui| {
                        for side in ["A", "B"] {
                            if ui.button(side).clicked() {
                                load = Some((side, path.clone()));
                            }
                        }
                        ui.label(path.file_stem().unwrap().to_string_lossy());
                    });
                }
            });
        if let Some((side, path)) = load {
            let slot = if side == "A" {
                &mut lib.left
            } else {
                lib.session_b = false;
                &mut lib.right
            };
            *slot = None;
            lib.compatible = false;
            match Reference::load(&path) {
                Ok(r) => {
                    *slot = Some(r);
                    lib.error.clear();
                }
                Err(e) => lib.error = format!("Cannot load reference. {e}"),
            }
        }
        if !lib.error.is_empty() {
            ui.colored_label(AMBER, &lib.error);
        }
        let mut copy = None;
        for (name, r) in [("A", lib.left.as_ref()), ("B", lib.right.as_ref())] {
            if let Some(r) = r {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{name}   {}", r.label()));
                    ui.label(format!(
                        "{} · {} VE cells · {} readings",
                        recordings::recording_date(r.at),
                        r.values.len(),
                        r.trace.row_count()
                    ));
                    if !r.trace.samples.is_empty()
                        && ui
                            .small_button(format!("Copy {name} to Recordings"))
                            .clicked()
                    {
                        copy = Some(&r.trace);
                    }
                });
                if !r.condition.is_empty() {
                    caption(ui, &r.condition);
                }
            }
        }
        if let (Some(a), Some(b)) = (&lib.left, &lib.right) {
            ui.checkbox(
                &mut lib.compatible,
                "I verified comparable engines, ECU roles and operating conditions",
            );
            match a.comparable(b, lib.compatible) {
                Ok(()) => compare(ui, a, b, units),
                Err(reason) => caption(ui, reason),
            }
        }
        if let Some(c) = copy {
            let path = self.root.join("recordings").join(format!(
                "reference-{}-{}-{copy_at}.json",
                if c.demo { "practice" } else { "vehicle" },
                c.started_ms
            ));
            self.status = match write_json(&path, c, false) {
                Ok(()) => {
                    self.refresh_files();
                    "Recording copied. Open it in Recordings.".into()
                }
                Err(e) => format!("Copy failed. {e}"),
            };
        }
    }
}

fn compare(ui: &mut Ui, a: &Reference, b: &Reference, units: Units) {
    ui.add_space(10.);
    ui.heading("VE change · B minus A");
    caption(
        ui,
        "Same pressure and RPM bins only. Changes are percentage points. Sample counts are shown with each mean. No interpolation or pass/fail verdict.",
    );
    let mut n = 0;
    let pressure = units.conversion("kilopascal");
    egui::Grid::new("ve_delta").striped(true).show(ui, |ui| {
        for h in [
            "RPM",
            "Absolute MAP",
            "A · %",
            "B · %",
            "Δ points",
            "Sources A / B",
        ] {
            ui.strong(h);
        }
        ui.end_row();
        for v in &a.values {
            let Some(w) = b.values.iter().find(|w| w.rpm == v.rpm && w.kpa == v.kpa) else {
                continue;
            };
            ui.label(format!("{}–<{}", v.rpm, v.rpm + 500));
            ui.label(format!(
                "{:.2}–<{:.2} {}",
                pressure.apply(f64::from(v.kpa)).unwrap(),
                pressure
                    .apply(f64::from(airflow::map_upper(v.kpa)))
                    .unwrap(),
                units.pressure.label()
            ));
            ui.label(format!("{:.2} (n={})", v.value, v.n));
            ui.label(format!("{:.2} (n={})", w.value, w.n));
            ui.colored_label(ACCENT, format!("{:+.2}", w.value - v.value));
            ui.colored_label(
                if v.origin == w.origin { MUTED } else { AMBER },
                format!("{} / {}", v.origin, w.origin),
            );
            ui.end_row();
            n += 1;
        }
    });
    if n == 0 {
        caption(
            ui,
            "No overlapping VE cells. Each session needs confirmed displacement, MAP and steady samples.",
        );
    }
    ui.heading("Recorded inputs at matched RPM and calculated load");
    let ra = a.metrics.get_or_init(|| a.paired());
    let rb = b.metrics.get_or_init(|| b.paired());
    let mut count = 0;
    egui::Grid::new("load_match").striped(true).show(ui, |ui| {
        for h in ["RPM", "Load", "Input", "A", "B", "Δ", "Unit"] {
            ui.strong(h);
        }
        ui.end_row();
        for (&(rpm, load, pid), &(x, n)) in ra {
            let Some(&(y, m)) = rb.get(&(rpm, load, pid)) else {
                continue;
            };
            let (tag, unit) = match pid {
                5 => ("Coolant", "celsius"),
                6 => ("STFT 1", "percent"),
                7 => ("LTFT 1", "percent"),
                8 => ("STFT 2", "percent"),
                9 => ("LTFT 2", "percent"),
                11 => ("MAP", "kilopascal"),
                15 => ("IAT", "celsius"),
                16 => ("MAF", "gramsPerSecond"),
                17 => ("Throttle", "percent"),
                _ => continue,
            };
            let c = units.conversion(unit);
            let (x, y) = (c.apply(x).unwrap(), c.apply(y).unwrap());
            ui.label(format!("{rpm}–<{}", rpm + 500));
            ui.label(format!(
                "{load}–{}{}%",
                if load == 90 { "" } else { "<" },
                load + 10
            ));
            ui.label(tag);
            ui.label(format!("{x:.2} (n={n})"));
            ui.label(format!("{y:.2} (n={m})"));
            ui.colored_label(ACCENT, format!("{:+.2}", y - x));
            ui.label(c.unit(unit_label(unit)));
            ui.end_row();
            count += 1;
        }
    });
    if count == 0 {
        caption(
            ui,
            "No matching timed inputs. Include 0104 and 010C with the signals you want to compare.",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ECU, frame, offline, render};
    use super::super::walkthrough::exercise;
    use super::*;
    #[test]
    fn returning_from_another_studio_page_cannot_endorse_a_different_ecu() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, inbox) = offline(tmp.path());
        seed(&mut app);
        let old = app.benchmark(ECU, false).unwrap();
        app.studio.library.replace_session(false, Ok(old));
        app.studio.library.compatible = true;
        // Both ECUs are available. The shared picker was changed elsewhere.
        let mut other = frame(
            6,
            1500,
            &[(4, &[100]), (12, &[0x1c, 0x20]), (16, &[5, 0x78])],
        );
        for r in &mut other.rows {
            r.source = Some(ECU + 1);
        }
        app.studio.feed.observe(&other);
        app.open_guide("P0420".into(), Some(ECU + 1), "03".into());
        assert!(app.benchmark(ECU + 1, true).is_err());
        render(&mut app, Page::Library);
        let lib = &app.studio.library;
        assert_eq!(lib.observed_ecu, Some(ECU + 1));
        assert!(!lib.known && !lib.compatible && !lib.session_b && lib.right.is_none());
        let next = app.benchmark(ECU + 1, true).unwrap();
        assert_eq!(next.ecu, ECU + 1);
        assert!(!next.known);
        assert!(inbox.try_recv().is_err());
    }
    #[test]
    fn walkthrough_preserves_saved_ve_reference_but_rewind_discards_future_session_data() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, inbox) = offline(tmp.path());
        for after in [false, true] {
            let (capture, _) = exercise(after);
            let file = tmp.path().join(format!("practice-{after}.json"));
            write_json(&file, &capture, false).unwrap();
            assert!(app.open_recording(file));
            app.seek_replay(capture.end_ms());
            app.engine.name = "Practice 2.0".into();
            app.engine.liters = "2.0".into();
            app.engine.four_stroke = true;
            assert!(app.engine.confirm());
            render(&mut app, Page::Library);
            app.studio.library.name = "Practice before".into();
            let reference = app.benchmark(ECU, !after).unwrap();
            assert!(reference.trace.demo);
            assert_eq!(reference.trace.vehicle.vin, capture.vehicle.vin);
            assert_eq!(reference.at, capture.end_ms());
            assert!(
                reference
                    .values
                    .iter()
                    .any(|v| v.kpa == 18 && v.origin == "0187 A")
            );
            assert!(!reference.paired().is_empty());
            if !after {
                let path = reference.save(tmp.path()).unwrap();
                app.studio
                    .library
                    .replace_session(true, Reference::load(&path));
                assert!(app.studio.library.left.is_some());
            } else {
                app.studio.library.replace_session(false, Ok(reference));
                let lib = &mut app.studio.library;
                let (a, b) = (lib.left.as_ref().unwrap(), lib.right.as_ref().unwrap());
                assert!(a.at < b.at && a.comparable(b, true).is_ok());
                assert!(
                    a.values
                        .iter()
                        .any(|v| b.values.iter().any(|w| v.kpa == w.kpa && v.rpm == w.rpm))
                );
                lib.compatible = true;
                lib.known = true;
                app.seek_replay(capture.started_ms + 2100);
                let lib = &app.studio.library;
                assert!(lib.left.is_some() && lib.right.is_none());
                assert!(!lib.known && !lib.compatible && !lib.session_b);
            }
        }
        assert!(
            inbox
                .try_iter()
                .all(|c| matches!(c, Command::Disconnect { .. }))
        );
    }
    #[test]
    fn matching_ecu_recording_preserves_poll_end_and_legacy_file_on_load() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(tmp.path());
        app.studio.library.name = "Synthetic ECU".into();
        let mut first = frame(
            1,
            1000,
            &[(4, &[100]), (12, &[0x1c, 0x20]), (16, &[0x05, 0x78])],
        );
        first.live_poll.as_mut().unwrap().finished = false;
        let mut last = frame(1, 1040, &[(0x87, &[1, 2, 0x40, 0, 0])]);
        last.rows[0].source = Some(ECU + 1);
        last.map_0187_only = vec![ECU + 1];
        app.studio.feed.observe(&first);
        app.studio.feed.observe(&last);
        let mut r = app.benchmark(ECU, true).unwrap();
        assert_eq!(r.trace.row_count(), 3);
        assert!(r.trace.samples[1].rows.is_empty());
        assert!(r.trace.samples[1].map_0187_only.is_empty());
        assert!(r.trace.samples[1].live_poll.unwrap().finished);
        assert_eq!(r.trace.samples[1].live_poll.unwrap().received_ms, 1040);
        assert_eq!(r.paired()[&(1500, 30, 16)], (14., 1));
        assert!(app.benchmark(ECU + 2, true).is_err());
        r.trace.samples[1] = last;
        let file = tmp.path().join("legacy.wbref");
        save_json(&file, &r).unwrap();
        let original = std::fs::read(&file).unwrap();
        let loaded = Reference::load(&file).unwrap();
        assert_eq!(loaded.trace.row_count(), 3);
        assert_eq!(loaded.trace.end_ms(), 1040);
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }
    #[test]
    fn failed_comparison_and_airflow_source_changes_revoke_stale_session_results() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(tmp.path());
        seed(&mut app);
        let r = app.benchmark(ECU, true).unwrap();
        let l = &mut app.studio.library;
        l.left = Some(r.clone());
        l.replace_session(false, Ok(r.clone()));
        l.compatible = true;
        l.replace_session(false, Err("Failed snapshot".into()));
        assert!(l.right.is_none() && !l.compatible && l.left.is_some());
        l.replace_session(false, Ok(r));
        l.compatible = true;
        l.replace_session(true, Err("Write failed".into()));
        assert!(l.left.is_none() && !l.compatible && l.right.is_some());
        app.compare_airflow(Some(ECU + 1));
        assert_eq!(app.studio.source, Some(ECU + 1));
        assert_eq!(app.page, Page::Library);
        assert!(app.studio.library.right.is_none());
    }
    fn seed(app: &mut Workbench) {
        app.studio.library.change_source(Some(ECU));
        app.engine.name = "Synthetic".into();
        app.engine.liters = "2.0".into();
        app.engine.four_stroke = true;
        assert!(app.engine.confirm());
        for i in 1..=5 {
            let s = frame(
                i,
                i * 250,
                &[
                    (4, &[100]),
                    (11, &[18]),
                    (12, &[0x1c, 0x20]),
                    (15, &[65]),
                    (16, &[5, 0x78]),
                ],
            );
            app.air.replay(&s, "", 1);
            app.studio.feed.observe(&s);
        }
        app.studio.library.name = "Good idle".into();
        app.studio.library.note = "Synthetic warm idle".into();
        app.studio.library.known = true;
    }
    #[test]
    fn reference_comparison_preserves_samples_raw_recording_and_exact_bins() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = offline(tmp.path());
        seed(&mut app);
        let a = app.benchmark(ECU, true).unwrap();
        assert_eq!(a.values.len(), 1);
        assert_eq!((a.values[0].kpa, a.values[0].n), (18, 3));
        assert_eq!(a.paired()[&(1500, 30, 16)], (14., 5));
        let p = a.save(tmp.path()).unwrap();
        let before = std::fs::read(&p).unwrap();
        assert_ne!(p, a.save(tmp.path()).unwrap());
        let mut b = load_json::<Reference>(&p).unwrap();
        b.validate().unwrap();
        assert_eq!(b.trace.samples.len(), 5);
        b.values[0].value += 7.5;
        app.studio.library.left = Some(a.clone());
        app.studio.library.right = Some(b);
        app.studio.library.compatible = true;
        assert!(render(&mut app, Page::Library).iter().any(|v| v == "+7.50"));
        app.studio.library.right.as_mut().unwrap().values[0].kpa = 20;
        assert!(!render(&mut app, Page::Library).iter().any(|v| v == "+7.50"));
        assert_eq!(std::fs::read(p).unwrap(), before);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn library_rejects_bad_bins_duplicate_entries_and_incompatible_pairs() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(tmp.path());
        seed(&mut app);
        let a = app.benchmark(ECU, true).unwrap();
        let mut b = a.clone();
        b.trace.demo = false;
        assert!(a.comparable(&b, true).is_err());
        b.trace.demo = true;
        b.liters = Some(3.);
        assert!(a.comparable(&b, true).is_err());
        assert!(a.comparable(&a, false).is_err());
        b.values.push(b.values[0].clone());
        assert!(b.validate().is_err());
        b.values.pop();
        b.values[0].kpa = 17;
        assert!(b.validate().is_err());
        app.vin_conflict = true;
        assert!(app.benchmark(ECU, true).is_err());
    }
}
