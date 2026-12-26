use super::{Settings, Workbench, appearance, updates, views};

#[derive(Default)]
pub(super) struct Setup {
    automatic: bool,
    error: Option<String>,
}

impl Setup {
    pub(super) fn for_choice(choice: Option<bool>) -> Option<Self> {
        choice.is_none().then(Self::default)
    }
}

fn choices(ui: &mut egui::Ui, automatic: &mut bool) -> bool {
    let mut selected = ui
        .radio_value(automatic, false, "Manual updates (recommended)")
        .clicked();
    ui.label("Use Updates to check, download and restart when you choose.");
    ui.add_space(8.0);
    selected |= ui
        .radio_value(automatic, true, "Automatic updates at startup")
        .clicked();
    ui.label("Check and download on launch, then offer a five-second countdown to install and restart. Choose Later to defer.");
    selected
}

impl Workbench {
    pub(super) fn save_update_preference(&mut self, automatic: bool) -> Result<(), String> {
        self.settings = Settings::edit(&self.root, |settings| {
            settings.automatic_updates = Some(automatic);
        })?;
        // Enabling automatic updates takes effect on the next launch. A manual
        // check during this session must never arm an automatic restart.
        self.startup_update.dismiss();
        self.status = if automatic {
            "Automatic updates enabled for the next launch."
        } else {
            "Manual updates selected. Use Updates when you are ready."
        }
        .into();
        Ok(())
    }

    pub(super) fn show_update_setup(&mut self, ctx: &egui::Context) -> bool {
        let Some(mut setup) = self.update_setup.take() else {
            return false;
        };
        let response = egui::Modal::new(egui::Id::new("update_setup")).show(ctx, |ui| {
            ui.set_width(430.0);
            ui.label(appearance::title("How would you like to update?", 25.0));
            ui.label("Choose once for this installation. You can change this later under Updates.");
            ui.add_space(12.0);
            choices(ui, &mut setup.automatic);
            if setup.automatic {
                views::caption(ui, "Automatic updates begin on your next launch and require the installed Windows app.");
            }
            if let Some(error) = &setup.error { ui.colored_label(appearance::AMBER, error); }
            ui.add_space(12.0);
            let save = ui.button("Save update choice").clicked();
            let continue_manually = setup.error.is_some()
                && ui.button("Continue with manual updates for this session").clicked();
            (save, continue_manually)
        });
        let (save, continue_manually) = response.inner;
        if continue_manually {
            self.settings.automatic_updates = None;
            self.startup_update.dismiss();
            self.status =
                "Manual updates for this session. You'll be asked again on the next launch.".into();
            return true;
        }
        if save {
            match self.save_update_preference(setup.automatic) {
                Ok(()) => return true,
                Err(error) => setup.error = Some(error),
            }
        }
        self.update_setup = Some(setup);
        true
    }

    pub(super) fn update_preferences(&mut self, ui: &mut egui::Ui) {
        let mut automatic = self.settings.automatic_updates == Some(true);
        if ui.checkbox(&mut automatic, "Automatic updates at startup")
            .on_hover_text("Opt in to checking, downloading and installing on startup with a five-second restart countdown. Manual updates are the default.")
            .changed() {
            if let Err(error) = self.save_update_preference(automatic) {
                self.status = format!("Could not save update preference: {error}");
            } else {
                self.update_setup = None;
            }
        }
        if self.updates.is_none() && updates::REPOSITORY.is_none() {
            views::caption(ui, "This build has no update source configured.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{StartupSplash, updates, worker};
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn manual_is_the_migration_default_and_update_choices_are_saved_once() {
        let folder = tempfile::tempdir().unwrap();
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.automatic_updates, None);
        assert!(!Setup::for_choice(old.automatic_updates).unwrap().automatic);
        let mut app = Workbench::new(folder.path().to_owned());
        app.save_update_preference(false).unwrap();
        let saved = Settings::load(folder.path()).unwrap();
        assert_eq!(saved.automatic_updates, Some(false));
        assert!(Setup::for_choice(saved.automatic_updates).is_none());
        app.save_update_preference(true).unwrap();
        assert_eq!(
            Settings::load(folder.path()).unwrap().automatic_updates,
            Some(true)
        );
        assert!(Setup::for_choice(Some(true)).is_none());
        let lock = super::super::model::lock_file(&folder.path().join("settings.lock")).unwrap();
        assert!(app.save_update_preference(false).is_err());
        assert_eq!(app.settings.automatic_updates, Some(true));
        drop(lock);
    }

    #[test]
    fn a_manually_downloaded_update_never_starts_the_countdown_or_restart() {
        let folder = tempfile::tempdir().unwrap();
        let (tx, commands) = worker::CommandSender::test_channel();
        let (_, rx) = mpsc::channel();
        let mut app = Workbench::with_worker(folder.path().join("data"), |_, _| (tx, rx));
        app.updates = Some(updates::Updates::test_ready(&folder.path().join("install")));
        let ctx = super::super::tests::render_context();
        let now = Instant::now();
        for preference in [None, Some(false)] {
            app.settings.automatic_updates = preference;
            app.startup_update = updates::StartupUpdate::default();
            for seconds in [0, 5, 60] {
                assert!(!app.show_startup_update(&ctx, now + Duration::from_secs(seconds)));
                assert!(app.restarting_for_update.is_none());
                assert!(commands.try_recv().is_err());
            }
        }
        assert!(app.update_ready());
    }

    fn draw_setup(
        ctx: &egui::Context,
        app: &mut Workbench,
        now: Instant,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 760.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| app.draw_app(ctx, now),
        )
    }

    fn find(output: &egui::FullOutput, label: &str) -> Option<egui::Rect> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.job.text == label => {
                Some(text.visual_bounding_rect())
            }
            _ => None,
        })
    }

    fn click_setup(ctx: &egui::Context, app: &mut Workbench, now: Instant, label: &str) {
        draw_setup(ctx, app, now, vec![]);
        let output = draw_setup(ctx, app, now, vec![]);
        let pointer = find(&output, label).unwrap().center();
        let click = |pressed| egui::Event::PointerButton {
            pos: pointer,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        draw_setup(
            ctx,
            app,
            now,
            vec![egui::Event::PointerMoved(pointer), click(true)],
        );
        draw_setup(ctx, app, now, vec![click(false)]);
    }

    #[test]
    fn first_use_prompts_after_the_splash_and_keeps_manual_selected() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = Workbench::new(folder.path().to_owned());
        app.update_setup = Setup::for_choice(None);
        app.show_startup_splash();
        let ctx = super::super::tests::render_context();
        let start = Instant::now();
        assert!(
            find(
                &draw_setup(&ctx, &mut app, start, vec![]),
                "How would you like to update?"
            )
            .is_none()
        );
        let ready = start + Duration::from_secs(1);
        draw_setup(&ctx, &mut app, ready, vec![]);
        let output = draw_setup(&ctx, &mut app, ready, vec![]);
        for label in [
            "How would you like to update?",
            "Manual updates (recommended)",
            "Automatic updates at startup",
        ] {
            assert!(find(&output, label).is_some(), "Missing {label}");
        }
        assert!(!app.update_setup.as_ref().unwrap().automatic);
        assert!(app.settings.automatic_updates.is_none());
        click_setup(&ctx, &mut app, ready, "Save update choice");
        assert!(matches!(app.splash, StartupSplash::Hidden));
        assert!(app.update_setup.is_none());
        assert_eq!(
            Settings::load(folder.path()).unwrap().automatic_updates,
            Some(false)
        );
        assert!(
            find(
                &draw_setup(&ctx, &mut app, ready, vec![]),
                "How would you like to update?"
            )
            .is_none()
        );
    }

    #[test]
    fn failed_first_use_save_allows_manual_updates_without_persisting_the_choice() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = Workbench::new(folder.path().to_owned());
        app.update_setup = Setup::for_choice(None);
        let ctx = super::super::tests::render_context();
        let now = Instant::now();
        let _lock = super::super::model::lock_file(&folder.path().join("settings.lock")).unwrap();
        click_setup(&ctx, &mut app, now, "Automatic updates at startup");
        click_setup(&ctx, &mut app, now, "Save update choice");
        let setup = app.update_setup.as_ref().unwrap();
        assert!(setup.automatic && setup.error.is_some());
        click_setup(
            &ctx,
            &mut app,
            now,
            "Continue with manual updates for this session",
        );
        assert!(app.update_setup.is_none());
        assert_eq!(app.settings.automatic_updates, None);
        let saved = Settings::load(folder.path()).unwrap();
        assert!(Setup::for_choice(saved.automatic_updates).is_some());
        app.updates = Some(updates::Updates::test_ready(&folder.path().join("install")));
        assert!(!app.show_startup_update(&ctx, now + Duration::from_secs(10)));
        assert!(app.restarting_for_update.is_none());
    }
}
