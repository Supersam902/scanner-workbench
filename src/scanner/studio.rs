//! Local diagnostic tools. All inputs come from existing Workbench events.
//! No adapter, HTTP, active tests or background diagnostic requests here.
use super::appearance::{ACCENT, AMBER, BORDER, INK, MUTED, RAISED, SURFACE};
use super::views::{action, caption, card};
use super::*;
use egui::{Color32, RichText, Ui};
use std::collections::BTreeMap;
use units::Units;

mod branding;
mod buffer;
mod engine;
mod evidence;
mod guide;
mod instruments;
mod library;
mod maps;
mod matching;
mod repair;
#[cfg(test)]
mod tests;
mod triggers;
#[cfg(test)]
mod walkthrough;

#[derive(Default, Copy, Clone, PartialEq)]
enum View {
    #[default]
    Summary,
    Patterns,
    Start,
    Misfire,
    Match,
    Guide,
    Trims,
    Throttle,
}

#[derive(Default)]
pub(super) struct Studio {
    scheduler: Scheduler,
    flight: buffer::Recorder,
    instruments: instruments::Instruments,
    library: library::Library,
    matching: matching::Matching,
    branding: branding::Branding,
    repair: repair::Repair,
    triggers: triggers::Triggers,
    feed: Feed,
    view: View,
    source: Option<u32>,
    bank: usize,
    guide: Option<guide::Guide>,
    note: String,
}

#[derive(Default)]
struct Scheduler {
    smart: bool,
    cursor: usize,
    focus: Vec<u8>,
    pins: BTreeSet<u8>,
}

// Fast PIDs are still subject to the user's current PID mask and adapter
// limits. Budget the rest with a rotating cursor instead of starving them.
impl Scheduler {
    fn plan(&mut self, selected: Vec<Query>) -> Vec<Query> {
        // A chosen analysis preset keeps its explicitly selected inputs
        // together even if added pins would otherwise rotate one out.
        let mut selected = selected;
        let focus = |q: &Query| match q.bytes.as_slice() {
            [1, p] => self.focus.iter().position(|v| v == p),
            _ => None,
        };
        if !self.focus.is_empty() {
            selected.sort_by_key(|q| focus(q).unwrap_or(usize::MAX));
        }
        if !self.smart {
            return selected;
        }
        const ORDER: &[u8] = &[
            0x0c, 0x10, 0x0b, 0x87, 0x0f, 0x11, 0x04, 6, 7, 8, 9, 0x0d, 0x49, 0x4c,
        ];
        let rank = |q: &Query| match q.bytes.as_slice() {
            [1, p] => focus(q).or_else(|| {
                ORDER
                    .iter()
                    .position(|v| v == p)
                    .or_else(|| self.pins.contains(p).then_some(ORDER.len()))
                    .map(|i| i + self.focus.len())
            }),
            _ => None,
        };
        let (mut fast, mut slow): (Vec<_>, Vec<_>) =
            selected.into_iter().partition(|q| rank(q).is_some());
        fast.sort_by_key(rank);
        if fast.is_empty() || slow.len() <= 4 {
            fast.extend(slow);
            self.cursor = 0;
        } else {
            let n = slow.len();
            self.cursor %= n;
            slow.rotate_left(self.cursor);
            fast.extend(slow.into_iter().take(4));
            self.cursor = (self.cursor + 4) % n;
        }
        fast
    }
}

#[derive(Default)]
struct Feed {
    pending: Vec<Sample>,
    done: Option<u64>,
    rejected: Option<u64>,
    latest_completed_ms: u64,
    maps: BTreeMap<u32, maps::Maps>,
    window: buffer::Window,
    engine: engine::EngineHistory,
    analysis: data_analysis::Analysis,
    steady: Option<u32>,
    breaks: u64,
}

impl Feed {
    fn interrupt(&mut self) {
        // Never accept the tail of an interrupted poll as a new full poll.
        if let Some(last) = self.pending.last().and_then(|s| s.live_poll) {
            self.reject_through(last.id);
        }
        self.pending.clear();
        self.analysis.interrupt();
        self.engine.pause();
        self.steady = None;
        self.breaks += 1;
        // Keep the last completed segment available after Stop and replay EOF.
        // The first new poll replaces the window before accepting an event.
    }
    fn reject_through(&mut self, id: u64) {
        self.rejected = Some(self.rejected.map_or(id, |old| old.max(id)));
    }
    fn observe(&mut self, s: &Sample) {
        if s.graph_break || s.clear_requested || s.rows.iter().any(|r| r.request == "04") {
            if let Some(p) = s.live_poll {
                self.reject_through(p.id);
            }
            self.interrupt();
            return;
        }
        let Some(p) = s.live_poll else {
            if s.rows.iter().any(|r| r.request.starts_with("01")) {
                self.interrupt();
            }
            return;
        };
        let previous = self.pending.last().and_then(|s| s.live_poll);
        if previous.is_some_and(|last| last.id != p.id) {
            self.interrupt();
        }
        if p.received_ms == 0
            || p.received_ms > s.at_ms
            || p.received_ms <= self.latest_completed_ms
            || self.done.is_some_and(|id| p.id <= id)
            || self.rejected.is_some_and(|id| p.id <= id)
            || self.pending.len() >= 512
            || previous.is_some_and(|last| last.id == p.id && p.received_ms < last.received_ms)
        {
            self.reject_through(p.id);
            self.interrupt();
            return;
        }
        self.pending.push(s.clone());
        if p.finished {
            self.finish(p.id);
        }
    }
    fn finish(&mut self, id: u64) -> bool {
        if self
            .pending
            .last()
            .and_then(|s| s.live_poll)
            .is_none_or(|p| p.id != id)
        {
            return false;
        }
        let mut samples = std::mem::take(&mut self.pending);
        let last = samples.last_mut().unwrap().live_poll.as_mut().unwrap();
        last.finished = true;
        self.done = Some(id);
        self.latest_completed_ms = last.received_ms;
        let batch = buffer::Batch::new(samples, self.breaks);
        for sample in &batch.samples {
            self.analysis.ingest(sample);
        }
        self.analysis.finish_cycle();
        if self
            .steady
            .is_some_and(|ecu| !self.analysis.motion_continues(ecu))
        {
            self.steady = None;
        }
        self.engine.cycle(&batch);
        self.ingest(&batch);
        self.window.push(batch);
        true
    }
}

impl Workbench {
    pub(super) fn reset_priorities(&mut self) {
        self.studio.scheduler.cursor = 0;
        self.studio.scheduler.focus.clear();
    }
    pub(super) fn plan_live(&mut self, queries: Vec<Query>) -> Vec<Query> {
        self.studio.scheduler.plan(queries)
    }
    pub(super) fn reset_studio(&mut self) {
        self.flush_event(true);
        self.studio.feed = Feed::default();
        self.studio.source = None;
        self.studio.guide = None;
        self.reset_priorities();
        self.studio.flight.reset();
        self.reset_voltage();
        self.studio.library.session_reset();
        self.studio.matching = Default::default();
        self.studio.branding.reset();
        self.studio.instruments.invalidate_cache();
        self.studio.repair.reset();
        self.studio.triggers = Default::default();
        self.studio.note.clear();
    }
    pub(super) fn studio_sample(&mut self, s: &Sample) {
        if s.clear_requested || s.rows.iter().any(|r| r.request == "04") {
            self.reset_studio();
        }
        self.studio.matching.observe(s);
        self.studio.feed.engine.record(s);
        if self.live || s.graph_break {
            self.studio.feed.observe(s);
        }
    }
    pub(super) fn studio_end(&mut self, id: u64) {
        if self.live && self.studio.feed.finish(id) {
            let collecting = self.event_pending();
            self.after_batch();
            if !collecting {
                self.auto_mark();
            }
        }
    }
    pub(super) fn studio_interrupt(&mut self) {
        self.studio.feed.interrupt();
        self.flush_event(true);
    }
    pub(super) fn studio_rewind(state: &mut Studio) {
        state.feed = Feed::default();
        state.guide = None;
        state.library.session_reset();
        state.matching = Default::default();
        state.branding.reset();
        state.instruments.invalidate_cache();
    }
    pub(super) fn studio_replay(state: &mut Studio, s: &Sample, start: u64, changed: bool) {
        if changed || s.clear_requested || s.rows.iter().any(|r| r.request == "04") {
            state.feed = Feed::default();
            state.guide = None;
            state.source = None;
            state.matching = Default::default();
            state.branding.reset();
            state.instruments.invalidate_cache();
            state.library.session_reset();
            state.repair.reset();
        }
        if let Some(p) = s.live_poll.filter(|p| p.received_ms < start) {
            state.feed.reject_through(p.id);
            state.feed.interrupt();
            return;
        }
        state.matching.observe(s);
        state.feed.engine.record(s);
        state.feed.observe(s);
    }
    fn select_study(&mut self, pids: &[u8]) {
        if self.playback.is_some()
            || self.live
            || self.busy
            || self.poll_in_flight
            || !self.connected
        {
            return;
        }
        let set:BTreeSet<_>=self.generic.iter().filter(|q|matches!(q.bytes.as_slice(),[1,pid] if pids.contains(pid) && self.pid_support.reported.contains(pid))).map(query_key).collect();
        if set.is_empty() {
            self.status =
                "None of these inputs have been reported. Check PID support first.".into();
            return;
        }
        self.manual_live_selection();
        self.studio.scheduler.focus = pids.to_vec();
        self.selected = set;
        self.status = format!(
            "{} reported inputs selected. Start live when ready.",
            self.selected.len()
        );
    }
    fn lab_controls(&mut self, ui: &mut Ui, inputs: &[u8]) {
        if self.playback.is_some() {
            self.replay_timeline(ui, "studio_replay");
            return;
        }
        ui.horizontal_wrapped(|ui|{
            if !inputs.is_empty() && ui.add_enabled(self.connected&&!self.busy&&!self.live&&!self.poll_in_flight,egui::Button::new("Select inputs")).on_hover_text("Select reported PIDs only. No requests are sent.").clicked(){
                self.select_study(inputs);
            }
            let enabled=self.live || self.connected && !self.busy && !self.poll_in_flight && self.selected_live_queries().next().is_some();
            if action(ui,if self.live{"Stop live"}else{"Start live"},enabled){
                if self.live{self.stop_operation();}else{self.start_live();}
            }
            ui.checkbox(&mut self.studio.scheduler.smart,"Smart polling").on_hover_text("Refresh the selected fast signals and rotate four other selected PIDs each cycle.");
            self.event_button(ui);
        });
    }
    pub(super) fn show_match(&mut self, ecu: Option<u32>) {
        self.studio.source = ecu;
        self.page = Page::Studio;
        self.studio.view = View::Match;
    }
    pub(super) fn studio_page(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(AMBER, "Experiment");
            for (v, label) in [
                (View::Summary, "Dashboard"),
                (View::Guide, "Guided checks"),
                (View::Patterns, "Catalyst & response"),
                (View::Start, "Cold start"),
                (View::Misfire, "Misfires"),
                (View::Match, "Match freeze frame"),
                (View::Trims, "Fuel trims"),
                (View::Throttle, "Airflow by throttle"),
            ] {
                ui.selectable_value(&mut self.studio.view, v, label);
            }
        });
        ui.add_space(8.);
        if self.vin_conflict || self.air.mixed_identity {
            ui.colored_label(AMBER,"Vehicle identity uncertain. Start a new verified session before interpreting measurements.");
            if self.playback.is_some() {
                self.replay_timeline(ui, "studio_replay");
            }
            return;
        }
        match self.studio.view {
            View::Summary => self.summary_page(ui),
            View::Patterns => self.patterns_page(ui),
            View::Start => self.cold_page(ui),
            View::Misfire => self.misfire_page(ui),
            View::Match => self.matching_page(ui),
            View::Guide => self.guide_page(ui),
            View::Trims | View::Throttle => self.map_page(ui),
        }
    }
    fn pick_ecu(&mut self, ui: &mut Ui, mut ids: Vec<u32>) -> Option<u32> {
        ids.sort_unstable();
        ids.dedup();
        if self.studio.source.is_none() {
            self.studio.source = ids.first().copied();
        }
        let current = self.studio.source;
        if !ids.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label("ECU");
                for &id in &ids {
                    ui.selectable_value(&mut self.studio.source, Some(id), ecu_label(Some(id)));
                }
                if current.is_some_and(|id| !ids.contains(&id)) {
                    ui.colored_label(AMBER, "Choose an available ECU.");
                }
            });
        }
        self.studio.source.filter(|id| ids.contains(id))
    }
}
