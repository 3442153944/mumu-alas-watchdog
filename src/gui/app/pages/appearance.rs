//! 外观页面，只编排外观设置和背景选择。
use super::super::*;
impl GuiApp {
    fn choose_background(&mut self, ctx: &egui::Context, path: Option<std::path::PathBuf>) {
        match background::load_background(ctx, path.as_deref()) {
            Ok(texture) => {
                self.background = Some(texture);
                self.appearance.background_path = path;
                self.message = "背景已预览，点击“保存外观”可在下次启动时保留".into();
            }
            Err(error) => self.message = format!("{error}；保留当前背景"),
        }
    }
    pub(in crate::gui::app) fn appearance_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let before = self.appearance.clone();
        ui.heading("外观与背景");
        ui.small("拖动即时预览，保存后下次启动沿用。");
        ui.add_space(8.0);
        theme::section(&self.appearance).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label("背景透明度");
            theme::transparency_slider(ui, &mut self.appearance.background_transparency);
            ui.add_space(6.0);
            ui.label("控件透明度");
            theme::transparency_slider(ui, &mut self.appearance.controls_transparency);
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(format!(
                "当前背景：{}",
                self.appearance
                    .background_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "内置庭院插画".into())
            ));
            ui.horizontal_wrapped(|ui| {
                if ui.button("选择背景图片…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_directory(constants::wd_dir().join("assets"))
                        .add_filter("背景图片", &["png", "jpg", "jpeg", "webp"])
                        .pick_file()
                    {
                        self.choose_background(ctx, Some(path));
                    }
                }
                if ui.button("使用内置背景").clicked() {
                    self.choose_background(ctx, None);
                }
                if ui.button("恢复默认外观").clicked() {
                    self.choose_background(ctx, None);
                    self.appearance = Appearance::default();
                }
                if ui
                    .add_enabled(
                        self.appearance != self.saved_appearance,
                        egui::Button::new("保存外观"),
                    )
                    .clicked()
                {
                    match self.appearance.save(&Appearance::path()) {
                        Ok(()) => {
                            self.saved_appearance = self.appearance.clone();
                            self.message = "外观已保存，立即生效；下次启动自动恢复".into();
                        }
                        Err(error) => self.message = format!("保存外观失败：{error}"),
                    }
                }
            });
            ui.small("支持 PNG、JPEG 和 WebP。图片按比例铺满窗口，请保留原文件。");
            if self.appearance != self.saved_appearance {
                ui.label("当前为未保存的外观预览");
            }
        });
        if before != self.appearance {
            theme::apply(ctx, &self.appearance);
        }
    }
}
