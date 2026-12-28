use super::*;
use buffer::Batch;

#[derive(Default, Clone, Copy)]
struct Tile {
    count: u64,
    a: f64,
    b: f64,
}
impl Tile {
    fn add(&mut self, a: f64, b: f64) {
        self.count += 1;
        self.a += (a - self.a) / (self.count as f64);
        self.b += (b - self.b) / (self.count as f64);
    }
}

#[derive(Default)]
struct Grid {
    cells: [[Tile; 12]; 10],
    used: u64,
    skipped: u64,
    why: &'static str,
}
#[derive(Default)]
pub(super) struct Maps {
    trims: [Grid; 2],
    air: Grid,
}

impl Batch {
    // Only accept a single complete generic signal of the intended kind.
    // A request can return several measurements (e.g. banks 2 and 4).
    pub(super) fn signal(&self, id: u32, pid: u8) -> Option<(u64, f64)> {
        let (name, unit, min, max) = match pid {
            4 => ("Calculated engine load", "percent", 0., 100.),
            5 => ("Engine coolant temperature", "celsius", -40., 215.),
            6 => ("Short term fuel trim (bank 1)", "percent", -100., 100.),
            7 => ("Long term fuel trim (bank 1)", "percent", -100., 100.),
            8 => ("Short term fuel trim (bank 2)", "percent", -100., 100.),
            9 => ("Long term fuel trim (bank 2)", "percent", -100., 100.),
            11 => ("Intake manifold absolute pressure", "kilopascal", 1., 255.),
            12 => ("Engine RPM", "rpm", 0., 16383.75),
            13 => ("Vehicle speed", "kilometersPerHour", 0., 255.),
            15 => ("Intake air temperature", "celsius", -40., 215.),
            16 => (
                "Air flow rate from mass air flow sensor",
                "gramsPerSecond",
                0.,
                655.35,
            ),
            17 => ("Absolute throttle position", "percent", 0., 100.),
            31 => ("Time since engine start", "seconds", 0., 65535.),
            66 => ("Control module voltage", "volts", 0., 65.535),
            73 => ("Accelerator pedal position D", "percent", 0., 100.),
            76 => ("Commanded throttle actuator control", "percent", 0., 100.),
            _ => return None,
        };
        let req = format!("01{pid:02X}");
        let mut value = None;
        for (time, r) in self
            .readings()
            .filter(|(_, r)| r.request == req && r.source.is_none_or(|source| source == id))
        {
            if r.source.is_none() {
                if unavailable(r) || r.is_signal_failure() || r.status != "ECU responded" {
                    return None;
                }
                continue;
            }
            if unavailable(r) && !r.is_signal_failure() {
                return None;
            }
            if r.name != name {
                continue;
            }
            let n = r.numeric?;
            if value.is_some()
                || r.is_signal_failure()
                || unavailable(r)
                || r.status != "ECU responded"
                || r.unit != unit
                || !(min..=max).contains(&n)
            {
                return None;
            }
            value = Some((time, n));
        }
        value
    }
    pub(super) fn aligned<const N: usize>(
        &self,
        ecu: u32,
        pids: [u8; N],
    ) -> Result<[f64; N], &'static str> {
        let mut first = u64::MAX;
        let mut last = 0;
        let mut values = [0.; N];
        for (slot, pid) in values.iter_mut().zip(pids) {
            let (ms, n) = self
                .signal(ecu, pid)
                .ok_or("Missing, failed or ambiguous input")?;
            first = first.min(ms);
            last = last.max(ms);
            *slot = n;
        }
        if last.saturating_sub(first) > 100 {
            return Err("Inputs over 100 ms apart");
        }
        Ok(values)
    }
}
impl Grid {
    fn add(&mut self, value: Result<[f64; 4], &'static str>) {
        let sample = value.and_then(|[rpm, pct, a, b]| {
            if !(500.0..6500.0).contains(&rpm) {
                return Err("RPM outside grid");
            }
            Ok((
                (rpm / 500.) as usize - 1,
                ((pct / 10.) as usize).min(9),
                a,
                b,
            ))
        });
        match sample {
            Ok((x, y, a, b)) => {
                self.cells[y][x].add(a, b);
                self.used += 1;
            }
            Err(reason) => {
                self.why = reason;
                self.skipped += 1;
            }
        }
    }
}

impl Feed {
    pub(super) fn ingest(&mut self, b: &Batch) {
        for id in b.ecus() {
            if !self.maps.contains_key(&id) && self.maps.len() >= 16 {
                continue;
            }
            let maps = self.maps.entry(id).or_default();
            for (bank, pid) in [(0, 6), (1, 8)] {
                maps.trims[bank].add(b.aligned(id, [12, 4, pid, pid + 1]));
            }
            maps.air
                .add(b.aligned(id, [12, 17, 16]).and_then(|[r, t, f]| {
                    if f <= 0. {
                        Err("No positive measured airflow")
                    } else {
                        Ok([r, t, f, 0.])
                    }
                }));
        }
    }
}

impl Workbench {
    pub(super) fn map_page(&mut self, ui: &mut Ui) {
        let trims = self.studio.view == View::Trims;
        if trims {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.studio.bank, 0, "Bank 1");
                ui.selectable_value(&mut self.studio.bank, 1, "Bank 2");
            });
        }
        let pids: &[u8] = match (trims, self.studio.bank) {
            (true, 0) => &[4, 6, 7, 12],
            (true, _) => &[4, 8, 9, 12],
            _ => &[12, 16, 17],
        };
        self.lab_controls(ui, pids);
        if self.playback.is_none() && ui.button("Reset both maps").clicked() {
            self.studio.feed.maps.clear();
        }
        let id = self.pick_ecu(ui, self.studio.feed.maps.keys().copied().collect());
        let units = self.unit_preferences();
        let title = if trims {
            "Short + long fuel trim · %".into()
        } else {
            format!("Measured airflow · {}", units.mass_flow.label())
        };
        ui.add_space(6.);
        ui.heading(title);
        caption(
            ui,
            if trims {
                "Rows show calculated load. Each value is the arithmetic sum of paired STFT and LTFT, a comparison aid only. Hover for separate averages."
            } else {
                "Rows show absolute throttle position. This grid uses measured MAF without manifold pressure. It cannot estimate VE."
            },
        );
        caption(
            ui,
            "Columns show engine speed in RPM. Only completed same-ECU polls within 100 ms count. Color indicates magnitude within this table.",
        );
        let Some(m) = id.and_then(|id| self.studio.feed.maps.get(&id)) else {
            caption(ui, "Waiting for timed readings.");
            return;
        };
        let grid = if trims {
            &m.trims[self.studio.bank]
        } else {
            &m.air
        };
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(ACCENT, format!("{} used", grid.used));
            ui.label(format!("{} excluded", grid.skipped));
            if grid.skipped > 0 {
                ui.small(format!("Last exclusion · {}", grid.why));
            }
        });
        draw_heatmap(ui, grid, trims, units);
    }
}

fn draw_heatmap(ui: &mut Ui, grid: &Grid, trims: bool, units: Units) {
    let convert = units.conversion("gramsPerSecond");
    let value = |c: &Tile| {
        if trims {
            c.a + c.b
        } else {
            convert.apply(c.a).unwrap_or_default()
        }
    };
    let peak = grid
        .cells
        .iter()
        .flatten()
        .map(|c| value(c).abs())
        .fold(0.01_f64, f64::max);
    let w = ((ui.available_width() - 84.) / 12.).clamp(64., 120.);
    egui::ScrollArea::horizontal()
        .id_salt("fuel_air_grid")
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(2., 2.);
            // The header is separate from the ten measured rows.
            ui.horizontal(|ui| {
                ui.add_sized(
                    [56., 26.],
                    egui::Label::new(if trims { "Load" } else { "TPS" }),
                );
                for column in 1..=grid.cells[0].len() {
                    ui.add_sized([w - 2., 25.], egui::Label::new((column * 500).to_string()));
                }
            });
            for (y, row) in grid.cells.iter().enumerate().rev() {
                ui.horizontal(|ui| {
                    ui.add_sized([56., 26.], egui::Label::new(format!("{}%", y * 10)));
                    for (x, tile) in row.iter().enumerate() {
                        let low = (x + 1) * 500;
                        let n = value(tile);
                        let alpha = (35. + 125. * n.abs() / peak) as u8;
                        let color = if tile.count == 0 {
                            RAISED
                        } else if n < 0. {
                            Color32::from_rgba_unmultiplied(73, 159, 207, alpha)
                        } else {
                            Color32::from_rgba_unmultiplied(224, 107, 42, alpha)
                        };
                        let label = if tile.count == 0 {
                            "—".into()
                        } else if trims {
                            format!("{n:+.1}")
                        } else {
                            format!("{n:.2}")
                        };
                        let r = ui.add_sized(
                            [w - 2., 35.],
                            egui::Button::new(RichText::new(label).color(INK))
                                .fill(color)
                                .sense(egui::Sense::hover()),
                        );
                        r.on_hover_ui(|ui| {
                            ui.label(format!(
                                "{low} to <{} RPM · {} to {}{}%",
                                low + 500,
                                y * 10,
                                if y == 9 { "" } else { "<" },
                                (y + 1) * 10
                            ));
                            ui.label(format!("{} paired samples", tile.count));
                            if tile.count > 0 && trims {
                                ui.label(format!("STFT {:+.2}% · LTFT {:+.2}%", tile.a, tile.b));
                            }
                        });
                    }
                });
            }
        });
}

#[cfg(test)]
impl Maps {
    pub(super) fn counts(&self) -> (u64, u64, u64) {
        (self.air.used, self.trims[0].used, self.trims[1].used)
    }
}

#[cfg(test)]
#[test]
fn heatmap_headers_and_rows_follow_the_same_bins_in_both_views() {
    use super::tests::{base, offline, render};
    let dir = tempfile::tempdir().unwrap();
    let (mut app, inbox) = offline(dir.path());
    app.studio.feed.observe(&base(1, 1000));
    for (view, header) in [(View::Trims, "Load"), (View::Throttle, "TPS")] {
        app.studio.view = view;
        let labels = render(&mut app, Page::Studio);
        let start = labels.iter().position(|s| s == header).expect("axis title");
        let mut labels = labels[start + 1..].iter().map(String::as_str);
        for rpm in (500..=6000).step_by(500) {
            assert_eq!(labels.next(), Some(rpm.to_string().as_str()));
        }
        for y in (0..10).rev() {
            assert_eq!(labels.next(), Some(format!("{}%", y * 10).as_str()));
            for _ in 0..12 {
                assert!(labels.next().is_some());
            }
        }
    }
    assert!(inbox.try_recv().is_err());
}
