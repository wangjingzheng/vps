//! 侧栏「tmux 会话」里点「结束」后的确认框。

use egui::RichText;

use crate::theme::Palette;

use super::widgets::*;
use super::App;

impl App {
    pub(super) fn tmux_kill_dialog(&mut self, ctx: &egui::Context) {
        let Some((uid, name, attached)) = self.pending_tmux_kill.clone() else {
            return;
        };
        let mut decision: Option<bool> = None;
        egui::Modal::new(egui::Id::new("tmux_kill_modal")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(crate::i18n::tr("结束 tmux 会话", "End tmux session"))
                        .size(16.0)
                        .strong(),
                );
                ui.add_space(6.0);
                let text = crate::ui::sidebar::tmux_kill_confirm_text(&name, attached);
                let color = if attached { Palette::DANGER } else { Palette::TEXT };
                ui.label(RichText::new(text).color(color));
            });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let bw = 72.0;
                let total = bw * 2.0 + ui.spacing().item_spacing.x;
                ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                if dialog_button(ui, crate::i18n::tr("结束", "End"), Some(Palette::DANGER), bw) {
                    decision = Some(true);
                }
                if dialog_button(ui, crate::i18n::tr("取消", "Cancel"), None, bw) {
                    decision = Some(false);
                }
            });
        });
        match decision {
            Some(true) => {
                // 发起的会话确认期间可能已被关掉：没有连接可用就作罢
                if let Some(i) = self.session_idx_by_uid(uid) {
                    let _ = self.sessions[i]
                        .cmd_tx
                        .send(crate::proto::UiCommand::KillTmuxSession { name });
                }
                self.pending_tmux_kill = None;
            }
            Some(false) => self.pending_tmux_kill = None,
            None => {}
        }
    }
}
