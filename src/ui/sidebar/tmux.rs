//! 侧栏「tmux 会话」区域：这台主机上 iShell 的持久会话，标出闲置多久，可一键结束。
//! 见 docs/superpowers/specs/2026-12-03-tmux-session-cleanup-design.md。

use egui::RichText;

use super::widgets::section;
use crate::i18n::{current, tr, Lang};
use crate::proto::TmuxSessionInfo;
use crate::theme::Palette;

/// 渲染 tmux 区域（`sessions` 为空时调用方不调用）。`own` 是本标签自己的会话名：标「当前」、不给结束按钮
/// （要结束请关标签）。点「结束」把 `(会话名, 是否有人连着)` 写进 `kill_click`，由 App 弹确认框。
pub fn tmux_section(
    ui: &mut egui::Ui,
    sessions: &[TmuxSessionInfo],
    own: Option<&str>,
    now: u64,
    kill_click: &mut Option<(String, bool)>,
) {
    use egui_phosphor::regular as icon;
    if !section(ui, "tmux", icon::STACK, tr("tmux 会话", "tmux sessions")) {
        return;
    }
    for s in sessions {
        let is_own = own == Some(s.name.as_str());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            let (dot, color) = if s.attached > 0 {
                ("●", Palette::ACCENT)
            } else {
                ("○", Palette::WARN)
            };
            ui.label(RichText::new(dot).color(color).size(11.0));
            let short = s.name.strip_prefix("ishell-").unwrap_or(&s.name);
            ui.label(RichText::new(short).color(Palette::TEXT).size(12.0))
                .on_hover_text(&s.name);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if is_own {
                    ui.label(RichText::new(tr("当前", "this tab")).color(Palette::ACCENT).size(11.0));
                } else if ui
                    .small_button(RichText::new(tr("结束", "End")).color(Palette::DANGER).size(11.0))
                    .clicked()
                {
                    *kill_click = Some((s.name.clone(), s.attached > 0));
                }
                let mut text = idle_label(s.attached, s.activity, now);
                if !s.command.is_empty() {
                    text = format!("{} · {text}", s.command);
                }
                ui.label(RichText::new(text).color(Palette::TEXT_DIM).size(11.0));
            });
        });
    }
    ui.add_space(2.0);
}

/// 「使用中」或「闲置 N 分钟/小时/天」。远端时钟比本机快时按 0 算。
pub fn idle_label(attached: u32, activity: u64, now: u64) -> String {
    if attached > 0 {
        return tr("使用中", "in use").to_string();
    }
    let secs = now.saturating_sub(activity);
    let (n, zh, en) = if secs >= 86400 {
        (secs / 86400, "天", "d")
    } else if secs >= 3600 {
        (secs / 3600, "小时", "h")
    } else {
        (secs / 60, "分钟", "m")
    };
    match (current(), n) {
        (Lang::Zh, 0) => "闲置 <1 分钟".to_string(),
        (Lang::En, 0) => "idle <1m".to_string(),
        (Lang::Zh, n) => format!("闲置 {n} {zh}"),
        (Lang::En, n) => format!("idle {n}{en}"),
    }
}

/// 侧栏结束会话的确认文字；有人连着时必须写明会终止另一个窗口里的程序。
pub fn kill_confirm_text(name: &str, attached: bool) -> String {
    let short = name.strip_prefix("ishell-").unwrap_or(name);
    match (current(), attached) {
        (Lang::Zh, false) => format!("结束 tmux 会话「{short}」？其中运行的程序会被终止。"),
        (Lang::Zh, true) => format!(
            "tmux 会话「{short}」另一个窗口正在使用，结束会终止其中运行的程序（例如 claude）。确定结束？"
        ),
        (Lang::En, false) => format!("End tmux session \"{short}\"? Programs running in it will be terminated."),
        (Lang::En, true) => format!(
            "tmux session \"{short}\" is in use by another window; ending it terminates the programs inside (e.g. claude). End it?"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{idle_label, kill_confirm_text};

    const NOW: u64 = 1_795_830_000;

    #[test]
    fn attached_is_in_use() {
        assert!(idle_label(1, NOW - 99_999, NOW).contains("使用中"));
    }

    #[test]
    fn idle_units() {
        assert_eq!(idle_label(0, NOW - 90, NOW), "闲置 1 分钟");
        assert_eq!(idle_label(0, NOW - 3 * 3600, NOW), "闲置 3 小时");
        assert_eq!(idle_label(0, NOW - (3 * 86400 + 3600), NOW), "闲置 3 天");
        assert_eq!(idle_label(0, NOW - 10, NOW), "闲置 <1 分钟");
        // 远端时钟比本机快：不出现负数
        assert_eq!(idle_label(0, NOW + 50, NOW), "闲置 <1 分钟");
    }

    #[test]
    fn confirm_warns_when_attached() {
        assert!(kill_confirm_text("ishell-a-1", true).contains("正在使用"));
        assert!(!kill_confirm_text("ishell-a-1", false).contains("正在使用"));
        assert!(kill_confirm_text("ishell-a-1", false).contains("a-1"));
    }
}
