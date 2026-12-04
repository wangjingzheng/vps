//! 侧栏「Claude」区域：账号额度（5 小时 / 本周）+ 这台主机上每个运行中的 claude 会话。

use egui::RichText;

use super::widgets::{meter_row, section};
use crate::i18n::tr;
use crate::proto::{ClaudeInfo, ClaudeWindow};
use crate::theme::Palette;

/// 渲染 Claude 区域。`can_install` 为假（本机标签，worker 不处理安装命令）时不显示安装按钮；
/// 点了按钮把 `install_click` 置真，由 App 下发 `UiCommand::InstallClaudeMonitor`。
pub fn claude_section(
    ui: &mut egui::Ui,
    info: &ClaudeInfo,
    now: u64,
    can_install: bool,
    install_click: &mut bool,
) {
    use egui_phosphor::regular as icon;
    if !section(ui, "claude", icon::SPARKLE, "Claude") {
        return;
    }

    if !info.installed {
        if can_install {
            let resp = ui
                .button(RichText::new(tr("启用 Claude 监控", "Enable Claude monitor")).size(12.0))
                .on_hover_text(tr(
                    "在这台服务器上安装一个 statusline 小脚本，并登记进 ~/.claude/settings.json（会先备份），\n\
                     用来显示 5 小时 / 本周额度、模型与 effort。原有的 statusline 照常显示。",
                    "Installs a small statusline script on this server and registers it in ~/.claude/settings.json (backed up first)\n\
                     to show 5-hour / weekly usage, model and effort. An existing statusline keeps working.",
                ));
            if resp.clicked() {
                *install_click = true;
            }
        }
    } else if let Some(l) = &info.limits {
        limit_row(ui, tr("会话", "5h"), l.five_hour.as_ref(), now);
        limit_row(ui, tr("本周", "Week"), l.seven_day.as_ref(), now);
    } else {
        ui.label(
            RichText::new(tr("等待 Claude 刷新状态 …", "Waiting for Claude to refresh …"))
                .color(Palette::TEXT_DIM)
                .size(11.5),
        );
    }

    for s in &info.sessions {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            let (dot, color) = match s.status.as_str() {
                "busy" => ("●", Palette::ACCENT),
                "waiting" => ("●", Palette::WARN),
                _ => ("○", Palette::TEXT_DIM),
            };
            ui.label(RichText::new(dot).color(color).size(11.0));
            ui.label(RichText::new(truncate(&s.name, 16)).color(Palette::TEXT).size(12.0))
                .on_hover_text(&s.name);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new(status_label(&s.status))
                        .color(Palette::TEXT_DIM)
                        .size(11.0),
                );
                let model = s.model.as_deref().unwrap_or("—");
                let text = match &s.effort {
                    Some(e) => format!("{model} · {e}"),
                    None => model.to_string(),
                };
                ui.label(RichText::new(text).color(Palette::TEXT_DIM).size(11.5));
            });
        });
    }
    ui.add_space(2.0);
}

fn limit_row(ui: &mut egui::Ui, label: &str, w: Option<&ClaudeWindow>, now: u64) {
    let Some(w) = w else { return };
    // 窗口已过重置时刻：旧百分比已不作数，显示 0% + 「已重置」
    let passed = w.resets_at.is_some_and(|t| t <= now);
    let pct = if passed { 0.0 } else { w.used_percent };
    let reset = reset_label(w.resets_at, now);
    let detail = if reset.is_empty() {
        format!("{pct:>3.0}%")
    } else {
        format!("{pct:>3.0}% · {reset}")
    };
    meter_row(ui, label, pct, &detail);
}

/// 重置时间：已过 →「已重置」；24 小时内 → 相对时长；更远 → 本地「MM-DD HH:MM」。
pub fn reset_label(resets_at: Option<u64>, now: u64) -> String {
    let Some(t) = resets_at else {
        return String::new();
    };
    if t <= now {
        return tr("已重置", "reset").into();
    }
    let left = t - now;
    if left < 86_400 {
        let (h, m) = (left / 3600, left % 3600 / 60);
        let span = if h > 0 { format!("{h}h{m:02}m") } else { format!("{m}m") };
        return match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("{span} 后重置"),
            crate::i18n::Lang::En => format!("resets in {span}"),
        };
    }
    // fmt_mtime → `YYYY-MM-DD HH:MM`（本地时区），去掉年份
    let full = crate::ui::file_panel::fmt_mtime(t);
    let short = full.get(5..).unwrap_or(&full);
    match crate::i18n::current() {
        crate::i18n::Lang::Zh => format!("{short} 重置"),
        crate::i18n::Lang::En => format!("resets {short}"),
    }
}

/// Claude 会话文件里的状态 → 显示文字。
pub fn status_label(status: &str) -> &'static str {
    match status {
        "busy" => tr("运行中", "busy"),
        "idle" => tr("空闲", "idle"),
        "waiting" => tr("等待确认", "waiting"),
        _ => "—",
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::{reset_label, status_label};

    const NOW: u64 = 1_795_830_000;

    #[test]
    fn reset_relative() {
        assert_eq!(reset_label(Some(NOW + 2 * 3600 + 13 * 60), NOW), "2h13m 后重置");
        assert_eq!(reset_label(Some(NOW + 9 * 60), NOW), "9m 后重置");
    }

    #[test]
    fn reset_passed() {
        assert_eq!(reset_label(Some(NOW - 1), NOW), "已重置");
    }

    #[test]
    fn reset_unknown_is_empty() {
        assert_eq!(reset_label(None, NOW), "");
    }

    #[test]
    fn reset_far_uses_local_date() {
        // 本地时区不定，只校验形状：`MM-DD HH:MM 重置`
        let s = reset_label(Some(NOW + 3 * 86_400), NOW);
        assert!(s.ends_with(" 重置"), "{s}");
        let date = s.trim_end_matches(" 重置");
        assert_eq!(date.len(), "11-30 08:00".len(), "{s}");
        assert_eq!(&date[2..3], "-", "{s}");
        assert_eq!(&date[8..9], ":", "{s}");
    }

    #[test]
    fn status_map() {
        assert_eq!(status_label("busy"), "运行中");
        assert_eq!(status_label("idle"), "空闲");
        assert_eq!(status_label("waiting"), "等待确认");
        assert_eq!(status_label("whatever"), "—");
    }
}
