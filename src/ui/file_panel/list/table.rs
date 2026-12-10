use std::collections::HashSet;

use egui::{RichText, Sense};

use super::super::{
    join_path, open_intent, Dialog, FileAction, FilePanelState, OpenIntent, Renaming, SortKey,
};
use super::helpers::{add_favorite, clip_targets, remove_favorite, spring_navigate, Menu};
use crate::theme::Palette;

#[path = "table_rows.rs"]
mod table_rows;
#[path = "table_selection.rs"]
mod table_selection;
#[path = "table_tail.rs"]
mod table_tail;

/// 文件列表专用键盘焦点 ID（仿 usage.rs 的 `list_focus_id`）：只有用户显式点击文件列表时才
/// 持有焦点，点击其它面板/弹窗/终端或 App 模态框弹出时自动让出，彻底避免无焦点时误抢快捷键。
pub(in crate::ui::file_panel) fn list_focus_id() -> egui::Id {
    egui::Id::new("file_panel_list_focus")
}

/// 排序：目录始终在前，组内按所选键升/降序。
///
/// 主键取 `!is_dir`：`false`(目录) < `true`(文件)，目录因此排在前面。写成 `is_dir` 会整个
/// 反过来，而降序分支的 `dir_end` 又会算成 0 把数组整体翻转、看似"修好"——两处错误互相
/// 抵消，只在切换升降序时露馅（0.17.0 就是这么错的）。别改这个取反。
///
/// `sort_by_cached_key`：小写名每行只算一次（此前比较器内每对比较都算两次）。
pub(in crate::ui::file_panel) fn sort_entries(
    entries: &mut [crate::proto::FileEntry],
    key: SortKey,
    desc: bool,
) {
    match key {
        SortKey::Name => entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase())),
        SortKey::Size => entries.sort_by_key(|e| (!e.is_dir, e.size)),
        SortKey::Mtime => entries.sort_by_key(|e| (!e.is_dir, e.mtime)),
    }
    if desc {
        // 目录分组不受升降影响：逐组反转（保持目录在前、组内反向）
        let dir_end = entries.iter().take_while(|e| e.is_dir).count();
        entries[..dir_end].reverse();
        entries[dir_end..].reverse();
    }
}

pub(super) fn file_table(
    ui: &mut egui::Ui,
    state: &mut FilePanelState,
    has_clip: bool,
    panel_rect: egui::Rect,
    actions: &mut Vec<FileAction>,
) {
    use egui_phosphor::regular as icon;
    let mut paste_here = false;
    let mut spring_target: Option<String> = None;
    let focus_id = list_focus_id();
    // 文件列表持焦时锁住上下方向键：否则 egui 0.34 的空间焦点导航会在按一次 ArrowUp/ArrowDown 后
    // 把焦点挪走（落到上方过滤框或表头），导致后续方向键与 Enter/Delete/Ctrl+A/Ctrl+Z 全失效。
    if ui.memory(|m| m.has_focus(focus_id)) {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                focus_id,
                egui::EventFilter {
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
    }

    // 加载/未缓存提前返回期间若列表原本持焦，保留待补焦标记；若用户期间点了面板外/模态框打开则取消。
    let press_pos = ui.input(|i| {
        if i.pointer.any_pressed() {
            i.pointer.interact_pos()
        } else {
            None
        }
    });
    let clicked_outside = press_pos.is_some_and(|p| {
        !panel_rect.contains(p)
            || ui
                .ctx()
                .layer_id_at(p)
                .is_some_and(|lid| lid != ui.layer_id())
    });
    if state.modal_blocked || clicked_outside {
        state.want_list_focus = false;
    }

    if state.loading.contains(&state.cwd) && !state.listings.contains_key(&state.cwd) {
        if !state.modal_blocked && !clicked_outside && ui.memory(|m| m.has_focus(focus_id)) {
            state.want_list_focus = true;
        }
        // 已重试过（att>1）即视为弱网，给出「网络较慢，正在重试」提示，避免看似卡死无反馈
        let slow = state
            .load_at
            .get(&state.cwd)
            .map(|v| v.1 > 1)
            .unwrap_or(false);
        ui.horizontal(|ui| {
            ui.spinner();
            let msg = if slow {
                crate::i18n::tr("网络较慢，正在重试 …", "Slow network, retrying …")
            } else {
                crate::i18n::tr("加载中 …", "Loading …")
            };
            ui.label(RichText::new(msg).color(Palette::TEXT_DIM));
        });
        return;
    }

    let cwd = state.cwd.clone();
    let favs = state.favorites.clone(); // 供表格内右键菜单判断「已收藏」（state 在表格闭包里已被可变借用）
    let total_count = state.listings.get(&cwd).map(|e| e.len()).unwrap_or(0);

    // 名称过滤行：左侧留边（与操作栏一致）、右侧顶到边
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 12,
            right: 0,
            top: 0,
            bottom: 0,
        })
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(icon::MAGNIFYING_GLASS)
                        .color(Palette::TEXT_DIM)
                        .size(12.0),
                );
                let clear_w = if state.filter.is_empty() { 0.0 } else { 22.0 };
                let filter_id = ui.make_persistent_id("file_panel_filter");
                if ui.memory(|m| m.has_focus(filter_id)) {
                    state.want_list_focus = false;
                }
                let prev_filter = state.filter.clone();
                super::super::ime::ime_apply_events(
                    ui,
                    filter_id,
                    &mut state.filter,
                    &mut state.filter_ime,
                );
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut state.filter)
                        .id(filter_id)
                        .desired_width(ui.available_width() - clear_w - 2.0)
                        .hint_text(crate::i18n::tr("按名称过滤", "Filter by name")),
                );
                if resp.changed() || state.filter != prev_filter {
                    // 过滤变化会改变行索引，清空选择避免错位
                    state.selected.clear();
                    state.anchor = None;
                }
                if !state.filter.is_empty()
                    && ui
                        .add(
                            egui::Button::new(
                                RichText::new(icon::X).size(11.0).color(Palette::TEXT_DIM),
                            )
                            .frame(false),
                        )
                        .on_hover_text(crate::i18n::tr("清除过滤", "Clear"))
                        .clicked()
                {
                    state.filter.clear();
                    state.filter_ime = None;
                    // 清除过滤会改变行索引，同步清空选择避免 Delete/右键误操作其它文件，并将焦点还给文件列表
                    state.selected.clear();
                    state.anchor = None;
                    state.want_list_focus = true;
                    ui.memory_mut(|m| m.request_focus(focus_id));
                }
            });
        });
    ui.add_space(2.0);

    // 排序+过滤后的视图缓存：命中（listing 版本/排序/过滤均未变）时仅一次 Rc clone，
    // 避免每帧全量 clone + sort_by（比较器内每次 to_lowercase 都是一次分配）。
    let gen = state.applied_list_gen.get(&cwd).copied().unwrap_or(0);
    let cache_hit = state.view_cache.as_ref().is_some_and(|c| {
        c.cwd == cwd
            && c.gen == gen
            && c.epoch == state.view_epoch
            && c.sort_key == state.sort_key
            && c.sort_desc == state.sort_desc
            && c.filter == state.filter
    });
    let entries_rc = if cache_hit {
        state.view_cache.as_ref().unwrap().entries.clone()
    } else {
        let mut entries = match state.listings.get(&cwd) {
            Some(e) => e.clone(),
            None => {
                if !state.modal_blocked && !clicked_outside && ui.memory(|m| m.has_focus(focus_id)) {
                    state.want_list_focus = true;
                }
                return;
            }
        };
        sort_entries(&mut entries, state.sort_key, state.sort_desc);
        // 应用名称过滤
        if !state.filter.trim().is_empty() {
            let f = state.filter.to_lowercase();
            entries.retain(|e| e.name.to_lowercase().contains(&f));
        }
        let rc = std::rc::Rc::new(entries);
        state.view_cache = Some(super::super::ViewCache {
            cwd: cwd.clone(),
            gen,
            epoch: state.view_epoch,
            sort_key: state.sort_key,
            sort_desc: state.sort_desc,
            filter: state.filter.clone(),
            entries: rc.clone(),
        });
        rc
    };
    let entries: &Vec<crate::proto::FileEntry> = &entries_rc;
    // 过滤后无匹配的提示（在渲染前提示，列表本体为空）
    if entries.is_empty() && !state.filter.trim().is_empty() {
        ui.add_space(8.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new(match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("无匹配（共 {total_count} 项）"),
                    crate::i18n::Lang::En => format!("No match ({total_count} items)"),
                })
                .color(Palette::TEXT_DIM)
                .size(12.0),
            );
        });
    }
    // 预取：进入目录后顺带请求各「直接子文件夹」的列表，点进下一级时即时显示（命中缓存）。
    // 每个子目录只在未缓存且未加载时请求一次；上限避免极端目录发起过多请求。
    {
        let mut prefetched = 0;
        for e in entries.iter().filter(|e| e.is_dir && !e.is_link) {
            if prefetched >= 64 {
                break;
            }
            let sub = join_path(&cwd, &e.name);
            if !state.listings.contains_key(&sub) && !state.loading.contains(&sub) {
                state.loading.insert(sub.clone());
                actions.push(FileAction::List(sub));
                prefetched += 1;
            }
        }
    }

    // 上传成功后选中所传文件：当前目录刷新出新列表时，按文件名定位行号并选中（命中后才清空，
    // 以兼容「刷新尚未到达、文件暂未出现」的情形；若已被当前过滤词隐藏但实际已在目录中，也清空
    // pending_select，避免稍后清过滤时意外劫持用户选区）。
    if let Some(names) = state
        .pending_select
        .as_ref()
        .filter(|(d, _)| *d == cwd)
        .map(|(_, n)| n.clone())
    {
        let sel: HashSet<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| names.contains(&e.name))
            .map(|(i, _)| i)
            .collect();
        if !sel.is_empty() {
            state.anchor = sel.iter().min().copied();
            state.selected = sel;
            state.pending_select = None;
        } else if state
            .listings
            .get(&cwd)
            .is_some_and(|all| all.iter().any(|e| names.contains(&e.name)))
        {
            state.pending_select = None;
        }
    }

    let mut navigate: Option<String> = None;
    let mut sort_click: Option<SortKey> = None;
    let mut menu: Vec<Menu> = Vec::new();
    let mut clicks: Vec<usize> = Vec::new(); // 本帧被点击的行
    let mut rclick: Option<usize> = None; // 本帧被右键的行
    let mut open_file: Option<String> = None; // 双击文本文件
    let mut open_image: Option<String> = None; // 双击图片文件
    let mut open_pdf: Option<String> = None; // 双击 PDF 文件
    let mut open_docx: Option<String> = None; // 双击 Word(docx) 文件
    let mut confirm_open: Option<(String, u64)> = None; // 大文本文件待确认
    let mut confirm_text: Option<(String, u64)> = None; // 非文本后缀，待确认是否强开
    let mut rename_commit: Option<(String, String)> = None;
    let mut cancel_rename = false;
    let mut drop_move: Option<(Vec<String>, String)> = None; // 拖拽释放到某文件夹 -> (srcs, dest_dir)
    let mut broken_link = false; // 双击断链 -> 表后统一提示
    let now = ui.input(|i| i.time);
    let (mod_ctrl, mod_shift) =
        ui.input(|i| (i.modifiers.command || i.modifiers.ctrl, i.modifiers.shift));

    // 空白区域右键 -> 新建文件/目录（仅覆盖列表区域，避免遮挡上方路径栏）；
    // 同时以 `list_focus_id()` 作为文件列表的键盘焦点宿主。
    let bg = ui.interact(
        ui.available_rect_before_wrap(),
        focus_id,
        Sense::click(),
    );
    // App 模态框打开或点击落在整个文件面板外/上层浮窗时，释放列表焦点，避免误吃终端/其它面板快捷键；
    // 点击落在文件面板内部（目录树/工具栏/面包屑/表头等）则保留列表焦点（若是输入框由 egui 自然切走焦点）。
    // 注意：绝不能在 `ui.input(...)` 闭包内调用 `ui.ctx().layer_id_at(...)`——egui 0.34 中
    // `Context::input` 持写锁而 `layer_id_at`（经 `memory`）取读锁，嵌套调用会直接自死锁！
    if state.want_list_focus {
        state.want_list_focus = false;
        let filter_id = ui.make_persistent_id("file_panel_filter");
        if !state.modal_blocked
            && !clicked_outside
            && state.dialog.is_none()
            && state.renaming.is_none()
            && state.path_edit.is_none()
            && !ui.memory(|m| m.has_focus(filter_id))
        {
            ui.memory_mut(|m| m.request_focus(focus_id));
        }
    }
    if ui.memory(|m| m.has_focus(focus_id)) && (state.modal_blocked || clicked_outside) {
        ui.memory_mut(|m| m.surrender_focus(focus_id));
    }
    // 点击/右键列表空白 → 夺取文件列表焦点（用 clicked_by(Primary) 而非 clicked()，避免 Enter/Space 触发 egui 伪点击）。
    if bg.clicked_by(egui::PointerButton::Primary) || bg.secondary_clicked() {
        ui.memory_mut(|m| m.request_focus(focus_id));
    }
    // 注意：bg 几何上覆盖整个列表，dnd_release_payload 用 contains_pointer 判定并「取走」载荷，
    // 若在此处先检查会把本应落到文件夹行的拖放抢走。故放到表格之后、仅当无行接收时再兜底。
    let mut bg_new_dir = false;
    let mut bg_new_file = false;
    let mut bg_upload = false;
    let mut bg_cd = false;
    let mut bg_fav: Option<bool> = None; // Some(true)=添加收藏，Some(false)=取消收藏
    let mut bg_refresh = false;
    let mut bg_usage = false;
    bg.context_menu(|ui| {
        if !state.cwd.is_empty()
            && ui
                .button(format!(
                    "{}  {}",
                    icon::ARROW_CLOCKWISE,
                    crate::i18n::tr("刷新", "Refresh")
                ))
                .clicked()
        {
            bg_refresh = true;
            ui.close();
        }
        if ui
            .button(format!(
                "{}  {}",
                icon::FOLDER_PLUS,
                crate::i18n::tr("新建文件夹", "New folder")
            ))
            .clicked()
        {
            bg_new_dir = true;
            ui.close();
        }
        if ui
            .button(format!(
                "{}  {}",
                icon::FILE_PLUS,
                crate::i18n::tr("新建文件", "New file")
            ))
            .clicked()
        {
            bg_new_file = true;
            ui.close();
        }
        if ui
            .button(format!(
                "{}  {}",
                icon::UPLOAD_SIMPLE,
                crate::i18n::tr("上传文件", "Upload")
            ))
            .clicked()
        {
            bg_upload = true;
            ui.close();
        }
        if has_clip {
            ui.separator();
            if ui
                .button(format!(
                    "{}  {}",
                    icon::CLIPBOARD_TEXT,
                    crate::i18n::tr("粘贴到此目录", "Paste here")
                ))
                .clicked()
            {
                paste_here = true;
                ui.close();
            }
        }
        if !state.cwd.is_empty() {
            ui.separator();
            let faved = state.favorites.iter().any(|f| f == &state.cwd);
            let lbl = if faved {
                format!(
                    "★  {}",
                    crate::i18n::tr("取消收藏当前目录", "Remove bookmark")
                )
            } else {
                format!(
                    "☆  {}",
                    crate::i18n::tr("收藏当前目录", "Bookmark current dir")
                )
            };
            if ui.button(lbl).clicked() {
                bg_fav = Some(!faved);
                ui.close();
            }
            if ui
                .button(format!(
                    "{}  {}",
                    icon::CHART_PIE,
                    crate::i18n::tr("占用分析", "Disk usage")
                ))
                .clicked()
            {
                bg_usage = true;
                ui.close();
            }
            if ui
                .button(format!(
                    "{}  {}",
                    icon::TERMINAL_WINDOW,
                    crate::i18n::tr("在终端打开当前目录", "Open current dir in terminal")
                ))
                .clicked()
            {
                bg_cd = true;
                ui.close();
            }
        }
    });
    let mut restore_focus = false;
    match bg_fav {
        Some(true) => {
            add_favorite(state, state.cwd.clone());
            restore_focus = true;
        }
        Some(false) => {
            remove_favorite(state, state.cwd.clone());
            restore_focus = true;
        }
        None => {}
    }
    if bg_refresh && state.refresh_dir(&cwd) {
        actions.push(FileAction::List(cwd.clone()));
        restore_focus = true;
    }
    if bg_usage {
        actions.push(FileAction::OpenUsage);
    }

    // —— 键盘导航：↑/↓ 移动选中行、Enter 打开/进入目录（仅当文件列表自身持焦且无弹窗/模态框时生效）——
    let mut focus_list = false; // 本帧是否有行被点击/右键 → 表外为文件列表夺取键盘焦点
    let mut scroll_to_row: Option<usize> = None;
    let kbd_nav = !state.modal_blocked
        && !egui::Popup::is_any_open(ui.ctx())
        && state.renaming.is_none()
        && state.path_edit.is_none()
        && state.dialog.is_none()
        && ui.ctx().memory(|m| m.has_focus(focus_id));
    if kbd_nav && !entries.is_empty() {
        let n = entries.len();
        let has_sel = !state.selected.is_empty();
        let cur = state
            .anchor
            .filter(|&a| a < n)
            .or_else(|| state.selected.iter().min().copied().filter(|&a| a < n));
        let (down, up, enter) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::Enter),
            )
        });
        if down || up {
            let nc = match cur {
                Some(c) if has_sel => {
                    if down {
                        (c + 1).min(n - 1)
                    } else {
                        c.saturating_sub(1)
                    }
                }
                _ => {
                    if down {
                        0
                    } else {
                        n - 1
                    }
                }
            };
            state.selected.clear();
            state.selected.insert(nc);
            state.anchor = Some(nc);
            scroll_to_row = Some(nc);
        } else if enter && has_sel {
            if let Some(e) = cur.and_then(|c| entries.get(c)) {
                let full = join_path(&cwd, &e.name);
                match open_intent(e, &full) {
                    OpenIntent::Navigate(p) => navigate = Some(p),
                    OpenIntent::Image(p) => open_image = Some(p),
                    OpenIntent::Pdf(p) => open_pdf = Some(p),
                    OpenIntent::Docx(p) => open_docx = Some(p),
                    OpenIntent::ConfirmText(p, sz) => confirm_text = Some((p, sz)),
                    OpenIntent::ConfirmLarge(p, sz) => confirm_open = Some((p, sz)),
                    OpenIntent::Text(p) => open_file = Some(p),
                    OpenIntent::Broken => actions.push(FileAction::Status(
                        crate::i18n::tr("断链：目标不存在", "Broken link: target missing").into(),
                    )),
                }
            }
        }
    }

    table_rows::render_table_rows(
        ui,
        state,
        entries,
        &cwd,
        &favs,
        has_clip,
        scroll_to_row,
        &mut sort_click,
        &mut menu,
        &mut clicks,
        &mut rclick,
        &mut navigate,
        &mut open_file,
        &mut open_image,
        &mut open_pdf,
        &mut open_docx,
        &mut confirm_open,
        &mut confirm_text,
        &mut rename_commit,
        &mut cancel_rename,
        &mut drop_move,
        &mut broken_link,
        &mut spring_target,
        &mut focus_list,
        now,
        mod_ctrl,
        mod_shift,
    );

    // 表头点击排序：同列切升/降；换列时按列性质选默认方向——
    // 大小/修改时间首次点击用降序（先看最大/最新），名称用升序（A→Z）。
    if let Some(k) = sort_click {
        if state.sort_key == k {
            state.sort_desc = !state.sort_desc;
        } else {
            state.sort_key = k;
            state.sort_desc = matches!(k, SortKey::Size | SortKey::Mtime);
        }
        state.selected.clear();
        state.anchor = None;
    }

    // 背景右键新建
    if bg_new_dir {
        state.pending_rename = None;
        state.dialog = Some(Dialog::NewDir {
            name: String::new(),
        });
    }
    if bg_new_file {
        state.pending_rename = None;
        state.dialog = Some(Dialog::NewFile {
            name: String::new(),
        });
    }
    if bg_upload {
        state.pending_rename = None;
        state.dialog = Some(Dialog::Upload {
            local: String::new(),
        });
    }
    if bg_cd {
        actions.push(FileAction::CdTerminal(state.cwd.clone()));
    }
    if !ui.input(|i| i.pointer.any_down()) {
        state.drag_paths.clear();
    }
    // 点击列表空白处（非任何行）：用 clicked_by(Primary) 避免 Enter/Space 的 egui 伪点击清空选区
    if bg.clicked_by(egui::PointerButton::Primary) && !state.selected.is_empty() {
        state.selected.clear();
        state.anchor = None;
        state.pending_rename = None;
    }

    // 延时重命名触发：单击后 0.4s 内无双击则进入重命名。
    // 若期间用户已切到输入框/路径栏/弹窗/终端或模态框打开，立即取消待触发重命名，避免突然弹出编辑框抢焦。
    if let Some((path, t)) = state.pending_rename.clone() {
        let interrupted = state.path_edit.is_some()
            || state.dialog.is_some()
            || state.modal_blocked
            || egui::Popup::is_any_open(ui.ctx())
            || ui
                .ctx()
                .memory(|m| m.focused().is_some_and(|id| id != focus_id));
        if interrupted {
            state.pending_rename = None;
        } else if now - t > 0.40 {
            if let Some(e) = entries.iter().find(|e| join_path(&cwd, &e.name) == path) {
                state.renaming = Some(Renaming {
                    full: path.clone(),
                    buf: e.name.clone(),
                    init: true,
                    ime: None,
                });
            }
            state.pending_rename = None;
        } else {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(450));
        }
    }
    // 提交 / 取消重命名
    if let Some((from, to)) = rename_commit.take() {
        if from != to {
            let new_name = super::super::basename(&to);
            let dup = state
                .listings
                .get(&cwd)
                .is_some_and(|list| list.iter().any(|e| e.name == new_name));
            if dup {
                actions.push(FileAction::Status(
                    crate::i18n::tr(
                        "重命名失败：同名文件或目录已存在",
                        "Rename failed: target name already exists",
                    )
                    .into(),
                ));
            } else {
                state.evict_cache_subtree(&from, true);
                state.evict_cache_subtree(&to, true);
                actions.push(FileAction::Rename { from, to });
            }
        }
        state.renaming = None;
        restore_focus = true;
    } else if cancel_rename {
        state.renaming = None;
        restore_focus = true;
    }
    // 双击断链：目标不存在，提示用户（不进入、不打开）
    if broken_link {
        actions.push(FileAction::Status(
            crate::i18n::tr("断链：目标不存在", "Broken link: target missing").into(),
        ));
    }
    // 双击打开文本文件
    if let Some(p) = open_file {
        actions.push(FileAction::OpenFile {
            path: p,
            force: false,
        });
    }
    // 双击打开图片 / PDF / Word
    if let Some(p) = open_image {
        actions.push(FileAction::OpenImage { path: p });
    }
    if let Some(p) = open_pdf {
        actions.push(FileAction::OpenPdf { path: p });
    }
    if let Some(p) = open_docx {
        actions.push(FileAction::OpenDocx { path: p });
    }
    if let Some((p, size)) = confirm_open {
        state.dialog = Some(Dialog::ConfirmOpenLarge { path: p, size });
    }
    if let Some((p, size)) = confirm_text {
        state.dialog = Some(Dialog::ConfirmOpenAsText { path: p, size });
    }

    table_selection::apply_click_selection(
        state,
        entries.len(),
        clicks,
        rclick,
        mod_ctrl,
        mod_shift,
    );

    // 处理右键菜单结果：下载/复制立即成动作，改权限/重命名/删除打开对话框；非对话框动作完成后恢复列表焦点
    for m in menu {
        match m {
            Menu::Download(idx) => {
                restore_focus = true;
                // 多选时批量下载（文件与文件夹均可，文件夹递归下载）
                let targets: Vec<usize> =
                    if state.selected.contains(&idx) && state.selected.len() > 1 {
                        let mut v: Vec<usize> = state.selected.iter().copied().collect();
                        v.sort_unstable();
                        v
                    } else {
                        vec![idx]
                    };
                for k in targets {
                    if let Some(e) = entries.get(k) {
                        actions.push(FileAction::Download(join_path(&cwd, &e.name)));
                    }
                }
            }
            Menu::CopyPath(p) => {
                restore_focus = true;
                actions.push(FileAction::CopyPath(p));
            }
            Menu::Chmod { path, mode, name } => {
                state.pending_rename = None;
                state.dialog = Some(Dialog::Chmod { path, mode, name });
            }
            Menu::Rename { path, name } => {
                state.pending_rename = None;
                state.dialog = Some(Dialog::Rename { path, name });
            }
            Menu::Delete(idx) => {
                state.pending_rename = None;
                // 多选时批量删除（含文件夹，递归删除）；否则只删右键的那一项
                let targets: Vec<usize> =
                    if state.selected.contains(&idx) && state.selected.len() > 1 {
                        let mut v: Vec<usize> = state.selected.iter().copied().collect();
                        v.sort_unstable();
                        v
                    } else {
                        vec![idx]
                    };
                let items: Vec<(String, bool, String)> = targets
                    .iter()
                    .filter_map(|&k| {
                        entries
                            .get(k)
                            .map(|e| (join_path(&cwd, &e.name), e.is_dir, e.name.clone()))
                    })
                    .collect();
                if !items.is_empty() {
                    state.dialog = Some(Dialog::ConfirmDelete { items });
                }
            }
            Menu::Copy(idx) => {
                restore_focus = true;
                let items = clip_targets(state, entries, &cwd, idx);
                if !items.is_empty() {
                    actions.push(FileAction::ClipCopy { items });
                }
            }
            Menu::Cut(idx) => {
                restore_focus = true;
                let items = clip_targets(state, entries, &cwd, idx);
                if !items.is_empty() {
                    actions.push(FileAction::ClipCut { items });
                }
            }
            Menu::Paste => {
                restore_focus = true;
                paste_here = true;
            }
            Menu::NewDir => {
                state.pending_rename = None;
                state.dialog = Some(Dialog::NewDir {
                    name: String::new(),
                })
            }
            Menu::NewFile => {
                state.pending_rename = None;
                state.dialog = Some(Dialog::NewFile {
                    name: String::new(),
                })
            }
            Menu::CdHere(p) => actions.push(FileAction::CdTerminal(p)),
            Menu::AddFavorite(p) => {
                restore_focus = true;
                add_favorite(state, p);
            }
            Menu::RemoveFavorite(p) => {
                restore_focus = true;
                remove_favorite(state, p);
            }
        }
    }
    if restore_focus && state.dialog.is_none() && !state.modal_blocked {
        ui.memory_mut(|m| m.request_focus(focus_id));
    }

    // 粘贴：工具栏按钮 / 右键菜单触发；具体同机或跨机、是否确认由 App 决定
    if paste_here && has_clip {
        actions.push(FileAction::Paste {
            dest_dir: cwd.clone(),
        });
    }

    table_tail::apply_table_tail_actions(ui, state, actions, entries, &cwd, &bg, drop_move);

    // 弹簧式拖拽导航：在 Up / 文件夹上持续悬停则进入目标目录，并在指针处双闪
    spring_navigate(ui, state, spring_target, actions);

    if let Some(p) = navigate {
        state.cwd = p;
        state.selected.clear();
    }
}
