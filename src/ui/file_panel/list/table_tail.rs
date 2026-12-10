//! File table tail actions: shortcuts, blank-drop moves, and undo.

use egui::Response;

use crate::proto::FileEntry;

use super::super::super::{basename, join_path, parent_of, Dialog, FileAction, FilePanelState};
use super::super::helpers::{valid_move_srcs, DragPaths};

pub(super) fn apply_table_tail_actions(
    ui: &egui::Ui,
    state: &mut FilePanelState,
    actions: &mut Vec<FileAction>,
    entries: &[FileEntry],
    cwd: &str,
    bg: &Response,
    mut drop_move: Option<(Vec<String>, String)>,
) {
    let list_kbd = !state.modal_blocked
        && !egui::Popup::is_any_open(ui.ctx())
        && state.renaming.is_none()
        && state.path_edit.is_none()
        && state.dialog.is_none()
        && ui.ctx().memory(|m| m.has_focus(super::list_focus_id()));

    // Ctrl/Cmd+A 全选当前列表（含已过滤后的所有行）。仅在文件列表自身持焦且无弹窗/模态框时触发。
    let select_all =
        ui.input(|i| (i.modifiers.command || i.modifiers.ctrl) && i.key_pressed(egui::Key::A));
    if select_all && list_kbd && !entries.is_empty() {
        state.selected = (0..entries.len()).collect();
        state.anchor = Some(0);
    }

    // 批量删除：Delete 键（仅在文件列表自身持焦且无弹窗/模态框时触发）
    let key_del = ui.input(|i| i.key_pressed(egui::Key::Delete)) && list_kbd;
    if key_del && !state.selected.is_empty() {
        let mut idxs: Vec<usize> = state.selected.iter().copied().collect();
        idxs.sort_unstable();
        let items: Vec<(String, bool, String)> = idxs
            .iter()
            .filter_map(|&k| {
                entries
                    .get(k)
                    .map(|e| (join_path(cwd, &e.name), e.is_dir, e.name.clone()))
            })
            .collect();
        if !items.is_empty() {
            state.dialog = Some(Dialog::ConfirmDelete { items });
        }
    }

    // 兜底：拖放释放在列表空白处（无任何行接收）-> 移入当前目录。
    // 必须在表格渲染之后再取载荷，否则 bg 会抢在文件夹行之前把载荷取走。
    if drop_move.is_none() {
        if let Some(payload) = bg.dnd_release_payload::<DragPaths>() {
            let srcs = valid_move_srcs(&payload.0, cwd);
            if !srcs.is_empty() {
                drop_move = Some((srcs, cwd.to_string()));
            }
        }
    }

    // 拖拽移动：释放到某文件夹后发起远端 mv，并记录撤销。
    if let Some((srcs, dest_dir)) = drop_move {
        // 按源项各自父目录乐观移除（无论 dest_dir 是否等于当前 cwd：弹簧跳转后 cwd 已变成 dest_dir，
        // 仍必须把源父目录缓存里的旧项清掉），并失效被移动目录的旧子树缓存。
        let moved: std::collections::HashSet<String> = srcs.iter().cloned().collect();
        let src_parents: std::collections::HashSet<String> =
            srcs.iter().map(|s| parent_of(s)).collect();
        for sp in src_parents {
            if let Some(list) = state.listings.get_mut(&sp) {
                list.retain(|e| !moved.contains(&join_path(&sp, &e.name)));
            }
        }
        for s in &srcs {
            state.evict_cache_subtree(s, true);
        }
        state.touch_listings();
        // 撤销栈只在「覆盖」策略下敢记。MoveRecord 的假设是「目标目录里那个同名项就是我们
        // 刚移过去的」，而在跳过/重命名下那个同名项恰恰**是目标目录原有的文件**：跳过时我们
        // 根本没移过去，重命名时我们落成了 `名 (1)`。照记的话，一次 Ctrl+Z 会把用户目标目录里
        // 那个原有文件挪走——这是实打实的数据事故，宁可这两种策略下不提供撤销。
        //
        // 乐观移除照做不误：重命名下项目确实离开了源目录；只有跳过时留在原处，worker 那边
        // 检测到有跳过就会补刷一次源目录，把它们放回列表（见 ssh/mod.rs 的 CopyMove 分支）。
        if matches!(
            state.conflict_policy,
            crate::proto::ConflictPolicy::Overwrite
        ) {
            state.record_move(srcs.clone(), dest_dir.clone());
        }
        actions.push(FileAction::Move { srcs, dest_dir });
        state.selected.clear();
        state.anchor = None;
    }

    // Ctrl+Z 撤销最近一次拖拽移动：把目标目录里的项移回原父目录，并在状态栏提示撤销了什么。
    // 仅在无文本框聚焦 / 无对话框 / 非重命名时触发，避免抢占输入框自身的撤销。
    let undo_key = ui.input(|i| {
        i.key_pressed(egui::Key::Z)
            && (i.modifiers.command || i.modifiers.ctrl)
            && !i.modifiers.shift
    });
    if undo_key && list_kbd {
        // 不直接执行：弹确认框，明确告知撤销的是「哪些文件、从哪移回哪」，用户确认后才执行。
        // 仅取栈顶预览（不出栈），真正出栈与反向 mv 在用户点「撤销」后于 dialogs() 中进行。
        if let Some(rec) = state.move_undo.last() {
            let orig_parent = parent_of(&rec.original[0]);
            let names: Vec<&str> = rec.original.iter().map(|o| basename(o)).collect();
            let what = if names.len() == 1 {
                names[0].to_string()
            } else {
                let shown = names.iter().take(3).cloned().collect::<Vec<_>>().join("、");
                let more = if names.len() > 3 {
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!(" 等 {} 项", names.len()),
                        crate::i18n::Lang::En => format!(" +{} more", names.len() - 3),
                    }
                } else {
                    String::new()
                };
                format!("{shown}{more}")
            };
            state.dialog = Some(Dialog::ConfirmUndoMove {
                what,
                from: rec.dest_dir.clone(),
                to: orig_parent,
            });
        } else {
            // 撤销栈为空：明确告知用户没有可撤销的移动
            actions.push(FileAction::Status(
                crate::i18n::tr("没有可撤销的移动", "Nothing to undo").into(),
            ));
        }
    }
}
