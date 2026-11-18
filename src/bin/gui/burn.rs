use super::*;
use artinchip_flash::device::{self, BurnOptions, BurnPlan, UpgDevice};
use artinchip_flash::protocol::commands::FwcMeta;
use artinchip_flash::transport::UpgTransport;

#[derive(Clone, Debug)]
pub(super) enum Target {
    Usb(DeviceSelector),
    Uart(UartSpec),
}

impl Target {
    pub(super) fn open(&self) -> Result<UpgDevice<Box<dyn UpgTransport>>, String> {
        match self {
            Self::Usb(selector) => Ok(AicDevice::open_selector(selector.clone())?.into_boxed()),
            Self::Uart(spec) => Ok(services::open_uart(spec)?.into_boxed()),
        }
    }

    pub(super) fn label(&self) -> String {
        match self {
            Self::Usb(DeviceSelector::PhysicalPort(bus, path)) => format!("USB {bus}:{path}"),
            Self::Usb(selector) => format!("USB {selector:?}"),
            Self::Uart(spec) => format!(
                "UART {} @ {}, speed={:?}, auto-enter={}",
                spec.port, spec.baud, spec.speed, spec.auto_enter
            ),
        }
    }
}

pub(super) fn usb_selector(device: &DeviceInfo) -> Result<DeviceSelector, String> {
    if device.port_path.is_empty() {
        return Err("Selected USB device has no stable physical port path".into());
    }
    Ok(DeviceSelector::PhysicalPort(
        device.bus_number,
        device.port_path.clone(),
    ))
}

pub(super) fn bilingual(lang: Language, en: &'static str, zh: &'static str) -> &'static str {
    match lang {
        Language::En => en,
        Language::ZhCn => zh,
    }
}

#[derive(Default)]
pub(super) struct BurnForm {
    partition: bool,
    no_updater: bool,
    no_reset: bool,
    log_file: Option<PathBuf>,
}

impl BurnForm {
    pub(super) fn skips_updater(&self) -> bool {
        self.no_updater
    }
    fn options(&self, parts: Vec<String>, force: bool, timeout: u64) -> BurnOptions {
        BurnOptions {
            selected_parts: parts,
            force_upgrade: force,
            partition_upgrade: self.partition,
            no_updater: self.no_updater,
            reset_after_burn: !self.no_reset && !force,
            burn_timeout: Duration::from_secs(timeout.max(1)),
            ..Default::default()
        }
    }
}

pub(super) struct PreparedBurn {
    pub(super) path: PathBuf,
    pub(super) log_file: Option<PathBuf>,
    target: Result<Target, String>,
    plan: BurnPlan,
    data: Vec<u8>,
    metas: Vec<FwcMeta>,
    options: BurnOptions,
    erase: Option<(PathBuf, String)>,
}

impl PreparedBurn {
    pub(super) fn execute(
        mut self,
        cancel: Arc<AtomicBool>,
        tx: &mpsc::Sender<WorkerEvent>,
    ) -> Result<(), String> {
        self.options.cancel = Some(cancel);
        let target = self.target?;
        let plan = device::plan_burn(&self.data, &self.metas, &self.options)?;
        device::validate_erase_plan(&plan, self.erase.is_some())?;
        let check_cancel = || {
            if device::is_cancelled(&self.options) {
                Err("Burn cancelled".to_owned())
            } else {
                Ok(())
            }
        };
        check_cancel()?;
        let _ = tx.send(WorkerEvent::ToolOutput(target.label()));
        let mut dev = target.open()?;
        let stage = dev.verify_upgrade_stage(self.options.no_updater)?;
        let _ = tx.send(WorkerEvent::ToolOutput(stage));
        check_cancel()?;
        if let Some((tool, media)) = self.erase {
            drop(dev);
            let (usb, uart, baud) = match &target {
                Target::Usb(DeviceSelector::PhysicalPort(bus, path)) => {
                    (format!("{bus}:{path}"), String::new(), String::new())
                }
                Target::Uart(spec) => (String::new(), spec.port.clone(), spec.baud.to_string()),
                _ => return Err("Full-chip erase requires an explicit physical target".into()),
            };
            let _ = tx.send(WorkerEvent::ToolOutput(format!(
                "Full-chip erase, media {media}"
            )));
            let output = official::run_pre_burn_erase(&tool, &media, None, &usb, &uart, &baud)
                .map_err(|error| format!("Pre-burn erase failed: {error}"))?;
            let _ = tx.send(WorkerEvent::ToolOutput(output));
            check_cancel()?;
            dev = target.open()?;
            dev.verify_upgrade_stage(self.options.no_updater)?;
        }
        dev.burn_image_with_options(
            &self.data,
            &self.metas,
            &self.options,
            Some(&mut |event| {
                let _ = tx.send(WorkerEvent::Burn(event));
            }),
        )
    }
}

impl GuiApp {
    pub(super) fn target(&self, pin: bool) -> Result<Target, String> {
        if self.transport == TransportKind::Uart {
            let port = self.selected_serial_port_name();
            let port = if pin && (port.eq_ignore_ascii_case("auto") || port.trim().is_empty()) {
                match self.serial_ports.as_slice() {
                    [only] => only.port_name.clone(),
                    _ => return Err("Select a specific UART port before a write operation".into()),
                }
            } else {
                port
            };
            return Ok(Target::Uart(UartSpec::new(
                &port,
                self.config.serial_baud,
                Some(self.config.serial_speed),
                self.config.serial_auto_enter,
            )));
        }
        let device = self
            .selected_device
            .and_then(|index| self.devices.get(index));
        match device {
            Some(device) if device.ready => Ok(Target::Usb(usb_selector(device)?)),
            Some(device) => Err(format!(
                "USB device is not ready: {}",
                device.status.as_deref().unwrap_or("unknown reason")
            )),
            None if !pin && self.devices.is_empty() => Ok(Target::Usb(DeviceSelector::Unique)),
            None => Err("Select an ArtInChip USB device".into()),
        }
    }

    pub(super) fn prepare_burn(&mut self) {
        let Some(path) = self.config.image_path.clone() else {
            self.log(self.t(Msg::SelectImageFirst));
            return;
        };
        let target = self.target(true);
        let options = self.burn_form.options(
            self.selected_parts.clone(),
            self.config.force_upgrade,
            self.config.burn_timeout_secs,
        );
        let erase = self.config.erase_all.then(|| {
            (
                self.config.upgcmd_path.clone(),
                self.config.erase_media.trim().to_owned(),
            )
        });
        let log_file = self.burn_form.log_file.clone();
        self.burn_preview = None;
        self.start_task(move || {
            if options.partition_upgrade && options.force_upgrade {
                return Err("Partition upgrade cannot be combined with force upgrade".into());
            }
            let (data, header, metas, _) = parser::read_image(&path)?;
            let plan = device::plan_burn(&data, &metas, &options)?;
            device::validate_erase_plan(&plan, erase.is_some())?;
            let erase = erase.map(|(tool, media)| {
                (
                    tool,
                    if media.is_empty() {
                        header.media_dev_id().to_string()
                    } else {
                        media
                    },
                )
            });
            if let Some(log) = &log_file {
                if std::fs::canonicalize(log)
                    .ok()
                    .zip(std::fs::canonicalize(&path).ok())
                    .is_some_and(|(log, image)| log == image)
                {
                    return Err("Burn log cannot overwrite the firmware image".into());
                }
            }
            Ok(WorkerEvent::BurnPreview(Box::new(PreparedBurn {
                path,
                target,
                plan,
                data,
                metas,
                options,
                erase,
                log_file,
            })))
        });
    }

    pub(super) fn ui_burn_options(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let text = |en, zh| bilingual(lang, en, zh);
        ui.horizontal_wrapped(|ui| {
            ui.radio_value(
                &mut self.burn_form.partition,
                false,
                text("Normal upgrade", "普通升级"),
            );
            ui.radio_value(
                &mut self.burn_form.partition,
                true,
                text("Partition upgrade", "分区升级"),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.radio_value(
                &mut self.burn_form.no_updater,
                false,
                text("ROM/BROM (stage 0)", "ROM/BROM（阶段 0）"),
            );
            ui.radio_value(
                &mut self.burn_form.no_updater,
                true,
                text(
                    "U-Boot (stage 1): skip RAM updater",
                    "U-Boot（阶段 1）：跳过 RAM updater",
                ),
            );
            ui.checkbox(
                &mut self.burn_form.no_reset,
                text("Do not reset", "烧录后不复位"),
            );
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(text("Choose burn log…", "选择烧录日志…"))
                .clicked()
            {
                self.burn_form.log_file =
                    rfd::FileDialog::new().set_file_name("burn.log").save_file();
            }
            if let Some(path) = &self.burn_form.log_file {
                ui.label(path.display().to_string());
                if ui.small_button(text("Remove", "移除")).clicked() {
                    self.burn_form.log_file = None;
                }
            }
        });
    }

    pub(super) fn ui_burn_preview(&mut self, ctx: &egui::Context) {
        let Some(preview) = &self.burn_preview else {
            return;
        };
        let lang = self.lang();
        let text = |en, zh| bilingual(lang, en, zh);
        let mut confirm = false;
        let mut open = true;
        egui::Window::new(text("Validated burn plan", "已校验的烧录计划"))
            .open(&mut open)
            .vscroll(true)
            .show(ctx, |ui| {
                ui.label(preview.path.display().to_string());
                match &preview.target {
                    Ok(target) => {
                        ui.label(target.label());
                    }
                    Err(error) => {
                        ui.colored_label(egui::Color32::RED, error);
                    }
                }
                ui.label(format!(
                    "{}: {}; {}: {} B",
                    text("Required boot stage", "要求的启动阶段"),
                    if preview.options.no_updater {
                        "1 / U-Boot"
                    } else {
                        "0 / ROM"
                    },
                    text("Transfer size", "传输大小"),
                    preview.plan.total_bytes
                ));
                ui.label(text(
                    "Updater runs in RAM. Selected targets write persistent storage.",
                    "Updater 在 RAM 中运行。已选目标写入持久存储。",
                ));
                for line in device::format_plan_lines(&preview.plan) {
                    ui.monospace(line);
                }
                ui.label(format!(
                    "{}: {}",
                    text("Reset after burn", "烧录后复位"),
                    preview.options.reset_after_burn
                ));
                if let Some((tool, media)) = &preview.erase {
                    ui.colored_label(
                        egui::Color32::RED,
                        format!(
                            "{}: {media} ({})",
                            text("Full-chip erase", "全片擦除"),
                            tool.display()
                        ),
                    );
                }
                if preview.options.force_upgrade {
                    ui.colored_label(
                        egui::Color32::RED,
                        text("Experimental force upgrade", "实验性强制升级"),
                    );
                }
                confirm = ui
                    .add_enabled(
                        !self.busy && preview.target.is_ok(),
                        egui::Button::new(text("Confirm and write", "确认并写入")),
                    )
                    .clicked();
            });
        if confirm {
            if let Some(preview) = self.burn_preview.take() {
                self.start_burn(*preview);
            }
        } else if !open {
            self.burn_preview = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d213_form_maps_explicit_partition_and_bootloader_mode() {
        let form = BurnForm {
            partition: true,
            no_updater: true,
            no_reset: true,
            log_file: None,
        };
        let options = form.options(vec!["ubiroot:rootfs".into()], false, 60);
        assert_eq!(options.selected_parts, ["ubiroot:rootfs"]);
        assert_eq!(device::upg_mode(&options), 0x01);
        assert!(options.no_updater);
        assert!(!options.reset_after_burn);
    }
}
