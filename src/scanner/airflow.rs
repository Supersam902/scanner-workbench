//! One bounded accumulator per live session. Feed only worker-timed LiveRows,
//! before display timestamps are adjusted. Never combine cycles or ECUs.

use super::model::{Sample, unavailable};
use crate::diagnostics::Reading;
use std::collections::BTreeMap;

// Lower bounds, inclusive. Keep the highest MAP at the top of the grid.
pub(super) const RPM_BINS: [u16; 12] = [
    500, 1000, 1500, 2000, 2500, 3000, 3500, 4000, 4500, 5000, 5500, 6000,
];
pub(super) const MAP_BINS: [u16; 8] = [160, 140, 120, 100, 80, 60, 40, 20];
const MAX_ECUS: usize = 16;
const MAX_SKEW_MS: u64 = 100;
const MAX_GAP_MS: u64 = 1500;
type Reason = &'static str;

#[derive(Clone, Copy, Default)]
pub(super) struct Cell {
    pub(super) n: u64,
    pub(super) mean: Option<f64>,
}

#[derive(Clone, Default)]
pub(super) struct Grid {
    pub(super) cells: [[Cell; RPM_BINS.len()]; MAP_BINS.len()],
    pub(super) accepted: u64,
    pub(super) excluded: u64,
    pub(super) issues: Vec<(Reason, u64)>,
    pub(super) ve: bool,
}

impl Grid {
    fn add(&mut self, x: usize, y: usize, value: f64) {
        let cell = &mut self.cells[y][x];
        cell.n += 1;
        let old = cell.mean.unwrap_or(value);
        cell.mean = Some(old + (value - old) / cell.n as f64);
        self.accepted += 1;
    }

    // Exactly one primary reason per excluded cycle. Only static reasons
    // defined in this module are stored, never raw diagnostic messages.
    fn exclude(&mut self, reason: Reason) {
        self.excluded += 1;
        if let Some((_, count)) = self.issues.iter_mut().find(|(key, _)| *key == reason) {
            *count += 1;
        } else {
            self.issues.push((reason, 1));
        }
    }
}

#[derive(Clone, Copy)]
struct Point {
    value: f64,
    ms: u64,
}
type Slot = Option<Result<Point, Reason>>;

const SIGNALS: [(&str, &str, &str); 4] = [
    ("010C", "Engine RPM", "rpm"),
    ("010B", "Intake manifold absolute pressure", "kilopascal"),
    (
        "0110",
        "Air flow rate from mass air flow sensor",
        "gramsPerSecond",
    ),
    ("010F", "Intake air temperature", "celsius"),
];

fn read(index: usize, row: &Reading, ms: u64) -> Result<Point, Reason> {
    let (_, name, unit) = SIGNALS[index];
    if row.status != "ECU responded" || row.is_signal_failure() || unavailable(row) {
        return Err("Failed or unavailable PID");
    }
    if row.name != name || row.unit != unit {
        return Err("Unexpected signal or unit");
    }
    let value = row.numeric.ok_or("Missing numeric value")?;
    let valid = match index {
        0 => value > 0.0 && value < 16383.5,
        1 => value > 0.0 && value <= 255.0,
        2 => value > 0.0 && value <= 655.35,
        _ => (-40.0..=215.0).contains(&value),
    };
    if !valid {
        return Err("Invalid reading or engine stopped");
    }
    Ok(Point { value, ms })
}

#[derive(Clone, Copy)]
struct Frame {
    rpm: f64,
    map: f64,
    maf: f64,
    iat: f64,
    ms: u64,
}

struct Steady {
    first: Frame,
    last_ms: u64,
    count: u32,
}

impl Steady {
    // Conservative sampling heuristic only. Anchor to the first frame so
    // many small successive changes cannot masquerade as a steady hold.
    fn accepts(&self, next: Frame) -> bool {
        let first = self.first;
        next.ms - self.last_ms <= MAX_GAP_MS
            && (next.rpm - first.rpm).abs() <= first.rpm * 0.05
            && (next.map - first.map).abs() <= 2.0
            && (next.maf - first.maf).abs() <= first.maf * 0.08
            && (next.iat - first.iat).abs() <= 2.0
    }
}

#[derive(Default)]
struct Source {
    maf: Grid,
    // Store mean estimates in %·L. Division by confirmed liters happens
    // on a copy, so edits neither mix engine sizes nor need raw history.
    ve_liters: Grid,
    pending: [Slot; 4],
    previous_ms: u64,
    latest_ms: u64,
    steady: Option<Steady>,
}

impl Source {
    fn push(&mut self, index: usize, row: &Reading, ms: u64) {
        self.pending[index] = Some(if self.pending[index].is_some() {
            Err("Duplicate PID in one poll")
        } else if ms == 0 || ms <= self.previous_ms || ms < self.latest_ms {
            Err("Missing, stale or out-of-order timestamp")
        } else {
            read(index, row, ms)
        });
        self.latest_ms = self.latest_ms.max(ms);
    }

    fn interrupt(&mut self) {
        self.pending = [None; 4];
        self.previous_ms = self.latest_ms;
        self.steady = None;
    }

    fn finish(&mut self) {
        self.previous_ms = self.latest_ms;
        let slots = std::mem::take(&mut self.pending);
        let accepted = self.maf.accepted;
        if let Err(reason) = self.commit(slots) {
            if self.maf.accepted == accepted {
                self.maf.exclude(reason);
            }
            self.ve_liters.exclude(reason);
            self.steady = None;
        }
    }

    fn commit(&mut self, slots: [Slot; 4]) -> Result<(), Reason> {
        let rpm = slots[0].ok_or("Missing RPM (010C)")??;
        let map = slots[1].ok_or("Missing absolute MAP (010B)")??;
        let maf = slots[2].ok_or("Missing MAF (0110)")??;
        let first = rpm.ms.min(map.ms).min(maf.ms);
        let last = rpm.ms.max(map.ms).max(maf.ms);
        if last - first > MAX_SKEW_MS {
            return Err("RPM, MAP and MAF over 100 ms apart");
        }
        let x = RPM_BINS
            .iter()
            .position(|&lo| (f64::from(lo)..f64::from(lo + 500)).contains(&rpm.value))
            .ok_or("RPM outside grid")?;
        let y = MAP_BINS
            .iter()
            .position(|&lo| (f64::from(lo)..f64::from(lo + 20)).contains(&map.value))
            .ok_or("MAP outside grid")?;
        self.maf.add(x, y, maf.value);

        // Missing IAT or a transient invalidates only the estimate.
        let iat = slots[3].ok_or("Missing intake temperature (010F)")??;
        if last.max(iat.ms) - first.min(iat.ms) > MAX_SKEW_MS {
            return Err("Intake temperature outside the 100 ms window");
        }
        let frame = Frame {
            rpm: rpm.value,
            map: map.value,
            maf: maf.value,
            iat: iat.value,
            ms: last.max(iat.ms),
        };
        let hold = match self.steady.as_mut() {
            Some(hold) if hold.accepts(frame) => {
                hold.last_ms = frame.ms;
                hold.count = hold.count.saturating_add(1);
                hold
            }
            _ => self.steady.insert(Steady {
                first: frame,
                last_ms: frame.ms,
                count: 1,
            }),
        };
        if hold.count < 3 || frame.ms - hold.first.ms < 400 {
            self.ve_liters
                .exclude("Need 3 steady polls spanning at least 400 ms");
            return Ok(());
        }
        // Dry-air density (kg/m³ = g/L) at absolute MAP, using IAT as a
        // proxy for charge temperature. Four-stroke intake cycles/s = RPM/120.
        let density = frame.map * 1000.0 / (287.05 * (frame.iat + 273.15));
        let ve_liters = 100.0 * frame.maf / (density * frame.rpm / 120.0);
        self.ve_liters.add(x, y, ve_liters);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Airflow {
    sources: BTreeMap<u32, Box<Source>>,
    unassigned: u64,
    active: bool,
}

impl Airflow {
    pub(super) fn ingest(&mut self, sample: &Sample) {
        if sample.graph_break
            || sample.clear_requested
            || sample.replace.is_some()
            || sample.emissions_scan.is_some()
            || sample.clear_scan_stage.is_some()
        {
            self.interrupt();
            return;
        }
        for row in &sample.rows {
            let Some(i) = SIGNALS.iter().position(|(pid, _, _)| row.request == *pid) else {
                continue;
            };
            self.active = true;
            let Some(id) = row.source.filter(|id| *id <= 0x1fff_ffff) else {
                self.unassigned += 1;
                continue;
            };
            if self.sources.len() >= MAX_ECUS && !self.sources.contains_key(&id) {
                self.unassigned += 1;
                continue;
            }
            self.sources.entry(id).or_default().push(
                i,
                row,
                sample.live_poll.map_or(sample.at_ms, |p| p.received_ms),
            );
        }
    }

    pub(super) fn finish_cycle(&mut self) {
        if !std::mem::take(&mut self.active) {
            self.interrupt();
            return;
        }
        for source in self.sources.values_mut() {
            source.finish();
        }
    }

    pub(super) fn interrupt(&mut self) {
        self.active = false;
        for source in self.sources.values_mut() {
            source.interrupt();
        }
    }

    pub(super) fn ecus(&self) -> impl Iterator<Item = u32> + '_ {
        self.sources.keys().copied()
    }

    pub(super) fn unassigned(&self) -> u64 {
        self.unassigned
    }

    /// None requests measured g/s. Only pass liters for a confirmed current
    /// four-stroke engine when the user has explicitly requested estimates.
    pub(super) fn grid(&self, ecu: u32, liters: Option<f64>) -> Grid {
        let source = self.sources.get(&ecu);
        let Some(liters) = liters else {
            return source.map(|s| s.maf.clone()).unwrap_or_default();
        };
        let mut grid = source.map(|s| s.ve_liters.clone()).unwrap_or_default();
        grid.ve = true;
        let mut invalid = !liters.is_finite() || liters <= 0.0;
        for mean in grid
            .cells
            .iter_mut()
            .flatten()
            .filter_map(|cell| cell.mean.as_mut())
        {
            *mean /= liters;
            invalid |= !mean.is_finite() || *mean <= 0.0;
        }
        if invalid {
            grid.cells = Default::default();
            grid.issues
                .push(("Invalid engine displacement", grid.accepted));
            grid.excluded += grid.accepted;
            grid.accepted = 0;
        }
        grid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{adapter::DiagnosticResponse, diagnostics};

    const ECU: u32 = 0x7e8;

    // Build real decoded rows from synthetic replies, without an adapter.
    fn sample(at_ms: u64) -> Sample {
        let rows = [
            vec![0x41, 0x0c, 0x25, 0x80], // 2400 RPM
            vec![0x41, 0x0b, 90],         // 90 kPa absolute
            vec![0x41, 0x10, 0x0c, 0x80], // 32 g/s
            vec![0x41, 0x0f, 67],         // 27 °C
        ]
        .into_iter()
        .flat_map(|bytes| {
            let query = super::super::generic_catalog()
                .iter()
                .find(|query| query.bytes == [1, bytes[1]])
                .unwrap();
            let reply = DiagnosticResponse::new(Some(ECU), bytes);
            diagnostics::decode(query, &reply, true).unwrap()
        })
        .collect();
        Sample {
            at_ms,
            rows,
            ..Default::default()
        }
    }

    fn poll(data: &mut Airflow, sample: Sample) {
        data.ingest(&sample);
        data.finish_cycle();
    }

    fn mean(grid: &Grid) -> f64 {
        grid.cells[4][3].mean.unwrap()
    }

    #[test]
    fn grouped_rows_keep_one_count_per_poll_and_scale_only_after_confirmation() {
        let mut data = Airflow::default();
        for at_ms in [1000, 1200, 1400] {
            // The worker sends one event per PID, even for a grouped reply.
            for row in sample(at_ms).rows {
                data.ingest(&Sample {
                    at_ms,
                    rows: vec![row],
                    ..Default::default()
                });
            }
            data.finish_cycle();
        }
        assert_eq!(data.ecus().collect::<Vec<_>>(), [ECU]);
        let measured = data.grid(ECU, None);
        assert!(!measured.ve);
        assert_eq!(mean(&measured), 32.0);
        assert_eq!(measured.cells[4][3].n, 3);
        assert_eq!(measured.cells[4][2].mean, None);
        let estimate = data.grid(ECU, Some(2.0));
        assert!(estimate.ve);
        assert_eq!((estimate.accepted, estimate.excluded), (1, 2));
        assert!((mean(&estimate) - 76.58494).abs() < 1e-6);
        assert!((mean(&data.grid(ECU, Some(1.0))) - 153.16988).abs() < 1e-6);
        for liters in [f64::NAN, -1.0, 0.0, f64::INFINITY] {
            let bad = data.grid(ECU, Some(liters));
            assert_eq!((bad.accepted, bad.excluded), (0, 3));
            assert!(bad.cells.iter().flatten().all(|cell| cell.mean.is_none()));
        }
        assert_eq!(mean(&data.grid(ECU, None)), 32.0);
    }

    #[test]
    fn no_carry_across_polls_even_with_identical_or_nearby_times() {
        let mut data = Airflow::default();
        let mut first = sample(1000);
        let rest = first.rows.split_off(2);
        poll(&mut data, first);
        poll(
            &mut data,
            Sample {
                at_ms: 1001,
                rows: rest,
                ..Default::default()
            },
        );
        poll(&mut data, sample(1200));
        poll(&mut data, sample(1200));
        poll(&mut data, sample(1150));
        let grid = data.grid(ECU, None);
        assert_eq!((grid.accepted, grid.excluded), (1, 4));
        assert_eq!(grid.issues.iter().map(|(_, n)| *n).sum::<u64>(), 4);
    }

    #[test]
    fn skew_is_bounded_and_missing_iat_does_not_discard_measured_maf() {
        let mut data = Airflow::default();
        for (at_ms, skew, split) in [(500, 100, 2), (800, 101, 2), (1100, 101, 3)] {
            let mut first = sample(at_ms);
            let rest = first.rows.split_off(split);
            data.ingest(&first);
            poll(
                &mut data,
                Sample {
                    at_ms: at_ms + skew,
                    rows: rest,
                    ..Default::default()
                },
            );
        }
        let mut missing = sample(1500);
        missing.rows.pop();
        poll(&mut data, missing);
        let grid = data.grid(ECU, None);
        assert_eq!((grid.accepted, grid.excluded), (3, 1));
        let estimates = data.grid(ECU, Some(2.0));
        assert_eq!((estimates.accepted, estimates.excluded), (0, 4));
        assert!(
            estimates
                .issues
                .iter()
                .any(|(label, _)| label.contains("010F"))
        );
    }

    #[test]
    fn incorrect_units_failed_duplicate_and_unknown_time_are_excluded() {
        let mut data = Airflow::default();
        for index in 0..10 {
            let mut sample = sample(200 * index);
            match index {
                0 => {}
                1 => sample.rows[2].unit = "poundsPerMinute".into(),
                2 => sample.rows[1].unit = "psi".into(),
                3 => sample.rows[0].numeric = Some(f64::NAN),
                4 => sample.rows[2].signal_failure = true,
                5 => sample.rows[1].status = "Timeout".into(),
                6 => sample.rows[2].numeric = None,
                7 => sample.rows.push(sample.rows[0].clone()),
                8 => sample.rows[0].numeric = Some(0.0),
                _ => sample.rows[1].name = "Gauge pressure".into(),
            }
            poll(&mut data, sample);
        }
        let grid = data.grid(ECU, None);
        assert_eq!((grid.accepted, grid.excluded), (0, 10));
        assert_eq!(grid.issues.iter().map(|(_, n)| *n).sum::<u64>(), 10);
        let mut wrong_iat = sample(2100);
        wrong_iat.rows[3].unit = "fahrenheit".into();
        poll(&mut data, wrong_iat);
        assert_eq!(data.grid(ECU, None).accepted, 1);
        assert_eq!(data.grid(ECU, Some(2.0)).excluded, 11);
    }

    #[test]
    fn ecus_are_isolated_and_unassigned_rows_do_not_claim_a_source() {
        let mut data = Airflow::default();
        let mut mixed = sample(1000);
        mixed.rows[2].source = Some(ECU + 1);
        mixed.rows[3].source = None;
        poll(&mut data, mixed);
        assert_eq!(data.unassigned(), 1);
        assert_eq!(data.ecus().collect::<Vec<_>>(), [ECU, ECU + 1]);
        for id in data.ecus() {
            let grid = data.grid(id, None);
            assert_eq!((grid.accepted, grid.excluded), (0, 1));
        }
        let mut both = sample(1200);
        let mut other = sample(1200);
        for row in &mut other.rows {
            row.source = Some(ECU + 1);
        }
        other.rows[2].numeric = Some(14.0);
        both.rows.extend(other.rows);
        poll(&mut data, both);
        assert_eq!(mean(&data.grid(ECU, None)), 32.0);
        assert_eq!(mean(&data.grid(ECU + 1, None)), 14.0);
    }

    #[test]
    fn interruptions_gaps_and_transients_restart_the_steady_window() {
        let mut data = Airflow::default();
        poll(&mut data, sample(1000));
        poll(&mut data, sample(1200));
        data.ingest(&sample(1400));
        data.ingest(&Sample {
            at_ms: 1500,
            graph_break: true,
            ..Default::default()
        });
        data.finish_cycle();
        poll(&mut data, sample(1600));
        poll(&mut data, sample(1800));
        poll(&mut data, sample(3500));
        poll(&mut data, sample(3700));
        let mut transient = sample(3900);
        transient.rows[1].numeric = Some(105.0);
        poll(&mut data, transient);
        for ms in [4100, 4200, 4300] {
            poll(&mut data, sample(ms));
        }
        assert_eq!(data.grid(ECU, None).accepted, 10);
        assert_eq!(data.grid(ECU, Some(2.0)).accepted, 0);
        poll(&mut data, sample(4500));
        assert_eq!(data.grid(ECU, Some(2.0)).accepted, 1);
    }

    #[test]
    fn sparse_cells_use_running_means_without_clamping_outside_samples() {
        let mut data = Airflow::default();
        poll(&mut data, sample(1000));
        let mut other = sample(1200);
        other.rows[2].numeric = Some(16.0);
        poll(&mut data, other);
        let mut outside = sample(1400);
        outside.rows[1].numeric = Some(180.0);
        poll(&mut data, outside);
        let grid = data.grid(ECU, None);
        assert_eq!((grid.accepted, grid.excluded), (2, 1));
        assert_eq!(mean(&grid), 24.0);
        assert_eq!(grid.cells.iter().flatten().filter(|c| c.n > 0).count(), 1);
    }

    #[test]
    fn source_count_is_bounded_even_if_identifiers_keep_changing() {
        let mut data = Airflow::default();
        let mut first = sample(1000);
        first.rows.truncate(1);
        for id in 0..MAX_ECUS as u32 + 5 {
            first.rows[0].source = Some(ECU + id);
            data.ingest(&first);
        }
        data.finish_cycle();
        assert_eq!(data.ecus().count(), MAX_ECUS);
        assert_eq!(data.unassigned(), 5);
    }
}
