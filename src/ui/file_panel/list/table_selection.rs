//! File table click selection rules.

use super::super::super::FilePanelState;

pub(super) fn apply_click_selection(
    state: &mut FilePanelState,
    entry_count: usize,
    clicks: Vec<usize>,
    rclick: Option<usize>,
    mod_ctrl: bool,
    mod_shift: bool,
) {
    // 处理选择（单选 / Ctrl 多选 / Shift 区间）
    for i in clicks {
        if i >= entry_count {
            continue;
        }
        if mod_shift {
            if let Some(a) = state.anchor.filter(|&a| a < entry_count) {
                let (lo, hi) = (a.min(i), a.max(i));
                if !mod_ctrl {
                    state.selected.clear();
                }
                for k in lo..=hi {
                    state.selected.insert(k);
                }
            } else {
                state.selected.insert(i);
                state.anchor = Some(i);
            }
        } else if mod_ctrl {
            if !state.selected.remove(&i) {
                state.selected.insert(i);
            }
            state.anchor = Some(i);
        } else {
            state.selected.clear();
            state.selected.insert(i);
            state.anchor = Some(i);
        }
    }

    // 右键命中不在选区的行 -> 改为只选它（让批量操作对象明确）
    if let Some(i) = rclick {
        if !state.selected.contains(&i) {
            state.selected.clear();
            state.selected.insert(i);
            state.anchor = Some(i);
        }
    }
}
