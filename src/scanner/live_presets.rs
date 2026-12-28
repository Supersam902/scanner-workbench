use super::appearance::title;
use super::{Page, PidSupport, Workbench, query_key};
use std::collections::BTreeSet;

const AIRFLOW: &str = "Airflow & VE · Experiment";
const STANDARD_AIRFLOW: &[u8] = &[0x0b, 0x0c, 0x0f, 0x10];
const BUILT_IN: [&str; 6] = [
    "All supported",
    AIRFLOW,
    "Engine",
    "Fuel trims",
    "Temperature",
    "Favorites",
];
const MAX_NAME_LENGTH: usize = 48;

enum Action {
    Save(String),
    Delete {
        name: String,
        original: BTreeSet<String>,
    },
}

pub(super) struct Dialog {
    action: Action,
    error: Option<String>,
    focus_name: bool,
}

impl PidSupport {
    fn reported_by(&self, pid: u8, source: u32) -> bool {
        self.sources_by_pid
            .get(&pid)
            .is_some_and(|sources| sources.contains(&Some(source)))
    }

    fn airflow_source(&self, source: u32) -> bool {
        self.reported_by(0x0c, source) && self.reported_by(0x10, source)
    }

    /// Trust the same ECU's checked bitmaps, never a timeout or another
    /// module's PID list. Actual replies and timing are checked separately.
    pub(super) fn allows_map87(&self, source: u32) -> bool {
        source <= 0x1fff_ffff
            && self.checked_through >= 0x87
            && self.reported_by(0x87, source)
            && self.airflow_source(source)
            && (!self.reported.contains(&0x0b)
                || self
                    .sources_by_pid
                    .get(&0x0b)
                    .is_some_and(|ids| !ids.contains(&None) && !ids.contains(&Some(source))))
    }

    pub(super) fn selected_airflow_map(&self, selected: &[&[u8]], ecu: Option<u32>) -> bool {
        let use_87 = ecu.map(|id| self.allows_map87(id));
        (selected.contains(&[1, 0x0b].as_slice()) && use_87 != Some(true))
            || (selected.contains(&[1, 0x87].as_slice())
                && use_87.unwrap_or_else(|| self.airflow_pids().contains(&0x87)))
    }

    fn airflow_pids(&self) -> &'static [u8] {
        let sources = |pid| {
            self.sources_by_pid
                .get(&pid)
                .into_iter()
                .flatten()
                .flatten()
                .copied()
        };
        if !sources(0x87).any(|id| self.allows_map87(id)) {
            STANDARD_AIRFLOW
        } else if sources(0x0b).any(|id| self.airflow_source(id)) {
            // Two different airflow-capable ECUs need different requests.
            &[0x0b, 0x0c, 0x0f, 0x10, 0x87]
        } else {
            &[0x0c, 0x0f, 0x10, 0x87]
        }
    }
}

impl Workbench {
    pub(super) fn select_all_live(&mut self) {
        self.reset_priorities();
        self.auto_select_live = true;
        self.airflow_preset = false;
        self.selected = self.generic.iter().filter(|query| {
            matches!(query.bytes.as_slice(), [1, pid] if !self.connected || self.pid_support.reported.contains(pid))
        }).map(query_key).collect();
    }

    pub(super) fn manual_live_selection(&mut self) {
        self.reset_priorities();
        self.auto_select_live = false;
        self.airflow_preset = false;
    }

    pub(super) fn update_live_support(&mut self, support: PidSupport) {
        self.pid_support = support;
        if self.auto_select_live {
            self.select_all_live();
        } else if self.airflow_preset {
            // Discovery can reach 0180 after the user selected the preset.
            self.preset(AIRFLOW);
        }
    }

    pub(super) fn preset(&mut self, name: &str) {
        self.reset_priorities();
        if name == "All supported" {
            self.select_all_live();
            return;
        }
        self.auto_select_live = false;
        self.airflow_preset = name == AIRFLOW;
        let pids: &[u8] = match name {
            "Fuel trims" => &[6, 7, 8, 9, 4, 12, 16],
            "Temperature" => &[5, 15, 70, 92],
            AIRFLOW if self.connected => self.pid_support.airflow_pids(),
            AIRFLOW => STANDARD_AIRFLOW,
            _ => &[4, 5, 6, 7, 12, 13, 16, 17, 66],
        };
        self.selected = self
            .generic
            .iter()
            .filter_map(|query| {
                let key = query_key(query);
                let included = if name == "Favorites" {
                    self.settings.favorites().contains(&key)
                } else {
                    query.target.is_none() && query.bytes.get(1).is_some_and(|p| pids.contains(p))
                };
                included.then_some(key)
            })
            .collect();
    }

    pub(super) fn save_live_preset(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty()
            || name.chars().count() > MAX_NAME_LENGTH
            || name.chars().any(char::is_control)
        {
            return Err(format!(
                "Enter a name of up to {MAX_NAME_LENGTH} characters."
            ));
        }
        if self.selected.is_empty() {
            return Err("Select at least one data item.".into());
        }

        let name = name.to_owned();
        let selection = self.selected.clone();
        let folded_name = name.to_lowercase();
        let profile = self.settings.active_profile.clone();
        self.try_edit_settings(|settings| {
            let presets = settings.user_presets_mut(profile.as_deref())?;
            let duplicate = BUILT_IN
                .into_iter()
                .chain(presets.keys().map(String::as_str))
                .any(|existing| existing.to_lowercase() == folded_name);
            if duplicate {
                return Err("That preset name is already in use.".into());
            }
            presets.insert(name, selection);
            Ok(())
        })?;
        Ok(())
    }

    pub(super) fn load_live_preset(&mut self, name: &str) -> Result<(), String> {
        let saved = self
            .settings
            .live_presets()
            .get(name)
            .ok_or_else(|| format!("Preset “{name}” is unavailable."))?;
        let selection: BTreeSet<_> = self
            .generic
            .iter()
            .map(query_key)
            .filter(|key| saved.contains(key))
            .collect();
        if selection.is_empty() {
            return Err(format!(
                "Preset “{name}” has no data items in this version."
            ));
        }
        if self.selected != selection {
            self.selected = selection;
            self.graph_signals = None;
        }
        self.manual_live_selection();
        Ok(())
    }

    pub(super) fn delete_live_preset(
        &mut self,
        name: &str,
        original: &BTreeSet<String>,
    ) -> Result<(), String> {
        let profile = self.settings.active_profile.clone();
        self.try_edit_settings(|settings| {
            let presets = settings.user_presets_mut(profile.as_deref())?;
            if presets.get(name).is_some_and(|current| current != original) {
                return Err(
                    "This preset changed in another window. Reopen the scanner to refresh it."
                        .into(),
                );
            }
            presets.remove(name);
            Ok(())
        })?;
        Ok(())
    }

    pub(super) fn live_presets_menu(&mut self, ui: &mut egui::Ui) {
        let mut load = None;
        ui.menu_button("Presets", |ui| {
            for name in BUILT_IN {
                if ui.button(name).clicked() {
                    self.preset(name);
                    ui.close_menu();
                }
            }
            ui.separator();
            if ui
                .add_enabled(
                    !self.selected.is_empty(),
                    egui::Button::new("Save current selection…"),
                )
                .clicked()
            {
                self.live_preset_dialog = Some(Dialog {
                    action: Action::Save(String::new()),
                    error: None,
                    focus_name: true,
                });
                ui.close_menu();
            }
            if !self.settings.live_presets().is_empty() {
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(180.0)
                    .show(ui, |ui| {
                        for (name, original) in self.settings.live_presets() {
                            ui.horizontal(|ui| {
                                if ui
                                    .add_sized([200.0, 22.0], egui::Button::new(name).truncate())
                                    .on_hover_text(format!(
                                        "{name} · {} data items",
                                        original.len()
                                    ))
                                    .clicked()
                                {
                                    load = Some(name.clone());
                                    ui.close_menu();
                                }
                                if ui
                                    .small_button("Delete…")
                                    .on_hover_text(format!("Delete preset {name}"))
                                    .clicked()
                                {
                                    self.live_preset_dialog = Some(Dialog {
                                        action: Action::Delete {
                                            name: name.clone(),
                                            original: original.clone(),
                                        },
                                        error: None,
                                        focus_name: false,
                                    });
                                    ui.close_menu();
                                }
                            });
                        }
                    });
            }
        });
        if let Some(name) = load {
            self.status = match self.load_live_preset(&name) {
                Ok(()) => format!("Loaded preset “{name}”."),
                Err(message) => message,
            };
        }
    }

    pub(super) fn show_live_preset_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.live_preset_dialog.take() else {
            return;
        };
        if self.page != Page::Live || self.playback.is_some() {
            return;
        }
        let response = egui::Modal::new(egui::Id::new("live_preset_dialog")).show(ctx, |ui| {
            ui.set_width(320.0);
            let (confirm, enabled, enter) = match &mut dialog.action {
                Action::Save(name) => {
                    ui.label(title("Save live-data preset", 23.0));
                    let input = ui.add(
                        egui::TextEdit::singleline(name)
                            .hint_text("Preset name")
                            .char_limit(MAX_NAME_LENGTH)
                            .desired_width(f32::INFINITY),
                    );
                    if std::mem::take(&mut dialog.focus_name) {
                        input.request_focus();
                    }
                    let enter =
                        input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    ("Save preset", !name.trim().is_empty(), enter)
                }
                Action::Delete { name, .. } => {
                    ui.label(title("Delete live-data preset", 23.0));
                    ui.label(&*name);
                    ("Delete preset", true, false)
                }
            };
            if let Some(message) = &dialog.error {
                ui.colored_label(super::appearance::AMBER, message.as_str());
            }
            let (confirmed, cancelled) = ui
                .horizontal(|ui| {
                    let confirmed = ui
                        .add_enabled(enabled, egui::Button::new(confirm))
                        .clicked();
                    (confirmed || enabled && enter, ui.button("Cancel").clicked())
                })
                .inner;
            if cancelled {
                return true;
            }
            if confirmed {
                let (result, message) = match &dialog.action {
                    Action::Save(name) => (
                        self.save_live_preset(name),
                        format!("Saved preset “{}”.", name.trim()),
                    ),
                    Action::Delete { name, original } => (
                        self.delete_live_preset(name, original),
                        format!("Deleted preset “{name}”."),
                    ),
                };
                match result {
                    Ok(()) => {
                        self.status = message;
                        return true;
                    }
                    Err(message) => dialog.error = Some(message),
                }
            }
            false
        });
        if !response.inner && !response.should_close() {
            self.live_preset_dialog = Some(dialog);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::DiagnosticResponse;
    use crate::diagnostics::SupportScan;

    fn support_for(entries: &[(Option<u32>, u8, bool)]) -> PidSupport {
        let mut scan = SupportScan::new(1, 0);
        for base in [0, 0x20, 0x40, 0x60, 0x80] {
            let packets = entries
                .iter()
                .map(|&(id, low, map87)| {
                    let bitmap = match base {
                        0 => [0, low, 0, 1],
                        0x80 => [if map87 { 2 } else { 0 }, 0, 0, 0],
                        _ => [0, 0, 0, 1],
                    };
                    let mut packet = vec![0x41, base];
                    packet.extend(bitmap);
                    DiagnosticResponse::new(id, packet)
                })
                .collect();
            scan.accept(Ok(packets));
        }
        scan.support
    }

    #[test]
    fn pressure_selection_uses_checked_support_from_each_airflow_source() {
        let engine = Some(0x7e8);
        let other = Some(0x7ea);
        // In the second bitmap byte, 13 = RPM, IAT and MAF, 20 = MAP.
        let split = support_for(&[(engine, 0x13, false), (other, 0x00, true)]);
        assert!(!split.allows_map87(0x7e8) && !split.allows_map87(0x7ea));
        assert!(!split.airflow_pids().contains(&0x87));
        let both = support_for(&[(engine, 0x33, true)]);
        assert!(!both.allows_map87(0x7e8));
        assert_eq!(both.airflow_pids(), STANDARD_AIRFLOW);
        let mixed = support_for(&[(engine, 0x13, true), (other, 0x33, true)]);
        assert!(mixed.allows_map87(0x7e8) && !mixed.allows_map87(0x7ea));
        assert!(mixed.airflow_pids().contains(&0x87));
        assert!(mixed.airflow_pids().contains(&0x0b));
        assert!(mixed.selected_airflow_map(&[&[1, 0x87]], engine));
        assert!(!mixed.selected_airflow_map(&[&[1, 0x87]], other));
        assert!(!mixed.selected_airflow_map(&[&[1, 0x0b]], engine));
        assert!(mixed.selected_airflow_map(&[&[1, 0x0b]], other));
        assert!(!both.selected_airflow_map(&[&[1, 0x87]], None));
        let unknown = support_for(&[(engine, 0x13, true), (None, 0x20, false)]);
        assert!(!unknown.allows_map87(0x7e8));
        let mut partial = support_for(&[(engine, 0x13, true)]);
        partial.checked_through = 0x7f;
        assert!(!partial.allows_map87(0x7e8));
    }

    #[test]
    fn delayed_map_discovery_updates_only_automatic_selections() {
        let dir = tempfile::tempdir().unwrap();
        let (commands, _inbox) = super::super::CommandSender::test_channel();
        let (_, rx) = std::sync::mpsc::channel();
        let mut app = Workbench::with_worker(dir.path().to_owned(), |_, _| (commands, rx));
        let only87 = support_for(&[(Some(0x7e8), 0x13, true)]);
        let both = support_for(&[(Some(0x7e8), 0x33, true)]);
        app.preset(AIRFLOW);
        assert!(app.selected.contains("OBD:010B"));
        app.connected = true;
        app.update_live_support(only87.clone());
        assert!(app.selected.contains("OBD:0187"));
        assert!(!app.selected.contains("OBD:010B"));
        app.update_live_support(both.clone());
        assert!(app.selected.contains("OBD:010B"));
        assert!(!app.selected.contains("OBD:0187"));
        app.manual_live_selection();
        let old = app.selected.clone();
        app.update_live_support(only87.clone());
        assert_eq!(app.selected, old);
        app.save_live_preset("Saved pressure").unwrap();
        app.preset(AIRFLOW);
        app.load_live_preset("Saved pressure").unwrap();
        app.update_live_support(only87);
        assert_eq!(app.selected, old);
        app.select_all_live();
        app.update_live_support(both);
        assert!(app.selected.contains("OBD:010B") && app.selected.contains("OBD:0187"));
        assert!(!app.live);
    }
}
