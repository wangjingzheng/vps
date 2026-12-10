//! iShell —— 现代化 Rust SSH 客户端。
//!
//! 布局：顶部会话标签；左侧系统信息（CPU/内存/磁盘/网络/进程）；
//! 中间交互式终端；右下 SFTP 文件操作区。

// 发布构建下隐藏 Windows 控制台窗口
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod connlog;
mod crash;
#[allow(dead_code)] // 帮助窗口接上之前（见 docs/superpowers/plans/2026-12-10-in-app-help.md Task 3）
mod help;
mod i18n;
mod limits;
mod local;
mod mcp_embed;
mod mcp_parent;
mod mcp_protocol;
mod proto;
mod pty_size;
mod ssh;
mod stall;
mod store;
mod terminal;
mod textcodec;
mod theme;
mod ui;
mod usage;
mod version;

/// 应用图标（任务栏/窗口/Alt-Tab）。编译期内嵌 PNG，运行时解码为 RGBA。
fn load_icon() -> egui::IconData {
    let bytes = include_bytes!("../assets/icon.png");
    match image::load_from_memory(bytes) {
        Ok(img) => {
            let img = img.into_rgba8();
            let (width, height) = img.dimensions();
            egui::IconData {
                rgba: img.into_raw(),
                width,
                height,
            }
        }
        Err(_) => egui::IconData::default(),
    }
}

/// 窗口的应用标识。必须与 `assets/linux/ishell.desktop` 的 `StartupWMClass` 完全一致——
/// 桌面环境靠这对值把「正在运行的窗口」认成「那个 .desktop 描述的应用」，对不上就会出现
/// 「点系统通知又开一个新实例」这类现象。有测试守着两边不许走散。
const APP_ID: &str = "ishell";

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("ishell {}", version::VERSION);
        return Ok(());
    }

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // 必须在日志之后、eframe 之前：桌面项启动时 stderr 无人可见，出事得有一份可交的日志
    crash::install_panic_hook();

    // 尽早加载界面语言：窗口标题等在 App::new 之前创建，需要语言已就位才能本地化（App::new 再设一次无妨）。
    if let Some(code) = store::load_lang() {
        i18n::set(i18n::Lang::from_code(&code));
    }

    // 强制 X11（XWayland）：Wayland 下 winit 类应用 fcitx/输入法常失效（与 Chrome/Electron 同病），
    // 清空 WAYLAND_DISPLAY 让 winit 退回 X11（其 XIM 输入法正常）。须在 eframe/winit 初始化前。
    // 由持久化设置或环境变量 ISHELL_X11 开启；仅 Linux 有意义。
    // 必须在下面清掉 WAYLAND_DISPLAY **之前**判断：强制 X11 时跑在 XWayland 上，被藏起的窗口
    // 同样收不到合成器的帧回调，vsync 的风险和原生 Wayland 一样。
    let wayland_session = is_wayland_session(
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
    );
    #[cfg(target_os = "linux")]
    if store::load_force_x11() || env_truthy("ISHELL_X11") {
        std::env::remove_var("WAYLAND_DISPLAY");
        log::info!("已强制 X11 后端（清空 WAYLAND_DISPLAY）以修复输入法");
    }

    // 关于 X11 下的 WM_CLASS：下面的 `with_app_id("ishell")` 在 X11 上**也是生效的**——
    // winit 在 Linux 把 `platform_specific.name` 做成 x11/wayland 共用字段，egui-winit 虽然
    // 只在 wayland 分支调 `with_name`，X11 后端读的是同一个值。实测 `xprop WM_CLASS` 得到
    // `"", "ishell"`：instance 段空、class 段是 ishell，而 GNOME 匹配 StartupWMClass 用的
    // 正是 class 段。曾经怀疑是"二进制文件名变成了 WM_CLASS"（winit 在 name 为 None 时确实
    // 会退回 argv[0]）并试图用 RESOURCE_NAME 兜底——那条路走不通，name 永远是 Some，
    // 环境变量根本不会被读。别再往这儿加。

    // Logo / 图标生成模式：窄长（logo）或方形（icon）画布，用于截图生成素材
    let logo = env_truthy("ISHELL_LOGO");
    let icon_gen = env_truthy("ISHELL_ICON");
    let viewport = if icon_gen {
        egui::ViewportBuilder::default().with_inner_size([256.0, 256.0])
    } else if logo {
        egui::ViewportBuilder::default().with_inner_size([440.0, 156.0])
    } else {
        egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 560.0])
            .with_title(i18n::tr(
                "iShell — Rust SSH 客户端",
                "iShell — Rust SSH Client",
            ))
            // app_id 必须与 Linux 桌面项 ishell.desktop 的基名/StartupWMClass 完全一致，
            // GNOME 等用它匹配 .desktop 取图标（不读窗口内嵌 _NET_WM_ICON）；统一小写避免大小写匹配失败
            .with_app_id(APP_ID)
            .with_icon(load_icon())
    };
    // 垂直同步。
    //
    // Wayland 上 Mesa EGL 在 `SwapInterval::Wait` 时会在 `eglSwapBuffers` 里等 frame
    // callback；窗口一旦被合成器藏起（最小化/其它工作区），那次回调可能永远不来，事件循环
    // 线程（连带 MCP 排空）就停死。glutin 文档也写了这一点。而且 Wayland 上
    // `Window::is_minimized` / `Occluded` 都不可用，应用侧无法靠「检测到最小化就跳过绘制」
    // 规避——所以 **Wayland 会话默认关 vsync**（`DontWait`），强制 X11（XWayland）时也一样。
    // 纯 X11 / 其它平台仍默认开。
    //
    // 另有 eframe 本地补丁（`vendor/eframe`）：可检测最小化的平台只跳过 swap；Wayland
    // 上优先 `request_redraw`，若 ~100ms 内没有 `RedrawRequested` 再直接 paint（见
    // ISHELL_PATCHES.md）——可见窗口仍跟合成器节奏，隐藏时 MCP 不会饿死。
    //
    // 覆盖：`ISHELL_NO_VSYNC=1` 强制关；`ISHELL_VSYNC=1` 强制开（Wayland 上仍可能在最小化
    // 后卡死，仅调试/接受风险时用）。
    let no_vsync = env_truthy("ISHELL_NO_VSYNC");
    let vsync = choose_vsync(no_vsync, env_truthy("ISHELL_VSYNC"), wayland_session);
    if !vsync {
        if no_vsync {
            log::info!("已关闭垂直同步（ISHELL_NO_VSYNC）：交换缓冲不再等垂直同步");
        } else if wayland_session {
            log::info!(
                "Wayland 下默认关闭垂直同步，避免最小化后 swap_buffers 阻塞事件循环/MCP；\
                 需要时可设 ISHELL_VSYNC=1（有卡死风险）"
            );
        }
    }
    let native_options = eframe::NativeOptions {
        viewport,
        vsync,
        ..Default::default()
    };

    eframe::run_native(
        "iShell",
        native_options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}

/// 环境变量布尔判定：未设置、空值、`0`、`false`（忽略大小写）均视为关闭，其余视为开启。
fn env_truthy(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| {
        let s = v.to_string_lossy();
        let t = s.trim();
        !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
    })
}

/// 是否启用垂直同步。纯函数，便于单测覆盖 Wayland 默认关 / 环境变量覆盖。
/// 是否运行在 Wayland 会话里（含被强制走 XWayland 的情况）。`XDG_SESSION_TYPE` 兜住
/// `WAYLAND_DISPLAY` 已被别处清掉的情形；两者都没有就按 X11 / 其它平台算。
fn is_wayland_session(wayland_display: bool, session_type: Option<&str>) -> bool {
    wayland_display || session_type.is_some_and(|t| t.eq_ignore_ascii_case("wayland"))
}

fn choose_vsync(force_no_vsync: bool, force_vsync: bool, on_wayland: bool) -> bool {
    if force_no_vsync {
        false
    } else if force_vsync {
        true
    } else {
        !on_wayland
    }
}

#[cfg(test)]
mod desktop_entry_tests {
    /// 直接编进测试里，改坏了当场挂——这个文件是被 `scripts/bump-version.sh` 自动改过的，
    /// 靠人眼复查守不住。
    const DESKTOP: &str = include_str!("../assets/linux/ishell.desktop");

    fn value_of(key: &str) -> Option<&'static str> {
        DESKTOP
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('=').map(str::trim))
    }

    /// `.desktop` 的 `Version=` 按规范是**桌面项规范的版本**，不是程序版本号。
    ///
    /// 早先 bump-version.sh 把应用版本写了进去（`Version=0.16.13`），
    /// `desktop-file-validate` 直接报 error。非法的桌面项可能被桌面环境拒收或部分忽略，
    /// 而 StartupWMClass 索引、菜单项都指着它。
    #[test]
    fn version_key_is_a_spec_version() {
        let v = value_of("Version").expect("桌面项应有 Version");
        assert!(
            ["1.0", "1.1", "1.4", "1.5"].contains(&v),
            "Version={v} 不是桌面项规范的版本号——是不是又把应用版本写进去了？"
        );
    }

    /// 窗口的 app_id 与桌面项的 StartupWMClass 必须一字不差，否则桌面环境认不出
    /// 「这个窗口就是那个应用」。
    #[test]
    fn startup_wm_class_matches_the_window_app_id() {
        assert_eq!(value_of("StartupWMClass"), Some(super::APP_ID));
    }

    /// 只能有一个主类目，否则应用会在菜单里出现两次（desktop-file-validate 的 hint）。
    #[test]
    fn categories_declare_a_single_main_category() {
        const MAIN: [&str; 12] = [
            "AudioVideo",
            "Audio",
            "Video",
            "Development",
            "Education",
            "Game",
            "Graphics",
            "Network",
            "Office",
            "Science",
            "Settings",
            "System",
        ];
        let cats = value_of("Categories").unwrap_or_default();
        let n = cats.split(';').filter(|c| MAIN.contains(c)).count();
        assert_eq!(n, 1, "Categories={cats} 里有 {n} 个主类目，应当只有一个");
    }
}

#[cfg(test)]
mod vsync_policy_tests {
    use super::{choose_vsync, is_wayland_session};

    /// 强制 X11 会清掉 WAYLAND_DISPLAY，但会话仍是 Wayland（XWayland）：照样默认关 vsync。
    #[test]
    fn forced_x11_inside_a_wayland_session_counts_as_wayland() {
        assert!(is_wayland_session(false, Some("wayland")));
        assert!(is_wayland_session(true, None));
        assert!(!is_wayland_session(false, Some("x11")));
        assert!(!is_wayland_session(false, None));
    }

    /// 钉子不是门禁（同下方 wayland_repaint_policy_tests：eframe 不是 workspace 成员，
    /// 这里复述 `winit_integration::skip_swap_while_minimized` 的合约）。首帧绝不能跳过——
    /// 窗口是首帧画完才显示的，跳过就永远不显示（0.24.2 的「启动没界面」）。
    #[test]
    fn swap_is_skipped_only_when_minimized_after_the_first_frame() {
        fn skip(min: Option<bool>, first: bool) -> bool {
            !first && min == Some(true)
        }
        assert!(skip(Some(true), false));
        assert!(!skip(Some(true), true), "首帧被跳过，窗口永远不显示");
        assert!(!skip(Some(false), false));
        assert!(
            !skip(None, false),
            "Wayland 报不了最小化，交给 run.rs 的回退"
        );
    }

    #[test]
    fn wayland_defaults_to_no_vsync() {
        assert!(!choose_vsync(false, false, true));
    }

    #[test]
    fn x11_defaults_to_vsync() {
        assert!(choose_vsync(false, false, false));
    }

    #[test]
    fn no_vsync_env_wins_over_wayland_and_force_on() {
        assert!(!choose_vsync(true, true, true));
        assert!(!choose_vsync(true, false, false));
    }

    #[test]
    fn force_vsync_overrides_wayland_default() {
        assert!(choose_vsync(false, true, true));
    }
}

#[cfg(test)]
mod wayland_repaint_policy_tests {
    use std::time::{Duration, Instant};

    /// 与 `vendor/eframe/src/native/run.rs` 的 `DueRepaintAction` / `due_repaint_action` 同构。
    /// eframe 不是 workspace member，crate 内单测不便从本仓直接跑，故在此钉住补丁合约。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DueRepaintAction {
        DirectPaint { throttle: bool },
        RequestRedraw,
        RequestRedrawWithFallback,
    }

    fn due_repaint_action(invisible_or_minimized: bool, on_wayland: bool) -> DueRepaintAction {
        if invisible_or_minimized {
            DueRepaintAction::DirectPaint { throttle: true }
        } else if on_wayland {
            DueRepaintAction::RequestRedrawWithFallback
        } else {
            DueRepaintAction::RequestRedraw
        }
    }

    /// 与 eframe `wayland_fallback_deadline` 同构：保留最早截止时间。
    fn wayland_fallback_deadline(
        existing: Option<Instant>,
        now: Instant,
        delay: Duration,
    ) -> Instant {
        let candidate = now + delay;
        match existing {
            Some(prev) => prev.min(candidate),
            None => candidate,
        }
    }

    #[test]
    fn invisible_windows_paint_directly_and_throttle() {
        assert_eq!(
            due_repaint_action(true, false),
            DueRepaintAction::DirectPaint { throttle: true }
        );
        assert_eq!(
            due_repaint_action(true, true),
            DueRepaintAction::DirectPaint { throttle: true }
        );
    }

    #[test]
    fn x11_visible_uses_request_redraw() {
        assert_eq!(
            due_repaint_action(false, false),
            DueRepaintAction::RequestRedraw
        );
    }

    #[test]
    fn wayland_visible_prefers_redraw_with_fallback_not_always_direct() {
        assert_eq!(
            due_repaint_action(false, true),
            DueRepaintAction::RequestRedrawWithFallback
        );
    }

    #[test]
    fn wayland_fallback_keeps_earliest_deadline_across_rapid_repaints() {
        let delay = Duration::from_millis(100);
        let t0 = Instant::now();
        let first = wayland_fallback_deadline(None, t0, delay);
        assert_eq!(first, t0 + delay);

        // <100ms 连续到期重绘不能把回退截止时间往后推，否则合成器一直不发
        // RedrawRequested 时直接绘制永远触发不了，MCP 会卡住。
        let t1 = t0 + Duration::from_millis(40);
        assert_eq!(wayland_fallback_deadline(Some(first), t1, delay), first);
        let t2 = t0 + Duration::from_millis(80);
        assert_eq!(wayland_fallback_deadline(Some(first), t2, delay), first);
    }
}
