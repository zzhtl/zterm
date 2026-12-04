use super::Host;
use crate::{
    script::Panel,
    session::Session,
    terminal::{Edit, Find, Terminal},
};
use eframe::egui;
use std::sync::Arc;
use tokio::runtime::Handle;

pub(super) struct TerminalView {
    pub term: Arc<Terminal>,
    find: Option<Find>,
    wheel_remainder: f32,
    preview: Option<String>,
    pub script: Panel,
}

impl TerminalView {
    pub fn new(term: Arc<Terminal>) -> Self {
        Self {
            term,
            find: None,
            wheel_remainder: 0.,
            preview: None,
            script: Default::default(),
        }
    }

    pub fn edit(&mut self, edit: Edit) {
        match edit {
            Edit::Find => self.find.get_or_insert_with(Find::default).focus = true,
            Edit::Preview(text) => self.preview = Some(text),
        }
    }

    pub fn toolbar(&mut self, ui: &mut egui::Ui, live: bool) {
        if ui
            .button("查找")
            .on_hover_text("Ctrl+Shift+F / ⌘F")
            .clicked()
        {
            self.edit(Edit::Find);
        }
        ui.add_enabled_ui(live || self.script.has_result(), |ui| {
            ui.toggle_value(&mut self.script.open, "运行脚本");
        });
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        session: &Session,
        live: bool,
        host: &Host,
        rt: &Handle,
    ) -> (egui::Rect, bool, bool) {
        self.script.visibility();
        if self.script.open {
            self.script
                .show(ui, &self.term, host.label(), session, live, rt);
        }
        let mut restore = false;
        if self.find.as_mut().is_some_and(|f| f.bar(ui)) {
            self.find = None;
            self.term.clear_selection();
            restore = true;
        }
        let rect = self
            .term
            .show(ui, self.find.as_mut(), &mut self.wheel_remainder, session);
        let blocked = self.preview.is_some();
        if let Some(text) = &mut self.preview {
            let modal = egui::Modal::new(ui.id().with("paste-preview")).show(ui.ctx(), |ui| {
                ui.heading("多行粘贴");
                ui.label(format!("发送到 {}", host.label()));
                egui::ScrollArea::vertical()
                    .max_height(230.)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(text)
                                .desired_width(450.)
                                .desired_rows(6)
                                .font(egui::TextStyle::Monospace),
                        );
                    });
                ui.horizontal(|ui| {
                    let send = ui
                        .add_enabled(live, egui::Button::new("发送到终端"))
                        .clicked();
                    (send, ui.button("取消").clicked())
                })
                .inner
            });
            if modal.inner.0 {
                self.term.paste(text);
            }
            if modal.inner.0 || modal.inner.1 || modal.should_close() {
                self.preview = None;
                restore = true;
                ui.ctx().request_repaint();
            }
        }
        (rect, restore, blocked)
    }
}
