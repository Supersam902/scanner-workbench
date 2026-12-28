//! Read-only review of saved emissions scans and optional live recordings.
//! A change is evidence for a technician to interpret, never a repair verdict.
use super::*;
use emissions_scan::State;
use readiness::{MonitorState, Period};
use recordings::recording_date;
use scan_comparison::{Assessment, Comparison};
use scan_history::{Entry, History};

#[derive(Default)]
pub(super) struct Repair {
    search: String,
    history: Option<Timeline>,
    error: String,
    tab: Tab,
    period: Period,
    changed_only: bool,
    show_unsupported: bool,
    clips: [Option<Trend>; 2],
    confirmation: bool,
    trace_error: String,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Tab {
    #[default]
    Timeline,
    Scans,
    Recordings,
}

type Monitors = BTreeMap<(u32, String), MonitorState>;

struct Visit {
    path: PathBuf,
    start: u64,
    date: String,
    stage: Option<ClearScanStage>,
    interrupted: bool,
    incomplete: bool,
    monitors: [Monitors; 2],
    code_conflict: bool,
}

fn identity(mut vehicle: Vehicle, vins: impl Iterator<Item = String>) -> Result<Vehicle, String> {
    vehicle.vin = vehicle.vin.trim().to_ascii_uppercase();
    if !vehicle.vin.is_empty() && !valid_vin(&vehicle.vin) {
        return Err("The saved VIN is invalid.".into());
    }
    for vin in vins.filter(|v| valid_vin(v)) {
        if !vehicle.vin.is_empty() && !vehicle.vin.eq_ignore_ascii_case(vin.trim()) {
            return Err("Conflicting VIN replies. Comparison unavailable.".into());
        }
        vehicle.vin = vin.trim().to_ascii_uppercase();
    }
    if !vehicle.has_identity() {
        return Err("A VIN or plate is needed to match saved evidence.".into());
    }
    Ok(vehicle)
}

// A plate-only visit cannot bridge two different VINs. Both sides must
// have a matching VIN or both must be identified by plate alone.
fn same(a: &Vehicle, b: &Vehicle) -> bool {
    valid_vin(&a.vin) == valid_vin(&b.vin) && scan_comparison::same_vehicle(a, b)
}

fn open(path: &Path) -> Result<Arc<Snapshot>, String> {
    let mut reader = History::default();
    reader.select(path.to_path_buf())?;
    let (_, mut scan) = reader
        .selected
        .take()
        .ok_or("The saved scan is unavailable.")?;
    let meta = scan
        .emissions_scan
        .as_ref()
        .ok_or("No emissions scan in this file.")?;
    if meta.ended_ms.is_some_and(|t| t != scan.at_ms)
        || scan.rows.len() + scan.failures.len() > MAX_CAPTURE_ROWS
        || scan
            .rows
            .iter()
            .chain(&scan.failures)
            .any(|v| !valid_recorded_reading(&v.reading))
    {
        return Err("The scan contains invalid readings or dates.".into());
    }
    let v = identity(
        scan.vehicle.clone(),
        scan.rows
            .iter()
            .filter(|r| r.reading.request == "0902")
            .map(|r| r.reading.value.clone()),
    )?;
    let view = Arc::make_mut(&mut scan);
    view.vehicle = v;
    mask_unverified_lists(view);
    Ok(scan)
}

// This is a private, in-memory view for the repair comparison only. Never
// rewrite the saved evidence. The comparison uses the last row for each
// service and ECU, which cannot resolve ambiguous lists from an import.
fn mask_unverified_lists(scan: &mut Snapshot) {
    let mut seen = BTreeSet::new();
    let mut invalid = BTreeSet::new();
    for row in &scan.rows {
        let r = &row.reading;
        let Some(category) = codes::Category::from_request(&r.request) else {
            continue;
        };
        let key = (r.source, category.request());
        if !seen.insert(key) || !current(scan, row) || !codes::verified_list(r) {
            invalid.insert(key);
        }
    }
    if invalid.is_empty() {
        return;
    }
    for row in &mut scan.rows {
        let r = &mut row.reading;
        if let Some(category) = codes::Category::from_request(&r.request)
            && invalid.contains(&(r.source, category.request()))
        {
            r.value = "Unavailable".into();
        }
    }
}

fn current(scan: &Snapshot, row: &Stamped) -> bool {
    !scan.predates_scan(row)
        && scan.evidence_issue(row).is_none()
        && !unavailable(&row.reading)
        && !row.reading.is_signal_failure()
        && row.reading.status == "ECU responded"
        && row.reading.source.is_some()
}

fn monitor_states(scan: &Snapshot, period: Period) -> Monitors {
    if scan
        .emissions_scan
        .as_ref()
        .is_none_or(|s| s.state != State::Finished)
    {
        return BTreeMap::new();
    }
    let reports = readiness::reports(
        scan.rows.iter().filter(|row| !scan.predates_scan(row)),
        scan.failures.iter().filter(|row| !scan.predates_scan(row)),
        period,
        |row| scan.predates_clear(row),
        |row| scan.refresh_failed(row),
    );
    let mut cells = Monitors::new();
    for report in reports {
        let Some(source) = report.source else {
            continue;
        };
        if report.historical || report.refresh_failed || report.latest.is_none() {
            continue;
        }
        if scan.rows.iter().any(|s| {
            s.reading.source == Some(source)
                && s.reading.request == period.request()
                && !current(scan, s)
        }) {
            continue;
        }
        for m in report.monitors {
            cells.insert((source, m.name.to_owned()), m.state);
        }
    }
    cells
}

fn mismatched_count(scan: &Snapshot) -> bool {
    scan.rows
        .iter()
        .filter(|s| {
            s.reading.request == "0101"
                && s.reading.name == "Number of DTCs stored in this ECU"
                && current(scan, s)
        })
        .any(|s| {
            let n = s.reading.value.parse::<usize>().ok();
            let codes = scan.rows.iter().find(|r| {
                r.reading.request == "03"
                    && r.reading.source == s.reading.source
                    && current(scan, r)
            });
            codes.is_none_or(|r| n != Some(codes::identifiers(&r.reading.value).count()))
        })
}

impl Visit {
    fn new(path: PathBuf, s: &Snapshot) -> Self {
        let scan = s.emissions_scan.as_ref().expect("validated emissions scan");
        let interrupted = scan.state != State::Finished;
        let monitors = [
            monitor_states(s, Period::SinceClear),
            monitor_states(s, Period::DriveCycle),
        ];
        let code_conflict = mismatched_count(s);
        let incomplete = interrupted
            || code_conflict
            || scan.checks().any(|(_, v)| v.is_none())
            || !s.failures.is_empty()
            || s.rows.iter().any(|r| {
                codes::Category::from_request(&r.reading.request).is_some() && !current(s, r)
            })
            || monitors.iter().any(BTreeMap::is_empty)
            || ["03", "07", "0A"].iter().any(|req| {
                !s.rows
                    .iter()
                    .any(|r| r.reading.request == *req && current(s, r))
            });
        Self {
            path,
            start: scan.started_ms,
            date: recording_date(scan.started_ms),
            stage: scan.clear_stage,
            interrupted,
            incomplete,
            monitors,
            code_conflict,
        }
    }
    fn status(&self) -> &'static str {
        if self.interrupted {
            "Interrupted"
        } else if self.code_conflict {
            "Code count unverified"
        } else if self.incomplete {
            "Partial coverage"
        } else {
            "Scan finished"
        }
    }
    fn label(&self) -> String {
        let stage = self.stage.map_or("", ClearScanStage::label);
        format!("{}  ·  {}  {}", self.date, self.status(), stage)
    }
    fn states(&self, period: Period) -> &Monitors {
        &self.monitors[usize::from(period == Period::DriveCycle)]
    }
}

struct Timeline {
    after: Arc<Snapshot>,
    end: Visit,
    candidates: VecDeque<PathBuf>,
    earlier: Vec<Visit>,
    skipped: usize,
    before: Option<usize>,
    comparison: Option<Comparison>,
    error: String,
}

impl Timeline {
    fn choose(path: &Path, entries: &[Entry]) -> Result<Self, String> {
        let after = open(path)?;
        let end = Visit::new(path.to_owned(), &after);
        let candidates = entries
            .iter()
            .rev()
            .filter(|entry| entry.path != path && entry.precedes(&after))
            .map(|entry| entry.path.clone())
            .collect();
        Ok(Self {
            after,
            end,
            candidates,
            earlier: vec![],
            skipped: 0,
            before: None,
            comparison: None,
            error: String::new(),
        })
    }
    // Load at most one older scan per frame. Only the later snapshot and
    // compact per-visit summaries stay in memory.
    fn advance(&mut self) {
        let Some(path) = self.candidates.pop_front() else {
            return;
        };
        match open(&path) {
            Ok(scan)
                if scan.demo == self.after.demo
                    && same(&scan.vehicle, &self.after.vehicle)
                    && scan.at_ms <= self.end.start
                    && scan
                        .emissions_scan
                        .as_ref()
                        .is_some_and(|s| s.started_ms < self.end.start) =>
            {
                self.earlier.push(Visit::new(path, &scan));
            }
            _ => self.skipped += 1,
        }
        if self.candidates.is_empty() {
            self.earlier.sort_by_key(|v| v.start);
            if let Some(last) = self.earlier.len().checked_sub(1) {
                self.compare(last);
            }
        }
    }
    fn compare(&mut self, index: usize) {
        self.comparison = None;
        self.before = None;
        self.error.clear();
        let Some(visit) = self.earlier.get(index) else {
            return;
        };
        let (path, start) = (visit.path.clone(), visit.start);
        let result = open(&path).and_then(|scan| {
            if !same(&self.after.vehicle, &scan.vehicle)
                || scan
                    .emissions_scan
                    .as_ref()
                    .is_none_or(|s| s.started_ms != start)
            {
                return Err("The saved selection changed. Refresh scans.".into());
            }
            let comparison = Comparison::new(&scan, &self.after)?;
            let updated = Visit::new(path, &scan);
            self.earlier[index] = updated;
            Ok(comparison)
        });
        match result {
            Ok(c) => {
                self.before = Some(index);
                self.comparison = Some(c);
            }
            Err(e) => self.error = e,
        }
    }
    fn visits(&self) -> impl Iterator<Item = &Visit> + Clone {
        self.earlier.iter().chain(std::iter::once(&self.end))
    }
    fn assessment(&self, assessment: Assessment) -> Assessment {
        let prior = self.before.and_then(|i| self.earlier.get(i));
        if self.end.interrupted
            || prior.is_none_or(|v| v.interrupted)
            || matches!(
                assessment,
                Assessment::NoLongerReported | Assessment::NewCode
            ) && (self.end.code_conflict || prior.is_some_and(|v| v.code_conflict))
        {
            Assessment::Unverified
        } else {
            assessment
        }
    }
}

#[derive(Default)]
struct Summary {
    n: usize,
    first: f64,
    last: f64,
    mean: f64,
}
impl Summary {
    fn add(&mut self, v: f64) {
        if self.n == 0 {
            self.first = v;
        }
        self.last = v;
        self.n += 1;
        self.mean += (v - self.mean) / self.n as f64;
    }
}

type Key = (u32, u16, u8, u8);
struct Trend {
    start: u64,
    end: u64,
    label: String,
    cells: BTreeMap<Key, Summary>,
    polls: usize,
    omitted: usize,
}

const SIGNALS: &[(u8, &str, &str)] = &[
    (5, "Coolant", "celsius"),
    (6, "STFT 1", "percent"),
    (7, "LTFT 1", "percent"),
    (8, "STFT 2", "percent"),
    (9, "LTFT 2", "percent"),
    (11, "MAP 010B", "kilopascal"),
    (15, "IAT", "celsius"),
    (16, "MAF", "gramsPerSecond"),
    (17, "Throttle", "percent"),
    (66, "ECU voltage", "volts"),
];

impl Trend {
    fn from_recording(
        c: Capture,
        vehicle: &Vehicle,
        demo: bool,
        label: String,
    ) -> Result<Self, String> {
        c.validate()?;
        let id = identity(
            c.vehicle.clone(),
            c.samples
                .iter()
                .flat_map(|s| &s.rows)
                .filter(|r| r.request == "0902")
                .map(|r| r.value.clone()),
        )?;
        if c.demo != demo || !same(&id, vehicle) {
            return Err(
                "Recording and scans must match the same vehicle and practice status.".into(),
            );
        }
        let mut result = Self {
            start: c.started_ms,
            end: c.end_ms(),
            label,
            cells: BTreeMap::new(),
            polls: 0,
            omitted: 0,
        };
        let mut last_done = None;
        let mut pending: Vec<Sample> = Vec::new();
        let mut last_ms = 0;
        for s in c.samples {
            if s.clear_requested || s.rows.iter().any(|r| r.request == "04") {
                return Err("This recording spans a clear request. Use separate recordings from each side of the repair.".into());
            }
            let Some(p) = s.live_poll else {
                if s.graph_break || s.rows.iter().any(|r| r.request.starts_with("01")) {
                    if !pending.is_empty() {
                        result.omitted += 1;
                    }
                    pending.clear();
                }
                continue;
            };
            if p.received_ms < c.started_ms
                || p.received_ms > s.at_ms
                || p.received_ms == 0
                || p.received_ms < last_ms
                || s.graph_break
                || s.replace.is_some()
                || last_done.is_some_and(|v| p.id <= v)
            {
                return Err(
                    "Invalid or repeated recording timestamps. Comparison unavailable.".into(),
                );
            }
            if pending
                .last()
                .and_then(|s| s.live_poll)
                .is_some_and(|prev| prev.id != p.id)
            {
                pending.clear();
                result.omitted += 1;
            }
            last_ms = p.received_ms;
            pending.push(s);
            if !p.finished {
                continue;
            }
            last_done = Some(p.id);
            let batch = buffer::Batch::new(std::mem::take(&mut pending), 0);
            let mut accepted = false;
            let ecus = batch.ecus();
            if ecus.len() > 16 {
                return Err("Too many ECU sources in one poll.".into());
            }
            for ecu in ecus {
                for &(pid, _, _) in SIGNALS {
                    if let Ok([rpm, load, v]) = batch.aligned(ecu, [12, 4, pid])
                        && (500.0..6500.0).contains(&rpm)
                    {
                        let key = (
                            ecu,
                            (rpm / 500.) as u16 * 500,
                            ((load / 10.) as u8).min(9) * 10,
                            pid,
                        );
                        result.cells.entry(key).or_default().add(v);
                        accepted = true;
                    }
                }
            }
            if accepted {
                result.polls += 1;
            } else {
                result.omitted += 1;
            }
        }
        if !pending.is_empty() {
            result.omitted += 1;
        }
        if result.cells.is_empty() {
            return Err("No matched timed inputs. Record RPM, calculated load and a supported signal in the same poll.".into());
        }
        Ok(result)
    }
    fn ordered(&self, later: &Self, scan_a: u64, scan_b: u64) -> bool {
        self.end < later.start && self.end < scan_b && later.start > scan_a
    }
}

fn draw_timeline(
    ui: &mut Ui,
    review: &Timeline,
    period: Period,
    show_unsupported: bool,
    changed: bool,
) {
    caption(
        ui,
        "Read from left to right. Each column is a saved observation. The exact completion time and whether a test is running remain unknown.",
    );
    if period == Period::DriveCycle {
        caption(
            ui,
            "Each result belongs to the drive cycle at that visit. A later scan can cover a different cycle.",
        );
    }
    let mut keys = BTreeSet::new();
    for v in review.visits() {
        for (key, state) in v.states(period) {
            if show_unsupported || *state != MonitorState::Unsupported {
                keys.insert(key.clone());
            }
        }
    }
    if keys.is_empty() {
        ui.colored_label(AMBER, "No verified monitors for this period and filter.");
        return;
    }
    egui::ScrollArea::horizontal().id_salt("readiness_visits").show(ui,|ui|{
        egui::Grid::new("readiness_path").striped(true).spacing(egui::vec2(16.,9.)).show(ui,|ui|{
            ui.strong("ECU");ui.strong("Monitor");
            for v in review.visits(){
                ui.vertical(|ui|{
                    ui.strong(v.date.replace("  ","\n"));
                    ui.colored_label(if v.incomplete{AMBER}else{MUTED},v.status());
                    if let Some(stage)=v.stage{ui.small(stage.label());}
                });
            }
            ui.end_row();
            let mut shown=0;
            for key in keys{
                let states:Vec<_>=review.visits().map(|v|v.states(period).get(&key).copied()).collect();
                if changed && !states.windows(2).any(|p|p[0]!=p[1]){continue;}
                shown+=1;
                ui.monospace(ecu_label(Some(key.0)));ui.label(&key.1);
                let mut prev:Option<MonitorState>=None;
                for current in states{
                    let label=current.map_or("Unverified",MonitorState::completion_label);
                    let color=match current{
                        None|Some(MonitorState::NotReady|MonitorState::DisabledOrUnknown)=>AMBER,
                        Some(MonitorState::Ready)=>INK,
                        _=>MUTED,
                    };
                    if let (Some(prior), Some(now)) = (prev, current) && prior != now {
                        ui.colored_label(color, RichText::new(label).strong())
                            .on_hover_text(format!("Prior observation · {}", prior.completion_label()));
                    } else {
                        ui.colored_label(color, label);
                    }
                    prev=current;
                }
                ui.end_row();
            }
            if shown==0{ui.label("No changes shown for this filter.");ui.end_row();}
        });
    });
}

fn draw_scans(ui: &mut Ui, t: &Timeline) {
    let Some(c) = t.comparison.as_ref() else {
        return;
    };
    let partial = t.end.incomplete || t.before.is_none_or(|i| t.earlier[i].incomplete);
    if partial {
        ui.colored_label(AMBER,"Incomplete scan coverage. Missing replies and interrupted scans cannot establish that a code was cleared.");
    }
    caption(
        ui,
        "Review stored, pending and permanent codes separately. An absent code alone cannot confirm a successful repair. Check monitor completion and compare the operating conditions.",
    );
    for (i, section) in c.sections.iter().enumerate() {
        ui.add_space(6.);
        ui.strong(section.title);
        egui::ScrollArea::horizontal()
            .id_salt(("repair_section", i))
            .show(ui, |ui| {
                egui::Grid::new(("scan_evidence", i))
                    .striped(true)
                    .spacing(egui::vec2(16., 7.))
                    .show(ui, |ui| {
                        for h in ["ECU", "Item", "Before", "After", "Finding"] {
                            ui.strong(h);
                        }
                        ui.end_row();
                        for change in &section.changes {
                            let status = t.assessment(change.assessment);
                            ui.monospace(ecu_label(change.source));
                            ui.label(&change.item);
                            ui.label(&change.before);
                            ui.label(&change.after);
                            let color = match status {
                                Assessment::NewCode
                                | Assessment::StillReported
                                | Assessment::Unverified => AMBER,
                                Assessment::Unchanged => MUTED,
                                _ => ACCENT,
                            };
                            ui.colored_label(color, status.label());
                            ui.end_row();
                        }
                    });
            });
    }
}

fn draw_trends(ui: &mut Ui, a: &Trend, b: &Trend, units: Units) {
    caption(
        ui,
        "Averages compare matching ECU, 500 RPM and 10% calculated-load bands. Each signal, RPM and load must arrive within 100 ms in the same completed poll. Hover for first and last samples.",
    );
    let matching = a.cells.keys().filter(|k| b.cells.contains_key(k)).count();
    if matching == 0 {
        ui.colored_label(
            AMBER,
            "No matching populated bands. No values were inferred.",
        );
        return;
    }
    ui.label(format!("{matching} comparable measurements"));
    egui::ScrollArea::horizontal()
        .id_salt("repair_trends")
        .show(ui, |ui| {
            egui::Grid::new("matched_live_data")
                .striped(true)
                .spacing(egui::vec2(16., 8.))
                .show(ui, |ui| {
                    for h in [
                        "ECU", "RPM", "Load", "Signal", "Before", "After", "Change", "Unit",
                    ] {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for (&key, x) in &a.cells {
                        let Some(y) = b.cells.get(&key) else {
                            continue;
                        };
                        let (ecu, rpm, load, pid) = key;
                        let Some(&(_, name, unit)) = SIGNALS.iter().find(|v| v.0 == pid) else {
                            continue;
                        };
                        let c = units.conversion(unit);
                        let (Some(first), Some(second)) = (c.apply(x.mean), c.apply(y.mean)) else {
                            continue;
                        };
                        ui.monospace(ecu_label(Some(ecu)));
                        ui.label(format!("{rpm}–<{}", rpm + 500));
                        ui.label(format!(
                            "{load}–{}{}%",
                            if load == 90 { "" } else { "<" },
                            load + 10
                        ));
                        ui.label(name);
                        for (item, mean) in [(x, first), (y, second)] {
                            let r = ui.label(format!("{mean:.2} (n={})", item.n));
                            if let (Some(a), Some(b)) = (c.apply(item.first), c.apply(item.last)) {
                                r.on_hover_text(format!("First {a:.2} · Last {b:.2}"));
                            }
                        }
                        ui.colored_label(ACCENT, format!("{:+.2}", second - first));
                        ui.label(c.unit(unit_label(unit)));
                        ui.end_row();
                    }
                });
        });
}

impl Repair {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
    fn clear_clips(&mut self) {
        self.clips = Default::default();
        self.confirmation = false;
        self.trace_error.clear();
    }
    fn select(&mut self, path: &Path, entries: &[Entry]) {
        self.clear_clips();
        self.history = None;
        self.error.clear();
        match Timeline::choose(path, entries) {
            Ok(history) => self.history = Some(history),
            Err(e) => self.error = e,
        }
    }
    fn recordings(&mut self, ui: &mut Ui, files: &[recordings::SavedRecording], units: Units) {
        let Some(t) = self.history.as_ref() else {
            return;
        };
        let Some(i) = t.before else {
            return;
        };
        caption(
            ui,
            "Choose recordings from the two visits. Vehicle identity and practice status must match the selected scans. The recording timestamps must fall on the correct side of the other visit.",
        );
        for (side, slot) in self.clips.iter_mut().enumerate() {
            let mut chosen = None;
            ui.horizontal_wrapped(|ui| {
                ui.strong(if side == 0 { "Before" } else { "After" });
                egui::ComboBox::from_id_salt(("repair_clip", side))
                    .width(320.)
                    .selected_text(
                        slot.as_ref()
                            .map_or("Select recording", |c| c.label.as_str()),
                    )
                    .show_ui(ui, |ui| {
                        for file in files {
                            ui.push_id(&file.path, |ui| {
                                if ui.selectable_label(false, &file.label).clicked() {
                                    chosen = Some(file);
                                }
                            });
                        }
                    });
            });
            if let Some(file) = chosen {
                self.confirmation = false;
                self.trace_error.clear();
                *slot = None;
                match load_json::<Capture>(&file.path).and_then(|c| {
                    Trend::from_recording(c, &t.after.vehicle, t.after.demo, file.label.clone())
                }) {
                    Ok(data) => *slot = Some(data),
                    Err(e) => self.trace_error = e,
                }
            }
            if let Some(c) = slot {
                ui.small(format!(
                    "{} · {} usable polls · {} omitted",
                    recording_date(c.start),
                    c.polls,
                    c.omitted
                ));
            }
        }
        if !self.trace_error.is_empty() {
            ui.colored_label(AMBER, &self.trace_error);
        }
        if files.is_empty() {
            caption(
                ui,
                "No saved recordings. Record a comparable session on each side of a repair.",
            );
        }
        let [Some(a), Some(b)] = &self.clips else {
            return;
        };
        if !a.ordered(b, t.earlier[i].start, t.end.start) {
            ui.colored_label(
                AMBER,
                "Recording order overlaps or conflicts with the two visits.",
            );
            return;
        }
        ui.checkbox(&mut self.confirmation,"I verified the before and after recordings, ECU roles and comparable operating conditions");
        if self.confirmation {
            draw_trends(ui, a, b, units);
        }
    }
}

impl Workbench {
    pub(in crate::scanner) fn repair_page(&mut self, ui: &mut Ui) {
        ui.heading("Repair verification");
        let units = self.unit_preferences();
        let mut refresh = false;
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.studio.repair.search)
                    .hint_text("Find a later scan by vehicle, date or work order")
                    .desired_width(365.),
            );
            refresh = ui.button("Refresh scans and recordings").clicked();
            if ui.button("Scan history").clicked() {
                self.page = Page::ScanHistory;
            }
        });
        if refresh || self.scan_history.entries.is_none() {
            self.scan_history.refresh(&self.root.join("scans"));
            self.refresh_files();
            if refresh {
                self.studio.repair.history = None;
                self.studio.repair.clear_clips();
                self.studio.repair.error.clear();
            }
        }
        let repair = &mut self.studio.repair;
        let entries = self.scan_history.entries.as_deref().unwrap_or_default();
        if let Some(error) = &self.scan_history.problem {
            ui.colored_label(AMBER, error);
        }
        if self.scan_history.pending_count() > 0 {
            ui.colored_label(AMBER, "Unsaved scans are missing from this review.");
        }
        if entries.is_empty() {
            caption(ui, "Save an emissions scan to start a readiness timeline.");
            return;
        }
        let mut select = None;
        let filter = repair.search.to_lowercase();
        egui::ComboBox::from_id_salt("repair_after")
            .width(ui.available_width().min(800.))
            .selected_text(
                repair
                    .history
                    .as_ref()
                    .map_or("Choose the later scan", |t| t.end.date.as_str()),
            )
            .show_ui(ui, |ui| {
                let mut found = false;
                for entry in entries.iter().filter(|e| e.matches(&filter)) {
                    found = true;
                    ui.push_id(&entry.path, |ui| {
                        let label = format!(
                            "{} · {} · {} · {}",
                            entry.date,
                            entry.title,
                            entry.vehicle_id(),
                            entry.state.label()
                        );
                        if ui.selectable_label(false, label).clicked() {
                            select = Some(entry.path.clone());
                        }
                    });
                }
                if !found {
                    caption(ui, "No matching scans.");
                }
            });
        if let Some(path) = select {
            repair.select(&path, entries);
        }
        if !repair.error.is_empty() {
            ui.colored_label(AMBER, &repair.error);
        }
        let Some(t) = repair.history.as_mut() else {
            caption(
                ui,
                "Select a saved scan. Earlier visits with a matching VIN or matching plate-only identity appear automatically.",
            );
            return;
        };
        t.advance();
        let vehicle = &t.after.vehicle;
        ui.horizontal_wrapped(|ui| {
            ui.strong(vehicle.label());
            if t.after.demo {
                ui.colored_label(AMBER, "Practice");
            }
            if valid_vin(&vehicle.vin) {
                ui.monospace(&vehicle.vin);
            } else {
                ui.colored_label(
                    AMBER,
                    format!("Plate match only · {}", vehicle.registration),
                );
            }
            ui.label(t.end.label());
        });
        if !t.candidates.is_empty() {
            ui.spinner();
            caption(
                ui,
                &format!("Reading earlier scans · {} remaining", t.candidates.len()),
            );
            ui.ctx().request_repaint();
            return;
        }
        if t.skipped != 0 {
            ui.colored_label(
                AMBER,
                format!(
                    "{} earlier entries could not be verified. History may have gaps.",
                    t.skipped
                ),
            );
        }
        ui.horizontal_wrapped(|ui| {
            for (tab, title) in [
                (Tab::Timeline, "Readiness timeline"),
                (Tab::Scans, "Before / after"),
                (Tab::Recordings, "Recorded trends"),
            ] {
                ui.selectable_value(&mut repair.tab, tab, title);
            }
        });
        if repair.tab == Tab::Timeline {
            ui.horizontal_wrapped(|ui| {
                for p in [Period::SinceClear, Period::DriveCycle] {
                    ui.selectable_value(&mut repair.period, p, p.label());
                }
                ui.checkbox(&mut repair.changed_only, "Changes only");
                ui.checkbox(&mut repair.show_unsupported, "Show unsupported");
            });
            draw_timeline(
                ui,
                t,
                repair.period,
                repair.show_unsupported,
                repair.changed_only,
            );
            return;
        }
        if t.earlier.is_empty() {
            caption(
                ui,
                "No earlier matching scan. The comparison requires two non-overlapping visits.",
            );
            return;
        }
        let mut choice = None;
        egui::ComboBox::from_id_salt("repair_before")
            .width(435.)
            .selected_text(t.before.map_or_else(
                || "Choose the earlier scan".into(),
                |i| format!("Before · {}", t.earlier[i].label()),
            ))
            .show_ui(ui, |ui| {
                for (i, v) in t.earlier.iter().enumerate().rev() {
                    if ui
                        .selectable_label(t.before == Some(i), v.label())
                        .clicked()
                    {
                        choice = Some(i);
                    }
                }
            });
        if let Some(i) = choice {
            t.compare(i);
            repair.clips = Default::default();
            repair.confirmation = false;
            repair.trace_error.clear();
        }
        if !t.error.is_empty() {
            ui.colored_label(AMBER, &t.error);
        }
        if repair.tab == Tab::Scans {
            draw_scans(ui, t);
        } else {
            repair.recordings(ui, &self.saved_recordings, units);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ECU, frame, offline, render};
    use super::super::walkthrough::exercise;
    use super::*;

    const VIN: &str = "TESTA000000000001";
    const OTHER: &str = "TESTB000000000002";
    fn vehicle(vin: &str) -> Vehicle {
        Vehicle {
            vin: vin.to_string(),
            registration: "TEST ONLY".into(),
            model: "Fixture".into(),
            ..Default::default()
        }
    }
    fn row(ecu: u32, req: &str, name: &str, value: &str) -> Reading {
        Reading {
            source: Some(ecu),
            request: req.into(),
            name: name.into(),
            value: value.into(),
            unit: String::new(),
            numeric: None,
            raw: String::new(),
            status: "ECU responded".into(),
            signal_failure: false,
        }
    }
    fn scan(start: u64, ready: bool, interrupted: bool) -> Snapshot {
        let mut results = Results::default();
        results.apply(&Sample {
            at_ms: start,
            emissions_scan: Some(ScanEvent::Started),
            ..Default::default()
        });
        let none = "No codes reported by this ECU";
        let rows = vec![
            row(ECU, "0101", "Ignition monitor type", "Spark"),
            row(
                ECU,
                "0101",
                "Catalyst monitoring",
                if ready { "Ready" } else { "Not ready" },
            ),
            row(
                ECU,
                "0101",
                "Number of DTCs stored in this ECU",
                if ready { "0" } else { "1" },
            ),
            row(
                ECU,
                "0101",
                "Malfunction indicator lamp",
                if ready { "Off" } else { "On" },
            ),
            row(ECU + 1, "0101", "Catalyst monitoring", "Not ready"),
            row(ECU, "0141", "Ignition monitor type", "Spark"),
            row(
                ECU,
                "0141",
                "Catalyst monitoring",
                "Disabled or unsupported",
            ),
            row(
                ECU,
                "03",
                "Stored codes",
                if ready { none } else { "P0420" },
            ),
            row(ECU, "07", "Pending codes", none),
            row(ECU, "0A", "Permanent codes", "P0420"),
            row(ECU, "0902", "VIN", VIN),
            row(ECU, "020200", "Freeze frame trigger", "P0420"),
        ];
        results.apply(&Sample {
            at_ms: start + 1,
            rows,
            ..Default::default()
        });
        results.apply(&Sample {
            at_ms: start + 2,
            emissions_scan: Some(if interrupted {
                ScanEvent::Interrupted
            } else {
                ScanEvent::Finished
            }),
            ..Default::default()
        });
        Snapshot::from_emissions_scan(&vehicle(VIN), true, &results).unwrap()
    }
    #[test]
    fn failed_or_ambiguous_pending_replies_cannot_imply_a_code_disappeared() {
        let tmp = tempfile::tempdir().unwrap();
        let mut before = scan(1000, false, false);
        before
            .rows
            .iter_mut()
            .find(|s| s.reading.request == "07")
            .unwrap()
            .reading
            .value = "P0420".into();
        for case in 0..5 {
            let mut after = scan(2000, true, false);
            let index = after
                .rows
                .iter()
                .position(|s| s.reading.request == "07")
                .unwrap();
            let mut second = after.rows[index].clone();
            second.reading.source = Some(ECU + 1);
            after.rows.push(second);
            match case {
                0 => after.rows[index].reading.signal_failure = true,
                1 => after.rows[index].reading.status = "Read failed".into(),
                2 => after.rows[index].reading.value = "P0300, P0300".into(),
                3 => after.rows[index].reading.value = "P04".into(),
                _ => {
                    let mut duplicate = after.rows[index].clone();
                    duplicate.reading.value = "P0420".into();
                    after.rows.insert(index, duplicate);
                }
            }
            let path = tmp.path().join(format!("after-{case}.json"));
            save_json(&path, &after).unwrap();
            let original = std::fs::read(&path).unwrap();
            let view = open(&path).unwrap();
            assert!(Visit::new(path.clone(), &view).incomplete);
            let comparison = Comparison::new(&before, &view).unwrap();
            let rows = &comparison.sections[0].changes;
            let pending = rows
                .iter()
                .find(|r| r.source == Some(ECU) && r.item == "Pending P0420")
                .unwrap();
            assert!(pending.assessment == Assessment::Unverified, "case {case}");
            assert_eq!(pending.after, "Unverified", "case {case}");
            assert!(
                rows.iter()
                    .any(|r| r.item == "Stored P0420"
                        && r.assessment == Assessment::NoLongerReported)
            );
            assert!(view.rows.iter().any(|s| s.reading.source == Some(ECU + 1)
                && s.reading.request == "07"
                && codes::verified_list(&s.reading)));
            assert_eq!(std::fs::read(path).unwrap(), original);
        }
    }

    #[test]
    fn walkthrough_reviews_both_visits_without_declaring_the_permanent_code_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, inbox) = offline(tmp.path());
        let scans = tmp.path().join("scans");
        let mut clips = Vec::new();
        for after in [false, true] {
            let (cap, snapshot) = exercise(after);
            let file = tmp.path().join(format!("practice-{after}.json"));
            write_json(&file, &cap, false).unwrap();
            clips.push(load_json::<Capture>(&file).unwrap());
            assert!(app.scan_history.archive(&scans, Arc::new(snapshot)).1);
        }
        app.scan_history.refresh(&scans);
        let entries = app.scan_history.entries.as_ref().unwrap();
        assert_eq!(entries.len(), 2);
        app.studio.repair.select(&entries[0].path, entries);
        let t = app.studio.repair.history.as_mut().unwrap();
        while !t.candidates.is_empty() {
            t.advance();
        }
        assert_eq!(t.before, Some(0));
        let codes = &t.comparison.as_ref().unwrap().sections[0].changes;
        assert!(codes.iter().any(|c| c.item == "Stored P0420"
            && t.assessment(c.assessment) == Assessment::NoLongerReported));
        assert!(codes.iter().any(|c| c.item == "Permanent P0420"
            && t.assessment(c.assessment) == Assessment::StillReported));
        let mut trends = clips.into_iter().map(|cap| {
            Trend::from_recording(cap, &t.after.vehicle, t.after.demo, "Practice".into()).unwrap()
        });
        let a = trends.next().unwrap();
        let b = trends.next().unwrap();
        assert!(a.ordered(&b, t.earlier[0].start, t.end.start));
        assert!(a.cells.keys().any(|key| b.cells.contains_key(key)));
        assert!(inbox.try_recv().is_err());
    }

    #[test]
    fn timeline_separates_periods_ecus_practice_missing_and_interrupted_scans() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = offline(dir.path());
        let scans = dir.path().join("scans");
        let mut before = scan(1000, false, false);
        let interrupted = scan(2000, true, true);
        let after = scan(4000, true, false);
        let mut other = scan(3200, true, false);
        other.demo = false;
        let mut swapped = scan(3500, true, false);
        swapped.vehicle = vehicle(OTHER);
        let mut failed = scan(3000, true, false);
        let mut f = row(ECU, "0101", "Readiness", "Unavailable");
        f.status = "Timeout: missing response".into();
        failed.failures.push(Stamped {
            at_ms: 3002,
            reading: f,
        });
        for s in [before.clone(), interrupted, failed, other, swapped, after] {
            assert!(app.scan_history.archive(&scans, Arc::new(s)).1);
        }
        app.scan_history.refresh(&scans);
        let entries = app.scan_history.entries.as_ref().unwrap();
        app.studio.repair.select(&entries[0].path, entries);
        let history = app.studio.repair.history.as_mut().unwrap();
        while !history.candidates.is_empty() {
            history.advance();
        }
        assert_eq!(history.earlier.len(), 3);
        let key = (ECU, "Catalyst monitoring".into());
        let states: Vec<_> = history
            .visits()
            .map(|v| v.states(Period::SinceClear).get(&key).copied())
            .collect();
        assert_eq!(
            states,
            [
                Some(MonitorState::NotReady),
                None,
                None,
                Some(MonitorState::Ready)
            ]
        );
        assert_eq!(
            history.end.states(Period::DriveCycle)[&key],
            MonitorState::Disabled
        );
        assert_eq!(
            history.end.states(Period::SinceClear)[&(ECU + 1, key.1.clone())],
            MonitorState::NotReady
        );
        history.compare(1);
        assert!(history.assessment(Assessment::NoLongerReported) == Assessment::Unverified);
        history.compare(0);
        let codes = &history.comparison.as_ref().unwrap().sections[0].changes;
        assert!(
            codes
                .iter()
                .any(|c| c.item == "Stored P0420" && c.assessment == Assessment::NoLongerReported)
        );
        assert!(
            codes
                .iter()
                .any(|c| c.item == "Permanent P0420" && c.assessment == Assessment::StillReported)
        );
        let labels = render(&mut app, Page::Repair);
        assert!(
            labels.iter().any(|l| l == "Readiness timeline"),
            "{labels:?}"
        );
        app.studio.repair.tab = Tab::Scans;
        assert!(
            render(&mut app, Page::Repair)
                .iter()
                .any(|s| s == "Stored P0420")
        );
        assert!(rx.try_recv().is_err());
        before
            .rows
            .iter_mut()
            .find(|s| s.reading.request == "03")
            .unwrap()
            .reading
            .value = "No codes reported by this ECU".into();
        assert!(mismatched_count(&before));
    }

    #[test]
    fn invalid_snapshot_cannot_retain_a_previous_pair_or_match_conflicting_vins() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("after.json");
        save_json(&p, &scan(4000, true, false)).unwrap();
        let mut repair = Repair::default();
        repair.select(&p, &[]);
        assert!(repair.history.is_some());
        let mut bad = scan(4000, true, false);
        bad.vehicle.vin = OTHER.into();
        save_json(&p, &bad).unwrap();
        repair.select(&p, &[]);
        assert!(repair.history.is_none());
        assert!(repair.error.contains("VIN"));
        assert!(!same(&vehicle(""), &vehicle(VIN)));
        assert!(same(&vehicle(""), &vehicle("")));
        std::fs::write(&p, b"{").unwrap();
        repair.select(&p, &[]);
        assert!(repair.history.is_none());
        assert!(!repair.error.is_empty());
    }

    fn clip(start: u64) -> Capture {
        let mut c = Capture::new(vehicle(VIN), true, start);
        c.samples.push(frame(
            1,
            start,
            &[
                (4, &[100]),
                (12, &[0x1c, 0x20]),
                (5, &[60]),
                (16, &[5, 0x78]),
            ],
        ));
        c.samples.push(frame(
            2,
            start + 200,
            &[
                (4, &[100]),
                (12, &[0x1c, 0x20]),
                (5, &[80]),
                (16, &[5, 0x78]),
            ],
        ));
        c
    }
    fn trend(c: Capture) -> Result<Trend, String> {
        Trend::from_recording(c, &vehicle(VIN), true, "Synthetic".into())
    }

    #[test]
    fn trends_preserve_canonical_means_through_unit_switches_and_time_ordering() {
        let before = trend(clip(1000)).unwrap();
        let after = trend(clip(4000)).unwrap();
        let cell = &before.cells[&(ECU, 1500, 30, 5)];
        assert_eq!(
            (cell.n, cell.first, cell.last, cell.mean),
            (2, 20., 40., 30.)
        );
        let mut units = Units::default();
        let f = units.conversion("celsius").apply(cell.mean).unwrap();
        assert_eq!(f, 86.);
        units.temperature = units::Temperature::Celsius;
        assert_eq!(units.conversion("celsius").apply(cell.mean), Some(30.));
        assert_eq!(before.cells[&(ECU, 1500, 30, 16)].mean, 14.);
        assert!(before.ordered(&after, 1500, 4200));
        assert!(!after.ordered(&before, 1500, 4200));
        assert!(!before.ordered(&after, 4200, 4300));
    }

    #[test]
    fn trends_reject_unknown_units_timing_mixed_ecus_clears_and_wrong_vehicles() {
        for kind in 0..9 {
            let mut c = clip(2000);
            match kind {
                0 => c.demo = false,
                1 => c.vehicle = vehicle(OTHER),
                2 => c.samples[0].clear_requested = true,
                3 => {
                    for s in &mut c.samples {
                        s.live_poll = None;
                    }
                }
                4 => {
                    for s in &mut c.samples {
                        s.live_poll.as_mut().unwrap().finished = false;
                    }
                }
                5 => {
                    for s in &mut c.samples {
                        s.rows[1].unit.clear();
                    }
                }
                6 => {
                    for s in &mut c.samples {
                        s.rows[1].source = Some(ECU + 1);
                    }
                }
                7 => c.samples[1].live_poll.as_mut().unwrap().received_ms = 3000,
                _ => c.samples[0].rows.push(row(ECU, "0902", "VIN", OTHER)),
            }
            assert!(trend(c).is_err(), "case {kind}");
        }
        let mut c = clip(2000);
        c.samples[0].live_poll.as_mut().unwrap().finished = false;
        let t = trend(c).unwrap();
        assert_eq!((t.polls, t.omitted), (1, 1));
    }
}
