//! 应用主体：会话管理 + 顶部标签 + 三区布局（系统信息 / 终端 / 文件）。

mod types;
mod util;
// `pub(crate)`：注入片段是「iShell 替用户敲进 shell 的东西」的唯一出处，终端侧的场景
// 测试要用同一份常量跑真 bash（见 terminal::shell_integration_tests）。
pub(crate) mod view_state;
mod widgets;
pub(in crate::app) use types::{
    xfer_order, DirectFallback, DirectJob, DocKind, EditorState, EditorTab, FileClip, ForwardEntry, AutoRole,
    ForwardUi, ImageTab, ImageView, KbdPrompt, LocalPeerXfer, PendingPaste, Popups, ProcPopup,
    Relay, RelayPhase, SaveState, Shot, Snippets, TabBar, TabMenu, Transfer, Transfers, XferFilter,
    SAVE_TIMEOUT,
};
#[allow(unused_imports)]
use util::*;
#[allow(unused_imports)]
use view_state::*;
#[allow(unused_imports)]
use widgets::*;
mod demo_init;
mod dialogs;
mod doc_parse;
mod doc_view;
mod editor_close;
mod editor_win;
mod editor_window_view;
mod file_actions;
mod frame;
mod frame_editor;
mod help_window;
mod layout;
mod layout_body;
mod layout_tabs;
mod local_api;
mod mcp_bridge;
pub(crate) use mcp_bridge::{
    mcp_remote_enabled, register_session_mcp_key, serve_forwarded, unregister_session_mcp_key,
};
mod pending;
mod screenshot;
mod session;
mod session_events;
mod tab_color;
mod tmux_kill;
mod tunnel;
mod transfers;
mod windows;
pub(in crate::app) use mcp_bridge::{PendingAiFileOp, PendingAiRun};
pub(in crate::app) use session::{Session, XferSpec};
pub use widgets::view_context_menu;
pub(crate) use help_window::{open_help, HelpEntry};

use std::sync::{Arc, Mutex};

use egui::RichText;

use crate::proto::{ConflictPolicy, UiCommand};
use crate::theme::Palette;

/// docx 后台解析线程回传的一条结果：(会话 uid, 占位标签 id, 解析出的文档+图片纹理 或 错误)。
pub(in crate::app) type DocParseMsg = (
    u64,
    u64,
    Result<
        (
            crate::ui::docx::Doc,
            std::collections::HashMap<String, egui::TextureHandle>,
        ),
        String,
    >,
);
use crate::ui::connect::ConnectForm;
use crate::ui::sidebar;

pub struct App {
    runtime: Arc<tokio::runtime::Runtime>,
    ctx: egui::Context,
    sessions: Vec<Session>,
    active: Option<usize>,
    /// 主窗口会话标签条的拖拽重排 + 滚动状态
    tabbar: TabBar,
    /// 某个标签底下的 shell 切换菜单（点圆点或双击标签打开）
    tab_menu: Option<TabMenu>,
    /// 会话唯一 id 计数器（标签滑动动画用）
    next_uid: u64,
    /// 帮助截图（`ISHELL_DEMO_HELP=hostkey`）：新会话不起 worker、不连网，见 `offline_channels`。
    demo_offline: bool,
    connect_form: ConnectForm,
    /// 默认下载目录（可在传输窗中修改，持久化）
    download_dir: std::path::PathBuf,
    /// 传输列表的状态筛选（全部 / 进行中 / 已完成 / 失败）
    xfer_filter: XferFilter,
    /// 传输进度浮窗是否显示
    show_transfers: bool,
    /// 传输浮窗刚打开（本帧跳过"点击外部关闭"判定）
    xfer_just_opened: bool,
    /// 顶部浮层提示 (文案, 起始时刻)：用于撤销等需要醒目反馈的操作，数秒后自动淡出
    toast: Option<(String, f64)>,
    /// 显示"确认退出"对话框
    show_close_confirm: bool,
    /// 待确认关闭的标签（仅当该会话仍连接中时弹确认）
    /// 待确认关闭的会话（记 uid 而不是下标：确认框开着时别的会话可能被关掉——比如 AI
    /// 关了它自己的会话——下标会指到另一个会话上，点「关闭」就关错了）
    pending_close_tab: Option<u64>,
    /// 待确认关闭的**单个**窗口（标签菜单里点 AI 窗口的 ×）。与 `pending_close_tab` 不同，
    /// 它只关这一个，不带上同一标签里的其它窗口。同样记 uid。
    pending_close_one: Option<u64>,
    /// 侧栏点了「结束」、等确认的 tmux 会话：(发起的会话 uid, 会话名, 是否有人连着)。
    /// kill 经发起会话的连接执行，确认时该会话已关就作罢。
    pending_tmux_kill: Option<(u64, String, bool)>,
    /// 自动反向隧道：每个隧道键的持有者与记录（见 `tunnel::reconcile_tunnels`）
    tunnels: std::collections::HashMap<tunnel::TunnelKey, tunnel::TunnelSlot>,
    /// 已确认可以关闭
    allow_close: bool,
    /// 编辑器状态：放在 Arc<Mutex> 里，供 deferred viewport 回调（'static + Send + Sync，
    /// 无法借用 &mut self）与主 update() 共享。改 deferred 是为根治 macOS 多窗口闪烁
    /// （immediate viewport 与主窗口同帧渲染、强耦合焦点，触发 Stage Manager 不停重拍）。
    editor_state: Arc<Mutex<EditorState>>,
    /// 看图工具状态（标签、激活项、聚焦请求、拖动重排）
    image: ImageView,
    /// docx 后台解析结果通道：(会话 uid, 占位标签 id, 解析结果)。
    /// 带 uid 是必须的：id 来自各会话独立的 next_xfer 计数器，跨会话会重号，
    /// 而编辑器标签是全局一张表——只按 id 找会装配到别的会话的同号标签上。
    doc_parse_tx: std::sync::mpsc::Sender<DocParseMsg>,
    doc_parse_rx: std::sync::mpsc::Receiver<DocParseMsg>,
    /// 下一个编辑器 TextEdit Id 序号
    next_editor_id: u64,
    /// 关闭大文件编辑器后延迟若干帧再 malloc_trim（等 galley 缓存被淘汰）
    trim_after: Option<u32>,
    /// 端口转发管理窗口 UI 状态（开关 / 表单 / 编辑 / 删除确认 / 校验错误）
    fwd: ForwardUi,
    /// 上一帧活动会话的 uid——切换会话时复位「跨会话易串台」的临时 UI 态（转发确认/编辑、进程弹窗）
    active_uid_prev: Option<u64>,
    /// 命令广播栏是否显示 + 输入内容
    show_broadcast: bool,
    broadcast_input: String,
    // 折叠监控栏/文件栏与界面缩放改为进程级全局状态（见本文件底部 view 状态），
    // 以便侧栏背景层与各子控件共用同一右键菜单。
    /// 传输冲突策略（目标已存在时；默认覆盖）
    conflict_policy: ConflictPolicy,
    /// 文件传输/复制粘贴/跨服务器中转与直传的聚合状态（从 App 抽出的内聚字段组）
    xfer: Transfers,
    /// 命令片段库（窗口开关 + 数据 + 编辑表单缓冲）
    snip: Snippets,
    /// 进程/GPU 详情小窗状态
    popups: Popups,
    /// 自检：每帧注入假 GPU 数据并保持详情窗打开（仅截图核对用）
    demo_gpu: bool,
    /// 自检：注入网络曲线波形（仅截图核对密度用）
    demo_net: bool,
    /// 自检截图模式（由环境变量触发，正常使用时为 None）
    shot: Option<Shot>,
    /// Logo 生成模式（ISHELL_LOGO）：只画 logo 圆角矩形
    logo: bool,
    /// AI/MCP 控制通道：本地 socket 收到的请求队列（未开启该功能时是个永远空的通道）
    mcp_rx: tokio::sync::mpsc::UnboundedReceiver<mcp_bridge::McpCall>,
    /// 本机 API（HTTP，回环）：跟着右键菜单里的开关起停，业务请求走同一条 `mcp_rx` 通道。
    local_api: local_api::ApiService,
    /// AI 请求 `open_session` 时待用户确认的一条连接请求（同一时刻只允许一条待确认）
    pending_open_consent: Option<mcp_bridge::PendingOpenConsent>,
    /// AI 想对用户自己打开的会话做写入类操作，正等用户当面授权。
    /// 用户已授权 AI 写入的会话 uid（即用户自己打开、但明确授权过的那些）。只活在进程
    /// 内存里，重启 iShell 一律重新授权；uid 由 `next_uid` 单调分配、不复用，所以不存在
    /// 授权被后开的会话捡到的问题。
    /// 本次运行期间已被用户允许过的已保存连接名（内存态，不持久化；重启后需要重新确认）
    mcp_open_approved: std::collections::HashSet<String>,
    /// `copy_between_sessions` 进行中的跨会话拷贝作业：这类操作要同时驱动两个会话各自的
    /// worker（源读、目标写），单个会话的 `pending_file_op` 忙碌位不足以描述多阶段状态，
    /// 所以单独用这个列表跟踪（见 mcp_bridge.rs 的 `CrossCopyJob`）。
    cross_copy_jobs: Vec<mcp_bridge::CrossCopyJob>,
    /// 已发出的在途 `TrustTempKey` 登记（`op_id -> (dest_uid, marker)`）：直到收到对应
    /// `TempKeyTrusted` 回执才移除（独立于 `cross_copy_jobs` 与 `pending_temp_key_untrusts` 生命周期），
    /// 确保即便先发出的 `UntrustTempKey` 先完成，迟到的 `TempKeyTrusted { ok: true }` 仍能触发二次补撤。
    inflight_temp_key_trusts: std::collections::HashMap<u64, (u64, String)>,
    inflight_temp_key_trust_order: std::collections::VecDeque<u64>,
    /// 已发出的在途临时公钥撤销登记（`op_id -> (dest_uid, marker, inflight_count)`）：记录每个 op 的
    /// 在途撤销次数，仅归零时才移除，防止首次撤销回执误清第二次补撤的追踪与 `trust_established`。
    pending_temp_key_untrusts: std::collections::HashMap<u64, (u64, String, usize)>,
    pending_temp_key_untrust_order: std::collections::VecDeque<u64>,
    /// 终端通知浮层（BEL 响铃 / OSC 9/777：AI CLI 等待确认、任务完成、脚本通知）。
    /// 右上角纵排，点击跳转对应会话，右键可逐条/全部删除。
    ai_notices: Vec<AiNotice>,
    /// 目录占用分析小窗（同一时刻一个，绑在打开它的会话上）。
    usage: Option<windows::usage::UsageWin>,
    /// 上一帧「窗口在前台时的活动会话 uid」（窗口不在前台则为 None）。
    ///
    /// 用来把「切到某标签 → 清掉它的通知」做成**边沿触发**：这个判断每帧都要做，而清理
    /// 动作要给通知线程发消息，每帧都发会把队列灌爆。而且也只在切换那一刻有意义——
    /// 停在同一个标签上时，该标签根本不会有新通知产生（生成时就被同一条规则挡掉了）。
    last_focused_tab: Option<u64>,
    /// 终端内容区在本帧的矩形（由 layout_body 记录）：通知浮层据此贴着终端摆，
    /// 而不是贴窗口边。None = 本帧没画终端（欢迎页等）。
    term_rect: Option<egui::Rect>,
    /// 上一帧主窗口上报的 IME 矩形。本帧 `o.ime` 为空时（控件失焦或整窗失焦催出的重绘）
    /// 沿用它，避免 X11 上 XDestroyIC/XCreateIC 把部分输入法的中文模式打回英文
    /// （见 `ui::ime_keepalive`）。
    ime_sticky: Option<egui::output::IMEOutput>,
    /// 上一帧是否实际执行过 `ui()`：仅在 `hidden && !ui_ran_last_frame`（eframe 真正跳过 `ui` 时）
    /// 才于 `logic()` 中计入 `crash::on_frame_ok()`，防止被遮挡但仍跑 `ui()` 的平台清零连续崩溃计数。
    ui_ran_last_frame: bool,
}

/// 一条终端通知浮层卡片。
pub struct AiNotice {
    /// 来源会话 uid（点击时按它跳转）
    pub session_uid: u64,
    /// 来源会话标签名（卡片上显示，便于多会话时辨认）
    pub session_title: String,
    /// 单行提示文本：OSC 通知的正文（有标题则 `标题：正文`），或 BEL 时的光标行预览。
    ///
    /// 从前是 title + body 两个字段、两行渲染，其中 BEL 的 title 恒为「响铃提醒」——一个
    /// 没有任何信息量的占位词，真正有用的是 body（光标行文本，通常就是那句待确认的提示）。
    /// 合成一行既省地方，也不会再出现「标题是占位词、正文才是内容」的别扭排版。
    pub text: String,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        crate::theme::apply(&cc.egui_ctx);
        // docx 后台解析结果通道（解析/纹理解码在工作线程，UI 不冻结）
        let (doc_parse_tx, doc_parse_rx) = std::sync::mpsc::channel();
        // 载入已保存的界面缩放到全局视图状态
        init_view_state();
        // 载入已保存语言（默认中文）
        if let Some(code) = crate::store::load_lang() {
            crate::i18n::set(crate::i18n::Lang::from_code(&code));
        }
        let worker_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(4, 8))
            .unwrap_or(4);
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads)
                .enable_all()
                .build()
                .expect("无法创建 tokio 运行时"),
        );
        crate::store::remove_stale_api_info();
        let (mcp_tx, mcp_rx) = tokio::sync::mpsc::unbounded_channel::<mcp_bridge::McpCall>();
        mcp_bridge::spawn_mcp_listener(&runtime, cc.egui_ctx.clone(), mcp_tx.clone());
        let mut form = ConnectForm::default();
        form.open = true; // 启动即弹出连接框

        let shot = std::env::var("ISHELL_SHOT").ok().map(|path| {
            let secs: u64 = std::env::var("ISHELL_SHOT_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(5);
            Shot {
                path,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(secs),
                requested: false,
            }
        });

        let mut app = Self {
            runtime,
            ctx: cc.egui_ctx.clone(),
            sessions: Vec::new(),
            active: None,
            tabbar: TabBar {
                total_w: 1.0,
                ..Default::default()
            },
            tab_menu: None,
            next_uid: 0,
            demo_offline: false,
            connect_form: form,
            download_dir: crate::store::load_download_dir()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(downloads_dir),
            xfer_filter: XferFilter::All,
            show_transfers: false,
            xfer_just_opened: false,
            toast: None,
            show_close_confirm: false,
            pending_close_tab: None,
            pending_close_one: None,
            pending_tmux_kill: None,
            tunnels: std::collections::HashMap::new(),
            allow_close: false,
            editor_state: Arc::new(Mutex::new(EditorState::default())),
            image: ImageView::default(),
            doc_parse_tx,
            doc_parse_rx,
            next_editor_id: 0,
            trim_after: None,
            fwd: ForwardUi::default(),
            active_uid_prev: None,
            show_broadcast: false,
            broadcast_input: String::new(),
            conflict_policy: crate::store::load_conflict_policy()
                .map(|s| ConflictPolicy::from_str(&s))
                .unwrap_or(ConflictPolicy::Overwrite),
            xfer: Transfers::default(),
            snip: Snippets {
                list: crate::store::load_snippets(),
                run: true,
                ..Default::default()
            },
            popups: Popups::default(),
            demo_gpu: std::env::var("ISHELL_DEMO_GPU").is_ok(),
            demo_net: std::env::var("ISHELL_DEMO_NET").is_ok(),
            shot,
            logo: std::env::var("ISHELL_LOGO").is_ok() || std::env::var("ISHELL_ICON").is_ok(),
            mcp_rx,
            local_api: local_api::ApiService::new(mcp_tx),
            pending_open_consent: None,
            mcp_open_approved: std::collections::HashSet::new(),
            cross_copy_jobs: Vec::new(),
            inflight_temp_key_trusts: std::collections::HashMap::new(),
            inflight_temp_key_trust_order: std::collections::VecDeque::new(),
            pending_temp_key_untrusts: std::collections::HashMap::new(),
            pending_temp_key_untrust_order: std::collections::VecDeque::new(),
            ai_notices: Vec::new(),
            usage: None,
            last_focused_tab: None,
            term_rect: None,
            ime_sticky: None,
            ui_ran_last_frame: false,
        };

        app.apply_demo_flags(cc);
        app
    }
}

impl eframe::App for App {
    // 窗口清屏色用主题背景，避免各区域间隙露出黑色
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.logo {
            return [1.0, 1.0, 1.0, 1.0]; // logo 模式白底，圆角矩形（米色）落在白底上便于裁切/置于浅色页
        }
        Palette::BG.to_normalized_gamma_f32()
    }

    /// 每帧的**非绘制**工作。eframe 无条件调用它，而 [`Self::ui`] 被 `if is_visible` 包着
    /// （`epi_integration.rs`）——凡是不需要 `Ui`、且不能因为窗口看不见就停摆的事情，
    /// 都该放在这里。见 [`App::pump_background`]。
    ///
    /// 「最小化之后 AI 操作不了 iShell」的真因是事件循环线程卡住（Wayland 上 frame
    /// callback / vsync `swap_buffers`），不是这条 `is_visible` 门——原生平台上
    /// `viewport.info.visible` 往往恒为真。修复在 `vendor/eframe` + Wayland 默认关 vsync
    /// （见 `main.rs`）。把 MCP 排空放在 `logic` 仍然正确：Windows 上 `is_visible` 会变假，
    /// 这些活本来就不该挂在「窗口可见」上。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 卡死看门狗：记「事件循环还活着」。必须记在 logic 而不是 ui——最小化时 ui 不再被
        // 调用，记在那边会把「窗口最小化」误判成「UI 线程卡死」。
        crate::stall::spawn(ctx.clone());
        let hidden = ctx.input(|i| {
            let vp = i.viewport();
            vp.minimized == Some(true) || vp.occluded == Some(true)
        });
        crate::stall::note_frame(
            ctx.input(|i| !i.events.is_empty()),
            // 最小化/被遮挡：卡死时据此判断该不该把账算到输入法头上（见 stall::on_stall）
            hidden,
        );
        let ui_ran = std::mem::replace(&mut self.ui_ran_last_frame, false);
        crate::crash::begin_frame();
        // 同 `ui` 的理由兜住 panic：这里跑的是 MCP 请求处理，一次意外不该带走整个进程。
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.pump_background(ctx)))
            .is_err()
        {
            crate::crash::on_frame_panic(ctx);
        } else if hidden && !ui_ran {
            // 仅当窗口隐藏且 eframe 真正跳过了 ui 时，才把干净的 logic 帧计入恢复
            crate::crash::on_frame_ok();
        }
    }

    /// 进程退出收尾：跨会话拷贝留下的临时 SSH 信任只能在这里尽力补救（worker 随进程
    /// 一起死，再晚就来不及发了）。详见 `mcp_bridge::revoke_temp_keys_on_exit`。
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.revoke_temp_keys_on_exit();
        self.local_api.stop(); // 发现文件里是活的令牌，退出时必须删
        if let Some(sock) = crate::store::mcp_socket_path() {
            let _ = std::fs::remove_file(sock);
        }
        for s in &self.sessions {
            let _ = s.cmd_tx.send(UiCommand::Disconnect);
        }
        for r in self.xfer.relays.drain(..) {
            Self::cleanup_relay_tmp(&r.tmp, r.is_dir);
        }
    }

    /// eframe 0.34 的现代入口。这里只是兜底外壳，真正的绘制在 [`App::ui_impl`]。
    ///
    /// 为什么要 `catch_unwind`：SSH 客户端崩一次的代价是所有会话断开 + 编辑器里未保存的
    /// 内容全丢，远大于「这一帧少画了点东西」。接住的位置刻意选在 `ui_impl` 外层——panic
    /// 只从我们自己的闭包里展开出来，eframe/egui 该收尾的 `end_pass` 照常执行，不会把
    /// egui 卡在半开的帧上。连续崩太多帧则不再兜底，详见 `crash::on_frame_panic`。
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.ui_ran_last_frame = true;
        let ctx = ui.ctx().clone();
        // AssertUnwindSafe：&mut self / &mut Ui 本就不是 UnwindSafe，我们接受「接住后状态
        // 可能是半截的」——横幅会明确提示用户尽快保存重启。
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.ui_impl(ui, frame)));
        match r {
            Ok(()) => crate::crash::on_frame_ok(),
            Err(_) => crate::crash::on_frame_panic(&ctx),
        }
    }
}

impl App {
    /// 每帧的实际绘制：所有面板通过 `show_inside` 嵌入根 `ui`。
    fn ui_impl(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // 恢复提示必须画在**这里**（catch_unwind 里面、且在任何面板打开之前），不能画在
        // 外层 catch 之后：那时 egui 的 pass 状态是半截的（panic 从某个面板/弹窗的闭包里
        // 展开出来，area/panel 没收尾），在上面再开一个 Window 有可能二次 panic——而二次
        // panic 是 abort，连下面的「连续 N 帧放弃兜底」都轮不到执行。
        // `on_frame_panic` 已经 request_repaint，提示会在紧接着那一帧干净地画出来。
        crate::crash::recovery_notice(ui.ctx());

        // Logo 生成模式：透明画布上画一个圆角矩形（初始界面背景色）+ iShell（accent 色、同字体）
        if self.logo {
            {
                let square = std::env::var("ISHELL_ICON").is_ok();
                if square {
                    // 应用图标：填满方形画布
                    let painter = ui.painter();
                    let rect = ui.max_rect().shrink(8.0);
                    painter.rect_filled(rect, 30.0, Palette::BG);
                    painter.text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "iShell",
                        egui::FontId::proportional(76.0),
                        Palette::ACCENT,
                    );
                } else {
                    // logo：圆角矩形贴合文字，四周边距大致相等（避免左右过宽）
                    let galley = ui.ctx().fonts_mut(|f| {
                        f.layout_no_wrap(
                            "iShell".to_owned(),
                            egui::FontId::proportional(76.0),
                            Palette::ACCENT,
                        )
                    });
                    let sz = galley.size();
                    // 上下内边距小一些（galley 自带行间距），让视觉四边接近
                    let rect = egui::Rect::from_center_size(
                        ui.max_rect().center(),
                        sz + egui::vec2(64.0, 40.0),
                    );
                    let painter = ui.painter();
                    painter.rect_filled(rect, 26.0, Palette::BG);
                    painter.galley(rect.center() - sz / 2.0, galley, Palette::ACCENT);
                }
            }
            let ctx = ui.ctx().clone();
            self.drive_screenshot(&ctx);
            return;
        }

        // 注：曾在此「聚焦文本框时每帧持续重绘」以试图修复 X11/fcitx 的输入法提交延迟，
        // 但该延迟实为 winit X11/XIM 的事件投递限制（提交事件晚到一拍），重绘并不能解决；
        // 反而导致开了编辑器/多窗口后两窗口 60fps 永动重绘 → macOS Stage Manager 缩略图不停闪。
        // 故移除：egui 本就在收到按键/IME 事件时反应式重绘，正常输入不受影响。

        // 全局界面缩放（左侧栏可调）：仅在变化时设置，避免每帧触发重排
        if (ui.ctx().zoom_factor() - ui_zoom()).abs() > f32::EPSILON {
            ui.ctx().set_zoom_factor(ui_zoom());
        }

        // 活动会话切换时，复位「跨会话易串台」的临时 UI 态：转发的删除确认/编辑、进程详情弹窗
        // （否则 Ctrl+Tab 切走后，转发窗按 id 的确认/编辑可能命中新会话同 id 的另一条；进程弹窗显示陈旧）。
        let cur_active_uid = self
            .active
            .and_then(|i| self.sessions.get(i))
            .map(|s| s.uid);
        if cur_active_uid != self.active_uid_prev {
            self.active_uid_prev = cur_active_uid;
            self.fwd.confirm_del = None;
            self.fwd.editing = None;
            self.fwd.pending_open_bind = None;
            self.fwd.error = None;
            self.popups.proc = None;
        }

        self.process_frame_events(ui);

        // 2) 连接对话框（浮动窗口）
        let ctx = ui.ctx().clone();
        if let Some(cfg) = self.connect_form.show(&ctx) {
            self.spawn_session(cfg);
        }

        // 3) 左侧操作栏：独立全高区域
        let mut proc_click: Option<(u32, egui::Pos2)> = None;
        let mut gpu_click: Option<egui::Pos2> = None;
        if !sidebar_collapsed() {
            egui::Panel::left("sidebar")
                .resizable(true)
                .default_size(300.0)
                .size_range(220.0..=460.0)
                .frame(
                    egui::Frame::new()
                        .fill(Palette::PANEL)
                        .inner_margin(egui::Margin {
                            left: 10,
                            right: 10,
                            top: 8,
                            bottom: 8,
                        }),
                )
                .show_inside(ui, |ui| {
                    // 背景层右键弹语言菜单：在子控件之前注册，置于最底层 z 序，
                    // 这样不会抢走进程行/网卡/IP 等子控件的左键；空白处右键仍可触发。
                    let bg = ui.interact(
                        ui.max_rect(),
                        ui.id().with("sidebar_bg"),
                        egui::Sense::click(),
                    );
                    // 监控栏右键：语言 / 字体大小 / 折叠开关 / 本机 API / 强制 X11 的统一入口
                    view_context_menu(&bg);
                    match self.active {
                        Some(idx) if idx < self.sessions.len() => {
                            let s = &mut self.sessions[idx];
                            let mon = s.monitor_ok;
                            let mut claude_install = false;
                            let mut tmux_kill: Option<(String, bool)> = None;
                            sidebar::show(
                                ui,
                                s.sysinfo.as_ref(),
                                &mut s.net_hist,
                                &mut s.selected_nic,
                                &mut s.proc_sort_mem,
                                &mut proc_click,
                                &mut gpu_click,
                                mon,
                                // 本机 worker 不处理安装命令：本机标签只看不装
                                !s.cfg.is_local(),
                                &mut claude_install,
                                s.cfg.tmux_session.as_deref(),
                                &mut tmux_kill,
                            );
                            if let Some((name, attached)) = tmux_kill {
                                self.pending_tmux_kill = Some((s.uid, name, attached));
                            }
                            if claude_install {
                                let _ = s.cmd_tx.send(crate::proto::UiCommand::InstallClaudeMonitor);
                                s.status = crate::i18n::tr(
                                    "正在启用 Claude 监控 …",
                                    "Enabling Claude monitor …",
                                )
                                .into();
                            }
                        }
                        _ => {
                            ui.add_space(16.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(egui_phosphor::regular::PLUGS)
                                        .size(28.0)
                                        .color(Palette::TEXT_DIM),
                                );
                                ui.label(
                                    RichText::new(crate::i18n::tr("未连接", "Not connected"))
                                        .color(Palette::TEXT_DIM),
                                );
                            });
                        }
                    }
                });
        } else {
            // 折叠态：保留一条细边，提供展开按钮 + 同样的右键菜单（否则收起后无处可点回来）
            egui::Panel::left("sidebar_strip")
                .resizable(false)
                .default_size(20.0)
                .size_range(20.0..=20.0)
                .frame(
                    egui::Frame::new()
                        .fill(Palette::PANEL_2)
                        .inner_margin(egui::Margin::same(2)),
                )
                .show_inside(ui, |ui| {
                    let bg = ui.interact(
                        ui.max_rect(),
                        ui.id().with("sidebar_strip_bg"),
                        egui::Sense::click(),
                    );
                    view_context_menu(&bg);
                    ui.add_space(4.0);
                    ui.vertical_centered(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(egui_phosphor::regular::CARET_RIGHT)
                                        .size(14.0)
                                        .color(Palette::TEXT_DIM),
                                )
                                .frame(false),
                            )
                            .on_hover_text(crate::i18n::tr(
                                "展开系统监控栏",
                                "Expand monitor sidebar",
                            ))
                            .clicked()
                        {
                            set_sidebar_collapsed(false);
                        }
                    });
                });
        }
        // 进程行被点击：打开详情小窗并请求详情
        if let Some((pid, pos)) = proc_click {
            let mut popup = None;
            if let Some(s) = self.active.and_then(|i| self.sessions.get(i)) {
                if let Some(p) = s
                    .sysinfo
                    .as_ref()
                    .and_then(|si| si.procs.iter().find(|p| p.pid == pid))
                {
                    popup = Some(ProcPopup {
                        pid,
                        name: p.name.clone(),
                        cpu: p.cpu,
                        mem: p.mem,
                        pos,
                        cmd: String::new(),
                        cwd: String::new(),
                        exe: String::new(),
                        copied_t: None,
                        confirm_kill: false,
                        uid: s.uid,
                    });
                }
                let _ = s.cmd_tx.send(UiCommand::ProcDetail(pid));
            }
            if let Some(pp) = popup {
                self.popups.proc = Some(pp);
                self.popups.proc_just_opened = true;
            }
        }
        if let Some(pos) = gpu_click {
            self.popups.gpu = Some(pos);
            self.popups.gpu_just_opened = true;
        }

        // Ctrl+Tab / Ctrl+Shift+Tab 切换会话标签（仅存在多标签时消费，单标签时透传给终端内 TUI/tmux）
        if session::tab_root_indices(&self.sessions).len() > 1 {
            let ctx = ui.ctx();
            if ctx.input_mut(|i| {
                i.consume_key(
                    egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                    egui::Key::Tab,
                )
            }) {
                self.switch_tab(-1);
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Tab)) {
                self.switch_tab(1);
            }
        }

        // 4) 顶部选项卡（仅位于右侧区域之上）
        self.top_tabs(ui);

        // 4.5) 命令广播栏
        self.broadcast_bar(ui);

        // 5) 右侧主体
        match self.active {
            Some(idx) if idx < self.sessions.len() => self.right_body(ui, idx),
            _ => self.welcome(ui),
        }

        // 顶部浮层提示（撤销结果等醒目反馈）
        self.toast_overlay(&ctx);

        // 右上角终端通知浮层（AI CLI 响铃 / OSC 9/777）
        self.ai_notice_overlay(&ctx);

        // 传输进度浮窗
        self.transfer_window(&ctx);

        // 目录占用分析
        self.usage_window(&ctx);

        // 端口转发管理浮窗
        self.forward_window(&ctx);

        // 进程详情小窗
        self.proc_popup_window(&ctx);

        // 「关于」弹框（右键菜单触发）
        about_window(&ctx);

        // 使用帮助：独立的系统窗口（标签栏 / 欢迎页 / 连接窗口 / 右键菜单都能打开）
        help_window::help_window(&ctx);

        // GPU 详情小窗
        self.gpu_popup_window(&ctx);

        // 文本编辑器浮窗
        self.editor_window(&ctx);

        // 看图工具浮窗
        self.image_window(&ctx);

        // 未知主机指纹确认（TOFU）
        self.host_key_dialog(&ctx);

        // 键盘交互认证（OTP / 2FA）
        self.kbd_prompt_dialog(&ctx);

        // 关闭活动标签二次确认
        self.close_tab_dialog(&ctx);
        self.tmux_kill_dialog(&ctx);

        // 粘贴确认（跨服务器：含「直传/中转」互斥选择）
        self.paste_confirm_dialog(&ctx);
        // 直传目标主机密钥未记录时的 TOFU 确认
        self.direct_hostkey_dialog(&ctx);
        // 直传失败后的「必须改用中转」提醒
        self.direct_fallback_dialog(&ctx);

        // 命令片段库
        self.snippets_window(&ctx);

        // 关闭确认：仍有会话连接时，先弹确认
        self.handle_close(&ctx);
        self.handle_ai_open_consent(&ctx);

        // 自检截图驱动
        self.drive_screenshot(&ctx);

        // 所有控件画完之后：本帧无人上报 o.ime 时沿用上一帧矩形（含整窗失焦催出的那一帧），
        // 避免 X11 销毁/重建输入上下文、把部分输入法打回英文。
        crate::ui::ime_keepalive::keep_ime_alive(ui.ctx(), &mut self.ime_sticky);
    }
}
