//! Experimental observations from completed, worker-timed Mode 01 polls.
//! Sampling windows and noise margins are heuristics, not OEM monitor limits.

use super::appearance::{self, AMBER, MUTED, RAISED, SELECTED};
use super::model::{Sample, unavailable};
use super::views::{caption, card};
use crate::diagnostics::Reading;
use egui::{Ui, pos2, vec2};
use std::collections::{BTreeMap, VecDeque};

type Reason = &'static str;
const SIGNALS: [(&str, &str, &str); 8] = [
    ("010C", "Engine RPM", "rpm"),
    ("0105", "Engine coolant temperature", "celsius"),
    ("0103", "Fuel system 1 status", ""),
    (
        "0124",
        "Lambda value, Equivalence Ratio Bank 1, Sensor 1",
        "scalar",
    ),
    ("0115", "O2S Output Voltage Bank 1, Sensor 2", "volts"),
    ("0149", "Accelerator pedal position D", "percent"),
    ("014C", "Commanded throttle actuator control", "percent"),
    ("0111", "Absolute throttle position", "percent"),
];
const CLOSED_LOOP: &str = "Closed loop - using oxygen sensor(s) as feedback for fuel control";
const LIMIT: usize = 256;
const OXYGEN_MIN_MS: u64 = 8000;
const RESPONSE_MIN_POLLS: usize = 13;

#[derive(Clone, Copy)]
enum Comparison {
    Oxygen,
    Motion,
}

impl Comparison {
    fn inputs(self) -> [usize; 5] {
        match self {
            Self::Oxygen => [0, 1, 2, 3, 4],
            Self::Motion => [0, 1, 5, 6, 7],
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Point {
    ms: u64,
    value: f64,
}
type Pending = [Option<Result<Point, Reason>>; 8];
// Both views start with RPM and coolant temperature. Then either fuel
// status, lambda and O2 voltage, or pedal, command and measured throttle.
type Frame = [Point; 5];

fn point(row: &Reading, index: usize, ms: u64) -> Result<Point, Reason> {
    if row.status != "ECU responded" || row.is_signal_failure() || unavailable(row) {
        return Err("A required reading failed or is unavailable.");
    }
    if row.unit != SIGNALS[index].2 {
        return Err("A required signal has unexpected units.");
    }
    if index == 2 {
        return if row.value == CLOSED_LOOP && row.numeric.is_none() {
            Ok(Point { ms, value: 1.0 })
        } else {
            Err("0103 must report closed-loop fuel control without a fault.")
        };
    }
    let value = row.numeric.ok_or("A numeric reading is missing.")?;
    let valid = match index {
        0 => value > 0.0 && value < 16383.5,
        1 => (70.0..=215.0).contains(&value),
        3 => (0.6..=1.5).contains(&value),
        4 => (0.0..=1.275).contains(&value),
        _ => (0.0..=100.0).contains(&value),
    };
    if !valid {
        return Err(if index == 1 {
            "Need warm coolant readings of at least 70 °C / 158 °F."
        } else {
            "A reading is outside the review range."
        });
    }
    Ok(Point { ms, value })
}

fn frame(pending: &Pending, indices: [usize; 5]) -> Result<Frame, Reason> {
    let mut frame = Frame::default();
    let (mut first, mut last) = (u64::MAX, 0);
    for (out, i) in frame.iter_mut().zip(indices) {
        *out = pending[i].ok_or(SIGNALS[i].1)??;
        first = first.min(out.ms);
        last = last.max(out.ms);
    }
    if first == 0 || last - first > 100 {
        return Err("Need all five readings within 100 ms of each other.");
    }
    if indices[2] == 2 && !(450.0..=4500.0).contains(&frame[0].value) {
        return Err("The oxygen comparison needs 450–4,500 RPM.");
    }
    Ok(frame)
}

#[derive(Default)]
struct Trace {
    rows: VecDeque<Frame>,
    missing: Option<Reason>,
    absent: u8,
    rejected: u8,
    restarts: u64,
}

impl Trace {
    fn push(&mut self, pending: &Pending, comparison: Comparison) {
        // Only completed polls contribute. Report every missing or unusable
        // input, even when code evidence or load confirmation is also missing.
        self.absent = 0;
        self.rejected = 0;
        let inputs = comparison.inputs();
        for i in inputs {
            match pending[i] {
                None => self.absent |= 1 << i,
                Some(Err(_)) => self.rejected |= 1 << i,
                Some(Ok(_)) => {}
            }
        }
        let row = match frame(pending, inputs) {
            Err(reason) => {
                if !self.rows.is_empty() {
                    self.restarts = self.restarts.saturating_add(1);
                }
                self.rows.clear();
                self.missing = Some(reason);
                return;
            }
            Ok(row) => row,
        };
        self.missing = None;
        if let Some(previous) = self.rows.back()
            && previous
                .iter()
                .zip(row)
                .any(|(a, b)| b.ms <= a.ms || b.ms - a.ms > 500)
        {
            self.restarts = self.restarts.saturating_add(1);
            self.rows.clear();
            self.missing =
                Some("Timing gap or repeated timestamp. Need polls at most 500 ms apart.");
        }
        while self.rows.len() >= LIMIT
            || self
                .rows
                .front()
                .is_some_and(|first| row[0].ms - first[0].ms > 30_000)
        {
            self.rows.pop_front();
        }
        self.rows.push_back(row);
    }

    // Use the shortest signal span for both the progress display and the
    // oxygen evidence gate. Elapsed time at the UI can overstate coverage.
    fn span_ms(&self) -> u64 {
        let (Some(first), Some(last)) = (self.rows.front(), self.rows.back()) else {
            return 0;
        };
        (0..5).map(|i| last[i].ms - first[i].ms).min().unwrap_or(0)
    }

    fn progress(&self, comparison: Comparison) -> String {
        let n = self.rows.len();
        let ms = self.span_ms();
        // Truncate rather than round a sub-threshold window up to 8.0 s.
        let seconds = format!("{}.{}", ms / 1000, ms % 1000 / 100);
        let mut summary = match comparison {
            Comparison::Oxygen => format!(
                "{n} synchronized polls · {seconds} s continuous · {} s minimum",
                OXYGEN_MIN_MS / 1000
            ),
            Comparison::Motion => format!(
                "{n} synchronized polls · {seconds} s continuous · {RESPONSE_MIN_POLLS} polls minimum"
            ),
        };
        if self.restarts > 0 {
            summary.push_str(&format!(" · Restarts {}", self.restarts));
        }
        summary
    }

    fn input_hint(&self) -> Option<String> {
        let pids = |mask: u8| {
            SIGNALS
                .iter()
                .enumerate()
                .filter_map(|(i, signal)| (mask & (1 << i) != 0).then_some(signal.0))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut hints = vec![];
        if self.absent != 0 {
            hints.push(format!(
                "Missing {}. Check PID selection and ECU support.",
                pids(self.absent)
            ));
        }
        if self.rejected != 0 {
            hints.push(format!(
                "Unusable {}. Check the readings and units.",
                pids(self.rejected)
            ));
        }
        if let Some(reason) = self.missing
            && !SIGNALS.iter().any(|s| s.1 == reason)
        {
            hints.push(reason.to_owned());
        }
        (!hints.is_empty()).then(|| hints.join(" "))
    }

    fn show_progress(&self, ui: &mut Ui, comparison: Comparison) {
        caption(ui, &self.progress(comparison));
        if let Some(hint) = self.input_hint() {
            ui.colored_label(AMBER, format!("Review unavailable · {hint}"));
        }
    }
}

#[derive(Default)]
struct Source {
    pending: Pending,
    oxygen: Trace,
    motion: Trace,
}

#[derive(Default)]
pub(super) struct Analysis {
    sources: BTreeMap<u32, Source>,
    pending_id: Option<u64>,
    unscoped_failure: [bool; SIGNALS.len()],
    paused: bool,
}

impl Analysis {
    pub(super) fn ingest(&mut self, sample: &Sample) {
        let Some(poll) = sample.live_poll else { return };
        if sample.graph_break
            || sample.clear_requested
            || sample.replace.is_some()
            || poll.received_ms > sample.at_ms
        {
            self.interrupt();
            return;
        }
        if self.paused || self.pending_id.is_some_and(|id| id != poll.id) {
            self.sources.clear();
            self.unscoped_failure.fill(false);
            self.paused = false;
        }
        self.pending_id = Some(poll.id);
        for row in &sample.rows {
            // A failed request may lack a signal name or ECU. Its position
            // among the other replies must not change the evidence.
            let failed = unavailable(row) && !row.is_signal_failure();
            let Some(ecu) = row.source.filter(|id| *id <= 0x1fff_ffff) else {
                if row.source.is_none()
                    && (failed || row.is_signal_failure() || row.status != "ECU responded")
                {
                    for (i, (pid, _, _)) in SIGNALS.iter().enumerate() {
                        self.unscoped_failure[i] |= *pid == row.request;
                    }
                }
                continue;
            };
            // Some PIDs return companion fields. Only the named signal counts.
            let Some(i) = SIGNALS
                .iter()
                .position(|(pid, name, _)| row.request == *pid && (failed || row.name == *name))
            else {
                continue;
            };
            if self.sources.len() >= 16 && !self.sources.contains_key(&ecu) {
                continue;
            }
            let slot = &mut self.sources.entry(ecu).or_default().pending[i];
            *slot = Some(if slot.is_some() {
                Err("Duplicate signal in one poll.")
            } else {
                point(row, i, poll.received_ms)
            });
        }
    }

    pub(super) fn finish_cycle(&mut self) {
        if self.pending_id.take().is_none() {
            return;
        }
        let failed = std::mem::take(&mut self.unscoped_failure);
        for source in self.sources.values_mut() {
            let mut pending = std::mem::take(&mut source.pending);
            for (slot, missing) in pending.iter_mut().zip(failed) {
                if missing {
                    *slot = Some(Err("A required request failed without an ECU identifier."));
                }
            }
            source.oxygen.push(&pending, Comparison::Oxygen);
            source.motion.push(&pending, Comparison::Motion);
        }
    }

    pub(super) fn interrupt(&mut self) {
        self.pending_id = None;
        self.paused = true;
        for source in self.sources.values_mut() {
            source.pending = Pending::default();
        }
    }

    pub(super) fn motion_continues(&self, ecu: u32) -> bool {
        !self.paused
            && self
                .sources
                .get(&ecu)
                .is_some_and(|s| s.motion.rows.len() >= 2)
    }

    pub(super) fn ecus(&self) -> impl Iterator<Item = u32> + '_ {
        self.sources.keys().copied()
    }
}

#[derive(Debug)]
struct Oxygen {
    front: usize,
    rear: usize,
    pairs: usize,
}

impl Oxygen {
    fn watch(&self) -> bool {
        self.pairs >= 4 && self.pairs * 10 >= self.front.max(self.rear) * 7
    }
}

// Lambda decreases toward rich. A narrowband voltage increases toward rich.
// Ignore intermediate values to avoid counting jitter as repeated transitions.
fn changes(
    trace: &Trace,
    column: usize,
    classify: impl Fn(f64) -> Option<bool>,
) -> Vec<(u64, bool)> {
    let mut previous = None;
    let mut events = vec![];
    for row in &trace.rows {
        let reading = row[column];
        if let Some(rich) = classify(reading.value)
            && previous.replace(rich).is_some_and(|state| state != rich)
        {
            events.push((reading.ms, rich));
        }
    }
    events
}

fn oxygen(trace: &Trace, p0420: bool, complete: bool) -> Result<Oxygen, Reason> {
    if !complete {
        return Err("Verify this ECU’s code scan and 0101 monitor evidence.");
    }
    if !p0420 {
        return Err("No verified stored or pending P0420 for this ECU.");
    }
    if let Some(reason) = trace.missing {
        return Err(reason);
    }
    if trace.span_ms() < OXYGEN_MIN_MS {
        return Err("Need 8 continuous seconds of warm, closed-loop readings.");
    }
    let front = changes(trace, 3, |v| {
        (v <= 0.985 || v >= 1.015).then_some(v <= 0.985)
    });
    let rear = changes(trace, 4, |v| (v <= 0.30 || v >= 0.65).then_some(v >= 0.65));
    let (mut pairs, mut j) = (0, 0);
    for (i, &(ms, state)) in front.iter().enumerate() {
        while j < rear.len() && rear[j].0 < ms {
            j += 1
        }
        if let Some(&(at, rich)) = rear.get(j)
            && front.get(i + 1).is_none_or(|next| at < next.0)
            && at - ms <= 600
            && rich == state
        {
            pairs += 1;
            j += 1;
        }
    }
    Ok(Oxygen {
        front: front.len(),
        rear: rear.len(),
        pairs,
    })
}

const RPM: usize = 0;
const PEDAL: usize = 2;
const COMMAND: usize = 3;
const THROTTLE: usize = 4;
const TICK: f64 = 100.0 / 255.0;

#[derive(Debug)]
struct Response {
    flag: Option<usize>,
    before: [f64; 5],
    after: [f64; 5],
    start: usize,
    settled: usize,
    end: usize,
}

fn response(trace: &Trace, stable_load: bool) -> Result<Response, Reason> {
    if !stable_load {
        return Err("Steady load has not been confirmed for this trace.");
    }
    if let Some(reason) = trace.missing {
        return Err(reason);
    }
    let rows = &trace.rows;
    if rows.len() < RESPONSE_MIN_POLLS {
        return Err("Need five baseline readings and at least eight during a held request.");
    }
    let mut observed = None;
    let mut start = 5;
    while start < rows.len() {
        let i = start;
        start += 1;
        if rows[i - 1][RPM].ms - rows[i - 5][RPM].ms < 400 {
            continue;
        }
        let mut base = [0.0; 5];
        let mut noise = [0.0; 5];
        for col in [RPM, PEDAL, COMMAND, THROTTLE] {
            let mut values: [f64; 5] = std::array::from_fn(|k| rows[i - 5 + k][col].value);
            values.sort_by(f64::total_cmp);
            base[col] = values[2];
            noise[col] = (values[4] - values[2]).max(values[2] - values[0]);
        }
        // Compare each PID to its own baseline rather than equating positions.
        let rise = |k: usize| rows[i][k].value - base[k];
        if [PEDAL, COMMAND]
            .into_iter()
            .any(|k| rise(k) < (10.0 * TICK).max(5.0 * noise[k]))
            || noise[THROTTLE] > 4.0 * TICK
            || noise[RPM] > base[RPM] * 0.06
        {
            continue;
        }
        while start < rows.len()
            && [PEDAL, COMMAND]
                .into_iter()
                .all(|k| (rows[start][k].value - rows[i][k].value).abs() <= rise(k) / 4.0)
        {
            start += 1
        }
        let end = start;
        let elapsed = |k: usize| rows[k][RPM].ms - rows[i][RPM].ms;
        if end - i < 8 || elapsed(end - 1) < 1200 {
            continue;
        }
        let settled = (i..end).find(|&k| elapsed(k) >= 400).unwrap_or(end);
        if end - settled < 3 || elapsed(end - 1) - elapsed(settled) < 700 {
            continue;
        }
        let increased = |col: usize, margin: f64| {
            let limit = base[col] + margin.max(2.0 * noise[col]);
            let n = rows
                .range(settled..end)
                .filter(|r| r[col].value > limit)
                .count();
            if n == 0 {
                Some(false)
            } else if n == end - settled {
                Some(true)
            } else {
                None
            }
        };
        let flag = match increased(THROTTLE, 2.0 * TICK) {
            None => continue,
            Some(false) => Some(THROTTLE),
            Some(true) => match increased(RPM, base[RPM] * 0.02) {
                None => continue,
                Some(false) => Some(RPM),
                Some(true) => None,
            },
        };
        let after = std::array::from_fn(|col| {
            let mut values: Vec<_> = rows.range(settled..end).map(|r| r[col].value).collect();
            values.sort_by(f64::total_cmp);
            let n = values.len();
            (values[(n - 1) / 2] + values[n / 2]) / 2.0
        });
        let event = Response {
            flag,
            before: base,
            after,
            start: i,
            settled,
            end,
        };
        if flag.is_some() {
            return Ok(event);
        }
        observed = Some(event);
    }
    observed
        .ok_or("No clear, sustained increase in both pedal and command with a consistent response.")
}

fn strip(ui: &mut Ui, trace: &Trace, event: &Response, col: usize, name: &str) {
    let marked = event.flag == Some(col);
    let color = if marked { AMBER } else { MUTED };
    let suffix = if marked {
        "   ·   Marked for review"
    } else {
        ""
    };
    ui.colored_label(
        color,
        format!(
            "{name}   {:.1} → {:.1}{suffix}",
            event.before[col], event.after[col]
        ),
    );
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, RAISED);
    let points = &trace.rows;
    let first = event.start - 5;
    let ms = |i: usize| points[i][col].ms - points[first][col].ms;
    let x = |i: usize| rect.left() + rect.width() * ms(i) as f32 / ms(event.end - 1) as f32;
    if marked {
        painter.rect_filled(
            egui::Rect::from_min_max(pos2(x(event.settled), rect.top()), rect.right_bottom()),
            3.0,
            SELECTED,
        );
    }
    let mut lo = event.before[col];
    let mut hi = lo;
    for row in points.range(first..event.end) {
        lo = lo.min(row[col].value);
        hi = hi.max(row[col].value);
    }
    let margin = if col == RPM { 40.0 } else { 1.0 };
    let y = |v: f64| {
        rect.bottom() - rect.height() * ((v - lo + margin) / (hi - lo + 2.0 * margin)) as f32
    };
    let mut previous = None;
    for (i, row) in points.iter().enumerate().take(event.end).skip(first) {
        let p = pos2(x(i), y(row[col].value));
        if let Some(last) = previous {
            painter.line_segment([last, p], egui::Stroke::new(1.7_f32, color));
        }
        if marked && i >= event.settled {
            painter.circle_filled(p, 3.0, AMBER);
        }
        previous = Some(p);
    }
}

impl Analysis {
    pub(super) fn show(
        &self,
        ui: &mut Ui,
        ecu: u32,
        p0420: bool,
        scan_complete: bool,
        stable_load: bool,
    ) {
        let Some(source) = self.sources.get(&ecu) else {
            caption(ui, "Experiment · Waiting for timed readings from one ECU.");
            return;
        };
        if self.paused {
            ui.colored_label(AMBER, "Paused · Showing the last completed trace.");
        }
        card(ui, |ui| {
            ui.label(appearance::title(
                "Experiment · P0420 and oxygen signals",
                19.0,
            ));
            source.oxygen.show_progress(ui, Comparison::Oxygen);
            match oxygen(&source.oxygen, p0420, scan_complete) {
                Err(why) if Some(why) == source.oxygen.missing => {}
                Err(why) => {
                    ui.label(format!("Review unavailable · {why}"));
                }
                Ok(o) => {
                    if o.watch() {
                        ui.colored_label(
                            AMBER,
                            "Review · Rear sensor repeatedly followed front mixture changes.",
                        );
                        ui.label("Possible explanations include reduced catalyst oxygen storage, exhaust leaks or sensor bias.");
                    } else if o.front < 4 {
                        ui.label("Inconclusive · Fewer than four clear front sensor changes.");
                    } else {
                        ui.label("Inconclusive · Rear timing did not consistently follow the front. P0420 remains unresolved.");
                    }
                    ui.label(format!(
                        "{} front changes   ·   {} rear changes   ·   {} matched within 600 ms",
                        o.front, o.rear, o.pairs
                    ));
                    caption(
                        ui,
                        "A review flag needs at least four matching changes covering 70% of each sensor’s transitions. Check other codes, fuel trims and freeze frame.",
                    );
                }
            }
            caption(
                ui,
                "Uses 0103 closed loop, 0105 coolant, 010C RPM, 0124 front lambda and 0115 rear voltage. Timing alone cannot confirm catalyst efficiency.",
            );
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.label(appearance::title(
                "Experiment · Throttle and RPM response",
                19.0,
            ));
            if !scan_complete {
                ui.colored_label(
                    AMBER,
                    "Scan or monitor evidence incomplete. Other faults may be unknown.",
                );
            }
            let trace = &source.motion;
            trace.show_progress(ui, Comparison::Motion);
            match response(trace, stable_load) {
                Err(why) if Some(why) == trace.missing => {}
                Err(why) => {
                    ui.label(format!("Review unavailable · {why}"));
                }
                Ok(event) => {
                    match event.flag {
                        Some(THROTTLE) => {
                            ui.colored_label(
                                AMBER,
                                "Review · No sustained throttle rise during a higher request.",
                            );
                            ui.label(
                                "Delayed movement or position feedback could explain this pattern.",
                            );
                        }
                        Some(_) => {
                            ui.colored_label(
                                AMBER,
                                "Review · RPM did not clearly rise after throttle increased.",
                            );
                            ui.label("Speed control or load changes could explain this pattern.");
                        }
                        None => {
                            ui.label("Throttle and RPM both rose during this request.");
                        }
                    }
                    let held = trace.rows[event.end - 1][RPM].ms - trace.rows[event.start][RPM].ms;
                    ui.label(format!(
                        "Pedal {:.1}% → {:.1}%   ·   Command {:.1}% → {:.1}%   ·   Held {:.1} s",
                        event.before[PEDAL],
                        event.after[PEDAL],
                        event.before[COMMAND],
                        event.after[COMMAND],
                        held as f64 / 1000.0
                    ));
                    caption(
                        ui,
                        &format!(
                            "Medians from five baseline samples and {} settled samples. The first 400 ms are excluded. Each graph has its own scale.",
                            event.end - event.settled
                        ),
                    );
                    strip(ui, trace, &event, THROTTLE, "Throttle (%)");
                    strip(ui, trace, &event, RPM, "RPM");
                }
            }
            caption(
                ui,
                "Uses 0105 coolant, 010C RPM, 0111 throttle, 0149 pedal and 014C command. Stale signals can mimic delayed response. This cannot identify a failed part.",
            );
        });
        caption(
            ui,
            "Last 30 s or 256 polls. Requires coolant at least 70 °C / 158 °F, readings within 100 ms and polls at most 500 ms apart. Timing reflects replies at the scanner.",
        );
    }
}

/// Local reference data never enters the active session, recordings or reports.
pub(super) fn show_example(ui: &mut Ui) {
    static EXAMPLE: std::sync::OnceLock<Analysis> = std::sync::OnceLock::new();
    let example = EXAMPLE.get_or_init(|| examples::collect(61, Some(RPM), |_, _| {}));
    ui.colored_label(AMBER, "Simulated example · P0420 and flat RPM · Experiment");
    caption(
        ui,
        "This example assumes steady load and a complete code scan. It uses fictional data and remains separate from your session.",
    );
    example.show(ui, examples::ECU, true, true, true);
}

mod examples {
    use super::super::{generic_catalog, model::LivePoll};
    use super::*;
    use crate::{adapter::DiagnosticResponse, diagnostics};

    pub(super) const ECU: u32 = 0x7e8;

    fn readings(pid: u8, data: &[u8]) -> Vec<Reading> {
        let Some(query) = generic_catalog().iter().find(|q| q.bytes == [1, pid]) else {
            return vec![];
        };
        let mut bytes = vec![0x41, pid];
        bytes.extend_from_slice(data);
        diagnostics::decode(query, &DiagnosticResponse::new(Some(ECU), bytes), true)
            .unwrap_or_default()
    }

    pub(super) fn simulated(i: u64, flat: Option<usize>) -> Sample {
        let moved = i >= 6;
        let rpm = if moved && flat.is_none() {
            1500u16
        } else {
            900u16
        };
        let mut rows = readings(0x0c, &(rpm * 4).to_be_bytes());
        rows.extend(readings(0x05, &[125]));
        rows.extend(readings(0x03, &[2, 0]));
        let rich = (i / 5) % 2 == 1;
        let delayed = (i.saturating_sub(1) / 5) % 2 == 1;
        rows.extend(readings(0x24, &[if rich { 0x7c } else { 0x84 }, 0, 0, 0]));
        rows.extend(readings(0x15, &[if delayed { 160 } else { 30 }, 128]));
        rows.extend(readings(0x49, &[if moved { 84 } else { 30 }]));
        rows.extend(readings(0x4c, &[if moved { 122 } else { 51 }]));
        rows.extend(readings(
            0x11,
            &[if moved && flat != Some(THROTTLE) {
                76
            } else {
                36
            }],
        ));
        let at_ms = 1000 + i * 200;
        Sample {
            at_ms,
            live_poll: Some(LivePoll {
                id: i + 1,
                received_ms: at_ms,
                finished: false,
            }),
            rows,
            ..Default::default()
        }
    }

    pub(super) fn collect(
        count: u64,
        flat: Option<usize>,
        edit: impl Fn(u64, &mut Sample),
    ) -> Analysis {
        let mut analysis = Analysis::default();
        for i in 0..count {
            let mut s = simulated(i, flat);
            edit(i, &mut s);
            analysis.ingest(&s);
            analysis.finish_cycle();
        }
        analysis
    }
}

impl Analysis {
    pub(super) fn review(
        &self,
        ecu: u32,
        active: bool,
        complete: bool,
        steady: bool,
    ) -> [String; 2] {
        let Some(s) = self.sources.get(&ecu) else {
            return [
                "Missing timed sensor inputs".into(),
                "Missing timed response inputs".into(),
            ];
        };
        let catalyst = match oxygen(&s.oxygen, active, complete) {
            Ok(o) if o.watch() => format!("Review timing · {} matched transitions", o.pairs),
            Ok(o) => format!("Inconclusive · {} paired changes", o.pairs),
            Err(e) => e.to_string(),
        };
        let movement = match response(&s.motion, steady) {
            Ok(e) if e.flag == Some(THROTTLE) => "Review throttle response".into(),
            Ok(e) if e.flag.is_some() => "Review RPM response".into(),
            Ok(_) => "Throttle and RPM rose together".into(),
            Err(e) => e.to_string(),
        };
        [catalyst, movement]
    }
}

#[cfg(test)]
pub(super) fn guard_sample(i: u64) -> Sample {
    examples::simulated(i, None)
}

#[cfg(test)]
mod tests {
    use super::examples::*;
    use super::*;

    #[test]
    fn experiment_progress_uses_the_shortest_signal_span_without_rounding_up() {
        let mut a = collect(40, None, |_, _| {});
        let mut early = simulated(40, None);
        let mut rest = early.clone();
        rest.rows = early.rows.split_off(1);
        early.live_poll.as_mut().unwrap().received_ms -= 1;
        a.ingest(&early);
        a.ingest(&rest);
        a.finish_cycle();
        let trace = &a.sources[&ECU].oxygen;
        assert_eq!(trace.span_ms(), 7999);
        let progress = trace.progress(Comparison::Oxygen);
        assert!(progress.contains("41 synchronized polls"));
        assert!(progress.contains("7.9 s continuous"));
        assert!(oxygen(trace, true, true).is_err());
        a.ingest(&simulated(41, None));
        a.finish_cycle();
        let trace = &a.sources[&ECU].oxygen;
        assert!(
            trace
                .progress(Comparison::Oxygen)
                .contains("8.2 s continuous")
        );
        assert!(oxygen(trace, true, true).is_ok());
        assert!(oxygen(trace, false, true).is_err());
        assert!(oxygen(trace, true, false).is_err());
    }

    #[test]
    fn experiment_input_hints_are_per_ecu_and_do_not_leak_between_comparisons() {
        let mut a = collect(13, None, |_, _| {});
        let mut sample = simulated(13, None);
        for row in &mut sample.rows {
            match row.request.as_str() {
                "0124" => row.source = Some(ECU + 1),
                "0115" => row.status = "Timeout".into(),
                _ => {}
            }
        }
        a.ingest(&sample);
        // Incomplete polls do not change displayed evidence.
        assert!(a.sources[&ECU].oxygen.input_hint().is_none());
        a.finish_cycle();
        let primary = &a.sources[&ECU];
        let hint = primary.oxygen.input_hint().unwrap();
        assert!(hint.contains("Missing 0124"));
        assert!(hint.contains("Unusable 0115"));
        assert_eq!(primary.oxygen.restarts, 1);
        assert!(primary.oxygen.rows.is_empty());
        assert!(primary.motion.input_hint().is_none());
        assert_eq!(primary.motion.restarts, 0);
        assert!(
            primary
                .motion
                .progress(Comparison::Motion)
                .contains("14 synchronized polls")
        );
        assert!(response(&primary.motion, false).is_err());
        let other = a.sources[&(ECU + 1)].oxygen.input_hint().unwrap();
        assert!(other.contains("010C") && !other.contains("0124"));
        a.ingest(&simulated(14, None));
        a.finish_cycle();
        let trace = &a.sources[&ECU].oxygen;
        assert!(trace.input_hint().is_none());
        assert_eq!(trace.span_ms(), 0);
        assert!(trace.progress(Comparison::Oxygen).contains("Restarts 1"));
        assert!(oxygen(trace, true, true).is_err());
    }

    #[test]
    fn experiment_progress_counts_one_restart_per_break_and_resets_after_pause() {
        let mut a = collect(20, None, |_, _| {});
        a.ingest(&simulated(24, None));
        a.finish_cycle();
        let motion = &a.sources[&ECU].motion;
        assert_eq!(motion.restarts, 1);
        assert_eq!(motion.span_ms(), 0);
        assert!(motion.input_hint().unwrap().contains("Timing gap"));
        for i in 25..28 {
            let mut bad = simulated(i, None);
            bad.rows.retain(|row| row.request != "0111");
            a.ingest(&bad);
            a.finish_cycle();
        }
        let motion = &a.sources[&ECU].motion;
        assert_eq!(motion.restarts, 2);
        assert!(motion.input_hint().unwrap().contains("Missing 0111"));
        a.interrupt();
        a.ingest(&simulated(28, None));
        a.finish_cycle();
        let motion = &a.sources[&ECU].motion;
        assert_eq!(motion.restarts, 0);
        assert!(motion.input_hint().is_none());
        assert!(
            motion
                .progress(Comparison::Motion)
                .contains("13 polls minimum")
        );
    }

    #[test]
    fn oxygen_pairing_requires_verified_code_and_scan() {
        let a = collect(61, None, |_, _| {});
        let trace = &a.sources[&ECU].oxygen;
        assert!(oxygen(trace, true, false).is_err());
        assert!(oxygen(trace, false, true).is_err());
        let review = oxygen(trace, true, true).unwrap();
        assert_eq!((review.front, review.rear, review.pairs), (12, 11, 11));
        assert!(review.watch());
    }

    #[test]
    fn steady_or_leading_rear_signal_does_not_track_front() {
        for leading in [true, false] {
            let a = collect(61, None, |i, s| {
                let row = s.rows.iter_mut().find(|r| r.name == SIGNALS[4].1).unwrap();
                row.numeric = Some(if leading && ((i + 1) / 5) % 2 == 1 {
                    0.8
                } else {
                    0.15
                });
            });
            let review = oxygen(&a.sources[&ECU].oxygen, true, true).unwrap();
            assert!(!review.watch());
            assert_eq!(review.pairs, 0);
        }
    }

    #[test]
    fn oxygen_requires_fresh_warm_closed_loop_signals_from_one_source() {
        for issue in 0..7 {
            let a = collect(45, None, |i, s| {
                if i != 30 {
                    return;
                }
                match issue {
                    0 => s.rows.retain(|r| r.request != "0103"),
                    1 => {
                        s.rows
                            .iter_mut()
                            .find(|r| r.request == "0105")
                            .unwrap()
                            .numeric = Some(30.0)
                    }
                    2 => {
                        s.rows
                            .iter_mut()
                            .find(|r| r.request == "0103")
                            .unwrap()
                            .value = "CL-Fault".into()
                    }
                    3 => {
                        s.rows
                            .iter_mut()
                            .find(|r| r.name == SIGNALS[4].1)
                            .unwrap()
                            .source = Some(ECU + 1)
                    }
                    4 => {
                        s.rows
                            .iter_mut()
                            .find(|r| r.name == SIGNALS[3].1)
                            .unwrap()
                            .signal_failure = true
                    }
                    5 => {
                        s.rows
                            .iter_mut()
                            .find(|r| r.name == SIGNALS[3].1)
                            .unwrap()
                            .unit = "volts".into()
                    }
                    _ => s.rows.push(s.rows[0].clone()),
                }
            });
            assert!(
                oxygen(&a.sources[&ECU].oxygen, true, true).is_err(),
                "issue {issue}"
            );
        }
    }

    #[test]
    fn motion_marks_only_settled_points_of_one_signal_and_requires_load_confirmation() {
        for flag in [Some(RPM), Some(THROTTLE), None] {
            let a = collect(20, flag, |_, _| {});
            let trace = &a.sources[&ECU].motion;
            assert!(response(trace, false).is_err());
            let event = response(trace, true).unwrap();
            assert_eq!(event.flag, flag);
            assert_eq!((event.start, event.settled, event.end), (6, 8, 20));
        }
    }

    #[test]
    fn mixed_response_short_request_and_failed_readings_are_inconclusive() {
        for issue in 0..4 {
            let a = collect(20, Some(RPM), |i, s| {
                if issue == 0 && i >= 9 {
                    s.rows
                        .iter_mut()
                        .find(|r| r.request == "014C")
                        .unwrap()
                        .numeric = Some(20.0);
                }
                if i != 10 {
                    return;
                }
                match issue {
                    1 => s.rows[0].numeric = Some(1800.0),
                    2 => s.rows[0].numeric = Some(f64::NAN),
                    3 => s.rows[0].status = "Timeout".into(),
                    _ => {}
                }
            });
            assert!(response(&a.sources[&ECU].motion, true).is_err());
        }
    }

    #[test]
    fn uses_worker_timing_and_rejects_skew_or_gaps() {
        let mut a = collect(60, None, |_, _| {});
        let mut sample = simulated(60, None);
        let mut later = sample.clone();
        later.rows = sample.rows.split_off(1);
        later.at_ms += 200;
        later.live_poll.as_mut().unwrap().received_ms += 101;
        a.ingest(&sample);
        a.ingest(&later);
        a.finish_cycle();
        assert!(a.sources[&ECU].oxygen.rows.is_empty());
        assert!(a.sources[&ECU].motion.rows.is_empty());
        let mut a = collect(61, None, |_, s| s.at_ms += 5000);
        assert!(oxygen(&a.sources[&ECU].oxygen, true, true).unwrap().watch());
        a.ingest(&simulated(65, None));
        a.finish_cycle();
        assert_eq!(a.sources[&ECU].oxygen.rows.len(), 1);
    }

    #[test]
    fn pause_preserves_completed_review_without_carrying_over_an_unfinished_poll() {
        let mut a = collect(61, None, |_, _| {});
        a.ingest(&simulated(61, None));
        a.interrupt();
        a.finish_cycle();
        assert!(oxygen(&a.sources[&ECU].oxygen, true, true).unwrap().watch());
        a.ingest(&simulated(62, None));
        a.finish_cycle();
        assert_eq!(a.sources[&ECU].oxygen.rows.len(), 1);
        assert!(oxygen(&a.sources[&ECU].oxygen, true, true).is_err());
    }

    #[test]
    fn history_is_bounded_by_time_and_count() {
        let a = collect(180, None, |_, _| {});
        assert_eq!(a.sources[&ECU].motion.rows.len(), 151);
        let b = collect(280, None, |i, s| {
            s.live_poll.as_mut().unwrap().received_ms = 1000 + i * 50
        });
        assert_eq!(b.sources[&ECU].motion.rows.len(), LIMIT);
    }
}
