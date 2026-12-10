//! Editor deferred viewport rendering. Split from editor_win.rs; behavior unchanged.

use egui::RichText;

use crate::proto::UiCommand;
use crate::theme::Palette;

use super::doc_view::doc_view;
use super::util::lock_mutex;
use super::widgets::*;
use super::{App, DocKind, EditorState};

impl App {
    /// 多标签文本编辑器：独立 OS 窗口（deferred viewport）。状态放在 self.editor_state（Arc<Mutex>），
    /// 回调与主 update() 共享。
    #[allow(deprecated)]
    pub(super) fn editor_window(&mut self, ctx: &egui::Context) {
        // 标题随激活文件变化：锁内算好即释放，回调运行时再单独加锁（二者不同时持锁）。
        let title = {
            let mut ed = lock_mutex(&self.editor_state);
            if ed.tabs.is_empty() {
                return; // 无标签：不再注册 viewport → eframe 自动关闭该窗口
            }
            if ed.active >= ed.tabs.len() {
                ed.active = ed.tabs.len() - 1;
            }
            let active = ed.active;
            ed.tabs
                .get(active)
                .map(|t| match crate::i18n::current() {
                    crate::i18n::Lang::Zh => {
                        format!("iShell 编辑器 — {}·{}", t.server, t.editor.filename())
                    }
                    crate::i18n::Lang::En => {
                        format!("iShell Editor — {}·{}", t.server, t.editor.filename())
                    }
                })
                .unwrap_or_else(|| crate::i18n::tr("iShell 编辑器", "iShell Editor").into())
        };
        let builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([900.0, 640.0])
            .with_min_inner_size([480.0, 320.0])
            .with_maximize_button(false);
        let vid = egui::ViewportId::from_hash_of("ishell_editor");
        let state = self.editor_state.clone();

        ctx.show_viewport_deferred(vid, builder, move |vctx, _class| {
            let mut ed = lock_mutex(&state);
            editor_window_frame(vctx, &mut ed);
        });
    }
}

/// 编辑器窗口的一帧（deferred viewport 回调的全部内容）。抽成函数是为了能在测试里用
/// 真实帧驱动——保存按钮 / Ctrl+S 这类入口曾在重构时被整段误删，只测下游路径的测试
/// 一条都没挂。
#[allow(deprecated)]
pub(super) fn editor_window_frame(vctx: &egui::Context, ed: &mut EditorState) {
    use egui_phosphor::regular as icon;
        if ed.tabs.is_empty() {
            return;
        }
        if ed.active >= ed.tabs.len() {
            ed.active = ed.tabs.len() - 1;
        }
        // 新开/切换文件后把本窗口置前并聚焦
        if ed.focus {
            vctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ed.focus = false;
        }
        if vctx.egui_wants_keyboard_input() {
            vctx.request_repaint();
        }
        super::screenshot::save_editor_shot(vctx);
        // Ctrl+Tab / Ctrl+Shift+Tab 切换编辑器标签（先 consume，免被文本框当作 Tab 字符）
        let n = ed.tabs.len();
        if n > 1 {
            if vctx.input_mut(|i| {
                i.consume_key(
                    egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                    egui::Key::Tab,
                )
            }) {
                ed.active = (ed.active + n - 1) % n;
            } else if vctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Tab)) {
                ed.active = (ed.active + 1) % n;
            }
        }
        let mut close_tab: Option<usize> = None;
        let mut activate: Option<usize> = None;
        let mut do_save = false;
        let mut toggle_find = false;
        let mut toggle_follow = false;
        // Markdown 预览切换（Ctrl+Shift+M 或顶栏按钮；只对 Markdown 文本标签有效）。
        // 先 consume，免得落到编辑区被当作普通按键。
        let mut toggle_preview = vctx.input_mut(|i| {
            i.consume_key(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::M,
            )
        });
        // 标签栏：左侧可拖动重排的标签（仿主窗口，带跟手+缓动），右侧「保存 / 查找」
        egui::Panel::top("editor_tabs")
            .frame(
                egui::Frame::new()
                    .fill(Palette::BG)
                    .inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show(vctx, |ui| {
                ui.style_mut().interaction.tooltip_delay = 0.5; // 悬停 0.5s 才弹出完整路径
                let want_scroll = ed.active != ed.shown;
                ui.horizontal(|ui| {
                    // 固定行高并整体垂直居中，保证保存/查找按钮与标签上下对齐
                    ui.set_min_height(28.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 居中要点：不在子布局再 set_min_height（与主窗口 top_tabs 一致）。
                        // 文档标签（PDF/Word 查看器）只读，不显示保存按钮
                        let is_doc = ed
                            .tabs
                            .get(ed.active)
                            .map(|t| t.doc.is_some())
                            .unwrap_or(false);
                        if !is_doc
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!(
                                            "{}  {}",
                                            icon::FLOPPY_DISK,
                                            crate::i18n::tr("保存", "Save")
                                        ))
                                        .color(egui::Color32::WHITE),
                                    )
                                    .fill(Palette::ACCENT),
                                )
                                .clicked()
                        {
                            do_save = true;
                        }
                        // 查找：采用主窗口右侧按钮（flat_button）样式
                        if flat_button(
                            ui,
                            &RichText::new(format!(
                                "{} {}",
                                icon::MAGNIFYING_GLASS,
                                crate::i18n::tr("查找", "Find")
                            )),
                            crate::i18n::tr("查找 / 替换", "Find / replace"),
                        ) {
                            toggle_find = true;
                        }
                        // Markdown 标签：源码 ⇄ 渲染预览
                        let md_preview = ed
                            .tabs
                            .get(ed.active)
                            .filter(|t| t.doc.is_none() && t.editor.is_markdown())
                            .map(|t| t.editor.previewing());
                        if let Some(on) = md_preview {
                            let (ic, label) = if on {
                                (icon::PENCIL_SIMPLE, crate::i18n::tr("源码", "Source"))
                            } else {
                                (icon::EYE, crate::i18n::tr("预览", "Preview"))
                            };
                            if flat_button(
                                ui,
                                &RichText::new(format!("{ic} {label}")),
                                crate::i18n::tr(
                                    "切换 Markdown 源码 / 渲染预览（Ctrl+Shift+M）",
                                    "Toggle Markdown source / preview (Ctrl+Shift+M)",
                                ),
                            ) {
                                toggle_preview = true;
                            }
                        }
                        ui.with_layout(
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                // 保存动画：珊瑚线上先「绿扫」(save 0→1) 跟随实际上传进度、再「珊瑚扫回」
                                // (save 1→2) 表示已保存。绿扫速度 = min(实际写入进度, 限速)，限速下每段
                                // 至少耗时 MIN_SWEEP（最快动画，避免小文件瞬移）。
                                const MIN_SWEEP: f64 = 0.32;
                                let now = ui.input(|i| i.time);
                                let mut any_saving = false;
                                // 先做可变推进：计算各标签的 save 值 [0,2] / -1，并驱动阶段切换与结束清理
                                let mut saves: Vec<f32> = Vec::with_capacity(ed.tabs.len());
                                for t in ed.tabs.iter_mut() {
                                    let save = match (t.save_at, t.save_done_at) {
                                        (Some(t0), None) => {
                                            // 绿扫阶段：实际进度（写完但无 total 时视为 1）与限速取小
                                            let actual = if t.save_total > 0 {
                                                (t.save_done as f64 / t.save_total as f64)
                                                    .clamp(0.0, 1.0)
                                            } else if !t.is_saving() {
                                                1.0
                                            } else {
                                                0.0
                                            };
                                            let g = actual
                                                .min(((now - t0) / MIN_SWEEP).clamp(0.0, 1.0));
                                            if !t.is_saving() && g >= 1.0 {
                                                t.save_done_at = Some(now); // 写完且绿扫满 → 转珊瑚扫回
                                            }
                                            any_saving = true;
                                            g as f32
                                        }
                                        (Some(_), Some(td)) => {
                                            let c = ((now - td) / MIN_SWEEP).clamp(0.0, 1.0);
                                            if c >= 1.0 {
                                                t.save_at = None; // 动画结束，清理
                                                t.save_done_at = None;
                                                t.save_done = 0;
                                                t.save_total = 0;
                                                -1.0
                                            } else {
                                                any_saving = true;
                                                (1.0 + c) as f32
                                            }
                                        }
                                        _ => -1.0,
                                    };
                                    saves.push(save);
                                }
                                let labels: Vec<(u64, String, String, f32, f32)> = ed
                                    .tabs
                                    .iter()
                                    .enumerate()
                                    .map(|(i, t)| {
                                        let dirty = if t.editor.dirty() { " ●" } else { "" };
                                        // 加载中 → 进度 [0,1]，驱动 tab 上珊瑚色进度条；否则 -1（不画）
                                        let prog = if t.load_id.is_some() {
                                            (t.load_done as f32 / t.load_total.max(1) as f32)
                                                .clamp(0.0, 1.0)
                                        } else {
                                            -1.0
                                        };
                                        // 图标按内容类型：PDF / Word 文档标签与文本编辑区分
                                        let ic = match &t.doc {
                                            Some(DocKind::Pdf { .. }) => icon::FILE_CODE,
                                            Some(DocKind::Docx { .. }) => icon::CLIPBOARD_TEXT,
                                            None => icon::FILE_CODE,
                                        };
                                        (
                                            t.text_id.value(),
                                            format!(
                                                "{} {}·{}{}",
                                                ic,
                                                t.server,
                                                t.editor.filename(),
                                                dirty
                                            ),
                                            t.editor.path.clone(),
                                            prog,
                                            saves[i],
                                        )
                                    })
                                    .collect();
                                if any_saving {
                                    ui.ctx().request_repaint(); // 动画进行中：持续重绘推进
                                }
                                let active = ed.active;
                                // 解引用为 &mut EditorState，借用检查器才允许同时可变借用多个不相交字段
                                let edm: &mut EditorState = &mut *ed;
                                let (act, cls, reord) = draggable_tabs(
                                    ui,
                                    &mut edm.tab_drag,
                                    &mut edm.tab_grab_dx,
                                    &mut edm.tab_total_w,
                                    active,
                                    want_scroll,
                                    &labels,
                                );
                                if let Some(a) = act {
                                    activate = Some(a);
                                }
                                if let Some(c) = cls {
                                    close_tab = Some(c);
                                }
                                if let Some((from, to)) = reord {
                                    if from < ed.tabs.len() && to < ed.tabs.len() {
                                        ed.tabs.swap(from, to);
                                        ed.active = if ed.active == from {
                                            to
                                        } else if ed.active == to {
                                            from
                                        } else {
                                            ed.active
                                        };
                                    }
                                }
                            },
                        );
                    });
                });
                ed.shown = ed.active;
            });
        if toggle_preview {
            let active = ed.active;
            if let Some(t) = ed.tabs.get_mut(active) {
                if t.doc.is_none() {
                    t.editor.toggle_preview();
                }
            }
        }
        if toggle_find {
            let active = ed.active;
            if let Some(t) = ed.tabs.get_mut(active) {
                match &mut t.doc {
                    // PDF 标签：查找按钮打开 PDF 全文查找条（远端 pdftotext）
                    Some(DocKind::Pdf { search_open, .. }) => *search_open = !*search_open,
                    // Word 标签：本地即时查找条
                    Some(DocKind::Docx { search_open, .. }) => *search_open = !*search_open,
                    None => t.editor.toggle_find(),
                }
            }
        }

        // 当前标签内容（无内边距：底部状态栏、编辑区贴到窗口左右/底边，仿 VSCode）
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Palette::PANEL).inner_margin(0))
            .show(vctx, |ui| {
                let active = ed.active;
                if let Some(tab) = ed.tabs.get_mut(active) {
                    let tid = tab.text_id;
                    // 外部改动冲突横幅：保存被拒后提示，可覆盖或取消
                    if tab.is_conflict() {
                        egui::Frame::new()
                            .fill(egui::Color32::from_rgb(255, 244, 220))
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "{}  {}",
                                            egui_phosphor::regular::WARNING,
                                            crate::i18n::tr(
                                                "文件已被外部修改，未保存",
                                                "File changed externally; not saved"
                                            )
                                        ))
                                        .color(Palette::TEXT)
                                        .size(12.0),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .button(crate::i18n::tr("取消", "Cancel"))
                                                .clicked()
                                            {
                                                tab.save = super::SaveState::Idle;
                                                // 取消冲突横幅，回到空闲（保留 dirty）
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(crate::i18n::tr(
                                                            "覆盖保存",
                                                            "Overwrite",
                                                        ))
                                                        .color(egui::Color32::WHITE),
                                                    )
                                                    .fill(Palette::DANGER),
                                                )
                                                .clicked()
                                            {
                                                // 先进入「保存中」（分配本次 save_op / 超时截止），再据此发送 WriteFile
                                                tab.begin_save(false); // 覆盖保存进行中，屏蔽再次保存直至结果返回或超时
                                                let _ = tab.cmd_tx.send(UiCommand::WriteFile {
                                                    id: tab.save_op,
                                                    path: tab.editor.path.clone(),
                                                    content: tab.editor.content.clone(),
                                                    encoding: tab.editor.encoding().to_string(),
                                                    eol: tab.editor.eol(),
                                                    expect_mtime: tab.editor.mtime(),
                                                    force: true,
                                                });
                                            }
                                        },
                                    );
                                });
                            });
                    }
                    if tab.doc.is_some() {
                        doc_view(ui, tab); // PDF / Word 文档视图（复用编辑器标签框架）
                    } else if crate::ui::editor::content(ui, &mut tab.editor, tid) {
                        do_save = true;
                    }
                }
            });

        // 状态栏「跟随」/「只读→可编辑」按钮请求与 Ctrl+S 均作用于本帧实际渲染的 active 标签，
        // 必须在切换 `activate` 之前消费，避免同帧点另一标签时误保存到新标签上。
        {
            let active = ed.active;
            if let Some(t) = ed.tabs.get_mut(active) {
                if t.editor.follow_req {
                    t.editor.follow_req = false;
                    toggle_follow = true;
                }
                // 状态栏「按编码重新打开」：条件不满足（有未保存修改等）时不做，状态栏给提示
                if let Some(enc) = t.editor.reopen_req.take() {
                    if !t.begin_reopen(enc) {
                        t.editor.set_status(crate::i18n::tr(
                            "有未保存的修改或正在跟随 / 加载：先保存或撤销，再按编码重新打开",
                            "Unsaved changes, following or loading: save or undo first",
                        ));
                    }
                }
                if t.editor.unlock_req {
                    t.editor.unlock_req = false;
                    t.editor.readonly = false;
                }
            }
        }
        // 跟随开关：开启要求文件无未保存修改（跟随=查看模式；退出后保存仍走 mtime 冲突确认）
        if toggle_follow {
            let now = vctx.input(|i| i.time);
            let active = ed.active;
            if let Some(t) = ed.tabs.get_mut(active) {
                if t.editor.follow {
                    t.editor.follow = false;
                } else if !t.editor.dirty() && t.load_id.is_none() {
                    t.start_follow(now);
                }
            }
        }
        if do_save {
            let active = ed.active;
            // 仅在「有改动」且「上次保存已完成」时才真正保存：无改动不触发也不放动画；
            // 保存进行中（大文件耗时）屏蔽再次保存，避免用旧 mtime 重复写入被误判为外部改动；
            // 跟随模式（tail -f）期间禁止保存——外部持续写入，本地内容无权威性。
            let should = ed
                .tabs
                .get(active)
                .is_some_and(|t| t.editor.dirty() && !t.is_saving() && !t.editor.is_readonly());
            if should {
                if let Some(tab) = ed.tabs.get_mut(active) {
                    // 先进入「保存中」（分配本次 save_op / 超时截止），再据此发送 WriteFile。
                    // 不在此处 mark_saved：只有收到服务器 FileSaved 确认（且签名一致）
                    // 才清 dirty——发送失败/远端写失败时标签必须仍是「未保存」。
                    tab.begin_save(false); // 保存进行中，收到 FileSaved/Conflict/Failed 或超时前屏蔽再次保存
                    let _ = tab.cmd_tx.send(UiCommand::WriteFile {
                        id: tab.save_op,
                        path: tab.editor.path.clone(),
                        content: tab.editor.content.clone(),
                        encoding: tab.editor.encoding().to_string(),
                        eol: tab.editor.eol(),
                        expect_mtime: tab.editor.mtime(),
                        force: false,
                    });
                    // 触发标签底部珊瑚线的「绿扫→珊瑚扫」保存动画（重置进度，跟随本次写入）
                    tab.save_at = Some(vctx.input(|i| i.time));
                    tab.save_done_at = None;
                    tab.save_done = 0;
                    tab.save_total = 0;
                }
            }
        }
        if let Some(i) = activate {
            ed.active = i;
        }
        if let Some(i) = close_tab {
            // 脏标签：先弹确认（保存并关闭 / 不保存 / 取消）；干净标签直接关
            if ed.tabs.get(i).map(|t| t.editor.dirty()).unwrap_or(false) {
                ed.close_tab_confirm = ed.tabs.get(i).map(|t| t.text_id);
            } else {
                ed.remove_tab_at(vctx, i);
            }
        }
        // 脏标签关闭确认：若在途保存刚完成导致该标签已干净，直接兑现关闭意图，避免残留陈旧「有未保存修改」弹框。
        if let Some(ti) = ed.confirm_tab_index() {
            if !ed.tabs.get(ti).is_some_and(|t| t.editor.dirty()) {
                ed.close_tab_confirm = None;
                ed.remove_tab_at(vctx, ti);
            }
        }
        if let Some(ti) = ed.confirm_tab_index() {
            let name = ed
                .tabs
                .get(ti)
                .map(|t| t.editor.filename())
                .unwrap_or_default();
            let readonly = ed.tabs.get(ti).is_some_and(|t| t.editor.is_readonly());
            let mut decision = 0u8; // 1=保存并关闭 2=不保存关闭 3=取消
            egui::Modal::new(egui::Id::new("editor_tab_close_modal")).show(vctx, |ui| {
                ui.set_width(330.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(crate::i18n::tr("关闭标签", "Close tab"))
                            .size(16.0)
                            .strong(),
                    );
                    ui.add_space(6.0);
                    ui.label(match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("{name} 有未保存的修改"),
                        crate::i18n::Lang::En => format!("{name} has unsaved changes"),
                    });
                });
                ui.add_space(12.0);
                let bw = 100.0;
                let total = bw * 3.0 + ui.spacing().item_spacing.x * 2.0;
                ui.horizontal(|ui| {
                    ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                    if ui
                        .add_enabled(
                            !readonly,
                            egui::Button::new(
                                RichText::new(crate::i18n::tr("保存并关闭", "Save & close"))
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(Palette::ACCENT)
                            .min_size(egui::vec2(bw, 0.0)),
                        )
                        .on_disabled_hover_text(crate::i18n::tr(
                            "只读模式（或有损解码）禁止保存，请先解锁或选择「不保存」",
                            "Read-only (or lossy-decoded) file cannot be saved; unlock first or discard",
                        ))
                        .clicked()
                    {
                        decision = 1;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(crate::i18n::tr("不保存", "Discard"))
                                    .color(Palette::DANGER),
                            )
                            .min_size(egui::vec2(bw, 0.0)),
                        )
                        .clicked()
                    {
                        decision = 2;
                    }
                    if ui
                        .add(
                            egui::Button::new(crate::i18n::tr("取消", "Cancel"))
                                .min_size(egui::vec2(bw, 0.0)),
                        )
                        .clicked()
                    {
                        decision = 3;
                    }
                });
            });
            if decision != 0 {
                if decision == 1 {
                    // 保存并关闭：发出保存后**不立即关闭**——等 FileSaved 确认才移除标签；
                    // 只读/有损解码/Follow 标签绝不能绕过只读门控写回远端。
                    if let Some(t) = ed.tabs.get_mut(ti) {
                        if !t.editor.is_readonly() {
                            if !t.is_saving() {
                                t.begin_save(true); // 保存中，且完成后关闭（先分配 save_op / 超时截止）
                                let _ = t.cmd_tx.send(UiCommand::WriteFile {
                                    id: t.save_op,
                                    path: t.editor.path.clone(),
                                    content: t.editor.content.clone(),
                                    encoding: t.editor.encoding().to_string(),
                                    eol: t.editor.eol(),
                                    expect_mtime: t.editor.mtime(),
                                    force: false,
                                });
                                t.save_at = Some(vctx.input(|i| i.time));
                                t.save_done_at = None;
                                t.save_done = 0;
                                t.save_total = 0;
                            } else {
                                t.request_close_on_saved(); // 已在保存中：标记完成后关闭（当前在途保存确认时处理）
                            }
                        }
                    }
                }
                if decision == 2 {
                    ed.remove_tab_at(vctx, ti);
                }
                ed.close_tab_confirm = None;
            }
        }

        super::editor_close::handle_editor_viewport_close(vctx, ed);

        // 编辑器是独立 OS 窗口，有自己的 egui-winit IME 状态；控件切焦点与整窗失焦同路径。
        crate::ui::ime_keepalive::keep_ime_alive(vctx, &mut ed.ime_sticky);
}

#[cfg(test)]
mod save_entry_tests {
    use super::super::{EditorTab, SaveState};
    use super::*;

    fn state() -> (EditorState, tokio::sync::mpsc::UnboundedReceiver<UiCommand>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut editor = crate::ui::editor::Editor::new("/t.txt".into(), "hi\n".into());
        editor.set_encoding("GBK".into()); // 有未保存的修改
        let mut ed = EditorState::default();
        ed.tabs.push(EditorTab {
            editor,
            server: String::new(),
            uid: 1,
            cmd_tx: tx,
            text_id: egui::Id::new("save-entry"),
            tid: 1,
            load_id: None,
            load_done: 0,
            load_total: 0,
            save: SaveState::Idle,
            save_at: None,
            save_done: 0,
            save_total: 0,
            save_done_at: None,
            save_op: 0,
            save_deadline: None,
            tail_offset: u64::MAX,
            tail_pending: false,
            tail_last: 0.0,
            doc: None,
            tail_carry: Vec::new(),
            file_size: None,
            reopening: false,
        });
        (ed, rx)
    }

    #[allow(deprecated)]
    fn frame(ctx: &egui::Context, ed: &mut EditorState, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 640.0),
            )),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| editor_window_frame(ctx, ed));
    }

    fn sent_saves(rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiCommand>) -> usize {
        let mut n = 0;
        while let Ok(c) = rx.try_recv() {
            if matches!(c, UiCommand::WriteFile { force: false, .. }) {
                n += 1;
            }
        }
        n
    }

    /// 编辑器窗口里按 Ctrl+S 必须发出一次保存请求。这个入口曾在重构跟随功能时被整段误删
    /// （`do_save` 照常置位却没人读），而那些直接发 `WriteFile` 的测试全都照常通过。
    #[test]
    fn ctrl_s_in_the_editor_window_sends_a_save() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let (mut ed, mut rx) = state();
        frame(&ctx, &mut ed, vec![]);
        // 打开文件时编辑区会被聚焦（Ctrl+S 由编辑区的输入处理接住）
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("save-entry")));
        frame(&ctx, &mut ed, vec![]);
        assert_eq!(sent_saves(&mut rx), 0, "没按键不该保存");
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let key = |pressed| egui::Event::Key {
            key: egui::Key::S,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: ctrl,
        };
        frame(&ctx, &mut ed, vec![key(true), key(false)]);
        assert_eq!(sent_saves(&mut rx), 1, "Ctrl+S 没有发出保存请求");
        assert!(ed.tabs[0].is_saving());
        // 保存在途时再按一次不重复发
        frame(&ctx, &mut ed, vec![key(true), key(false)]);
        assert_eq!(sent_saves(&mut rx), 0);
    }
}
