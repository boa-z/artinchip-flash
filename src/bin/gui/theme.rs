use eframe::egui;

pub(super) const THEMES: [&str; 3] = ["system", "light", "dark"];

pub(super) fn apply_preference(ctx: &egui::Context, preference: &str) {
    ctx.set_theme(match preference {
        "light" => egui::ThemePreference::Light,
        "dark" => egui::ThemePreference::Dark,
        _ => egui::ThemePreference::System,
    });
}

pub(super) fn install(ctx: &egui::Context, preference: &str) {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let mut style = (*ctx.style_of(theme)).clone();
        style.spacing.interact_size.y = 34.0;
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(12.0, 5.0);
        style.spacing.window_margin = egui::Margin::same(14);
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(15.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(15.0));
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(23.0));
        for widgets in [
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
        ] {
            widgets.corner_radius = egui::CornerRadius::same(7);
        }
        ctx.set_style_of(theme, style);
    }
    apply_preference(ctx, preference);
}

pub(super) fn primary(ui: &mut egui::Ui, enabled: bool, label: &str) -> egui::Response {
    let button = egui::Button::new(
        egui::RichText::new(label)
            .size(16.0)
            .strong()
            .color(egui::Color32::WHITE),
    )
    .min_size(egui::vec2(180.0, 48.0))
    .fill(egui::Color32::from_rgb(30, 91, 170))
    .corner_radius(egui::CornerRadius::same(8));
    ui.add_enabled(enabled, button)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_fits_narrow_high_dpi_window_in_both_themes() {
        let ctx = egui::Context::default();
        let has_cjk = super::super::load_cjk_font().is_some();
        if has_cjk {
            super::super::install_cjk_font(&ctx);
        }
        for (preference, theme, label) in [
            ("light", egui::Theme::Light, "Start burn · Review plan"),
            ("dark", egui::Theme::Dark, "开始烧录 · 核对计划"),
        ] {
            install(&ctx, preference);
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(480.0, 420.0));
            let mut input = egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(2.0);
            let mut output = ctx.run_ui(input, |ui| {
                let button = primary(ui, true, label);
                assert!(rect.contains_rect(button.rect));
                assert!(button.rect.width() >= 180.0);
                assert!(button.rect.height() >= 48.0);
                assert_eq!(ui.ctx().theme(), theme);
                assert_eq!(ui.ctx().pixels_per_point(), 2.0);
                if has_cjk {
                    assert!(ui.ctx().fonts_mut(
                        |fonts| fonts.has_glyphs(&egui::FontId::proportional(15.0), label)
                    ));
                }
            });
            output.textures_delta.clear();
        }
    }
}
