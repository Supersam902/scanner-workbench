//! Live and replay use the same boundaries. Display timestamps, arbitrary
//! diagnostic reads and the last values in Results cannot establish a poll.
use super::Workbench;
use super::airflow::{Airflow, Grid, MAP_BINS, RPM_BINS, map_upper};
use super::appearance::{self, ACCENT, AMBER, INK, MUTED, RAISED, SELECTED};
use super::model::{Capture, LivePoll, Sample, ecu_label};
use super::units::{Pressure, Units, format_number};
use super::views::{action, caption, card};
use egui::{Align2, FontId, Sense, Ui, vec2};

#[derive(Default)]
pub(super) struct Session {
    pub(super) table: Airflow,
    pub(super) ve: bool,
    ecu: Option<u32>,
    pending: Option<u64>,
    completed: Option<u64>,
    discard: bool,
    lost: u64,
    untimed: bool,
    pub(super) mixed_identity: bool,
    replay_identity: Option<String>,
}

impl Session {
    // Replay reads only the prefix through the selected time. Never average data
    // across a recorded identity change, even in a manually imported capture.
    pub(super) fn replay(&mut self, sample: &Sample, expected: &str, start: u64) -> bool {
        if sample.live_poll.is_some_and(|p| p.received_ms < start) {
            self.interrupt();
            self.untimed = true;
            return false;
        }
        let mut reset = false;
        for r in sample.rows.iter().filter(|r| r.request == "0902") {
            let id = r.value.trim().to_ascii_uppercase();
            if !super::model::valid_vin(&id)
                || super::model::unavailable(r)
                || (super::model::valid_vin(expected) && !expected.trim().eq_ignore_ascii_case(&id))
                || self
                    .replay_identity
                    .as_ref()
                    .is_some_and(|prior| prior != &id)
            {
                *self = Self {
                    mixed_identity: true,
                    ..Default::default()
                };
                reset = true;
            }
            self.replay_identity = Some(id);
        }
        self.observe(sample);
        reset
    }

    pub(super) fn begin_request(&mut self) {
        if self.pending.is_some() {
            self.interrupt();
        }
        self.discard = false;
    }

    pub(super) fn stamp(&self, id: u64, received_ms: u64) -> Option<LivePoll> {
        (!self.discard).then_some(LivePoll {
            id,
            received_ms,
            finished: false,
        })
    }

    pub(super) fn interrupt(&mut self) {
        if self.pending.take().is_some() {
            self.lost += 1;
        }
        self.table.interrupt();
    }

    pub(super) fn discard_poll(&mut self) {
        if self.pending.is_none() {
            self.lost += 1;
        }
        self.interrupt();
        self.discard = true;
    }

    pub(super) fn rewind(&mut self) {
        *self = Self {
            ve: self.ve,
            ecu: self.ecu,
            ..Default::default()
        };
    }

    pub(super) fn observe(&mut self, sample: &Sample) {
        if sample.graph_break
            || sample.clear_requested
            || sample.rows.iter().any(|r| r.request == "04")
        {
            self.interrupt();
            return;
        }
        let Some(poll) = sample.live_poll else {
            // An untimed Mode 01 reply can be a discarded group on replay.
            // Do not treat the timed readings around it as consecutive.
            if sample.rows.iter().any(|r| r.request.starts_with("01")) {
                self.interrupt();
            }
            if sample.rows.iter().any(|r| {
                matches!(
                    r.request.as_str(),
                    "010C" | "010B" | "0187" | "010F" | "0110"
                )
            }) {
                self.untimed = true;
            }
            return;
        };
        if self.pending.is_some_and(|id| id != poll.id) {
            self.interrupt();
        }
        if poll.received_ms > sample.at_ms || self.completed.is_some_and(|done| poll.id <= done) {
            self.interrupt();
            self.completed = Some(self.completed.unwrap_or(0).max(poll.id));
            return;
        }
        self.pending = Some(poll.id);
        self.table.ingest(sample);
        if poll.finished {
            self.complete(poll.id, None);
        }
    }

    pub(super) fn complete(&mut self, id: u64, capture: Option<&mut Capture>) {
        if self.pending != Some(id) {
            return;
        }
        self.pending = None;
        self.completed = Some(id);
        self.table.finish_cycle();
        // A stopped recording or an abandoned cycle never acquires an end marker.
        if let Some(capture) = capture
            && let Some(last) = capture
                .samples
                .iter_mut()
                .rev()
                .find_map(|s| s.live_poll.as_mut())
            && last.id == id
        {
            last.finished = true;
        }
    }
}

/// Session-only, intentionally independent of VIN profiles or lookup services.
#[derive(Default)]
pub(super) struct Engine {
    pub(super) name: String,
    pub(super) liters: String,
    pub(super) four_stroke: bool,
    confirmed: Option<(String, f64)>,
    pub(super) editing: bool,
}
impl Engine {
    fn values(&self) -> Option<(String, f64)> {
        let name = self.name.trim();
        let value = self.liters.trim().replace(',', ".");
        if !self.four_stroke
            || name.is_empty()
            || name.chars().count() > 80
            || name.chars().any(char::is_control)
            || !value.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return None;
        }
        let liters = value.parse::<f64>().ok()?;
        // Catch accidental cc entries (e.g. 1998 instead of 1.998 L).
        if !liters.is_finite() || !(0.05..=100.0).contains(&liters) {
            return None;
        }
        Some((name.into(), liters))
    }

    pub(super) fn confirm(&mut self) -> bool {
        self.confirmed = self.values();
        self.confirmed.is_some()
    }

    pub(super) fn confirmed_liters(&self) -> Option<f64> {
        let saved = self.confirmed.as_ref()?;
        self.values().filter(|entry| entry == saved).map(|v| v.1)
    }
}

impl Workbench {
    pub(super) fn invalidate_engine(&mut self) {
        self.engine = Engine::default();
        self.air.ve = false;
    }

    fn engine_input(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            ui.colored_label(AMBER, "Experiment · Four-stroke engine for VE");
            caption(
                ui,
                "Confirm the engine and displacement for this session or recording. Editing clears confirmation.",
            );
            let engine = &mut self.engine;
            let mut edited = false;
            ui.horizontal_wrapped(|ui| {
                ui.label("Engine");
                edited |= ui
                    .add(
                        egui::TextEdit::singleline(&mut engine.name)
                            .char_limit(80)
                            .desired_width(210.),
                    )
                    .changed();
                ui.label("Displacement (L)");
                edited |= ui
                    .add(
                        egui::TextEdit::singleline(&mut engine.liters)
                            .char_limit(12)
                            .desired_width(80.),
                    )
                    .changed();
            });
            if edited {
                engine.confirmed = None;
                engine.four_stroke = false;
                self.air.ve = false;
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(
                        &mut engine.four_stroke,
                        "I verified this four-stroke engine",
                    )
                    .changed()
                {
                    engine.confirmed = None;
                    self.air.ve = false;
                }
                if ui
                    .add_enabled(
                        engine.values().is_some(),
                        egui::Button::new("Confirm for VE"),
                    )
                    .clicked()
                    && engine.confirm()
                {
                    engine.editing = false;
                }
                if ui.button("Close").clicked() {
                    engine.editing = false;
                }
            });
            if engine.four_stroke && engine.values().is_none() {
                ui.colored_label(
                    AMBER,
                    "Enter the engine name and positive displacement in liters, not cc.",
                );
            }
        });
    }

    pub(super) fn airflow_page(&mut self, ui: &mut Ui) {
        let replay = self.playback.is_some();
        ui.horizontal_wrapped(|ui|{
            if ui.button("Compare tables").clicked(){self.compare_airflow(self.air.ecu);}
            if replay {
                self.replay_timeline(ui,"airflow_timeline");
            } else {
                let ready=self.connected && !self.busy && self.selected_live_queries().next().is_some();
                if action(ui,if self.live {"Stop live"} else {"Start live"},self.live||ready){
                    if self.live {self.stop_operation();} else {self.start_live();}
                }
                if ui.add_enabled(!self.live && !self.busy,egui::Button::new("Select airflow PIDs"))
                .on_hover_text("Select RPM, absolute MAP, MAF and intake temperature. Prefer 010B. Use 0187 only for an ECU reporting it without 010B.").clicked(){
                    self.preset("Airflow & VE · Experiment");
                    self.status="Airflow PIDs selected. Start live to collect readings.".into();
                }
                if ui.add_enabled(!self.live && !self.busy && !self.poll_in_flight,egui::Button::new("Reset table")).clicked(){
                    self.air.rewind();
                }
                if !self.connected {caption(ui,"Connect or start Practice to collect live samples.");}
            }
        });
        if !replay {
            let selected = self
                .selected_live_queries()
                .map(|q| q.bytes.as_slice())
                .collect::<Vec<_>>();
            let missing = [
                (0x0Bu8, "Absolute MAP"),
                (0x0C, "RPM"),
                (0x10, "MAF"),
                (0x0F, "IAT for VE"),
            ]
            .into_iter()
            .filter_map(|(pid, name)| {
                let included = if pid == 0x0b {
                    self.pid_support
                        .selected_airflow_map(&selected, self.air.ecu)
                } else {
                    selected.contains(&[1, pid].as_slice())
                };
                (!included).then_some(name)
            })
            .collect::<Vec<_>>();
            if !missing.is_empty() {
                ui.colored_label(
                    AMBER,
                    format!("Not selected or unavailable  ·  {}", missing.join("  ·  ")),
                );
            }
        }
        ui.add_space(6.0);
        if self.vin_conflict || self.air.mixed_identity {
            ui.colored_label(AMBER,"Uncertain vehicle identity. Verify the selected ECU and current engine before interpreting any data.");
        }
        let liters = self
            .engine
            .confirmed_liters()
            .filter(|_| !self.vin_conflict && !self.air.mixed_identity && !self.connecting);
        if liters.is_none() {
            self.air.ve = false;
        }
        let sources: Vec<u32> = self.air.table.ecus().collect();
        if self.air.ecu.is_none() {
            self.air.ecu = sources.first().copied();
        }
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.air.ve, false, "Measured MAF");
            ui.add_enabled_ui(liters.is_some(), |ui| {
                ui.selectable_value(&mut self.air.ve, true, "Estimated VE");
            })
            .response
            .on_disabled_hover_text(
                "Confirm the current four-stroke engine and displacement first.",
            );
            if let Some(size) = liters {
                ui.label(format!("{}  ·  {size} L", self.engine.name.trim()));
            }
            if ui
                .button(if liters.is_some() {
                    "Edit engine"
                } else {
                    "Confirm engine"
                })
                .clicked()
            {
                self.engine.editing = !self.engine.editing;
            }
            if let Some(ecu) = self.air.ecu {
                egui::ComboBox::from_id_salt("air-ecu")
                    .selected_text(format!("ECU {}", ecu_label(Some(ecu))))
                    .show_ui(ui, |ui| {
                        for &source in &sources {
                            if ui
                                .selectable_value(
                                    &mut self.air.ecu,
                                    Some(source),
                                    ecu_label(Some(source)),
                                )
                                .changed()
                            {
                                self.air.ve = false;
                            }
                        }
                    });
            }
        });
        ui.add_space(6.0);
        if self.engine.editing {
            self.engine_input(ui);
        }
        // Convert only the view. The accumulator, bin membership and VE math stay
        // in the ECU's original units, including when replay is paused.
        let units = self.unit_preferences();
        let grid = self.air.table.grid(
            self.air.ecu.unwrap_or(u32::MAX),
            if self.air.ve { liters } else { None },
        );
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(AMBER, "Experiment");
                ui.label(appearance::title(
                    if grid.ve {
                        "Estimated volumetric efficiency  ·  %".to_owned()
                    } else {
                        format!("Measured airflow  ·  {}", units.mass_flow.label())
                    },
                    20.0,
                ));
                ui.label(appearance::label(format!("{} used", grid.accepted), 15.0).color(ACCENT));
                ui.label(format!("{} excluded", grid.excluded));
                match grid.map_source {
                    Some(source) => {
                        ui.colored_label(ACCENT, format!("MAP source · {}", source.label()))
                            .on_hover_text("Last completed poll for the selected ECU. Hover a cell for its recorded sources.");
                    }
                    None => {
                        ui.colored_label(MUTED, "MAP source · Unavailable")
                            .on_hover_text("Requires 010B or a verified single-channel 0187 reply from the same ECU.");
                    }
                }
            });
            caption(
                ui,
                &format!(
                    "Absolute MAP ({}) by engine speed (RPM). Cells show the average and sample count. Hover for ranges.",
                    units.pressure.label()
                ),
            );
            if self.air.untimed && replay {
                ui.colored_label(AMBER,"Readings without poll timing are omitted. Older recordings still play in Readings.");
            }
            if self.air.lost != 0 {
                ui.colored_label(
                    AMBER,
                    format!("{} interrupted or retried polls omitted.", self.air.lost),
                );
            }
            if self.air.table.unassigned() != 0 {
                ui.colored_label(
                    AMBER,
                    format!(
                        "{} readings without a usable ECU were omitted.",
                        self.air.table.unassigned()
                    ),
                );
            }
            if grid.accepted == 0 && grid.excluded == 0 {
                caption(
                    ui,
                    if replay {
                        "No completed, timed airflow polls at this position."
                    } else {
                        "Waiting for RPM, MAP and MAF from one ECU in the same poll."
                    },
                );
            }
            ui.horizontal_wrapped(|ui| {
                for (reason, n) in &grid.issues {
                    ui.colored_label(AMBER, format!("{reason} ({n})"));
                }
            });
            ui.add_space(5.0);
            draw_grid(ui, &grid, units);
        });
        ui.add_space(6.0);
        if grid.ve {
            caption(
                ui,
                "VE uses confirmed displacement, absolute manifold pressure and intake air temperature. Use three steady polls spanning at least 400 ms and no more than 1.5 s apart. Boost, EGR and sensor placement can bias estimates. No pass/fail verdict.",
            );
        } else {
            caption(
                ui,
                "Replies must finish within 100 ms of each other. Use the airflow preset and grouped CAN where available. Slow or sequential reads can leave cells empty.",
            );
        }
    }
}

fn map_edge(units: Units, kpa: u16) -> String {
    if units.pressure == Pressure::Kpa {
        return kpa.to_string();
    }
    units
        .conversion("kilopascal")
        .apply(f64::from(kpa))
        .map_or_else(|| "—".to_owned(), format_number)
}

fn cell_range(units: Units, rpm: u16, map: u16) -> String {
    format!(
        "{rpm} to <{} RPM\n{} to <{} {}",
        rpm + 500,
        map_edge(units, map),
        map_edge(units, map_upper(map)),
        units.pressure.label()
    )
}

fn draw_grid(ui: &mut Ui, grid: &Grid, units: Units) {
    let flow = units.conversion("gramsPerSecond");
    let max = grid
        .cells
        .iter()
        .flatten()
        .filter_map(|cell| cell.mean)
        .fold(0f64, f64::max);
    let cols = RPM_BINS.len() as f32;
    let label_width = 67.0;
    let width = ((ui.available_width() - label_width) / cols)
        .floor()
        .max(64.0);
    egui::ScrollArea::horizontal()
        .id_salt("airflow-columns")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let header = 26.0;
            let height = 45.0;
            let (bounds, _) = ui.allocate_exact_size(
                vec2(
                    label_width + cols * width,
                    header + height * MAP_BINS.len() as f32,
                ),
                Sense::hover(),
            );
            let painter = ui.painter_at(bounds);
            let label = |p, text: String| {
                painter.text(
                    p,
                    Align2::CENTER_CENTER,
                    text,
                    FontId::proportional(13.0),
                    MUTED,
                );
            };
            label(
                bounds.min + vec2(label_width * 0.5, header * 0.5),
                units.pressure.label().into(),
            );
            for (x, rpm) in RPM_BINS.iter().enumerate() {
                label(
                    bounds.min + vec2(label_width + (x as f32 + 0.5) * width, header * 0.5),
                    rpm.to_string(),
                );
            }
            for (y, map) in MAP_BINS.iter().enumerate() {
                let y0 = header + y as f32 * height;
                label(
                    bounds.min + vec2(label_width * 0.5, y0 + height * 0.5),
                    map_edge(units, *map),
                );
                for (x, rpm) in RPM_BINS.iter().enumerate() {
                    let cell = &grid.cells[y][x];
                    let rect = egui::Rect::from_min_size(
                        bounds.min + vec2(label_width + x as f32 * width, y0),
                        vec2(width, height),
                    )
                    .shrink(1.2);
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    let fill = cell.mean.map_or(RAISED, |v| {
                        let ratio = (v / max.max(f64::EPSILON)).clamp(0., 1.) as f32;
                        SELECTED.lerp_to_gamma(ACCENT, ratio * 0.42)
                    });
                    painter.rect_filled(rect, 4., fill);
                    let result = if let Some(value) = cell.mean {
                        let text = if grid.ve {
                            format!("{value:.1}%")
                        } else {
                            flow.apply(value)
                                .map_or_else(|| "—".to_owned(), format_number)
                        };
                        painter.text(
                            rect.center() - vec2(0., 8.),
                            Align2::CENTER_CENTER,
                            &text,
                            FontId::proportional(14.),
                            INK,
                        );
                        painter.text(
                            rect.center() + vec2(0., 9.),
                            Align2::CENTER_CENTER,
                            format!("n={}", cell.n),
                            FontId::proportional(12.),
                            INK,
                        );
                        if grid.ve {
                            format!("{text}  ·  {} samples", cell.n)
                        } else {
                            format!("{text} {}  ·  {} samples", units.mass_flow.label(), cell.n)
                        }
                    } else {
                        painter.text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "—",
                            FontId::proportional(13.),
                            MUTED,
                        );
                        "No samples".to_owned()
                    };
                    ui.interact(rect, ui.id().with(("air-cell", x, y)), Sense::hover())
                        .on_hover_ui(|ui| {
                            ui.label(format!("{}\n{result}", cell_range(units, *rpm, *map)));
                            if cell.n > 0 {
                                ui.label(format!("MAP source · {}", cell.map_sources()));
                            }
                        });
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_tooltips_convert_both_edges_of_the_original_half_open_bin() {
        assert_eq!(
            cell_range(Units::default(), 500, 18),
            "500 to <1000 RPM\n2.61 to <2.90 psi"
        );
        assert_eq!(
            cell_range(
                Units {
                    pressure: Pressure::Kpa,
                    ..Default::default()
                },
                500,
                18
            ),
            "500 to <1000 RPM\n18 to <20 kPa"
        );
        for (pressure, expected) in [
            (Pressure::Psi, "5.80 to <8.70 psi"),
            (Pressure::Kpa, "40 to <60 kPa"),
            (Pressure::Bar, "0.40 to <0.60 bar"),
        ] {
            let units = Units {
                pressure,
                ..Default::default()
            };
            assert_eq!(
                cell_range(units, 1500, 40),
                format!("1500 to <2000 RPM\n{expected}")
            );
        }
    }
}
