use super::super::Editor;
use super::commands::{
    auto_close_for, line_comment, skip_closing_pair, v_delete_line, v_duplicate_line, v_move_line,
    v_toggle_comment,
};
use super::edit::{
    v_apply, v_backspace, v_block_indent, v_complete_accept, v_complete_refresh, v_ctrl_d,
    v_delete_fwd, v_delete_selection, v_delete_word, v_insert, v_move_doc, v_move_edge, v_move_h,
    v_move_v, v_move_word, v_multi_backspace, v_multi_copy, v_multi_delete, v_multi_move,
    v_multi_replace, v_newline_indent, v_redo, v_undo, normalize_paste,
};
use super::geom::{next_char_boundary, v_sel_range};
use super::wrap::v_recompute;
use crate::ui::ime_safe::replace_preedit;

/// 撤销一段**没提交**的组字，把内容恢复到组字前。
///
/// 三个调用点：输入法明确说组字取消（`ImeEvent::Disabled`）、编辑器失焦、以及「收到裸文本
/// 输入却没有任何 Ime 事件」。后两个是**自愈**用的：输入法进程半路没了（fcitx 崩溃/重启、
/// 远程桌面会话切换）时 `Disabled` 永远不会来，组字区间就一直挂着——屏幕上留着一截没提交
/// 的拼音，而下一次组字还会拿这个陈旧区间去 `replace_preedit`，替到别的地方去。
/// （区间本身落在多字节字符中间也不会 panic，那由 `ui::ime_safe` 兜住；这里管的是
/// 「内容被改到不该改的位置」。）
///
/// 没有组字在进行时是无操作，可以随便调。
pub(in crate::ui::editor) fn v_cancel_preedit(ed: &mut Editor) {
    let Some(r) = ed.vime_preedit.take() else {
        return;
    };
    ed.vcaret = replace_preedit(&mut ed.content, r, "").0;
    ed.vsel = None;
    ed.msel = std::mem::take(&mut ed.ime_msel); // 组字开始时收起的多选原样放回
    // 内容恢复到组字前，可能恰好回到保存点上——全量重算 dirty
    ed.recompute_dirty();
    v_recompute(ed);
}

/// 输入法组字（预编辑）文本更新。
pub(super) fn v_preedit(ed: &mut Editor, t: &str) {
    // 没有组字在进行、来的又是空组字：什么都不该发生（尤其不该把选区删掉）
    if t.is_empty() && ed.vime_preedit.is_none() {
        return;
    }
    // 组字文本是临时的：直接改 content、不入撤销栈。
    // 但组字**开始时**若有选区，被替换掉的原文是一次真实的删除，必须作为正式编辑进撤销栈：
    // 悄悄抹掉的话，栈里更早的操作偏移全部错位（再撤销就越界 panic 或改错位置），而且
    // 取消组字后那段原文再也找不回来。
    let r = match ed.vime_preedit.take() {
        Some(r) => r,
        // 多光标：组字只在主光标处显示，各选区原样留到提交时一并替换。区间先收起来——
        // 组字文本会让它们暂时对不上内容，不能留在 msel 里被绘制/编辑拿去用。
        None if !ed.msel.is_empty() => {
            ed.ime_msel = std::mem::take(&mut ed.msel);
            (ed.vcaret, ed.vcaret)
        }
        None => {
            if let Some((a, b)) = v_sel_range(ed).filter(|(a, b)| b > a) {
                v_apply(ed, a, b - a, "");
            }
            (ed.vcaret, ed.vcaret)
        }
    };
    // 必须走 replace_preedit 而不是裸 replace_range：撤销/重新加载会在两条
    // Preedit 之间换掉 content，旧区间可能落在多字节字符中间——那是 panic，
    // 不是越界，`.min(len)` 挡不住。
    let (s, end) = replace_preedit(&mut ed.content, r, t);
    ed.vcaret = end;
    ed.vsel = None;
    ed.msel.clear();
    if t.is_empty() {
        // 组字被删空：内容已回到组字前，可能正好在保存点上；收起的多选也原样放回
        ed.vime_preedit = None;
        ed.msel = std::mem::take(&mut ed.ime_msel);
        ed.recompute_dirty();
    } else {
        ed.vime_preedit = Some((s, end));
        ed.dirty_flag = true; // 组字内容已上屏
    }
    v_recompute(ed);
}

/// 输入法提交：撤掉组字文本，再把提交的文字作为一次正式编辑插入。
pub(super) fn v_ime_commit(ed: &mut Editor, t: &str) {
    if let Some(r) = ed.vime_preedit.take() {
        ed.vcaret = replace_preedit(&mut ed.content, r, "").0;
        ed.vsel = None;
        v_recompute(ed);
    }
    // 组字开始时收起的多选：组字文本已撤掉，区间重新对得上内容了
    if !ed.ime_msel.is_empty() {
        ed.msel = std::mem::take(&mut ed.ime_msel);
    }
    // 多光标模式：英文/输入法提交也要作用到全部光标（系统输入法激活后字母走 Commit 而非 Text）
    if ed.msel.is_empty() {
        v_insert(ed, t);
    } else {
        v_multi_replace(ed, t);
    }
}

pub(super) fn handle_input(
    ui: &mut egui::Ui,
    ed: &mut Editor,
    focused: bool,
    page: isize,
) -> (bool, bool, bool) {
    let mut save = false;
    // ——— 输入（聚焦时）———
    // 视角跟随只看「光标是否真的移动」：按下任意键/输入法每帧都发事件会让旧的 moved 一直为真、
    // 导致不停把视角拉回光标、无法自由滚动。这里记下输入前的光标，处理完输入后用差异判断。
    let prev_caret = ed.vcaret;
    // 自绘 IME（同 egui 路径，绕开 egui Commit 门）：处理组字/提交，并在下方上报 o.ime 激活+定位候选框。
    if focused {
        if ed.is_readonly() {
            // 只读/跟随：IME 绝不能改写缓冲。旧路径在只读门之前无条件跑 IME 并把事件
            // 从流里剔除，导致中文组字/提交绕过只读门、置 dirty。
            v_cancel_preedit(ed);
            ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Ime(_))));
        } else {
            let ime_events: Vec<egui::ImeEvent> = ui.input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| {
                        if let egui::Event::Ime(ev) = e {
                            Some(ev.clone())
                        } else {
                            None
                        }
                    })
                    .collect()
            });
            // 本帧到底有没有输入法事件——下面的「组字状态自愈」要用。
            let ime_seen = !ime_events.is_empty();
            for ev in ime_events {
                match ev {
                    egui::ImeEvent::Enabled => {}
                    egui::ImeEvent::Preedit(t) => {
                        if t == "\n" || t == "\r" {
                            continue;
                        }
                        v_preedit(ed, &t);
                    }
                    egui::ImeEvent::Commit(t) => {
                        if t == "\n" || t == "\r" {
                            continue;
                        }
                        v_ime_commit(ed, &t);
                    }
                    egui::ImeEvent::Disabled => v_cancel_preedit(ed),
                }
            }
            // 已自绘处理，移除 Ime 事件，避免主循环重复处理
            ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Ime(_))));
            // 组字状态自愈（信号二）：本帧收到了普通文本输入，却一条 Ime 事件都没有。
            // XIM 组字期间按键会被输入法过滤掉，能收到裸 `Text` 就说明组字已经不在了——
            // 输入法多半是半路没了（fcitx 崩溃/重启、远程桌面会话切换），`Disabled` 永远不会来。
            if !ime_seen && ed.vime_preedit.is_some() {
                let typed_plain =
                    ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Text(_))));
                if typed_plain {
                    v_cancel_preedit(ed);
                }
            }
        } // !readonly
    }
    if !focused {
        ed.complete = None; // 失焦关闭补全弹窗
                            // 组字状态自愈（信号一）：失焦时把没提交的组字撤掉。不撤的话，用户去重启了输入法
                            // 再点回来，屏幕上还留着上次那截没提交的拼音，而且 `vime_preedit` 里那个陈旧区间
                            // 会被下一次组字拿去替换——替到别的地方，看起来就是「输入法一抽风编辑器就乱」。
        v_cancel_preedit(ed);
    }
    let mut typed = false; // 本帧是否有字符输入（补全触发 + 光标闪烁重置）
    if focused {
        let vver0 = ed.vver;
        let caret0 = ed.vcaret;
        let events = ui.input(|i| i.events.clone());
        for ev in events {
            // 补全弹窗打开时优先消费导航键：↑↓ 选择、Enter/Tab 接受、Esc 关闭
            if ed.complete.is_some() {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = &ev
                {
                    let n = ed
                        .complete
                        .as_ref()
                        .map(|(v, _, _)| v.len())
                        .unwrap_or(0)
                        .max(1);
                    match key {
                        egui::Key::ArrowDown if !modifiers.any() => {
                            if let Some((_, sel, _)) = &mut ed.complete {
                                *sel = (*sel + 1) % n;
                            }
                            continue;
                        }
                        egui::Key::ArrowUp if !modifiers.any() => {
                            if let Some((_, sel, _)) = &mut ed.complete {
                                *sel = (*sel + n - 1) % n;
                            }
                            continue;
                        }
                        egui::Key::Enter | egui::Key::Tab if !modifiers.any() => {
                            let sel = ed.complete.as_ref().map(|(_, s, _)| *s).unwrap_or(0);
                            v_complete_accept(ed, sel);
                            continue;
                        }
                        egui::Key::Escape => {
                            ed.complete = None;
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            // 跟随 / 大文件只读：吞掉常规修改输入（导航/复制/查找仍可用）
            if ed.is_readonly() {
                match &ev {
                    egui::Event::Text(_)
                    | egui::Event::Paste(_)
                    | egui::Event::Ime(_)
                    | egui::Event::Cut => continue,
                    egui::Event::Key {
                        key:
                            egui::Key::Backspace | egui::Key::Delete | egui::Key::Enter | egui::Key::Tab,
                        pressed: true,
                        ..
                    } => continue,
                    _ => {}
                }
            }
            if matches!(&ev, egui::Event::Text(t) if !t.is_empty()) {
                typed = true;
            }
            // 多光标模式（msel 非空）：编辑/复制作用于全部选区；移动等其它键退出多选、走常规
            if !ed.msel.is_empty() {
                let mut handled = true;
                match &ev {
                    egui::Event::Text(t) if !t.is_empty() => v_multi_replace(ed, t),
                    egui::Event::Paste(t) if !t.is_empty() => {
                        v_multi_replace(ed, &normalize_paste(t))
                    }
                    egui::Event::Ime(egui::ImeEvent::Commit(t)) if !t.is_empty() => {
                        v_multi_replace(ed, t)
                    }
                    egui::Event::Copy => {
                        let s = v_multi_copy(ed);
                        if !s.is_empty() {
                            ui.ctx().copy_text(s);
                        }
                    }
                    egui::Event::Cut => {
                        let s = v_multi_copy(ed);
                        if !s.is_empty() {
                            ui.ctx().copy_text(s);
                            v_multi_replace(ed, "");
                        }
                    }
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => {
                        let cmd = modifiers.command || modifiers.ctrl;
                        match key {
                            egui::Key::Escape => ed.msel.clear(),
                            egui::Key::Backspace => v_multi_backspace(ed),
                            egui::Key::Delete => v_multi_delete(ed),
                            egui::Key::Enter => v_multi_replace(ed, "\n"),
                            // Shift+Tab 是反缩进，不是「插入一个缩进」；多光标下没有对应操作
                            egui::Key::Tab if modifiers.shift => {}
                            egui::Key::Tab => {
                                let u = ed.indent.unit();
                                v_multi_replace(ed, &u);
                            }
                            egui::Key::D if cmd => v_ctrl_d(ed),
                            egui::Key::ArrowLeft if !cmd => v_multi_move(ed, false),
                            egui::Key::ArrowRight if !cmd => v_multi_move(ed, true),
                            // 纵向导航 / Ctrl+组合键 → 退出多选、走常规处理
                            egui::Key::ArrowUp
                            | egui::Key::ArrowDown
                            | egui::Key::Home
                            | egui::Key::End
                            | egui::Key::PageUp
                            | egui::Key::PageDown
                                if !cmd =>
                            {
                                ed.msel.clear();
                                handled = false;
                            }
                            _ if cmd => {
                                ed.msel.clear();
                                handled = false;
                            }
                            // 普通字母/符号键：会另发 Text 事件做多光标插入，这里不清 msel
                            _ => handled = false,
                        }
                    }
                    _ => handled = false,
                }
                if handled {
                    continue; // 视角跟随由「光标是否移动」统一判断
                }
            }
            match ev {
                egui::Event::Text(t) if !t.is_empty() => {
                    // 已在闭合符前再敲同一闭合符 → 跳过（如 "" 中间再敲 " 移到右侧）
                    if v_sel_range(ed).is_none() && skip_closing_pair(ed, &t) {
                        ed.vcaret = next_char_boundary(&ed.content, ed.vcaret);
                        ed.vgoal_col = None;
                    // 自动补全括号/引号：无选区→插入成对并把光标放中间；有选区→用括号包裹并保留选中
                    } else if let Some(close) = auto_close_for(&t) {
                        if let Some((a, b)) = v_sel_range(ed) {
                            let inner = ed.content[a..b].to_string();
                            v_apply(ed, a, b - a, &format!("{t}{inner}{close}"));
                            ed.vsel = Some(a + t.len());
                            ed.vcaret = a + t.len() + inner.len();
                            ed.vgoal_col = None;
                        } else {
                            v_insert(ed, &format!("{t}{close}"));
                            ed.vcaret -= close.len();
                        }
                    } else {
                        v_insert(ed, &t);
                    }
                }
                egui::Event::Paste(t) if !t.is_empty() => {
                    // 编辑器内部内容统一用 LF（保存时按 tab.eol 换行还原，见
                    // ssh/sftp_write.rs）；粘贴源（尤其 Windows 上的记事本/Office/浏览器）
                    // 几乎总是 CRLF，不归一化会让裸 \r 混进 content，读起来正常但保存后
                    // 文件里带杂散 \r，且后续每次比对内容是否变化都会被这些字符干扰。
                    v_insert(ed, &normalize_paste(&t));
                }
                egui::Event::Ime(egui::ImeEvent::Commit(t)) if !t.is_empty() => v_insert(ed, &t),
                egui::Event::Copy => {
                    if let Some(s) = v_sel_range(ed).map(|(a, b)| ed.content[a..b].to_string()) {
                        ui.ctx().copy_text(s);
                    }
                }
                egui::Event::Cut => {
                    if let Some(s) = v_sel_range(ed).map(|(a, b)| ed.content[a..b].to_string()) {
                        ui.ctx().copy_text(s);
                        v_delete_selection(ed);
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    let cmd = modifiers.command || modifiers.ctrl;
                    match key {
                        egui::Key::S if cmd => {
                            // 保存前撤掉尚未提交的 IME 预编辑文本，避免把临时拼音写进远端文件
                            v_cancel_preedit(ed);
                            save = true;
                        }
                        egui::Key::F if cmd => ed.open_find(),
                        egui::Key::G if cmd => {
                            ed.goto_open = !ed.goto_open;
                            if ed.goto_open {
                                ed.goto_focus = true;
                            }
                        }
                        egui::Key::A if cmd => {
                            ed.vsel = Some(0);
                            ed.vcaret = ed.content.len();
                        }
                        egui::Key::D if cmd => v_ctrl_d(ed),
                        egui::Key::Z if cmd && modifiers.shift => v_redo(ed),
                        egui::Key::Z if cmd => v_undo(ed),
                        egui::Key::Y if cmd => v_redo(ed),
                        egui::Key::Slash if cmd => {
                            if let Some(p) = line_comment(&ed.language) {
                                v_toggle_comment(ed, p);
                            }
                        }
                        egui::Key::K if cmd && modifiers.shift => v_delete_line(ed),
                        egui::Key::Backspace if cmd => v_delete_word(ed, false),
                        egui::Key::Delete if cmd => v_delete_word(ed, true),
                        egui::Key::Backspace => v_backspace(ed),
                        egui::Key::Delete => v_delete_fwd(ed),
                        egui::Key::Enter => v_newline_indent(ed),
                        egui::Key::Tab if modifiers.shift => v_block_indent(ed, false),
                        egui::Key::Tab => {
                            // 选区跨行 → 块缩进；否则插入一个缩进单位
                            if v_sel_range(ed).is_some_and(|(a, b)| ed.content[a..b].contains('\n'))
                            {
                                v_block_indent(ed, true);
                            } else {
                                let u = ed.indent.unit();
                                v_insert(ed, &u);
                            }
                        }
                        egui::Key::ArrowUp if modifiers.alt && modifiers.shift => {
                            v_duplicate_line(ed, false)
                        }
                        egui::Key::ArrowDown if modifiers.alt && modifiers.shift => {
                            v_duplicate_line(ed, true)
                        }
                        egui::Key::ArrowUp if modifiers.alt => v_move_line(ed, true),
                        egui::Key::ArrowDown if modifiers.alt => v_move_line(ed, false),
                        egui::Key::ArrowLeft if cmd => v_move_word(ed, false, modifiers.shift),
                        egui::Key::ArrowRight if cmd => v_move_word(ed, true, modifiers.shift),
                        egui::Key::ArrowLeft => v_move_h(ed, false, modifiers.shift),
                        egui::Key::ArrowRight => v_move_h(ed, true, modifiers.shift),
                        egui::Key::ArrowUp => v_move_v(ed, -1, modifiers.shift),
                        egui::Key::ArrowDown => v_move_v(ed, 1, modifiers.shift),
                        egui::Key::Home if cmd => v_move_doc(ed, false, modifiers.shift),
                        egui::Key::End if cmd => v_move_doc(ed, true, modifiers.shift),
                        egui::Key::Home => v_move_edge(ed, false, modifiers.shift),
                        egui::Key::End => v_move_edge(ed, true, modifiers.shift),
                        egui::Key::PageUp => v_move_v(ed, -page, modifiers.shift),
                        egui::Key::PageDown => v_move_v(ed, page, modifiers.shift),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        ed.vcaret = ed.vcaret.min(ed.content.len());
        // 补全触发/维护：有字符输入 →（重新）打开；其它编辑（如退格）→ 按新前缀刷新；
        // 纯光标移动 → 关闭（避免弹窗脱离输入上下文）
        if !ed.msel.is_empty() {
            // 多光标下不弹补全：接受补全走的是单光标插入，只会补一处、其余光标错位
            ed.complete = None;
        } else if typed || (ed.complete.is_some() && ed.vver != vver0) {
            v_complete_refresh(ed);
        } else if ed.complete.is_some() && ed.vcaret != caret0 {
            ed.complete = None;
        }
    }
    // 真正判断光标是否移动（仅此情况才让视角跟随；无移动时自由滚动、绝不拉回）
    let moved = ed.vcaret != prev_caret;
    // 光标移动或输入时重置闪烁相位，使光标立即显示
    if focused && (moved || typed) {
        ed.caret_blink_at = ui.input(|i| i.time);
    }
    (save, moved, typed)
}

#[cfg(test)]
mod preedit_healing_tests {
    use super::*;

    /// `v_cancel_preedit` 是「输入法半路没了」的自愈原语：把没提交的组字从内容里撤掉，
    /// 回到组字前的样子。三个调用点——`Ime(Disabled)`、编辑器失焦、收到裸文本却没有任何
    /// Ime 事件——后两个正是为了 fcitx 崩溃/重启时 `Disabled` 永远不来的那种情况。
    #[test]
    fn cancelling_an_unfinished_composition_restores_the_buffer() {
        let mut ed = Editor::new("/tmp/a.txt".into(), "前缀后缀".into());
        ed.set_meta("UTF-8".into(), crate::proto::Eol::Lf, 1);
        super::super::wrap::v_recompute(&mut ed);
        // 模拟组字已上屏："前缀" 之后插了一截拼音
        let at = "前缀".len();
        let (s, e) = crate::ui::ime_safe::replace_preedit(&mut ed.content, (at, at), "zhong");
        ed.vime_preedit = Some((s, e));
        ed.vcaret = e;
        assert_eq!(ed.content, "前缀zhong后缀");

        v_cancel_preedit(&mut ed);
        assert_eq!(ed.content, "前缀后缀", "没提交的组字没有被撤掉");
        assert!(ed.vime_preedit.is_none(), "组字区间必须一并清掉");
        assert_eq!(ed.vcaret, at, "光标应回到组字起点");
    }

    /// 没有组字在进行时必须是无操作——三个调用点里有两个是无条件调的（失焦每帧都会走到）。
    #[test]
    fn cancelling_without_a_composition_is_a_no_op() {
        let mut ed = Editor::new("/tmp/a.txt".into(), "hello".into());
        ed.set_meta("UTF-8".into(), crate::proto::Eol::Lf, 1);
        super::super::wrap::v_recompute(&mut ed);
        ed.vcaret = 5;
        v_cancel_preedit(&mut ed);
        assert_eq!(ed.content, "hello");
        assert_eq!(ed.vcaret, 5, "无组字时不该动光标");
    }

    /// 组字区间**陈旧**（缓冲区在两条 Ime 事件之间被撤销/重载换掉，区间落在多字节字符
    /// 中间）时，自愈也不能 panic——它走的是 `ime_safe::replace_preedit`，那里负责吸附。
    #[test]
    fn cancelling_a_stale_range_does_not_panic() {
        let mut ed = Editor::new("/tmp/a.txt".into(), "中文".into());
        ed.set_meta("UTF-8".into(), crate::proto::Eol::Lf, 1);
        super::super::wrap::v_recompute(&mut ed);
        ed.vime_preedit = Some((5, 999)); // 5 落在「文」中间，999 越界
        v_cancel_preedit(&mut ed);
        assert!(ed.vime_preedit.is_none());
        assert!(ed.content.is_char_boundary(ed.vcaret));
    }

    /// 带选区开始组字：被替换掉的原文必须能撤销回来，而且撤销栈不能和内容错位。
    ///
    /// 原先组字直接把选区从 content 里抹掉、不留任何撤销记录：栈里更早的操作偏移从此全错，
    /// 再按 Ctrl+Z 就是拿旧偏移去 `replace_range`——越界即 panic，连带丢掉所有未保存内容；
    /// 不越界则是悄悄改错位置。
    #[test]
    fn composing_over_a_selection_keeps_the_undo_stack_consistent() {
        use super::super::edit::{v_insert, v_undo};
        let mut ed = Editor::new("/tmp/a.txt".into(), String::new());
        super::super::wrap::v_recompute(&mut ed);
        v_insert(&mut ed, "hello world");
        ed.vsel = Some(6);
        ed.vcaret = 11; // 选中 "world"
        v_preedit(&mut ed, "shijie");
        v_ime_commit(&mut ed, "世界");
        assert_eq!(ed.content, "hello 世界");
        // 一路撤销到底：不能 panic，且必须经过「原文还在」的状态、最终回到空文件
        let mut seen = vec![ed.content.clone()];
        for _ in 0..8 {
            v_undo(&mut ed);
            seen.push(ed.content.clone());
        }
        assert!(seen.contains(&"hello world".to_string()), "被组字覆盖的原文撤销不回来：{seen:?}");
        assert_eq!(ed.content, "");
    }

    /// 带选区开始组字后又取消：选中的原文不能就此消失（至少能 Ctrl+Z 找回）。
    #[test]
    fn cancelling_a_composition_over_a_selection_does_not_lose_the_text() {
        use super::super::edit::v_undo;
        let mut ed = Editor::new("/tmp/a.txt".into(), "hello world".into());
        super::super::wrap::v_recompute(&mut ed);
        ed.vsel = Some(6);
        ed.vcaret = 11;
        v_preedit(&mut ed, "sh");
        v_cancel_preedit(&mut ed);
        if ed.content != "hello world" {
            v_undo(&mut ed);
        }
        assert_eq!(ed.content, "hello world");
    }

    /// 只读（大文件只读 / 跟随）是「内容不许变」，不是「某几个键不许按」。原先的只读门只吞
    /// 文本/退格/回车等几类事件，Ctrl+Z、删行、注释切换、行移动，以及右键菜单和查找替换
    /// 都能照改不误。门设在所有修改的必经之路上才封得住。
    #[test]
    fn readonly_blocks_every_mutation_path() {
        use super::super::commands::{v_delete_line, v_duplicate_line, v_move_line, v_toggle_comment};
        use super::super::edit::{v_apply, v_block_indent, v_insert, v_redo, v_undo};
        let mut ed = Editor::new("/tmp/a.rs".into(), "fn a() {}\nfn b() {}\n".into());
        super::super::wrap::v_recompute(&mut ed);
        v_insert(&mut ed, "x"); // 撤销栈里留一条
        v_undo(&mut ed); // 重做栈里也留一条
        v_insert(&mut ed, "y");
        let before = ed.content.clone();
        let dirty = ed.dirty();
        ed.readonly = true;
        v_undo(&mut ed);
        v_redo(&mut ed);
        v_delete_line(&mut ed);
        v_duplicate_line(&mut ed, true);
        v_move_line(&mut ed, false);
        v_toggle_comment(&mut ed, "//");
        v_block_indent(&mut ed, true);
        v_apply(&mut ed, 0, 2, "zz"); // 右键剪切/粘贴、查找替换最终都落到这里
        assert_eq!(ed.content, before);
        assert_eq!(ed.dirty(), dirty);
        // 跟随模式同理
        ed.readonly = false;
        ed.follow = true;
        v_apply(&mut ed, 0, 2, "zz");
        v_undo(&mut ed);
        assert_eq!(ed.content, before);
    }
}
