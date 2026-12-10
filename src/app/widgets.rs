//! 通用 UI 小部件：可拖拽标签条、扁平按钮、对话框骨架、监控栏右键菜单、关于窗。

use egui::{RichText, Sense};

use crate::theme::Palette;

use super::util::edge_fade;
#[allow(unused_imports)]
use super::view_state::*;

/// 侧栏右键菜单的最小宽度（pt，随 UI 缩放一起放大）。
const MENU_MIN_W: f32 = 190.0;

/// 本 fork（非官方修改版）的仓库：朋友从这里的 Releases 下载更新。
const FORK_REPO_URL: &str = "https://github.com/wangjingzheng/vps";
/// 原版仓库，「关于」里注明出处。
const UPSTREAM_REPO_URL: &str = "https://github.com/wqkx/ishell";

fn fork_releases_url() -> String {
    format!("{FORK_REPO_URL}/releases")
}

pub fn view_context_menu(resp: &egui::Response) {
    resp.context_menu(|ui| {
        // 菜单项不换行，避免较长英文项折行
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        // 此前没设宽度、完全按内容自适应：顶层只有「视图/外观/AI 控制/启动选项」几个短词，
        // 挤出来的菜单又窄又局促。给个下限撑开（终端右键菜单是 170，这里项更长些）。
        ui.set_min_width(MENU_MIN_W);

        // —— 语言 ——
        // 语言留在顶层平铺（不收进「外观」子菜单）：切换语言是最常用的一项，藏进二级菜单
        // 反而比原来更难点。
        ui.label(
            RichText::new(crate::i18n::tr("语言", "Language"))
                .color(Palette::TEXT_DIM)
                .size(11.0),
        );
        crate::i18n::language_menu(ui);
        ui.separator();

        // 其余按主题收进二级子菜单：平铺时这里有近十项 + 内嵌的加减按钮/token 行，
        // 右键一下糊一屏（与终端右键菜单「终端配色」等的做法一致）。
        ui.menu_button(
            format!(
                "{}  {}",
                egui_phosphor::regular::SIDEBAR_SIMPLE,
                crate::i18n::tr("视图", "View")
            ),
            |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                let s_label = if sidebar_collapsed() {
                    crate::i18n::tr("显示系统监控栏", "Show monitor sidebar")
                } else {
                    crate::i18n::tr("隐藏系统监控栏", "Hide monitor sidebar")
                };
                if ui.button(s_label).clicked() {
                    set_sidebar_collapsed(!sidebar_collapsed());
                    ui.close();
                }
                let f_label = if files_collapsed() {
                    crate::i18n::tr("显示文件栏", "Show file panel")
                } else {
                    crate::i18n::tr("隐藏文件栏", "Hide file panel")
                };
                if ui.button(f_label).clicked() {
                    set_files_collapsed(!files_collapsed());
                    ui.close();
                }
            },
        );

        ui.menu_button(
            format!(
                "{}  {}",
                egui_phosphor::regular::PALETTE,
                crate::i18n::tr("外观", "Appearance")
            ),
            |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.label(
                    RichText::new(format!(
                        "{}  {:.0}%",
                        crate::i18n::tr("字体大小", "Font size"),
                        ui_zoom() * 100.0
                    ))
                    .color(Palette::TEXT_DIM)
                    .size(11.0),
                );
                ui.horizontal(|ui| {
                    // +/- 不关闭菜单，便于连续调整；百分比实时更新
                    if ui
                        .button(RichText::new(egui_phosphor::regular::MINUS).size(13.0))
                        .clicked()
                    {
                        set_ui_zoom(ui_zoom() - 0.1);
                    }
                    if ui
                        .button(RichText::new(egui_phosphor::regular::PLUS).size(13.0))
                        .clicked()
                    {
                        set_ui_zoom(ui_zoom() + 0.1);
                    }
                    if ui.button(crate::i18n::tr("复位", "Reset")).clicked() {
                        set_ui_zoom(1.0);
                    }
                });
            },
        );

        ui.menu_button(
            format!(
                "{}  {}",
                egui_phosphor::regular::ROBOT,
                crate::i18n::tr("AI 控制", "AI control")
            ),
            |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                // —— AI 通知 ——
                // 放在 MCP 开关之前：通知与「是否让 AI 控制终端」互不依赖（BEL/OSC 9 是
                // 终端里的程序自己发的，不经 MCP），所以不该藏在 mcp_on 之后。
                use crate::store::AiNotifyMode;
                let mode = crate::store::load_ai_notify_mode();
                ui.label(
                    RichText::new(crate::i18n::tr("AI 通知", "AI alerts"))
                        .color(Palette::TEXT_DIM)
                        .size(11.0),
                );
                for (m, zh, en, tip_zh, tip_en) in [
                    (
                        AiNotifyMode::NeedsInput,
                        "仅需要我处理时",
                        "Only when it needs me",
                        "AI 在等你确认/输入时才提醒。「任务完成」那类每轮都来的提醒会被过滤掉。\n\
                         裸响铃（BEL）任何档位下都不提醒：它和补全失败、readline 报错是同一个\
                         字节，分不出类别，用它当判据必然误报。要准确分档请用终端右键的\
                         「配置 AI 完成通知」装一次 hook。第三方主动发的 OSC 通知照常提醒。",
                        "Alert only when the AI is waiting on you. Per-turn \"task done\" \
                         notices are filtered out.\n\
                         A bare bell (BEL) never alerts, in any mode: it is the same byte as a \
                         failed completion or a readline error, so it cannot be classified and \
                         always misfires. For accurate classification install the hook via the \
                         terminal context menu. Third-party OSC notifications still alert.",
                    ),
                    (
                        AiNotifyMode::All,
                        "含任务完成",
                        "Incl. task done",
                        "「需要确认」和「任务完成」都提醒。裸响铃仍然不提醒（见上一档说明）。",
                        "Alert on both \"needs you\" and \"task done\". A bare bell still never \
                         alerts (see the mode above).",
                    ),
                    (
                        AiNotifyMode::Off,
                        "关闭",
                        "Off",
                        "完全不提醒（浮层和系统通知都不出现）。",
                        "No alerts at all (neither the overlay card nor system notifications).",
                    ),
                ] {
                    if ui
                        .selectable_label(mode == m, crate::i18n::tr(zh, en))
                        .on_hover_text(crate::i18n::tr(tip_zh, tip_en))
                        .clicked()
                    {
                        crate::store::save_ai_notify_mode(m);
                        ui.close();
                    }
                }
                ui.separator();

                let mut mcp_on = crate::store::load_mcp_consent();
                if ui
                    .checkbox(
                        &mut mcp_on,
                        crate::i18n::tr(
                            "允许 AI 通过 MCP 控制终端（关闭立即生效）",
                            "Allow AI to control terminal via MCP (off takes effect now)",
                        ),
                    )
                    .on_hover_text(crate::i18n::tr(
                        "让 AI（Claude Code 等）驱动已打开的真实终端：跑命令、读输出、读写文件。\n\
                         · 不开任何网络端口：连到服务器的终端经 SSH 反向转发——只对信任的服务器开启；\
                         「本机」终端用本机 Unix socket（0600，Windows 上没有）\n\
                         · 多机共用一台 AI 服务器时：只有在你这台 iShell 的终端里启动的 AI 才连得上\
                         你的 iShell（连上时会给该终端的登录 shell 登记），别人的 AI 碰不到它\n\
                         · 关闭后立刻拒绝新的 MCP 操作，此后新连的服务器也不再登记（重新打开后要\
                         重连才能用）；若本次启动时开关已开，再打开即恢复，不必重启\n\
                         · 若启动时开关是关的，打开后需要重启 iShell 才会生效",
                        "Let AI (Claude Code, …) drive open terminals: run commands, read output, \
                         read/write files.\n\
                         · No network port is opened: terminals on a server go through an SSH \
                         reverse forward — enable only for servers you trust; “local” terminals use \
                         a local Unix socket (mode 0600; none on Windows)\n\
                         · Sharing one AI server: only an AI started inside one of YOUR iShell \
                         terminals can reach your iShell (it registers each terminal's login shell \
                         when it connects); anyone else's AI cannot touch it\n\
                         · Turning off refuses new MCP ops immediately and stops registering servers \
                         you connect to afterwards (reconnect them after turning it back on); if the \
                         switch was on at startup, turning it back on resumes without restart\n\
                         · If it was off at startup, turning it on needs an iShell restart to take effect",
                    ))
                    .clicked()
                {
                    crate::store::save_mcp_consent(mcp_on);
                    ui.close();
                }

                // 0.21 起，原来的三个子开关（「AI 新开会话无需逐次确认」「自动登记终端」
                // 「只响应带凭据的请求」）不再是用户选项：全部内化为总开关的固定行为。判定收敛在
                // store 的 loader（恒真）与 `session_owned_by` 里。
                //
                // 协议 v8 起不再有「配对 token」这个用户可见的东西，也没有「复制配对配置」：
                // 只有 iShell 终端里启动的 AI 才连得上（iShell 连上后给该终端的登录 shell 登记会话，代理沿
                // 进程祖先找到它），不在 iShell 终端里启动的 AI 一律连不上 iShell——没有手动配置的口子，
                // 也就没有「写进共享配置而串台」这条路。
            },
        );

        local_api_menu(ui);

        // 终端程序写剪贴板（OSC 52）
        {
            let mut allow = super::view_state::osc52_allowed();
            if ui
                .checkbox(
                    &mut allow,
                    crate::i18n::tr(
                        "允许终端程序写入剪贴板",
                        "Let terminal programs write the clipboard",
                    ),
                )
                .on_hover_text(crate::i18n::tr(
                    "远端的 nvim / tmux 等程序「复制」到本机剪贴板靠的是 OSC 52。\n\
                     它是终端输出里的一段序列，任何输出（包括 cat 一个文件）都能发，\n\
                     所以每次写入都会有提示；不需要这个功能可以关掉。\n\
                     读取剪贴板的请求一律不响应。",
                    "Remote nvim / tmux copy to your clipboard via OSC 52. It is a sequence in \n\
                     terminal output, so any output can send it; each write shows a notice. \n\
                     Turn it off if you don't need it. Clipboard reads are never answered.",
                ))
                .clicked()
            {
                super::view_state::set_osc52_allowed(allow);
                ui.close();
            }
        }

        // 强制 X11：仅 Linux 有意义（修复 Wayland 下输入法），其它平台连这一项都不该出现。
        #[cfg(target_os = "linux")]
        ui.menu_button(
            format!(
                "{}  {}",
                egui_phosphor::regular::GEAR,
                crate::i18n::tr("启动选项", "Startup")
            ),
            |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                let mut fx = crate::store::load_force_x11();
                if ui
                    .checkbox(
                        &mut fx,
                        crate::i18n::tr(
                            "强制 X11（修复输入法·重启生效）",
                            "Force X11 (fix IME · restart)",
                        ),
                    )
                    .on_hover_text(crate::i18n::tr(
                        "Wayland 下输入法常失效；开启后下次启动改走 X11",
                        "IME often fails on Wayland; enabling switches to X11 on next launch",
                    ))
                    .clicked()
                {
                    crate::store::save_force_x11(fx);
                    ui.close();
                }

                // 输入法候选框跟随光标：关掉它能封死一条会把整个界面冻住的路径，
                // 详见 store::load_ime_follow_caret 的说明。即时生效，不用重启。
                let mut follow = crate::store::load_ime_follow_caret();
                if ui
                    .checkbox(
                        &mut follow,
                        crate::i18n::tr(
                            "输入法候选框跟随光标",
                            "IME candidate window follows the caret",
                        ),
                    )
                    .on_hover_text(crate::i18n::tr(
                        "关掉它可以治「用 fcitx 打字/删除时整个界面冻住」——远程桌面下多见。\n\
                         原因：把光标位置告诉输入法在 X11 上是一次同步的 XIM 请求，Xlib 发出去\n\
                         之后无限期等回复（没有超时），输入法一旦在这中间没了，画界面的线程就\n\
                         永远停在那里。关掉后 iShell 恒定上报同一个坐标，这条请求一次都不会发。\n\
                         代价只是候选框停在输入区左上角，中文照常能打。即时生效。",
                        "Turn this off to cure \"the whole UI freezes while typing with fcitx\" — \n\
                         common over remote desktops. Telling the IME where the caret is means a \n\
                         synchronous XIM request on X11, and Xlib waits for the reply forever (no \n\
                         timeout); if the IME dies in between, the UI thread is stuck for good. \n\
                         With this off iShell always reports the same spot, so that request is \n\
                         never sent. The candidate window just stops following the caret. \n\
                         Takes effect immediately.",
                    ))
                    .clicked()
                {
                    crate::store::save_ime_follow_caret(follow);
                    ui.close();
                }
            },
        );

        // —— 使用帮助 / 关于 ——
        ui.separator();
        if ui
            .button(format!(
                "{}  {}",
                egui_phosphor::regular::QUESTION,
                crate::i18n::tr("使用帮助", "Help")
            ))
            .clicked()
        {
            crate::app::open_help(crate::app::HelpEntry::Menu);
            ui.close();
        }
        if ui
            .button(format!(
                "{}  {}",
                egui_phosphor::regular::INFO,
                crate::i18n::tr("关于 iShell", "About iShell")
            ))
            .clicked()
        {
            set_about_open(true);
            ui.close();
        }
    });
}

/// 监控栏右键菜单里的「本机 API」：开关、当前状态、复制地址与令牌文件路径。
/// 和 MCP 开关互相独立，关掉或打开都立刻生效。
fn local_api_menu(ui: &mut egui::Ui) {
    use crate::store::ApiState;

    let enabled = crate::store::load_api_enabled();
    let state = crate::store::api_state();
    let icon = if matches!(state, ApiState::Listening { .. }) {
        egui_phosphor::regular::PLUGS_CONNECTED
    } else {
        egui_phosphor::regular::PLUGS
    };
    ui.menu_button(
        format!(
            "{}  {}",
            icon,
            crate::i18n::tr("本机 API", "Local API")
        ),
        |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.set_min_width(MENU_MIN_W);
            let (color, status) = match &state {
                ApiState::Listening { port } => (Palette::OK, format!("127.0.0.1:{port}")),
                ApiState::Starting => (
                    Palette::WARN,
                    crate::i18n::tr("启动中…", "starting…").to_string(),
                ),
                ApiState::Failed(_) => (
                    Palette::DANGER,
                    crate::i18n::tr("启动失败", "failed to start").to_string(),
                ),
                ApiState::Off => (
                    Palette::TEXT_DIM,
                    crate::i18n::tr("已关闭", "off").to_string(),
                ),
            };
            let status_label = ui.label(RichText::new(status).color(color).size(11.0));
            if let ApiState::Failed(reason) = &state {
                status_label.on_hover_text(reason);
            }

            let mut on = enabled;
            if ui
                .checkbox(
                    &mut on,
                    crate::i18n::tr(
                        "开启本机 API（立即生效）",
                        "Enable Local API (takes effect now)",
                    ),
                )
                .on_hover_text(crate::i18n::tr(
                    "开启后，本机的其它程序（尤其是本地 AI agent）可以通过 HTTP API 控制 iShell，能力与 MCP 相同。\n\
                     · 只监听 127.0.0.1；令牌每次开启随机生成，写在 ~/.config/ishell/api.json（仅本人可读）\n\
                     · 持有令牌的本机进程就能用——只在你信任本机其它程序时开启\n\
                     · 与 MCP 开关互相独立；只能读写 API 调用方自己开的会话，看不到你的窗口",
                    "Lets other programs on this computer (especially local AI agents) control iShell over an \
                     HTTP API, with the same capabilities as MCP.\n\
                     · Listens on 127.0.0.1 only; the token is random per enable and stored in \
                     ~/.config/ishell/api.json (owner-only)\n\
                     · Any local process that holds the token can use it — enable only if you trust the other \
                     programs on this machine\n\
                     · Independent of the MCP switch; a caller can only touch sessions it opened itself",
                ))
                .clicked()
            {
                crate::store::save_api_enabled(on);
            }
            ui.separator();
            if let ApiState::Listening { port } = state {
                if ui
                    .button(crate::i18n::tr("复制 API 地址", "Copy API address"))
                    .clicked()
                {
                    ui.ctx().copy_text(format!("http://127.0.0.1:{port}"));
                    ui.close();
                }
            }
            if let Some(p) = crate::store::api_info_path() {
                if ui
                    .button(crate::i18n::tr("复制令牌文件路径", "Copy token file path"))
                    .clicked()
                {
                    ui.ctx().copy_text(p.display().to_string());
                    ui.close();
                }
            }
        },
    );
}

/// 「关于」弹框：软件名 / 版本 / 主页 / 发布 / 许可 / 技术栈。版本号取自 Cargo.toml（编译期内嵌）。
pub(crate) fn about_window(ctx: &egui::Context) {
    if !about_open() {
        return;
    }
    let ver = crate::version::VERSION;
    let mut open = true;
    // 版本号同时放进标题，确保一定可见
    let title = match crate::i18n::current() {
        crate::i18n::Lang::Zh => format!("关于 iShell  ·  v{ver}"),
        crate::i18n::Lang::En => format!("About iShell  ·  v{ver}"),
    };
    egui::Window::new(title)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .open(&mut open) // 标题栏 X 关闭
        .show(ctx, |ui| {
            ui.set_width(330.0);
            ui.vertical_centered(|ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("iShell")
                        .size(28.0)
                        .strong()
                        .color(Palette::ACCENT),
                );
                ui.label(
                    RichText::new(crate::i18n::tr(
                        "现代化 Rust SSH 客户端",
                        "A modern Rust SSH client",
                    ))
                    .size(12.0)
                    .color(Palette::TEXT_DIM),
                );
                ui.add_space(8.0);
                // 版本行：强调色加大，显式着色，确保醒目可见
                ui.label(
                    RichText::new(format!("{} {ver}", crate::i18n::tr("版本", "Version")))
                        .size(16.0)
                        .strong()
                        .color(Palette::ACCENT),
                );
                ui.add_space(6.0);
            });
            ui.separator();
            ui.add_space(6.0);
            egui::Grid::new("about_grid")
                .num_columns(2)
                .spacing([12.0, 7.0])
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(crate::i18n::tr("项目主页", "Repository"))
                            .color(Palette::TEXT_DIM),
                    );
                    ui.hyperlink_to(
                        FORK_REPO_URL.trim_start_matches("https://"),
                        FORK_REPO_URL,
                    );
                    ui.end_row();
                    ui.label(
                        RichText::new(crate::i18n::tr("基于", "Based on")).color(Palette::TEXT_DIM),
                    );
                    ui.hyperlink_to(
                        crate::i18n::tr("wqkx/ishell（原版）", "wqkx/ishell (upstream)"),
                        UPSTREAM_REPO_URL,
                    );
                    ui.end_row();
                    ui.label(
                        RichText::new(crate::i18n::tr("下载发布", "Releases"))
                            .color(Palette::TEXT_DIM),
                    );
                    ui.hyperlink_to(
                        crate::i18n::tr("最新版本与各平台包", "Latest & platform builds"),
                        fork_releases_url(),
                    );
                    ui.end_row();
                    ui.label(
                        RichText::new(crate::i18n::tr("许可", "License")).color(Palette::TEXT_DIM),
                    );
                    ui.label("MIT");
                    ui.end_row();
                    ui.label(
                        RichText::new(crate::i18n::tr("技术栈", "Built with"))
                            .color(Palette::TEXT_DIM),
                    );
                    ui.label("Rust · egui/eframe · russh");
                    ui.end_row();
                });
            ui.add_space(10.0);
            ui.vertical_centered(|ui| {
                if ui
                    .add(
                        egui::Button::new(crate::i18n::tr("关闭", "Close"))
                            .min_size(egui::vec2(80.0, 0.0)),
                    )
                    .clicked()
                {
                    set_about_open(false);
                }
            });
        });
    if !open {
        set_about_open(false);
    }
}

/// 弹框内容统一包裹：固定宽度 + 内边距，避免文字直接贴到窗口边缘不美观。
pub(crate) fn dialog_body<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(420.0);
            add(ui)
        })
        .inner
}

/// 扁平按钮（无边框、悬停高亮），用于标签栏等处。
/// 对话框按钮：用 egui 原生按钮（自然高度，仅约束最小宽度），由 egui 居中文字，
/// 与全局其它按钮一致，避免硬编码像素偏移在不同字体下错位。
pub(crate) fn dialog_button(
    ui: &mut egui::Ui,
    label: &str,
    fill: Option<egui::Color32>,
    width: f32,
) -> bool {
    let text = match fill {
        Some(_) => RichText::new(label).color(egui::Color32::WHITE),
        None => RichText::new(label),
    };
    let mut btn = egui::Button::new(text).min_size(egui::vec2(width, 0.0));
    if let Some(f) = fill {
        btn = btn.fill(f);
    }
    ui.add(btn).clicked()
}

/// 可拖动重排 + 缓动动画的标签条（仿主窗口顶部标签）。在当前 `ui` 内画一行可横向滚动的标签。
/// `labels`：每项 (稳定 uid, 显示文本, 悬停提示)。`drag`/`grab_dx`/`total_w` 为调用方持有的状态。
/// 返回 (要激活索引, 要关闭索引, 重排 (from,to))。
pub(crate) fn draggable_tabs(
    ui: &mut egui::Ui,
    drag: &mut Option<usize>,
    grab_dx: &mut f32,
    total_w: &mut f32,
    active: usize,
    want_scroll: bool,
    labels: &[(u64, String, String, f32, f32)],
) -> (Option<usize>, Option<usize>, Option<(usize, usize)>) {
    let mut to_activate = None;
    let mut to_close = None;
    let mut reorder = None;
    let mut drag_start: Option<usize> = None;
    let mut new_grab: Option<f32> = None;
    let mut drag_w = 0.0f32;
    let mut tab_rects: Vec<(usize, egui::Rect)> = Vec::new();
    let dragging_tab = *drag;
    let total_w_in = (*total_w).max(1.0);
    let out = egui::ScrollArea::horizontal()
        .auto_shrink([false, true])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .scroll_source(egui::scroll_area::ScrollSource::MOUSE_WHEEL)
        .show(ui, |ui| {
            let tab_h = 24.0;
            let spacing = 4.0;
            let (area, _) = ui.allocate_exact_size(egui::vec2(total_w_in, tab_h), Sense::hover());
            let origin = area.min;
            let pointer = ui.input(|i| i.pointer.interact_pos());
            let drag_down = ui.input(|i| i.pointer.any_down());
            let ctx = ui.ctx().clone();
            let font = egui::FontId::proportional(12.0);
            let mut acc = 0.0f32;
            for (i, (uid, text, tip, prog, save)) in labels.iter().enumerate() {
                let selected = active == i;
                // 标签文本最大宽度约束：超长文件名截断加 …（完整名走悬停提示），
                // 否则一个长名字会把整个标签栏/窗口撑得很长
                const TAB_TEXT_MAX: f32 = 190.0;
                let mut text_show = text.clone();
                let mut title_w = ctx.fonts_mut(|f| {
                    f.layout_no_wrap(text_show.clone(), font.clone(), Palette::TEXT)
                        .rect
                        .width()
                });
                let mut truncated = false;
                if title_w > TAB_TEXT_MAX {
                    truncated = true;
                    // 先按比例粗截，再逐步收敛（至多几次布局，成本可忽略）
                    let chars: Vec<char> = text.chars().collect();
                    let min_keep = chars.len().min(4);
                    let mut keep = ((chars.len() as f32) * TAB_TEXT_MAX / title_w) as usize;
                    loop {
                        keep = keep.clamp(min_keep, chars.len());
                        text_show = chars.iter().take(keep).collect::<String>() + "…";
                        title_w = ctx.fonts_mut(|f| {
                            f.layout_no_wrap(text_show.clone(), font.clone(), Palette::TEXT)
                                .rect
                                .width()
                        });
                        if title_w <= TAB_TEXT_MAX || keep <= min_keep {
                            break;
                        }
                        keep = keep.saturating_sub(2);
                    }
                }
                let w = title_w + 16.0 + 22.0; // 左内边距 + 文本 + 右侧关闭区
                let target = acc;
                if selected && want_scroll {
                    let r = egui::Rect::from_min_size(
                        egui::pos2(origin.x + target, origin.y),
                        egui::vec2(w, tab_h),
                    );
                    ui.scroll_to_rect(r.expand2(egui::vec2(12.0, 0.0)), None);
                }
                let id = egui::Id::new(("dtabx", *uid));
                let dragging_this = drag_down && dragging_tab == Some(i);
                if dragging_this {
                    drag_w = w;
                }
                let x = if dragging_this {
                    let want = pointer.map(|p| p.x - origin.x - *grab_dx).unwrap_or(target);
                    ctx.animate_value_with_time(id, want, 0.0) // 跟手
                } else {
                    ctx.animate_value_with_time(id, target, 0.14) // 缓动到目标槽
                };
                let tab_rect = egui::Rect::from_min_size(
                    egui::pos2(origin.x + x, origin.y),
                    egui::vec2(w, tab_h),
                );
                let mut resp = ui.interact(
                    tab_rect,
                    egui::Id::new(("dtab", *uid)),
                    Sense::click_and_drag(),
                );
                // 拖动期间不弹路径提示（避免拖着拖着冒出悬停 tooltip）
                if dragging_tab.is_none() && !tip.is_empty() {
                    resp = resp.on_hover_text(tip.as_str());
                } else if dragging_tab.is_none() && truncated {
                    resp = resp.on_hover_text(text.as_str()); // 被截断且无路径提示 → 悬停显示完整名
                }
                let close_rect = egui::Rect::from_center_size(
                    egui::pos2(tab_rect.right() - 12.0, tab_rect.center().y),
                    egui::vec2(16.0, 16.0),
                );
                let close_resp = ui.interact(
                    close_rect,
                    egui::Id::new(("dtabclose", *uid)),
                    Sense::click(),
                );
                let p = ui.painter();
                let fill = if dragging_this {
                    Palette::ACCENT_SOFT
                } else if selected {
                    Palette::PANEL_2
                } else {
                    egui::Color32::TRANSPARENT
                };
                p.rect_filled(tab_rect, 6, fill);
                if *save >= 0.0 {
                    // 保存动画：底部整条珊瑚线上，先绿色从左扫到右（save 0→1，「保存中」），
                    // 再珊瑚色从左扫回覆盖绿色（save 1→2，「已保存」）。
                    let y = tab_rect.bottom() - 1.0;
                    let coral = Palette::ACCENT;
                    let green = egui::Color32::from_rgb(46, 200, 120);
                    if *save <= 1.0 {
                        let x = tab_rect.left() + tab_rect.width() * *save;
                        p.hline(
                            tab_rect.left()..=tab_rect.right(),
                            y,
                            egui::Stroke::new(2.0, coral),
                        );
                        p.hline(tab_rect.left()..=x, y, egui::Stroke::new(2.0, green));
                    } else {
                        let x = tab_rect.left() + tab_rect.width() * (*save - 1.0);
                        p.hline(
                            tab_rect.left()..=tab_rect.right(),
                            y,
                            egui::Stroke::new(2.0, green),
                        );
                        p.hline(tab_rect.left()..=x, y, egui::Stroke::new(2.0, coral));
                    }
                } else if *prog >= 0.0 {
                    // 加载中：底部珊瑚线从左到右随下载进度增长（替代选中态整条下划线）
                    let w_done = (tab_rect.width() * prog.clamp(0.0, 1.0)).max(0.0);
                    p.hline(
                        tab_rect.left()..=(tab_rect.left() + w_done),
                        tab_rect.bottom() - 1.0,
                        egui::Stroke::new(2.0, Palette::ACCENT),
                    );
                } else if selected && !dragging_this {
                    p.hline(
                        tab_rect.left()..=tab_rect.right(),
                        tab_rect.bottom() - 1.0,
                        egui::Stroke::new(2.0, Palette::ACCENT),
                    );
                }
                let tcolor = if selected {
                    Palette::TEXT
                } else {
                    Palette::TEXT_DIM
                };
                p.text(
                    egui::pos2(tab_rect.left() + 8.0, tab_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    &text_show,
                    font.clone(),
                    tcolor,
                );
                let xcolor = if close_resp.hovered() {
                    Palette::DANGER
                } else {
                    Palette::TEXT_DIM
                };
                p.text(
                    close_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    egui_phosphor::regular::X,
                    egui::FontId::proportional(11.0),
                    xcolor,
                );
                if close_resp.clicked() {
                    to_close = Some(i);
                } else if resp.clicked() {
                    to_activate = Some(i);
                } else if resp.middle_clicked() {
                    to_close = Some(i);
                }
                if resp.drag_started() {
                    drag_start = Some(i);
                    if let Some(pp) = pointer {
                        // drag_started() 触发时指针已越过拖拽阈值离开真实按下点，
                        // 抓取偏移须用按下位置计算，否则拖动起始瞬间标签会相对光标跳动
                        let press = crate::ui::drag_press_pos(ui, pp);
                        new_grab = Some(press.x - (origin.x + x));
                    }
                }
                tab_rects.push((
                    i,
                    egui::Rect::from_min_size(
                        egui::pos2(origin.x + target, origin.y),
                        egui::vec2(w, tab_h),
                    ),
                ));
                acc += w + spacing;
            }
            acc
        });
    *total_w = out.inner.max(1.0);
    // 溢出渐隐提示
    let off = out.state.offset.x;
    let vw = out.inner_rect.width();
    if off > 0.5 {
        edge_fade(ui.painter(), out.inner_rect, true, Palette::BG);
    }
    if off + vw < out.inner - 0.5 {
        edge_fade(ui.painter(), out.inner_rect, false, Palette::BG);
    }
    if let Some(g) = new_grab {
        *grab_dx = g;
    }
    if let Some(f) = drag_start {
        *drag = Some(f);
    }
    if let Some(from) = *drag {
        if ui.input(|i| i.pointer.any_down()) {
            if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                let drag_center = pos.x - *grab_dx + drag_w / 2.0;
                let mut to = from;
                if from > 0 {
                    if let Some(&(_, lr)) = tab_rects.get(from - 1) {
                        if drag_center < lr.center().x {
                            to = from - 1;
                        }
                    }
                }
                if to == from {
                    if let Some(&(_, rr)) = tab_rects.get(from + 1) {
                        if drag_center > rr.center().x {
                            to = from + 1;
                        }
                    }
                }
                if to != from {
                    reorder = Some((from, to));
                    *drag = Some(to);
                }
            }
        } else {
            *drag = None;
        }
    }
    (to_activate, to_close, reorder)
}

pub(crate) fn flat_button(ui: &mut egui::Ui, text: &RichText, tip: &str) -> bool {
    let mut clicked = false;
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
        v.widgets.inactive.bg_stroke = egui::Stroke::NONE;
        v.widgets.hovered.bg_stroke = egui::Stroke::NONE;
        v.widgets.active.bg_stroke = egui::Stroke::NONE;
        clicked = ui
            .add(egui::Button::new(text.clone()).corner_radius(6.0))
            .on_hover_text(tip)
            .clicked();
    });
    clicked
}

#[cfg(test)]
mod fork_link_tests {
    /// 「关于」里的项目主页和下载链接指向本 fork（朋友从这里下载更新），同时注明原版出处。
    #[test]
    fn about_links_point_to_the_fork_and_credit_upstream() {
        assert_eq!(super::FORK_REPO_URL, "https://github.com/wangjingzheng/vps");
        assert_eq!(super::fork_releases_url(), "https://github.com/wangjingzheng/vps/releases");
        assert_eq!(super::UPSTREAM_REPO_URL, "https://github.com/wqkx/ishell");
    }
}
