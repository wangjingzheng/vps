//! App 的编辑器独立窗口渲染与标签关闭确认（`impl App` 方法，行为不变）。

use egui::RichText;

use crate::theme::Palette;

use super::widgets::*;
use super::App;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseChoice {
    Cancel,
    /// 关闭；持久会话的 tmux 会话保留
    Close,
    /// 先结束持久会话的 tmux 会话，再关闭
    KillAndClose,
}

impl App {
    /// 关闭活动标签前的二次确认（会话仍连接时）。
    pub(super) fn close_tab_dialog(&mut self, ctx: &egui::Context) {
        // 单个窗口（标签菜单里点 AI 窗口的 ×）优先；否则确认的是整个标签。
        let (uid, single) = match (self.pending_close_one, self.pending_close_tab) {
            (Some(u), _) => (u, true),
            (None, Some(u)) => (u, false),
            (None, None) => return,
        };
        let Some(idx) = self.session_idx_by_uid(uid) else {
            // 会话已不在
            self.pending_close_one = None;
            self.pending_close_tab = None;
            return;
        };
        // 整个标签：根会话，以及折在它里面的 AI 窗口。单个窗口：只有它自己。
        let (root_uid, members) = if single {
            (uid, vec![idx])
        } else {
            let root_uid = super::session::tab_root_uid(&self.sessions, self.sessions[idx].uid);
            (
                root_uid,
                super::session::group_member_indices(&self.sessions, root_uid),
            )
        };
        let mut title = String::new();
        let mut ai_owned = false;
        let mut root_connected = false;
        let mut dirty = 0usize;
        let mut ai_kids = 0usize;
        for &i in &members {
            let s = &self.sessions[i];
            if s.uid == root_uid {
                title = s.title.clone();
                ai_owned = s.ai_owned;
                root_connected = s.connected;
            }
            if s.ai_owned {
                ai_kids += 1;
            }
            dirty += super::util::lock_mutex(&self.editor_state).dirty_tabs_for_session(s.uid);
        }
        // 根会话自己也是 AI 开的时，ai_kids 把根算进去了；提示里说的是「另外打开的」。
        if ai_owned {
            ai_kids = ai_kids.saturating_sub(1);
        }
        let needs = members.iter().any(|&i| {
            let s = &self.sessions[i];
            let d = super::util::lock_mutex(&self.editor_state).dirty_tabs_for_session(s.uid);
            super::session::session_close_needs_confirm(s.connected, s.ai_owned, d)
        });
        if !needs {
            self.pending_close_one = None;
            self.pending_close_tab = None;
            return;
        }
        let tmux_members: Vec<(bool, bool)> = members
            .iter()
            .map(|&i| {
                let s = &self.sessions[i];
                (s.cfg.tmux_session.is_some(), s.connected)
            })
            .collect();
        let ask_tmux =
            super::session::close_dialog_kind(&tmux_members) == super::session::CloseKind::AskTmux;
        // tmux 里正在跑的程序：取自该窗口最近一次侧栏探测；还没探测到就不显示这一行
        let running: Vec<String> = members
            .iter()
            .filter_map(|&i| {
                let s = &self.sessions[i];
                let name = s.cfg.tmux_session.as_deref()?;
                let t = s.sysinfo.as_ref()?.tmux.iter().find(|t| t.name == name)?;
                (!t.command.is_empty()).then(|| t.command.clone())
            })
            .collect();
        let mut decision: Option<CloseChoice> = None;
        egui::Modal::new(egui::Id::new("close_tab_modal")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(crate::i18n::tr("关闭会话", "Close session"))
                        .size(16.0)
                        .strong(),
                );
                ui.add_space(6.0);
                ui.label(if ai_owned {
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!(
                            "「{title}」是 AI 正在使用的终端，关闭会立即终止这条连接——\
                             AI 之后对它的操作都会失败。确定关闭吗？"
                        ),
                        crate::i18n::Lang::En => format!(
                            "\"{title}\" is a terminal AI is currently using. Closing it \
                             immediately terminates that connection — any further AI action \
                             on it will fail. Close it?"
                        ),
                    }
                } else if root_connected {
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("「{title}」仍在连接中，确定关闭吗？"),
                        crate::i18n::Lang::En => {
                            format!("\"{title}\" is still connected. Close it?")
                        }
                    }
                } else {
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("确定关闭「{title}」吗？"),
                        crate::i18n::Lang::En => format!("Close \"{title}\"?"),
                    }
                });
                // 关会话会连同它打开的编辑器标签一起关掉：有没保存的修改必须说出来
                if ai_kids > 0 {
                    ui.add_space(6.0);
                    ui.label(match crate::i18n::current() {
                        crate::i18n::Lang::Zh => {
                            format!("其中 AI 打开的 {ai_kids} 个终端会一起关闭。")
                        }
                        crate::i18n::Lang::En => format!(
                            "{ai_kids} terminal(s) opened by AI in this tab will close too."
                        ),
                    });
                }
                if dirty > 0 {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(match crate::i18n::current() {
                            crate::i18n::Lang::Zh => format!(
                                "编辑器里有 {dirty} 个文件的修改尚未保存，关闭后这些修改会丢失。"
                            ),
                            crate::i18n::Lang::En => format!(
                                "{dirty} file(s) in the editor have unsaved changes that will be lost."
                            ),
                        })
                        .color(Palette::DANGER),
                    );
                }
            });
            if ask_tmux {
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    ui.label(crate::i18n::tr(
                        "这是持久会话（tmux）：是否同时结束服务器上的 tmux 会话？",
                        "This is a persistent (tmux) session. End the tmux session on the server too?",
                    ));
                    if !running.is_empty() {
                        let list = running.join(", ");
                        ui.label(
                            RichText::new(match crate::i18n::current() {
                                crate::i18n::Lang::Zh => format!("tmux 会话里正在运行：{list}"),
                                crate::i18n::Lang::En => format!("Running in the tmux session: {list}"),
                            })
                            .color(Palette::WARN),
                        );
                    }
                });
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ask_tmux {
                    let (bw_kill, bw) = (128.0, 80.0);
                    let total = bw_kill + bw * 2.0 + ui.spacing().item_spacing.x * 2.0;
                    ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                    if dialog_button(
                        ui,
                        crate::i18n::tr("结束会话并关闭", "End & close"),
                        Some(Palette::DANGER),
                        bw_kill,
                    ) {
                        decision = Some(CloseChoice::KillAndClose);
                    }
                    if dialog_button(ui, crate::i18n::tr("保留会话", "Keep session"), None, bw) {
                        decision = Some(CloseChoice::Close);
                    }
                    if dialog_button(ui, crate::i18n::tr("取消", "Cancel"), None, bw) {
                        decision = Some(CloseChoice::Cancel);
                    }
                    return;
                }
                let bw = 72.0;
                let total = bw * 2.0 + ui.spacing().item_spacing.x;
                ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                if dialog_button(
                    ui,
                    crate::i18n::tr("关闭", "Close"),
                    Some(Palette::DANGER),
                    bw,
                ) {
                    decision = Some(CloseChoice::Close);
                }
                if dialog_button(ui, crate::i18n::tr("取消", "Cancel"), None, bw) {
                    decision = Some(CloseChoice::Cancel);
                }
            });
        });
        if decision == Some(CloseChoice::KillAndClose) {
            // 先发 kill 再关（关 = 发 Disconnect）：worker 按序处理且 kill 内联执行，保证先结束 tmux。
            // 只对还连着的持久会话发；同一标签里的 AI 窗口不是持久会话，不受影响。
            for &i in &members {
                let s = &self.sessions[i];
                if let (Some(name), true) = (s.cfg.tmux_session.clone(), s.connected) {
                    let _ = s
                        .cmd_tx
                        .send(crate::proto::UiCommand::KillTmuxSession { name });
                }
            }
        }
        match decision {
            Some(CloseChoice::Close | CloseChoice::KillAndClose) => {
                if single {
                    // 确认框开着时下标可能变过，按 uid 重新找
                    if let Some(i) = self.session_idx_by_uid(uid) {
                        self.close_session(i);
                    }
                } else {
                    self.close_session_group(root_uid);
                }
                self.pending_close_one = None;
                self.pending_close_tab = None;
            }
            Some(CloseChoice::Cancel) => {
                self.pending_close_one = None;
                self.pending_close_tab = None;
            }
            None => {}
        }
    }
}
