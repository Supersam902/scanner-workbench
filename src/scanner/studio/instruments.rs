use super::*;
use egui::{Sense, Stroke, pos2, vec2};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Gauges,
    Overlay,
    Timing,
    Charging,
}

#[derive(Default, Serialize, Deserialize, Clone, Copy, PartialEq)]
enum Style {
    #[default]
    Digital,
    Dial,
    Trend,
}

#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
struct Gauge {
    key: String,
    kind: Style,
    // Limits are stored in the signal's native unit.
    below: Option<f64>,
    above: Option<f64>,
}

#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
struct Layout {
    gauges: Vec<Gauge>,
    overlay: BTreeSet<String>,
}

impl Layout {
    fn validate(&self) -> Result<(), String> {
        let mut keys = BTreeSet::new();
        if self.gauges.len() > 2048
            || self.overlay.len() > 2048
            || self.gauges.iter().any(|g| {
                g.key.is_empty()
                    || !keys.insert(&g.key)
                    || g.above.is_some_and(|n| !n.is_finite())
                    || g.below.is_some_and(|n| !n.is_finite())
            })
        {
            return Err("Invalid or oversized layout.".into());
        }
        Ok(())
    }
    fn read(path: &Path) -> Result<Self, String> {
        if !path.try_exists().map_err(|e| e.to_string())? {
            return Ok(Self::default());
        }
        let layout = load_json::<Self>(path)?;
        layout.validate()?;
        Ok(layout)
    }
}

#[derive(PartialEq)]
struct SeriesKey {
    segment: u64,
    poll: Option<u64>,
    end: Option<u64>,
    batches: usize,
    units: Units,
    charging: bool,
}
type Lines = BTreeMap<String, Series>;

#[derive(Default)]
pub(super) struct Instruments {
    tab: Tab,
    layout: Layout,
    search: String,
    dlc: Option<VoltageAdapter>,
    voltage: VecDeque<GraphPoint>,
    editing: bool,
    loaded: bool,
    profile: Option<String>,
    last_saved: Option<Layout>,
    layout_error: Option<String>,
    cache: Option<(SeriesKey, Arc<Lines>)>,
}

#[derive(Default, Clone)]
pub(super) struct Series {
    pub label: String,
    pub unit: String,
    pub raw_unit: String,
    pub request: String,
    pub source: Option<u32>,
    pub points: Vec<GraphPoint>,
}
impl Series {
    pub fn span(&self) -> Option<(f64, f64)> {
        let mut values = self.points.iter().filter_map(|p| p.value);
        let n = values.next()?;
        Some(values.fold((n, n), |(a, b), n| (a.min(n), b.max(n))))
    }
    fn rate(&self) -> (usize, Option<f64>, u64) {
        let mut first = None;
        let mut last = 0;
        let mut n = 0;
        let mut gap = 0;
        for p in &self.points {
            if p.value.is_some() && p.at_ms > last {
                if n > 0 {
                    gap = gap.max(p.at_ms - last);
                }
                first.get_or_insert(p.at_ms);
                last = p.at_ms;
                n += 1;
            }
        }
        (
            n,
            first
                .filter(|&t| t < last)
                .map(|t| (n - 1) as f64 * 1000. / (last - t) as f64),
            gap,
        )
    }
    pub fn latest(&self) -> Option<f64> {
        self.points.last()?.value
    }
    fn at(&self, ms: u64) -> Option<GraphPoint> {
        self.points
            .partition_point(|p| p.at_ms <= ms)
            .checked_sub(1)
            .map(|i| self.points[i])
    }
}
impl Feed {
    pub(super) fn series(&self, units: Units) -> BTreeMap<String, Series> {
        self.series_for(units, false)
    }
    fn series_for(&self, units: Units, charging: bool) -> Lines {
        let mut all: BTreeMap<String, Series> = BTreeMap::new();
        for batch in &self.window.batches {
            // Resolve whole-request failures over the entire poll before
            // emitting points. Preserve other ECUs on a scoped failure.
            let failed: BTreeMap<_, _> = batch
                .readings()
                .filter(|(_, r)| {
                    r.request.starts_with("01")
                        && (unavailable(r) && !r.is_signal_failure()
                            || r.source.is_none()
                                && (r.is_signal_failure() || r.status != "ECU responded"))
                })
                .map(|(ms, r)| ((r.source, r.request.as_str()), ms))
                .collect();
            if !failed.is_empty() {
                for s in all.values_mut() {
                    if let Some(&at_ms) = failed
                        .get(&(None, s.request.as_str()))
                        .or_else(|| failed.get(&(s.source, s.request.as_str())))
                    {
                        s.points.push(GraphPoint { at_ms, value: None });
                    }
                }
            }
            for (ms, row) in batch.readings() {
                if !row.request.starts_with("01") || (charging && row.request != "0142") {
                    continue;
                }
                if failed.contains_key(&(None, row.request.as_str()))
                    || failed.contains_key(&(row.source, row.request.as_str()))
                {
                    continue;
                }
                let key = row_key(row);
                if row.source.is_none() || row.numeric.is_none() && !all.contains_key(&key) {
                    continue;
                }
                // An ECU can change the one active 0187 channel between polls.
                // Keep history but never let the former channel drive a gauge.
                if row.request == "0187"
                    && !unavailable(row)
                    && !row.is_signal_failure()
                    && row.status == "ECU responded"
                {
                    for (other, s) in &mut all {
                        if other != &key
                            && s.source == row.source
                            && s.request == "0187"
                            && s.latest().is_some()
                        {
                            s.points.push(GraphPoint {
                                at_ms: ms,
                                value: None,
                            });
                        }
                    }
                }
                let c = units.conversion(&row.unit);
                let s = all.entry(key).or_insert_with(|| Series {
                    label: format!("{} · {} {}", ecu_label(row.source), row.request, row.name),
                    unit: c.unit(unit_label(&row.unit)).into(),
                    raw_unit: row.unit.clone(),
                    request: row.request.clone(),
                    source: row.source,
                    ..Default::default()
                });
                let value = if s.raw_unit == row.unit
                    && !unavailable(row)
                    && !row.is_signal_failure()
                    && row.status == "ECU responded"
                {
                    row.numeric.and_then(|n| c.apply(n))
                } else {
                    None
                };
                s.points.push(GraphPoint { at_ms: ms, value });
            }
        }
        all
    }
}
const COLORS: [Color32; 7] = [
    ACCENT,
    Color32::from_rgb(118, 205, 241),
    Color32::from_rgb(156, 220, 148),
    Color32::from_rgb(209, 157, 248),
    AMBER,
    Color32::from_rgb(242, 143, 159),
    INK,
];

pub(super) fn plot(ui: &mut Ui, lines: &[&Series], shared: bool) {
    let Some(start) = lines
        .iter()
        .filter_map(|s| s.points.first().map(|p| p.at_ms))
        .min()
    else {
        caption(ui, "No samples selected.");
        return;
    };
    let end = lines
        .iter()
        .filter_map(|s| s.points.last().map(|p| p.at_ms))
        .max()
        .unwrap_or(start);
    let duration = end.saturating_sub(start).max(1);
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width().max(50.), 216.), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6., SURFACE);
    let inner = rect.shrink(12.);
    for i in 0..=4 {
        let y = inner.top() + inner.height() * i as f32 / 4.;
        painter.hline(inner.x_range(), y, Stroke::new(1.0_f32, BORDER));
    }
    let joint = lines
        .iter()
        .filter_map(|s| s.span())
        .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));
    let cursor = response.hover_pos().map(|p| {
        let x = p.x.clamp(inner.left(), inner.right());
        painter.vline(x, inner.y_range(), Stroke::new(1.0_f32, INK));
        start.saturating_add(
            (duration as f64 * ((x - inner.left()) / inner.width()) as f64).round() as u64,
        )
    });
    ui.horizontal_wrapped(|ui| {
        ui.small(format!("{:.2} s window", duration as f64 / 1000.));
        if let Some(t) = cursor {
            ui.colored_label(
                ACCENT,
                format!("Cursor +{:.3} s", t.saturating_sub(start) as f64 / 1000.),
            );
        }
        ui.small(if shared {
            "Shared scale · V"
        } else {
            "Independent scales · hover for sampled values"
        });
    });
    for (i, line) in lines.iter().enumerate() {
        let Some((lo, hi)) = line.span() else {
            continue;
        };
        let (a, b) = if shared { joint.unwrap() } else { (lo, hi) };
        let color = COLORS[i % COLORS.len()];
        let mut last = None;
        for p in &line.points {
            let Some(n) = p.value else {
                last = None;
                continue;
            };
            let x = inner.left()
                + inner.width() * (p.at_ms.saturating_sub(start) as f32 / duration as f32);
            let f = if b > a {
                ((n - a) / (b - a)) as f32
            } else {
                0.5
            };
            let pos = pos2(x, inner.bottom() - inner.height() * f);
            if let Some((prev, t)) = last
                && p.at_ms.saturating_sub(t) <= if shared { 5000 } else { 2000 }
            {
                painter.line_segment([prev, pos], Stroke::new(1.8_f32, color));
            }
            painter.circle_filled(pos, 1.8, color);
            last = Some((pos, p.at_ms));
        }
        let t = cursor.unwrap_or(end);
        let current = line
            .at(t)
            .and_then(|p| {
                p.value.map(|n| {
                    format!(
                        "{n:.2} {}  ·  {:.2} s earlier",
                        line.unit,
                        (t - p.at_ms) as f64 / 1000.
                    )
                })
            })
            .unwrap_or_else(|| "gap".into());
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(color, &line.label);
            ui.label(current);
            ui.small(format!(
                "min {lo:.2}   max {hi:.2}   Δ {:.2} {}",
                hi - lo,
                line.unit
            ));
        });
    }
}

fn threshold(ui: &mut Ui, name: &str, t: &mut Option<f64>, unit: units::Conversion, current: f64) {
    let mut checked = t.is_some();
    ui.checkbox(&mut checked, name);
    if checked {
        let mut shown = t.and_then(|n| unit.apply(n)).unwrap_or(current);
        let changed = ui
            .add(egui::DragValue::new(&mut shown).speed(0.1))
            .changed();
        if t.is_some() && !changed {
            return;
        }
        let zero = unit.apply(0.).unwrap_or(0.);
        let scale = unit.apply(1.).unwrap_or(1.) - zero;
        let v = (shown - zero) / scale;
        if v.is_finite() {
            *t = Some(v);
        }
    } else {
        *t = None;
    }
}
fn gauge(ui: &mut Ui, g: &mut Gauge, s: &Series, units: Units, now: u64, edit: bool) {
    let Some((a, b)) = s.span() else {
        caption(ui, "Waiting for data");
        return;
    };
    let Some(n) = s.latest() else {
        ui.colored_label(AMBER, "Last sample unavailable");
        return;
    };
    let unit = units.conversion(&s.raw_unit);
    let aged = now.saturating_sub(s.points.last().unwrap().at_ms);
    let low = g.below.and_then(|v| unit.apply(v));
    let high = g.above.and_then(|v| unit.apply(v));
    let invalid = matches!((low,high),(Some(l),Some(h)) if l>=h);
    let warn = !invalid && (low.is_some_and(|v| n < v) || high.is_some_and(|v| n > v));
    let color = if aged > 3000 {
        MUTED
    } else if warn {
        AMBER
    } else {
        ACCENT
    };
    if g.kind != Style::Digital {
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 72.), Sense::hover());
        let p = ui.painter_at(r);
        let f = |x: f64| {
            if b > a {
                ((x - a) / (b - a)) as f32
            } else {
                0.5
            }
        };
        if g.kind == Style::Dial {
            let c = pos2(r.center().x, r.bottom() - 4.);
            let offset =
                |v: f32, k: f32| c + egui::Vec2::angled((1. + v) * std::f32::consts::PI) * k;
            for i in 0..=24 {
                let x = i as f32 / 24.;
                p.line_segment(
                    [offset(x, 57.), offset(x, 65.)],
                    Stroke::new(2.0_f32, if x <= f(n) { color } else { BORDER }),
                );
            }
            p.line_segment([c, offset(f(n), 52.)], Stroke::new(3.0_f32, color));
            p.circle_filled(c, 4., INK);
        } else {
            let start = s.points.first().unwrap().at_ms;
            let span = s.points.last().unwrap().at_ms.saturating_sub(start).max(1);
            let mut last = None;
            for sample in &s.points {
                if let Some(v) = sample.value {
                    let xy = pos2(
                        r.left() + r.width() * (sample.at_ms - start) as f32 / span as f32,
                        r.bottom() - 3. - (r.height() - 6.) * f(v),
                    );
                    if let Some((prev, t)) = last
                        && sample.at_ms.saturating_sub(t) <= 2000
                    {
                        p.line_segment([prev, xy], Stroke::new(2.0_f32, color));
                    }
                    p.circle_filled(xy, 1.5, color);
                    last = Some((xy, sample.at_ms));
                } else {
                    last = None;
                }
            }
        }
    }
    ui.label(
        RichText::new(format!("{n:.2} {}", s.unit))
            .color(color)
            .size(26.)
            .strong(),
    );
    ui.small(format!(
        "Observed {a:.2} – {b:.2}  ·  {:.1} s ago",
        aged as f64 / 1000.
    ));
    if invalid {
        ui.colored_label(AMBER, "Check your alert limits");
    } else if aged > 3000 {
        ui.colored_label(MUTED, "Historical sample");
    } else if warn {
        ui.colored_label(AMBER, "Outside your limits");
    }
    if edit {
        ui.horizontal_wrapped(|ui| {
            for (style, label) in [
                (Style::Digital, "Digital"),
                (Style::Dial, "Dial"),
                (Style::Trend, "Trend"),
            ] {
                ui.selectable_value(&mut g.kind, style, label);
            }
        });
        ui.horizontal_wrapped(|ui| {
            threshold(ui, "Below", &mut g.below, unit, n);
            threshold(ui, "Above", &mut g.above, unit, n);
        });
    }
}

struct DragGauge(usize);
impl Instruments {
    fn panel(&mut self, ui: &mut Ui, all: &BTreeMap<String, Series>, units: Units, now: u64) {
        let mut moved = None;
        let mut remove = None;
        let columns = ((ui.available_width() / 295.) as usize).clamp(1, 4);
        for (row, chunk) in self.layout.gauges.chunks_mut(columns).enumerate() {
            ui.columns(columns, |cols| {
                for (col, (g, ui)) in chunk.iter_mut().zip(cols).enumerate() {
                    let idx = row * columns + col;
                    ui.push_id(idx, |ui| {
                        let tile = card(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let s = all.get(&g.key);
                            let label = s.map_or("Signal unavailable", |s| s.label.as_str());
                            let drag = ui
                                .add(
                                    egui::Label::new(RichText::new(label).strong())
                                        .truncate()
                                        .sense(Sense::drag()),
                                )
                                .on_hover_text(format!("{label} · drag to reorder"));
                            drag.dnd_set_drag_payload(DragGauge(idx));
                            if let Some(s) = s {
                                gauge(ui, g, s, units, now, self.editing);
                            } else {
                                ui.small(&g.key);
                            }
                            if self.editing && ui.small_button("Remove").clicked() {
                                remove = Some(idx);
                            }
                        });
                        if let Some(from) = tile.response.dnd_release_payload::<DragGauge>() {
                            moved = Some((from.0, idx));
                        }
                    });
                }
            });
            ui.add_space(8.);
        }
        if let Some(i) = remove {
            self.layout.gauges.remove(i);
        } else if let Some((a, b)) = moved
            && a < self.layout.gauges.len()
            && b < self.layout.gauges.len()
        {
            let g = self.layout.gauges.remove(a);
            self.layout.gauges.insert(b, g);
        }
    }
    fn path(root: &Path, profile: &Option<String>) -> PathBuf {
        let id = profile
            .as_deref()
            .map_or("default".to_string(), |id| encode_hex(id.as_bytes()));
        root.join("instruments").join(format!("layout-{id}.json"))
    }
    fn load(&mut self, root: &Path, profile: Option<String>) -> Result<(), String> {
        if !self.loaded || self.profile != profile {
            self.profile = profile;
            self.loaded = true;
            self.layout = Layout::default();
            self.last_saved = None;
            self.editing = false;
            return self.reload(root);
        }
        Ok(())
    }
    fn reload(&mut self, root: &Path) -> Result<(), String> {
        match Layout::read(&Self::path(root, &self.profile)) {
            Ok(layout) => {
                self.last_saved = Some(layout.clone());
                self.layout = layout;
                self.layout_error = None;
                Ok(())
            }
            Err(e) => {
                self.layout_error = Some(e.clone());
                Err(e)
            }
        }
    }
    fn save_layout(&mut self, root: &Path) -> Result<(), String> {
        if self.layout_error.is_some() || self.last_saved.is_none() {
            return Err("Reload the saved layout before writing changes.".into());
        }
        self.layout.validate()?;
        let path = Self::path(root, &self.profile);
        std::fs::create_dir_all(root.join("instruments")).map_err(|e| e.to_string())?;
        let _guard = lock_file(&path.with_extension("lock"))
            .map_err(|_| "The layout is in use. Try again.")?;
        if Some(&Layout::read(&path)?) != self.last_saved.as_ref() {
            return Err("The saved layout has changed. Reload before editing.".into());
        }
        save_json(&path, &self.layout)?;
        self.last_saved = Some(self.layout.clone());
        Ok(())
    }
    pub(super) fn invalidate_cache(&mut self) {
        self.cache = None;
    }
    fn cached_series(&mut self, feed: &Feed, units: Units) -> Arc<Lines> {
        let key = SeriesKey {
            segment: feed.breaks,
            poll: feed.done,
            end: feed.window.batches.back().map(|b| b.at),
            batches: feed.window.batches.len(),
            units,
            charging: self.tab == Tab::Charging,
        };
        if let Some((last, values)) = &self.cache
            && *last == key
        {
            return values.clone();
        }
        let values = Arc::new(feed.series_for(units, key.charging));
        self.cache = Some((key, values.clone()));
        values
    }
}
impl Workbench {
    pub(super) fn show_charging(&mut self) {
        self.studio.instruments.tab = Tab::Charging;
        self.page = Page::Instruments;
    }
    pub(in crate::scanner) fn observe_voltage(&mut self, sample: Option<&VoltageSample>) {
        let inst = &mut self.studio.instruments;
        if self.demo || self.playback.is_some() {
            return;
        }
        let mut n = None;
        let mut time = Instant::now();
        if let Some(s) = sample {
            if inst.dlc.as_ref() != Some(&s.adapter) {
                inst.voltage.clear();
                inst.dlc = Some(s.adapter.clone());
            }
            n = Some(s.millivolts as f64 / 1000.);
            time = s.sampled_at;
        }
        let at_ms = self.base_ms + time.saturating_duration_since(self.clock).as_millis() as u64;
        if inst.voltage.back().is_some_and(|prev| prev.at_ms >= at_ms) {
            return;
        }
        inst.voltage.push_back(GraphPoint { at_ms, value: n });
        while inst.voltage.len() > 180
            || inst
                .voltage
                .front()
                .is_some_and(|s| at_ms - s.at_ms > 300000)
        {
            inst.voltage.pop_front();
        }
    }
    pub(super) fn reset_voltage(&mut self) {
        self.studio.instruments.voltage.clear();
        self.studio.instruments.dlc = None;
    }
    pub(in crate::scanner) fn instruments_page(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            for (tab, label) in [
                (Tab::Gauges, "Gauges"),
                (Tab::Overlay, "Graph overlay"),
                (Tab::Timing, "Refresh rates"),
                (Tab::Charging, "Voltage history"),
            ] {
                ui.selectable_value(&mut self.studio.instruments.tab, tab, label);
            }
        });
        self.lab_controls(
            ui,
            if self.studio.instruments.tab == Tab::Charging {
                &[66]
            } else {
                &[]
            },
        );
        let units = self.unit_preferences();
        let now = self.view_time();
        let inst = &mut self.studio.instruments;
        let all = inst.cached_series(&self.studio.feed, units);
        if let Err(e) = inst.load(&self.root, self.settings.active_profile.clone()) {
            self.status = format!("Could not open gauge layout. {e}");
        }
        if !self.live && self.playback.is_none() {
            caption(
                ui,
                "Live polling is off. Displaying the last recorded values.",
            );
        }
        if matches!(inst.tab, Tab::Gauges | Tab::Overlay) {
            let overlay = inst.tab == Tab::Overlay;
            if let Some(e) = &inst.layout_error {
                ui.colored_label(AMBER, format!("Layout unavailable · {e}"));
            }
            ui.horizontal_wrapped(|ui| {
                if !overlay {
                    ui.toggle_value(&mut inst.editing, "Edit gauges");
                }
                if ui
                    .add_enabled(
                        inst.layout_error.is_none(),
                        egui::Button::new("Save layout"),
                    )
                    .clicked()
                {
                    self.status = match inst.save_layout(&self.root) {
                        Ok(()) => "Layout and graph selection saved for this profile.".into(),
                        Err(e) => format!("Layout save failed. {e}"),
                    };
                }
                if ui
                    .button("Reload layout")
                    .on_hover_text("Discard edits and reload the saved profile layout.")
                    .clicked()
                {
                    self.status = match inst.reload(&self.root) {
                        Ok(()) => "Saved layout loaded.".into(),
                        Err(e) => format!("Could not reload the saved layout. {e}"),
                    };
                }
                if ui.button("Clear selection").clicked() {
                    if overlay {
                        inst.layout.overlay.clear();
                    } else {
                        inst.layout.gauges.clear();
                    }
                }
            });
            if !overlay {
                caption(
                    ui,
                    "Drag gauge titles to reorder. Dials scale to observed values. Optional limits are personal reminders.",
                );
            }
            if all.is_empty() {
                caption(ui, "Waiting for numeric data from completed live polls.");
            } else {
                egui::CollapsingHeader::new("Choose signals")
                    .id_salt(("gauge signals", overlay))
                    .default_open(if overlay {
                        inst.layout.overlay.is_empty()
                    } else {
                        inst.layout.gauges.is_empty()
                    })
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut inst.search)
                                .hint_text("Search name, ECU or PID"),
                        );
                        let term = inst.search.to_lowercase();
                        for (k, s) in all
                            .iter()
                            .filter(|(_, s)| s.label.to_lowercase().contains(&term))
                        {
                            let mut on = if overlay {
                                inst.layout.overlay.contains(k)
                            } else {
                                inst.layout.gauges.iter().any(|g| g.key == *k)
                            };
                            if ui.checkbox(&mut on, &s.label).changed() {
                                if overlay {
                                    if on {
                                        inst.layout.overlay.insert(k.clone());
                                    } else {
                                        inst.layout.overlay.remove(k);
                                    }
                                } else if on {
                                    inst.layout.gauges.push(Gauge {
                                        key: k.clone(),
                                        ..Default::default()
                                    });
                                } else {
                                    inst.layout.gauges.retain(|g| g.key != *k);
                                }
                            }
                        }
                    });
            }
            if overlay {
                let lines: Vec<_> = inst
                    .layout
                    .overlay
                    .iter()
                    .filter_map(|k| all.get(k))
                    .collect();
                plot(ui, &lines, false);
            } else {
                inst.panel(ui, &all, units, now);
            }
        } else if inst.tab == Tab::Timing {
            caption(
                ui,
                "Last completed polling segment, up to 60 s. Rate uses successful receipt timestamps. Long gaps include retries and scheduling. A stopped stream shows historical averages.",
            );
            let mut rates: Vec<_> = all.values().map(|s| (s, s.rate())).collect();
            rates.sort_by(|a, b| {
                (a.1)
                    .1
                    .partial_cmp(&(b.1).1)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            egui::Grid::new("sample_rates")
                .striped(true)
                .show(ui, |ui| {
                    for h in [
                        "ECU / signal",
                        "Received",
                        "Rate",
                        "Longest gap",
                        "Last good",
                        "Gaps",
                    ] {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for (s, (n, hz, gap)) in rates {
                        ui.add_sized(
                            [ui.available_width().clamp(180., 390.), 22.],
                            egui::Label::new(&s.label).truncate(),
                        )
                        .on_hover_text(&s.label);
                        ui.label(n.to_string());
                        ui.label(hz.map_or("—".into(), |v| format!("{v:.2} Hz")));
                        ui.label(if n > 1 {
                            format!("{gap} ms")
                        } else {
                            "—".into()
                        });
                        ui.label(
                            s.points.iter().rev().find(|p| p.value.is_some()).map_or(
                                "—".into(),
                                |p| {
                                    format!(
                                        "{:.1} s ago",
                                        now.saturating_sub(p.at_ms) as f64 / 1000.
                                    )
                                },
                            ),
                        );
                        ui.label(
                            s.points
                                .iter()
                                .filter(|p| p.value.is_none())
                                .count()
                                .to_string(),
                        );
                        ui.end_row();
                    }
                });
        } else {
            caption(
                ui,
                "DLC voltage uses existing adapter samples. ECU voltage uses 0142 where supported. Different sample times and wiring points can produce different values. Brief dips may be missed.",
            );
            let dlc = Series {
                label: "Diagnostic connector".into(),
                unit: "V".into(),
                points: inst.voltage.iter().copied().collect(),
                ..Default::default()
            };
            let mut lines: Vec<_> = all
                .values()
                .filter(|s| s.request == "0142" && s.raw_unit == "volts")
                .collect();
            if !dlc.points.is_empty() && !self.demo && self.playback.is_none() {
                lines.insert(0, &dlc);
            }
            if lines.is_empty() {
                caption(ui, "No voltage history for this session.");
            } else {
                plot(ui, &lines, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{base, frame, offline, render};
    use super::*;
    #[test]
    fn map_channel_change_retires_only_the_previous_signal_of_that_ecu() {
        use super::super::tests::{ECU, read};
        let mut f = Feed::default();
        let mut a = frame(1, 1000, &[(0x87, &[1, 2, 0x40, 0, 0])]);
        a.rows.extend(read(ECU + 1, 0x87, &[1, 2, 0x40, 0, 0]));
        let old = row_key(&a.rows[0]);
        let other = row_key(&a.rows[1]);
        f.observe(&a);
        let b = frame(2, 1250, &[(0x87, &[2, 0, 0, 2, 0x60])]);
        f.observe(&b);
        let all = f.series(Units::default());
        assert_eq!(all[&old].latest(), None);
        assert!(all[&old].points[0].value.is_some());
        assert_eq!(all[&old].points[1].at_ms, 1250);
        assert!(all[&other].latest().is_some());
        assert!(all[&row_key(&b.rows[0])].latest().is_some());
    }
    #[test]
    fn graph_cache_reuses_paints_but_respects_live_polls_units_voltage_and_rewinds() {
        let mut feed = Feed::default();
        let mut inst = Instruments::default();
        let input = frame(1, 1000, &[(66, &[0x36, 0xb0]), (16, &[5, 0x78])]);
        feed.observe(&input);
        let mut units = Units::default();
        let a = inst.cached_series(&feed, units);
        let b = inst.cached_series(&feed, units);
        assert!(Arc::ptr_eq(&a, &b));
        units.mass_flow = units::MassFlow::KilogramsPerHour;
        let c = inst.cached_series(&feed, units);
        assert!(!Arc::ptr_eq(&b, &c));
        assert!((c[&row_key(&input.rows[1])].latest().unwrap() - 50.4).abs() < 1e-6);
        inst.tab = Tab::Charging;
        let voltage = inst.cached_series(&feed, units);
        assert_eq!(voltage.len(), 1);
        assert!(voltage.values().all(|s| s.request == "0142"));
        feed.observe(&base(2, 1250));
        let d = inst.cached_series(&feed, units);
        assert!(!Arc::ptr_eq(&voltage, &d));
        feed.interrupt();
        let e = inst.cached_series(&feed, units);
        assert!(!Arc::ptr_eq(&d, &e));
        inst.invalidate_cache();
        assert!(!Arc::ptr_eq(&e, &inst.cached_series(&feed, units)));
    }
    #[test]
    fn partial_and_concurrently_changed_layouts_are_protected_until_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = Some("test".to_string());
        let path = Instruments::path(tmp.path(), &profile);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{").unwrap();
        let mut inst = Instruments::default();
        assert!(inst.load(tmp.path(), profile.clone()).is_err());
        inst.load(tmp.path(), profile).unwrap();
        assert!(inst.save_layout(tmp.path()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
        let mut layout = Layout::default();
        layout.overlay.insert("A".into());
        save_json(&path, &layout).unwrap();
        inst.reload(tmp.path()).unwrap();
        assert!(inst.layout.overlay.contains("A"));
        layout.overlay.insert("B".into());
        save_json(&path, &layout).unwrap();
        assert!(inst.save_layout(tmp.path()).is_err());
        assert!(Layout::read(&path).unwrap().overlay.contains("B"));
        inst.reload(tmp.path()).unwrap();
        inst.layout.overlay.insert("C".into());
        inst.save_layout(tmp.path()).unwrap();
        assert_eq!(Layout::read(&path).unwrap().overlay.len(), 3);
    }
    #[test]
    fn receipt_rate_skips_failed_and_duplicate_timestamps_and_keeps_gaps() {
        let mut feed = Feed::default();
        for i in 1..=5 {
            let mut s = base(i, i * 250);
            if i == 3 {
                let r = s.rows.iter_mut().find(|r| r.request == "0110").unwrap();
                r.numeric = None;
                r.value = "Unavailable".into();
            }
            feed.observe(&s);
        }
        let mut list = feed.series(Units::default());
        let line = list.values_mut().find(|s| s.request == "0110").unwrap();
        line.points.push(*line.points.last().unwrap());
        assert_eq!(line.rate(), (4, Some(3.), 500));
        assert!(line.at(760).unwrap().value.is_none());
        assert!(line.at(200).is_none());
        assert_eq!(line.at(1000).unwrap().value, Some(14.));
        feed.interrupt();
        assert!(!feed.window.batches.is_empty());
        feed.observe(&base(6, 1600));
        assert_eq!(feed.window.batches.len(), 1);
    }
    #[test]
    fn voltage_history_never_combines_adapters_or_practice_and_real_data() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(tmp.path());
        let sample = |label: &str| VoltageSample {
            adapter: VoltageAdapter::J2534(DriverInfo {
                name: label.into(),
                path: PathBuf::from(label),
            }),
            sampled_at: Instant::now(),
            millivolts: 13500,
        };
        app.observe_voltage(Some(&sample("first")));
        assert!(app.studio.instruments.voltage.is_empty());
        app.demo = false;
        app.observe_voltage(Some(&sample("first")));
        app.observe_voltage(Some(&sample("second")));
        assert_eq!(app.studio.instruments.voltage.len(), 1);
        assert_eq!(
            app.studio.instruments.voltage.front().unwrap().value,
            Some(13.5)
        );
        app.reset_studio();
        assert!(app.studio.instruments.voltage.is_empty());
    }
    #[test]
    fn profile_gauge_configuration_overlay_and_voltage_render_from_synthetic_data() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(tmp.path());
        for i in 1..=8 {
            app.studio.feed.observe(&frame(
                i,
                app.now() - 2000 + i * 250,
                &[
                    (66, &[0x36, 0xb0]),
                    (12, &[0x1c, 0x20]),
                    (16, &[0x05, 0x78]),
                ],
            ));
        }
        let all = app.studio.feed.series(Units::default());
        let mut layout = Layout::default();
        for (k, kind) in all.keys().zip([Style::Dial, Style::Digital, Style::Trend]) {
            layout.overlay.insert(k.clone());
            layout.gauges.push(Gauge {
                key: k.clone(),
                kind,
                below: None,
                above: Some(1.),
            });
        }
        save_json(
            &Instruments::path(tmp.path(), &app.settings.active_profile),
            &layout,
        )
        .unwrap();
        for (tab, text) in [
            (Tab::Gauges, "Outside your limits"),
            (Tab::Timing, "4.00 Hz"),
            (Tab::Overlay, "Independent scales"),
            (Tab::Charging, "Shared scale"),
        ] {
            app.studio.instruments.tab = tab;
            let output = render(&mut app, Page::Instruments);
            assert!(
                output.iter().any(|s| s.contains(text)),
                "{text} in {output:?}"
            );
        }
        app.studio
            .instruments
            .load(tmp.path(), Some("different".into()))
            .unwrap();
        assert!(app.studio.instruments.layout.gauges.is_empty());
    }
}
