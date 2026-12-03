use super::*;
use artinchip_flash::image::RawImageRequest;

#[derive(Clone, Default)]
pub(super) struct RawImageForm {
    pub config: String,
    pub image: String,
    pub output: String,
}

impl RawImageForm {
    /// Load the persisted paths for the first render.
    pub(super) fn from_config(config: &AppConfig) -> Self {
        Self {
            config: config.raw_image_config.clone(),
            image: config.raw_image_source.clone(),
            output: config.raw_image_output.clone(),
        }
    }

    /// Store the current paths so the next launch starts where this one left off.
    fn store(&self, config: &mut AppConfig) {
        config.raw_image_config = self.config.clone();
        config.raw_image_source = self.image.clone();
        config.raw_image_output = self.output.clone();
    }

    /// Validate the fields and hand the worker owned copies of the paths.
    fn paths(&self, lang: Language) -> Result<(PathBuf, PathBuf, PathBuf), String> {
        let config = self.config.trim();
        let image = self.image.trim();
        let output = self.output.trim();
        let missing = |label: &str| format!("{}: {label}", tr(lang, Msg::ErrorPrefix));
        if config.is_empty() {
            return Err(missing(tr(lang, Msg::RawImageConfig)));
        }
        if image.is_empty() {
            return Err(missing(tr(lang, Msg::RawImageSource)));
        }
        if output.is_empty() {
            return Err(missing(tr(lang, Msg::RawImageOutput)));
        }
        Ok((
            PathBuf::from(config),
            PathBuf::from(image),
            PathBuf::from(output),
        ))
    }
}

impl GuiApp {
    pub(super) fn ui_raw_image(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new(self.t(Msg::RawImageSection)).show(ui, |ui| {
            ui.label(self.t(Msg::RawImageNote));
            ui.horizontal_wrapped(|ui| {
                ui.label(self.t(Msg::RawImageConfig));
                if ui.button(self.t(Msg::Browse)).clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("image_cfg.json", &["json"])
                        .pick_file()
                    {
                        self.raw_image_form.config = path.display().to_string();
                    }
                }
            });
            ui.add(
                egui::TextEdit::singleline(&mut self.raw_image_form.config)
                    .hint_text("/path/to/target/<platform>/<board>/pack/image_cfg.json")
                    .desired_width(f32::INFINITY),
            );
            ui.horizontal_wrapped(|ui| {
                ui.label(self.t(Msg::RawImageSource));
                if ui.button(self.t(Msg::Browse)).clicked() {
                    if let Some(path) = rfd::FileDialog::new().pick_file() {
                        self.raw_image_form.image = path.display().to_string();
                    }
                }
            });
            ui.add(
                egui::TextEdit::singleline(&mut self.raw_image_form.image)
                    .hint_text("production.img")
                    .desired_width(f32::INFINITY),
            );
            ui.horizontal_wrapped(|ui| {
                ui.label(self.t(Msg::RawImageOutput));
                if ui.button(self.t(Msg::Browse)).clicked() {
                    if let Some(path) = rfd::FileDialog::new().save_file() {
                        self.raw_image_form.output = path.display().to_string();
                    }
                }
            });
            ui.add(
                egui::TextEdit::singleline(&mut self.raw_image_form.output)
                    .hint_text("flash.raw")
                    .desired_width(f32::INFINITY),
            );
            if ui
                .add_enabled(!self.busy, egui::Button::new(self.t(Msg::RawImageRun)))
                .clicked()
            {
                self.start_raw_image();
            }
        });
    }

    fn start_raw_image(&mut self) {
        let (config, image, output) = match self.raw_image_form.paths(self.lang()) {
            Ok(paths) => paths,
            Err(error) => {
                self.logs_open = true;
                self.log_error(error);
                return;
            }
        };
        self.log(format!(
            "{} {} -> {}",
            self.t(Msg::RawImageRun),
            image.display(),
            output.display()
        ));
        self.raw_image_form.store(&mut self.config);
        let _ = self.config.save_to(&self.settings_path);
        self.start_task(move || {
            let request = RawImageRequest {
                config: &config,
                image: &image,
                output: &output,
                media: None,
            };
            let report = artinchip_flash::image::raw_image::convert(&request)
                .map_err(|error| error.to_string())?;
            Ok(WorkerEvent::Structured(report.to_json()))
        });
    }
}
