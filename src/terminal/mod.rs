//! 终端模拟：用 `vt100` 维护屏幕模型，并在 egui 中以等宽字体逐格渲染；
//! 同时把键盘事件编码为终端字节流。

use egui::{FontId, Key, Rect, Sense, Vec2};

mod default;
mod feed;
mod input;
mod keys;
mod osc;
mod paint;
mod search;
mod selection;
mod theme;
mod ui_paint;
mod vt;

use input::HistState;
pub(crate) use osc::open_url;
use keys::{encode_mouse, HeldButtons};
use search::{Find, FindAction};
pub use theme::current_bg;
use theme::{term_theme, TERM_THEMES};
use ui_paint::PaintParams;

/// 默认字号（pt）。
const FONT_SIZE: f32 = 14.0;

/// 回看缓冲行数（固定默认，不做配置以免右键菜单过重；够覆盖常见回看需求）。
const DEFAULT_SCROLLBACK: usize = 5000;

/// 一条待上报的「终端通知」：BEL 响铃（Claude Code 等 AI CLI 等待确认/任务完成时的
/// 标准提示信号）或 OSC 9 / OSC 777 notify 序列。
pub struct TermNotice {
    /// OSC 通知标题（BEL 时 None，由 App 层生成「响铃提醒」类标题）
    pub title: Option<String>,
    /// 正文/预览（OSC 通知正文；BEL 时为光标所在行的文本预览——确认菜单常显示在这行）
    pub body: String,
    /// 类别。终端层只负责如实上报「发生了什么」，弹不弹由 App 层按策略决定
    /// （见 `frame.rs` 的通知过滤与 `store::AiNotifyMode`）。
    pub kind: NoticeKind,
}

/// 一条终端通知的类别来源。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoticeKind {
    /// iShell 自己装的 hook 明确标了「需要人干涉」（等待确认/等待输入）。
    Need,
    /// iShell hook 明确标了「任务完成」。
    Done,
    /// 第三方程序主动发的 OSC 9/777，但没带类别标记（codex、`printf '\e]9;...\a'` 等）。
    /// 发这个序列本身就是程序在明确要求「提醒用户」，所以照弹，只是分不出档。
    Untagged,
    /// 裸 BEL 响铃。
    ///
    /// **App 层不会为它弹通知。** 它和 shell 补全失败、readline 报错发的是同一个字节，
    /// 而 Claude Code 在既不是「等你确认」也不是「任务完成」的时候同样会响它——拿它当
    /// 判据必然误报，这正是「通知不准确」的根因。要准确分档只能靠发送方标注，也就是
    /// iShell 装的那个 hook（见 `NOTICE_TAG_*`）。
    ///
    /// 仍然如实上报而不是在终端层就丢掉：终端层的职责是解析、不是决定策略。放在 App 层
    /// 意味着以后要加「也提醒裸响铃」这档设置时，不用再动解析器。
    Bell,
}

/// iShell 自己装的 hook 用 OSC 777 的**标题位**打这个标记，好让通知能被分档过滤。
///
/// 为什么必须由发送方标注、不能靠内容猜：裸 BEL 和第三方的 OSC 9 里没有任何东西能区分
/// 「AI 在等你确认」和「任务跑完了」——按关键字猜必然时对时错。iShell 装 hook 时既然自己
/// 生成命令，就顺手把类别写进去；猜不出来的一律当「需要人干涉」，宁可多提醒也不漏掉。
pub const NOTICE_TAG_DONE: &str = "ishell:done";
pub const NOTICE_TAG_NEED: &str = "ishell:need";

/// 一条待吞除的回显武装记录：对应一次「我们替用户/AI 键入命令」的打字。
/// `expect` 是被打字命令的原文（终端会原样回显）；`pos` 是已匹配的前缀长度
/// （`pos == expect.len()` 即命令体已吞完、正在吞紧随的回车换行）；`pending` 是部分匹配中
/// 暂存的疑似字节（证明是巧合后还给真实输出，不能凭空丢）；`head_since` 见 [`ECHO_ARM_TTL`]。
struct EchoArm {
    expect: Vec<u8>,
    pos: usize,
    pending: Vec<u8>,
    /// 这条记录**成为队首**的时刻（入队时若队列本来就空，就是入队时刻；否则在前一条出队时
    /// 刷新）。只有队首会参与匹配，用入队时刻计时会把「排在后面干等」也算进寿命。
    head_since: std::time::Instant,
    /// 部分匹配（pos>0）期间已连续吞掉的 `\r`/`\n` 个数。真实输出偶发首字节命中 expect
    /// 后紧跟用户回车时，旧逻辑会无限吞换行并把行黏在一起；设上限后超限按失配自愈。
    newlines_swallowed: u8,
}

/// 队首武装记录的寿命上限：超过它还一个字节都没匹配上（`pos == 0`），就丢弃这条记录。
///
/// **这是 FIFO 队列的自愈机制，不能省。** 回显要走一个远端往返才回来，正常情况下远小于
/// 这个窗口；而「永远等不到回显」是真实存在的：命令让前台程序进了 raw 模式（`vim`）后，
/// 紧跟着打的哨兵行根本不会被 tty 回显，那条记录就永远停在 `pos == 0`。队首不出队，
/// 后面排队的记录一条都轮不到——整条连接的回显吞除从此失效，而且队首每撞上一个与
/// `expect[0]` 相同的字节就会把紧随的换行吞掉（见 `strip_echo` 的部分匹配分支），
/// 屏幕上表现为行与行黏连。改队列之前，这种卡死会被下一次 `expect_echo` 的整体覆写冲掉，
/// 是自愈的；队列语义下必须由这个 TTL 把自愈补回来。
///
/// **5 秒 > 自动注入的 2 秒静止窗口，这是有意的取舍。** 两者相等的话能得到「闸门一开，
/// 队首必定干净」这个漂亮的不变量；但代价是：链路慢到回显往返超过 2 秒时，一条**正常**的
/// 武装会被误丢，那行命令的回显就原样留在用户屏幕上。两种错法的后果同为「漏一行回显」，
/// 而卡死本来就是异常路径、误丢却打在正常路径上——所以宁可让卡死多活 3 秒。落在 2~5 秒
/// 之间的那一次注入，其回显会漏出一行，不会丢数据也不会串到别的命令里。
const ECHO_ARM_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// 部分匹配期间最多吞几个连续换行。注入命令极少跨行回显；超过此数几乎肯定是
/// 「巧合前缀 + 用户真实回车」——继续吞会把命令行与输出黏成一行，且队列可能卡死。
/// 取 1：允许一次异常折行字节，`\r\n` 的第二字节会触发自愈（见对应单测）。
const ECHO_PARTIAL_NEWLINE_CAP: u8 = 1;

pub struct Terminal {
    parser: vt100::Parser,
    cols: u16,
    rows: u16,
    scrollback: usize,
    /// 可调字号（Ctrl+滚轮）
    font_size: f32,
    /// 选区两端（**绝对历史行** row + 屏幕列 col）；None 表示无选区。
    /// 绝对行锚定内容本身：本地滚动、远端新输出上滚、scrollback 修剪后选区都不漂移
    /// （视图坐标会随 scrollback 偏移变化，曾致「滚动后选区停在屏幕原位、复制到错位内容」）。
    sel_anchor: Option<(usize, u16)>,
    sel_cursor: Option<(usize, u16)>,
    /// 系统剪贴板（懒初始化，用于右键粘贴）
    clipboard: Option<arboard::Clipboard>,
    /// 剪贴板里是**图片**时的粘贴请求：PNG 字节。终端自己没法把图片喂给远端程序，
    /// 交给 App 落地成文件（远端会话则上传上去），再把路径打进终端——AI CLI 认路径。
    paste_image: Option<Vec<u8>>,
    /// 本轮 Ctrl+V 有没有产生过 `Event::Paste`（等价于「剪贴板里有文本」）。见 `input.rs`
    /// 里那段关于 egui-winit 在按下时就吞掉 Ctrl+V 的说明。
    saw_text_paste: bool,
    /// 上一次 V **按下**的事件有没有到达过我们。裸 V 会到；被 egui-winit 当成粘贴命令吞掉的
    /// Ctrl+V / Ctrl+Shift+V 不会到。这是「这一下 V 是不是粘贴」的判据之一，另一条是
    /// `paste_chord`（输入法吞掉的 v 也没有按下）。不看**松开时**的修饰键——松开 Ctrl 和
    /// 松开 V 的先后是任意的，按松开时的修饰键判会时灵时不灵。
    saw_v_press: bool,
    /// 粘贴修饰键（macOS 的 Cmd / 其他平台的 Ctrl，即 egui 的 `modifiers.command`）按着、
    /// 之后还没有别的输入。egui 只在按着它时才吞掉 V 的按下，所以「被吞的粘贴」必须有它；
    /// 输入法吞掉 v 的按下、只留下松开（拼音 ü）时没有它。见 `collect_input` 里 V 松开的分支。
    paste_chord: bool,
    /// 终端配色索引（见 TERM_THEMES）；全局共享，切一个即全部同步
    theme: u8,
    /// 当前输入行的影子缓冲（用于前缀历史搜索）
    input_line: String,
    /// 本会话命令历史
    history: Vec<String>,
    /// 历史前缀搜索状态
    hist: Option<HistState>,
    /// 终端内容搜索
    find: Option<Find>,
    /// 当前命中所在的屏幕行（高亮用）
    search_hl: Option<u16>,
    /// 鼠标上报模式下当前按住的按钮（支持多键同持）
    held_btns: HeldButtons,
    /// 一次 Shift+右键已转发给远端、释放还没转发（见 `ui()` 里的右键转发块）。
    right_fwd: bool,
    /// OSC 52 刚写过剪贴板：写入的字符数，等 App 取走弹提示。
    clipboard_note: Option<usize>,
    /// shell 集成（OSC 133）的 token：只认带 `aid=<它>` 的标记。None = 没注入过我们的片段，
    /// 一条 133 都不认（见 `set_integration_token`）。
    osc133_token: Option<String>,
    /// 首次 `ui()` 是否已完成初始布局尺寸对齐（首次跳过 130ms resize 去抖，避免 PTY 先按 80×24 启动）。
    has_initial_size: bool,
    /// OSC 通知限速窗口：(窗口起点, 窗口内已放行的条数)。
    notice_window: (std::time::Instant, u32),
    /// 上一次上报的鼠标移动：(行, 列, 按钮码)。同一格内的移动不重复上报。
    last_motion: Option<(u16, u16, u8)>,
    /// 最近一次鼠标上报坐标（离开上报模式时用于合成释放事件）。
    last_mouse_cell: (u16, u16),
    /// 离散滚轮路径（鼠标上报 / 备用屏转方向键）的亚行余量，攒够一行才发一步。
    wheel_accum: f32,
    /// 水平滚轮余量（鼠标上报 66/67）。
    wheel_accum_x: f32,
    /// 输入行影子已不可信（按过跟踪不了的键）：到下一次回车 / Ctrl+C 为止停用本地前缀历史。
    input_untracked: bool,
    /// 跨数据块暂存的不完整 UTF-8 尾字节（避免多字节中文被拆分后乱码）
    utf8_pending: Vec<u8>,
    /// 跨数据块暂存的未终止字符串类转义序列（OSC/DCS…），供通知扫描拼接。
    /// 与 `utf8_pending` 不同，它**不影响**喂给 vt100 的字节，只服务于通知/响铃识别。
    /// 详见 `feed()` 里 `NOTICE_TAIL_CAP` 那段说明。
    notice_tail: Vec<u8>,
    /// 外部（如「在终端 cd 到此处」）请求下一帧聚焦终端
    focus_req: bool,
    /// 会话日志：开启后把远端原始字节追加写入该文件（typescript 式）
    log_file: Option<std::fs::File>,
    /// 关键字高亮（ERROR/WARN 等）开关
    highlight: bool,
    /// 由 OSC 7 解析到的当前工作目录（用于断线重连后恢复）
    osc7_cwd: Option<String>,
    /// 由 OSC 0/2 设置的动态窗口标题；标签栏优先显示，空/`None` 回落到连接名
    window_title: Option<String>,
    /// 右键菜单「在文件列表中显示当前目录」请求：App 取走后导航文件区
    reveal_cwd: Option<String>,
    /// 无 cwd 时点该菜单 → 请求 App 弹确认框注入 OSC 7
    inject_request: bool,
    /// 回显吞除队列：每条「我们替用户/AI 键入的命令」对应一条武装记录，按打字先后排队。
    /// 到达的字节与**队首**记录做前缀匹配；队首完整命中（含尾随换行）后出队、同一字节
    /// 继续与新的队首比较。不再是一次武装整体覆写上一条——哨兵吞除与自动注入（OSC 7/
    /// cwd 恢复）的回显可以同时挂着：谁先打字谁先回显，tty 输出顺序与打字
    /// 顺序一致，FIFO 天然对齐。深度有界（见 `expect_echo`），溢出丢最旧的一条（回显漏出
    /// 可见）而不是无限攒。
    echo_queue: std::collections::VecDeque<EchoArm>,
    /// 队列溢出丢弃队首时，若队首正卡在部分匹配，其 `pending` 是真实输出字节——
    /// 不能随记录一起丢掉（否则屏幕缺字）。下一次 `strip_echo` 开头吐出。
    echo_orphan_pending: Vec<u8>,
    /// 上一次 `expect_echo` 武装的时刻：见 `injection_idle_for`
    echo_armed_at: Option<std::time::Instant>,
    /// 本次连接里是否见过 OSC 133（shell 集成片段已生效）。见 `shell_integration_active`。
    shell_integration: bool,
    /// 本次连接里是否见过 OSC 133 的 **`C`**（命令开始执行）。用来区分「这个 shell 发不出
    /// `C`」和「这条 `D` 是杂散的」——两者的现象都是「收到 D 时没见过 C」，处理方式却相反。
    /// 见 `capture_progress` 的收束判据。
    shell_integration_c: bool,
    /// IME 预编辑串（拼音组字中的未提交文本），显示在光标处
    ime_preedit: String,
    /// 上一帧焦点状态（仅用于焦点变化时打印诊断日志）
    prev_focused: bool,
    /// 上次是否处于备用屏（vim/less 等）；用于离开备用屏时恢复光标可见，防「光标丢失」
    prev_alt: bool,
    /// 正在拖动右侧滚动条（区别于拖动选择文本）
    sb_dragging: bool,
    /// AI/MCP 命令补全检测：等待中的哨兵前缀 + 滑动扫描缓冲（与 `strip_echo` 完全独立的
    /// 状态，避免耦合到已在生产使用的回显吞除逻辑）。见 `feed.rs` 里的扫描步骤。
    ai_capture: Option<AiCapture>,
    /// 哨兵命中后的 (退出码, 纯文本输出)，供 App 每帧取走（None=尚未完成/无正在等待的捕获）。
    ai_done: Option<(i32, String)>,
    /// 普通屏本地回滚的像素余量：smooth_scroll_delta 带惯性，连续多帧的小增量若逐帧
    /// round 会一直得 0（触控板/平滑滚轮尤其明显），导致"滚了但纹丝不动"。这里跨帧
    /// 累计，凑够一整行才真正推动 vt100 scrollback，不足一行的余量保留到下一帧。
    local_scroll_accum: f32,
    /// 最近一次收到远端输出的时刻（feed 更新）：「是否疑似在跑前台任务」的判定信号之一
    last_output_at: Option<std::time::Instant>,
    /// 最近一次用户键盘输入的时刻（Text/Key/Paste/IME）：自动注入类操作（MCP 配对
    /// export）必须等用户停笔，否则注入字符会插进用户正在输入的命令里
    last_input_at: Option<std::time::Instant>,
    /// 待上报的终端通知（BEL 响铃 / OSC 9 / OSC 777 notify），由 App 每帧取走渲染浮层
    notices: Vec<TermNotice>,
    /// 右键菜单「配置 AI 完成通知」请求：App 取走后往本终端打一条安装命令（见 layout_body）。
    notify_setup_request: bool,
    /// 右键菜单「把 AI 控制代理装到这台服务器」请求：App 取走后下发 `DeployMcpAgent`。
    deploy_agent_request: bool,
    /// 本标签里是否**跑过** AI CLI（claude/codex 等）。裸 BEL 只有在这个标志为真时才当通知，
    /// 否则普通 shell 的补全失败/readline 报错会让每个标签都在弹提醒。见 `is_ai_cli_command`。
    ///
    /// 为什么只能是**粘性**的（一旦置位就不再撤销）：`commit_line` 对任何裸回车都会触发，
    /// 包括你在 claude 里敲提示词后按的那个回车——iShell 分不出这个回车是给 shell 的还是给
    /// 前台程序的。所以「下一条非 AI 命令就清除」行不通：claude 自己的提示词会立刻把标志清掉。
    /// 代价是 claude 退出后同一标签的 BEL 噪音会回来，换新标签即可。
    ai_cli_seen: bool,
    /// URL / 关键字高亮的行内容缓存（key=行内容哈希）：命中后跳过每帧逐行的正则/关键字
    /// 扫描——高速输出满帧率时的主要 CPU 热点之一。容量封顶，满时清空重建（代价一次扫描）。
    url_cache: std::collections::HashMap<u64, Vec<(u16, u16, String)>>,
    hl_cache: std::collections::HashMap<u64, Vec<Option<egui::Color32>>>,
    /// 终端查询序列可能跨 SSH 数据块；暂存尚不能确定是否为完整查询的短尾。
    query_tail: Vec<u8>,
    /// OSC 8 当前激活的超链接 URL（`ESC]8;;urlST` … `ESC]8;;ST` 之间）。
    osc8_url: Option<String>,
    /// 当前链接起点：`(历史绝对行, 列)`。结束或切换时与当前光标收成 `osc8_spans`。
    osc8_anchor: Option<(usize, u16)>,
    /// 已闭合的 OSC 8 区间：`(绝对行, 起始列, 结束列含, url)`，供点击打开。
    osc8_spans: Vec<(usize, u16, u16, String)>,
    /// 结尾停在一条**未完成 CSI**（`ESC [` 还没等到终结字节）时暂存的那几个字节，下一块拼回前面。
    ///
    /// 与 `utf8_pending` 同类：这是**真的从字节流里扣下来**的，不是副本。vt100 自己能处理被切断的
    /// CSI，本来不需要帮忙；要帮忙的是 `feed()` 里对 `ESC[2J` / `ESC[3J` 的**子串匹配**——它是在
    /// 单次 feed 的字节上做的，一条 4 字节的序列被 SSH 切在中间，两包各看到半截、谁都匹配不上，
    /// 于是「重建解析器真正清空回滚缓冲」那条特殊路径整个不执行：用户 clear 完还能往上滚出旧内容。
    /// 只暂存 `CSI_TAIL_CAP` 以内的短序列——`ESC[2J`/`ESC[3J` 都只有 4 字节，长参数的 CSI 与这里
    /// 的识别无关，不必为它们攒缓冲。
    csi_pending: Vec<u8>,
    /// 「同步输出」帧缓冲（DEC 私有模式 2026）：`ESC[?2026h`…`ESC[?2026l` 之间的一整帧
    /// 先攒在这里、不喂解析器，到 `2026l` 才一次性 `process`——帧内的中间态（整屏擦除、
    /// 逐行清空重建）永远不会上屏。kimi/codex 这类「内联视口」TUI 每帧都靠它把整框重绘
    /// 包成原子操作；不识别 2026 的终端会把中间态逐数据包画出来，表现为内容持续「跳跃」。
    /// 标记本身不喂给 vt100（它的 unhandled 回调是空操作，喂了也无意义），只在这里消费。
    sync_buf: Vec<u8>,
    /// 当前是否处于 2026 帧内（见到 `2026h` 置真，`2026l`/看门狗/上限 flush 时清假）。
    /// resize 重建解析器时不清它：攒着的半帧之后照常灌进新解析器，顺序不变。
    sync_active: bool,
    /// 帧开始时刻，看门狗判据：程序崩溃在帧中间（`2026l` 永远不来）时，下一包到达会把
    /// 超过 `SYNC_WATCHDOG` 的半帧强刷上去——宁可画半帧也不能让画面永久冻结。
    sync_since: std::time::Instant,
    /// resize 去抖：拖拽窗口时每帧尺寸都在变，若每帧都真正 resize（普通屏会序列化整缓冲+重建
    /// 解析器重放，且向远端连发 SIGWINCH）会导致 codex 等自绘 TUI 反复重绘「历史从头刷到尾」。
    /// 这里只记录目标尺寸+首次出现时刻，稳定 ~130ms 后才真正 resize（本地重排 + 上报远端一次）。
    pending_resize: Option<((u16, u16), std::time::Instant)>,
}

struct AiCapture {
    mode: CaptureMode,
    /// 武装以来喂入的原始字节（命令结束前的这段即命令输出，剥 ANSI 后返回给 AI）。
    /// 超过上限会从前端裁掉最早的部分并标记 `truncated`（极端长输出兜底，不做无界增长）。
    buf: Vec<u8>,
    truncated: bool,
}

/// AI 命令「何时算跑完、退出码是多少」的两种判据。
///
/// - [`CaptureMode::Integration`] 是**首选**：shell 集成（OSC 133）由 shell 自己在执行前/
///   打印提示符时发序列，不往 tty 里多打任何东西——读 stdin 的程序（cat/REPL/ssh）吃不掉它，
///   也没有回显要吞、没有「命令形态吞掉哨兵」那一族问题，退出码来自 shell 的 `$?`。
/// - [`CaptureMode::Sentinel`] 是**回退**：目标 shell 不支持集成片段（fish/csh、或注入还没
///   发生）时，仍用「多打一行 printf 哨兵」的老办法。它脆弱的地方一条没少，所以只在集成
///   不可用时才用（见 `Terminal::shell_integration_active`）。
enum CaptureMode {
    /// 哨兵前缀（含唯一 nonce，以真实 0x1E 开头），命中后紧跟的数字到下一个 `\x1e` 即退出码。
    Sentinel { prefix: Vec<u8> },
    /// 等 OSC 133：`C` 到达时把它之前的字节（命令行回显等）丢掉，`D;<code>` 到达即完成。
    ///
    /// `started` 记录「本次运行已经收到过 `C`」，并且**参与收束判据**：只有
    /// `started` 或「这个 shell 从来发不出 `C`」（`shell_integration_c == false`）时，
    /// `D` 才算本次运行的结束。两种「收到 D 却没见过 C」必须分开处理：
    /// - shell 发不出 `C`（bash < 4.4 没有 PS0）——这是降级，`D` 要认，代价是输出多带一段
    ///   命令行回显，由调用方的 trim 处理；
    /// - shell 发得出 `C`，这条 `D` 却没有配对的 `C`——这是**杂散 D**，必须忽略。空行
    ///   （裸回车）就会产生它：bash 不展开 PS0（无 `C`）却照常跑 PROMPT_COMMAND（有 `D`），
    ///   而且带的是**上一条**命令的 `$?`。认下来就是「命令没跑就报完成、退出码还是别人的」。
    Integration { started: bool },
}

/// 逐行裁掉行尾空白，再裁掉结尾的连续空行——`screen_text`/`history_text` 共用的收尾步骤。
fn finalize_lines(lines: Vec<String>) -> Vec<String> {
    let mut lines: Vec<String> = lines
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

impl Terminal {
    pub fn new() -> Self {
        Self {
            parser: vt100::Parser::new(24, 80, DEFAULT_SCROLLBACK),
            cols: 80,
            rows: 24,
            scrollback: 0,
            font_size: crate::store::load_term_font().unwrap_or(FONT_SIZE),
            sel_anchor: None,
            sel_cursor: None,
            clipboard: None,
            theme: term_theme().load(std::sync::atomic::Ordering::Relaxed), // 全局配色，沿用上次选择

            input_line: String::new(),
            history: Vec::new(),
            hist: None,
            find: None,
            search_hl: None,
            paste_image: None,
            saw_text_paste: false,
            saw_v_press: false,
            paste_chord: false,
            held_btns: HeldButtons::default(),
            right_fwd: false,
            clipboard_note: None,
            osc133_token: None,
            has_initial_size: false,
            notice_window: (std::time::Instant::now(), 0),
            last_motion: None,
            last_mouse_cell: (0, 0),
            wheel_accum: 0.0,
            wheel_accum_x: 0.0,
            input_untracked: false,
            utf8_pending: Vec::new(),
            notice_tail: Vec::new(),
            focus_req: false,
            log_file: None,
            highlight: true,
            osc7_cwd: None,
            window_title: None,
            reveal_cwd: None,
            inject_request: false,
            echo_queue: Default::default(),
            echo_orphan_pending: Vec::new(),
            echo_armed_at: None,
            shell_integration: false,
            shell_integration_c: false,
            ime_preedit: String::new(),
            prev_focused: false,
            local_scroll_accum: 0.0,
            last_output_at: None,
            last_input_at: None,
            notices: Vec::new(),
            notify_setup_request: false,
            deploy_agent_request: false,
            ai_cli_seen: false,
            url_cache: std::collections::HashMap::new(),
            hl_cache: std::collections::HashMap::new(),
            query_tail: Vec::new(),
            osc8_url: None,
            osc8_anchor: None,
            osc8_spans: Vec::new(),
            csi_pending: Vec::new(),
            sync_buf: Vec::new(),
            sync_active: false,
            sync_since: std::time::Instant::now(),
            prev_alt: false,
            sb_dragging: false,
            ai_capture: None,
            ai_done: None,
            pending_resize: None,
        }
    }

    /// 由 OSC 7 解析到的当前工作目录（若 shell 上报）。
    pub fn cwd(&self) -> Option<&str> {
        self.osc7_cwd.as_deref()
    }

    /// 由 OSC 0/2 设置的动态窗口标题（若远端上报）。
    pub fn window_title(&self) -> Option<&str> {
        self.window_title.as_deref()
    }
    /// 取走「在文件列表中显示当前目录」请求（右键菜单触发）。
    pub fn take_reveal_cwd(&mut self) -> Option<String> {
        self.reveal_cwd.take()
    }
    /// 取走「粘贴了一张图片」请求（PNG 字节）。由 App 落地/上传后把路径打进终端。
    pub fn take_paste_image(&mut self) -> Option<Vec<u8>> {
        self.paste_image.take()
    }
    /// 把「我们替用户键入的一段文本」补进输入行影子缓冲。
    /// 影子缓冲只服务于本地前缀历史搜索，替用户键入的内容也得记上，否则接着按 ↑ 会
    /// 拿一个和屏幕上不一致的前缀去搜历史。
    pub fn push_input_line(&mut self, text: &str) {
        self.input_line.push_str(text);
        self.hist = None;
    }
    /// 取走「无 cwd 时请求注入」标志。
    pub fn take_inject_request(&mut self) -> bool {
        std::mem::take(&mut self.inject_request)
    }
    /// 登记一段「我们替用户键入」的命令文本，其 shell 回显将从输出中被吞掉（不显示在终端）。
    /// 须在发送命令后、回显到达前调用（即点击注入的同一帧）。
    ///
    /// **按打字顺序排队**（FIFO），后来的武装不再覆盖先来的：哨兵吞除与自动注入的回显
    /// 可以同时挂着，谁先打字谁先回显，顺序天然对齐。队列深度封顶 8——超出说明注入逻辑
    /// 出了异常，丢最旧的一条（它的回显会漏到屏幕上，可见）而不是无限攒内存。
    /// 等不到回显的队首由 [`ECHO_ARM_TTL`] 兜底丢弃，队列不会被一条卡死的记录堵死。
    pub fn expect_echo(&mut self, s: &str) {
        if self.echo_queue.len() >= 8 {
            log::warn!("回显吞除队列溢出（>8），丢最旧的一条武装：{:?}", s);
            if let Some(mut dropped) = self.echo_queue.pop_front() {
                // 部分匹配暂存的是真实输出，不能随武装一起扔
                self.echo_orphan_pending.append(&mut dropped.pending);
            }
        }
        self.echo_queue.push_back(EchoArm {
            expect: s.as_bytes().to_vec(),
            pos: 0,
            pending: Vec::new(),
            head_since: std::time::Instant::now(),
            newlines_swallowed: 0,
        });
        self.echo_armed_at = Some(std::time::Instant::now());
    }

    /// 距上一次「替用户键入」是否已过 `d`。自动注入类操作的节流前提之一。
    ///
    /// 不能用「队列是否非空」来判：记录命中后**就出队**了，队列空不代表回显已经回到
    /// 屏幕（也不代表没有武装——只是吞完了）。也不能只挡同一帧：回显要走一个远端往返才
    /// 回来，而注入走 `cmd_tx`，既不碰 `last_output_at` 也不碰 `last_input_at`——下一帧
    /// （重绘心跳 150/200ms）那几道「静止」判据仍然全部放行，第二条注入紧跟着第一条打出、
    /// 提示符上一片注入痕迹。这里用时间窗把两次自动注入隔开。（覆写问题本身已由
    /// `echo_queue` 的排队语义解决，覆写不再发生。）
    pub fn injection_idle_for(&self, d: std::time::Duration) -> bool {
        self.echo_armed_at.is_none_or(|t| t.elapsed() >= d)
    }

    /// 自动注入路径的吞除登记。回显吞除改为 FIFO 队列（`echo_queue`）后，注入与哨兵的
    /// 吞除按打字顺序各吞各的、不再相互覆写，这里与 `expect_echo` 不再有行为差别——
    /// 保留单独的方法名，只是让注入点在代码里自标注「这是程序替用户敲的键盘」，方便审查。
    pub fn expect_auto_inject_echo(&mut self, s: &str) {
        self.expect_echo(s);
    }

    /// 武装一次「等待哨兵」捕获：`prefix` 是唯一前缀（含 nonce），命中后紧跟的退出码数字
    /// 到下一个 `\x1e` 之间会被解析出来，见 `take_ai_done`。
    pub fn arm_ai_capture(&mut self, prefix: Vec<u8>) {
        self.arm_capture(CaptureMode::Sentinel { prefix });
    }

    /// 登记本次注入的 shell 集成片段所用的 token。此后只有带 `aid=<token>` 的 OSC 133 才算数。
    ///
    /// OSC 133 是输出里的字节，谁都能发：`cat` 一个文件、ssh 到的另一台机器的横幅、一个
    /// 网页的响应体。不校验来源的话，一段输出里的 `133;D;0` 就能让 AI 的命令捕获提前收束
    /// 并拿到一个伪造的「退出码 0」；一条 `133` 还会把集成模式永久打开。token 只存在于我们
    /// 注入的提示符钩子里，静态内容里不会有。
    pub fn set_integration_token(&mut self, token: String) {
        self.osc133_token = Some(token);
    }

    /// 武装一次 **shell 集成**捕获：不需要任何哨兵，`OSC 133;C` 起算输出、`D;<code>` 收束。
    /// 调用方须先确认 [`Self::shell_integration_active`]——否则永远等不到 D。
    pub fn arm_ai_capture_integration(&mut self) {
        self.arm_capture(CaptureMode::Integration { started: false });
    }

    fn arm_capture(&mut self, mode: CaptureMode) {
        self.ai_capture = Some(AiCapture {
            mode,
            buf: Vec::new(),
            truncated: false,
        });
        self.ai_done = None;
    }

    /// 测试用：把队首武装记录的「成为队首时刻」往前拨，免得测 [`ECHO_ARM_TTL`] 要真等 5 秒。
    #[cfg(test)]
    pub(super) fn backdate_echo_head(&mut self, by: std::time::Duration) {
        if let Some(a) = self.echo_queue.front_mut() {
            a.head_since -= by;
        }
    }

    /// 这个会话的 shell 是否已经在发 OSC 133（集成片段生效）。只要见过一条就为真——
    /// 片段注入后 shell 打印下一个提示符时就会发 `D`，所以它几乎是注入成功的同义词。
    /// 断线重连会新建 `Terminal`，标记随之复位（新 shell 尚未注入）。
    pub fn shell_integration_active(&self) -> bool {
        self.shell_integration
    }

    /// 是否已有一次 AI 捕获正在等待（同一时刻只允许一个，见调用方的 busy 判断）。
    pub fn ai_capture_pending(&self) -> bool {
        self.ai_capture.is_some()
    }

    /// 取走哨兵命中后的结果：`(退出码, 已剥离 ANSI 的纯文本输出)`（取走即清空；None=仍未完成）。
    pub fn take_ai_done(&mut self) -> Option<(i32, String)> {
        self.ai_done.take()
    }

    /// 放弃当前捕获（如 App 侧判定超时/请求被取消）。
    pub fn cancel_ai_capture(&mut self) {
        self.ai_capture = None;
        self.ai_done = None;
    }

    /// 捕获尚未完成时，看一眼「目前为止」已剥离 ANSI 的输出（不消费、不影响后续检测）。
    pub fn peek_ai_output(&self) -> Option<String> {
        self.ai_capture
            .as_ref()
            .map(|c| vt::strip_ansi_to_text(&c.buf))
    }

    /// 当前可见屏幕的纯文本（tmux capture-pane 风格），自动裁掉尾部空行。
    pub fn screen_text(&mut self) -> String {
        let saved = self.scrollback;
        if saved != 0 {
            self.parser.screen_mut().set_scrollback(0);
        }
        let cols = self.cols;
        let lines: Vec<String> = self.parser.screen().rows(0, cols).collect();
        if saved != 0 {
            self.parser.screen_mut().set_scrollback(saved);
        }
        finalize_lines(lines).join("\n")
    }

    /// 完整历史（回滚缓冲区 + 当前可见屏），从最早到最新排列；`max_lines == 0` 不限制，
    /// 否则只保留最后 `max_lines` 行（避免超长回滚一次性喂给 AI）。
    pub fn history_text(&mut self, max_lines: usize) -> String {
        let mut lines = finalize_lines(self.collect_lines());
        if max_lines > 0 && lines.len() > max_lines {
            let start = lines.len() - max_lines;
            lines.drain(..start);
        }
        lines.join("\n")
    }

    /// 请求下一帧让终端区域获得键盘焦点。
    pub fn request_focus(&mut self) {
        self.focus_req = true;
    }

    /// 取走待上报的终端通知（BEL / OSC 9 / OSC 777），供 App 渲染通知浮层。
    pub fn take_notices(&mut self) -> Vec<TermNotice> {
        std::mem::take(&mut self.notices)
    }

    /// 取走「配置 AI 完成通知」请求（右键菜单触发）。
    pub fn take_deploy_agent_request(&mut self) -> bool {
        std::mem::take(&mut self.deploy_agent_request)
    }


    pub fn take_notify_setup_request(&mut self) -> bool {
        std::mem::take(&mut self.notify_setup_request)
    }

    /// 远端输出是否已静止至少 `d`。自动注入类操作的安全前提之一（另见 `input_idle_for`）。
    ///
    /// **`None`（本次连接以来一个字节都还没收到）算不静止，不算静止。** 这一条曾经反过来
    /// 写成「视为静止」，后果是自动注入必然发生在**最不该注入的那一帧**：`do_reconnect`
    /// 会 `Terminal::new()`，`last_output_at` 归 `None`；`WorkerEvent::Connected` 在同一帧
    /// 被排空，而 `Connected` 只是「SSH 连上了」——远端的 MOTD/banner 还差一个网络往返才
    /// 到。于是「输出静止 2s」在那一帧恒真（连同 `never_typed`、`input_idle_for` 一起），
    /// 判据全部放行，`cd '…'\r` 正好打进那个即将开始吐 banner、或者停在登录脚本某个程序
    /// 上的 shell 里。
    ///
    /// 语义上也该是这样：这道判据问的是「shell 现在闲在提示符上吗」，而一个字节都没见过
    /// 的连接，我们根本还没见过它的提示符。
    pub fn output_idle_for(&self, d: std::time::Duration) -> bool {
        self.last_output_at.is_some_and(|t| t.elapsed() >= d)
    }

    pub fn last_output_at(&self) -> Option<std::time::Instant> {
        self.last_output_at
    }

    /// 本次（重）连以来用户一次键都没敲过。
    ///
    /// 自动注入（重连后 cd 回原目录）的**必要**前提。光靠「输出静止 + 用户停笔」分不清
    /// 「shell 提示符」和「某个程序正阻塞在 stdin 上」——`sudo`/`ssh` 的密码提示符
    /// 恰好也是不输出、不动的，而 `expect_echo` 还会把注入的回显吞掉，token 就这么
    /// 无声无息进了对方的 auth log。而要走到那种提示符前，用户必然先敲过命令，
    /// 所以「一个键都没敲过」能把这类场景整个排除掉。
    ///
    /// 代价：用户在连上后的静止窗口出现之前就动了键盘，本次连接不再自动注入，
    /// MCP 多机路由退回原有的「多实例弹窗选择」——是既有的降级路径，不是坏掉。
    pub fn never_typed(&self) -> bool {
        self.last_input_at.is_none()
    }

    /// 记一次「用户亲手向远端送了输入」。键盘事件在 `collect_input` 里就地记；不经过
    /// 那里的路径（右键粘贴、鼠标上报、被吞掉按下事件的 Ctrl+V、广播输入）调这个。
    pub fn note_user_input(&mut self) {
        self.last_input_at = Some(std::time::Instant::now());
    }

    /// 离散滚轮：把本帧的滚动量（单位：行）并入余量，返回该发几步（正=上，负=下）。
    /// 攒够一行才发一步——触控板/高分辨率滚轮每个事件只有零点几行，逐个取整会把每个事件
    /// 都放大成整步。每帧最多 3 步，多出来的丢掉（不让一次猛滚在之后几帧里慢慢放出来）。
    fn wheel_steps(&mut self, raw_lines: f32) -> i32 {
        if raw_lines == 0.0 {
            return 0;
        }
        // 换方向：之前同向攒下的零头作废，不然反向的第一格会被它抵掉
        if self.wheel_accum * raw_lines < 0.0 {
            self.wheel_accum = 0.0;
        }
        self.wheel_accum += raw_lines;
        let steps = self.wheel_accum.trunc();
        self.wheel_accum -= steps;
        (steps as i32).clamp(-3, 3)
    }

    fn wheel_steps_x(&mut self, raw_cols: f32) -> i32 {
        if raw_cols == 0.0 {
            return 0;
        }
        if self.wheel_accum_x * raw_cols < 0.0 {
            self.wheel_accum_x = 0.0;
        }
        self.wheel_accum_x += raw_cols;
        let steps = self.wheel_accum_x.trunc();
        self.wheel_accum_x -= steps;
        (steps as i32).clamp(-3, 3)
    }

    /// 光标所在的格子（行, 列）。
    ///
    /// 光标写满一行后「悬」在行尾等着折行时，解析器报的列等于列数（越过最后一格）。
    /// 画光标、给输入法报位置都要用格子里的坐标，所以钳回最后一列。
    pub(super) fn cursor_cell(&self) -> (u16, u16) {
        let (r, c) = self.parser.screen().cursor_position();
        (r, c.min(self.cols.saturating_sub(1)))
    }

    /// （重）连时复位输入时钟：新 shell 是全新的一轮，`never_typed` 该重新计。
    pub fn reset_input_clock(&mut self) {
        self.last_input_at = None;
    }

    /// 测试用：模拟用户敲了一下键盘。生产路径是 `collect_input`，而那条要 `egui::Ui`
    /// ——没有这个入口，「用户一动手就不许注入」这道**最要紧的**安全边界就测不到。
    #[cfg(test)]
    pub fn note_user_input_for_test(&mut self) {
        self.last_input_at = Some(std::time::Instant::now());
    }

    /// 用户是否已停笔至少 `d`：本地输入行为空，且最近无键盘事件。
    /// 不满足时往终端注入字符会插进用户正在输入的命令。
    pub fn input_idle_for(&self, d: std::time::Duration) -> bool {
        self.input_line.is_empty() && self.last_input_at.is_none_or(|t| t.elapsed() >= d)
    }

    /// 终端是否**疑似**正在运行前台任务。用于「在终端打开当前目录」
    /// 等注入式操作：任务运行时注入的字符会被前台程序吃掉或排队到任务结束后才执行，
    /// 行为不可预期。
    ///
    /// 信号（启发式，无法确知远端状态，按可靠性组合）：
    /// - 备用屏 / 鼠标上报：vim/htop/tmux 等全屏程序的确切信号
    /// - 最近 1s 内有输出：主屏上 gromacs/编译等持续刷日志的任务
    ///
    /// 长时间无输出的静默任务无法检测——注入方应配合「再次点击强制执行」的逃生口。
    ///
    /// ⚠ **不要**把应用光标模式（DECCKM，`\e[?1h`）加回来。它曾经在这里，是个反向指标：
    /// zsh 的 zle 每次进入行编辑都发 `smkx`（xterm-256color 的 `smkx=\E[?1h\E=` 含 DECCKM），
    /// 接受命令行时才发 `rmkx` 复位。实测一次 zsh 交互会话的私有模式序列正是
    /// `?1h ?2004h`（进提示符）→ `?1l ?2004l`（开始跑命令）——**空闲提示符下恒置位、真正跑
    /// 命令时反而复位**，语义与"忙"完全相反。带上它等于让所有 zsh 用户的注入类功能永久失效
    /// （MCP 自动配对更是静默失效，因为那条路径没有强制逃生口）。bash 默认 readline
    /// `enable-keypad` 为关，从不发 smkx，所以这个 bug 只在 zsh 用户身上出现。
    /// 全屏程序（vim/htop/tmux）另有 `alternate_screen` 覆盖，去掉 DECCKM 不留检测缺口。
    pub fn appears_busy(&self) -> bool {
        let s = self.parser.screen();
        if s.alternate_screen() || s.mouse_protocol_mode() != vt100::MouseProtocolMode::None {
            return true;
        }
        self.last_output_at
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1))
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// 渲染终端内容。返回本帧用户键盘输入产生的字节流（交给 worker 发送）。
    ///
    /// `focused` 表示终端区域是否持有焦点，决定是否采集键盘事件。
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Vec<u8> {
        // 从全局配色同步：任一终端切换后，所有终端下一帧统一生效
        self.theme = term_theme().load(std::sync::atomic::Ordering::Relaxed);
        // Ctrl+Shift+F 切换终端内容搜索（仅当终端或查找栏聚焦，或无其他文本控件占用键盘时响应）
        let allow_find_shortcut =
            self.prev_focused || self.find.is_some() || !ui.ctx().egui_wants_keyboard_input();
        if allow_find_shortcut
            && ui.input(|i| {
                (i.modifiers.ctrl || i.modifiers.command)
                    && i.modifiers.shift
                    && i.key_pressed(Key::F)
            })
        {
            if self.find.is_some() {
                self.find = None;
                self.search_hl = None;
                self.focus_req = true;
            } else {
                self.find = Some(Find {
                    focus: true,
                    ..Default::default()
                });
            }
        }
        if self.find.is_some() {
            match self.draw_find_bar(ui) {
                FindAction::Search => self.run_search(),
                FindAction::Step(d) => self.search_step(d),
                FindAction::Close => {
                    self.find = None;
                    self.search_hl = None;
                    self.scrollback = 0;
                    self.parser.screen_mut().set_scrollback(0);
                    self.focus_req = true;
                }
                FindAction::None => {}
            }
        }

        let font = FontId::monospace(self.font_size);
        // 以字符 'M' 的宽高度量单元格尺寸
        let (char_w_raw, glyph_h) = ui.ctx().fonts_mut(|f| {
            let w = f.glyph_width(&font, 'M');
            let h = f.row_height(&font);
            (w, h)
        });
        // 把单元格宽高吸附到「整数物理像素」：否则逐格 col*char_w 累积非整数像素位置，
        // 等宽/中文字形采样落在像素缝里 → 发虚（mac Retina 尤其明显）。
        let ppp = ui.ctx().pixels_per_point();
        let snap = |v: f32| ((v * ppp).round().max(1.0)) / ppp;
        let char_w = snap(char_w_raw);
        // 行高 = 字形高度 × 1.2，避免上下两行过挤；字形在行内纵向居中
        let char_h = snap(glyph_h * 1.2);
        let cell = Vec2::new(char_w, char_h);

        let avail = ui.available_size();
        // 申请整块区域并捕获键盘/鼠标焦点（按下即聚焦，避免拖拽/鼠标上报模式下漏聚焦）
        let (rect, resp) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        if resp.clicked() || resp.is_pointer_button_down_on() {
            resp.request_focus();
        }
        if self.focus_req {
            resp.request_focus();
            self.focus_req = false;
        }
        let focused = resp.has_focus();
        let eff_focused = focused && ui.input(|i| i.focused);
        let mut focus_out: Vec<u8> = Vec::new();
        // 诊断：焦点变化时打印一次（DEC ?1004 焦点上报依赖有效焦点；IME 保持绑定控件持焦以防 X11 重建 IC 卡死）
        if eff_focused != self.prev_focused {
            log::debug!("terminal focus = {eff_focused}");
            self.prev_focused = eff_focused;
            if self.parser.screen().focus_reporting() {
                focus_out.extend_from_slice(if eff_focused { b"\x1b[I" } else { b"\x1b[O" });
            }
            // 组字状态自愈（失焦）：把还挂在屏幕上的组字预编辑清掉。输入法半路没了
            // （fcitx 崩溃/重启、远程桌面会话切换）时 `Disabled` 永远不会来，这截拼音
            // 就会一直画在光标处，看起来像终端花了。用户「重启输入法」这条自救路径
            // 必须能把界面恢复干净。
            if !eff_focused {
                self.ime_preedit.clear();
            }
            // 「被吞掉的 Ctrl+V」的判定靠一对跨事件的标记（见 collect_input）；按键按到一半
            // 焦点换了，这对标记就不成对了，留着会让下一次粘贴判断出错。
            self.saw_v_press = false;
            self.saw_text_paste = false;
            self.paste_chord = false;
        }

        // 关键：终端聚焦时锁定 Tab / 方向键 / Esc，使其传给 shell（修复 Tab 补全），
        // 而不是被 egui 用于控件间焦点切换。
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    resp.id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                )
            });
        }

        // 根据可用区域换算行列，必要时上报 resize（由调用方读 size 比较）。
        // 首帧直接对齐真实尺寸（不走 130ms 去抖），让刚连接的 PTY 直接以真实行列启动；
        // 后续窗口缩放走 130ms 去抖，避免拖窗时向远端连发 SIGWINCH。
        let new_cols = ((avail.x - 8.0) / char_w).floor().max(2.0) as u16;
        let new_rows = (avail.y / char_h).floor().max(1.0) as u16;
        const RESIZE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(130);
        if !self.has_initial_size {
            self.has_initial_size = true;
            self.resize(new_cols, new_rows);
            self.pending_resize = None;
        } else if (new_cols, new_rows) == (self.cols, self.rows) {
            self.pending_resize = None; // 已是目标尺寸，无待决
        } else {
            let now = std::time::Instant::now();
            let started = match self.pending_resize {
                Some((sz, at)) if sz == (new_cols, new_rows) => at, // 目标未变：沿用计时起点
                _ => now, // 首次出现该目标（或目标变了）：重置计时
            };
            if now.duration_since(started) >= RESIZE_DEBOUNCE {
                self.resize(new_cols, new_rows);
                self.pending_resize = None;
            } else {
                self.pending_resize = Some(((new_cols, new_rows), started));
                // egui 无变化时不会自动重绘 → 主动安排在稳定时刻醒来应用，否则卡在旧尺寸
                ui.ctx()
                    .request_repaint_after(RESIZE_DEBOUNCE - now.duration_since(started));
            }
        }

        // 单元格定位（屏幕字符坐标）。捕获 cols/rows 副本以免与后续 &mut self 冲突。
        let (cols, rows) = (self.cols, self.rows);
        let cell_at = |pos: egui::Pos2| -> (u16, u16) {
            let c =
                (((pos.x - rect.left()) / char_w).floor() as i32).clamp(0, cols as i32 - 1) as u16;
            let r =
                (((pos.y - rect.top()) / char_h).floor() as i32).clamp(0, rows as i32 - 1) as u16;
            (r, c)
        };

        // 远端是否开启了鼠标上报（vim/htop/tmux 等）。按住 Shift 时临时强制本地选择（xterm 习惯）。
        let mmode = self.parser.screen().mouse_protocol_mode();
        let menc = self.parser.screen().mouse_protocol_encoding();
        let shift = ui.input(|i| i.modifiers.shift);
        let report_mouse = mmode != vt100::MouseProtocolMode::None && !shift;
        let mut mouse_out: Vec<u8> = Vec::new();

        // 滚轮：Ctrl 调字号；鼠标上报时发滚轮键（64/65）；全屏程序（htop/less/codex/
        // claude code 这类跑在备用屏幕、但没开鼠标上报的 TUI）转发方向键模拟滚动；
        // 否则（主屏幕、无鼠标上报）本地回滚。
        //
        // 鼠标滚轮键/方向键这两条路径都是「离散点击」语义（一次滚轮缺口 = 一次点击/
        // 一次按键），必须用本帧的原始滚轮事件，不能用 smooth_scroll_delta：后者带惯性
        // 平滑，一次真实滚动会在其后连续多帧里持续吐出衰减的非零值，若照旧按帧转换成
        // 点击/按键，会把一次滚动动作放大成几十次点击尾随发送给远端，表现为「点了但慢
        // 慢滚」的本地场景感觉正常，一到把滚轮语义变成离散点击/按键的远端 TUI 程序里就
        // 变成「越滚越快、停不下来」（这正是 claude code 里滚动特别快的根因）。本地像素级
        // 回滚（最后的 else 分支）仍用 smooth_scroll_delta，因为它要的就是这种连续平滑感。
        if resp.hovered() {
            let (smooth, raw, raw_x, zoom, wheel_alt) = ui.input(|i| {
                let mut raw_lines = 0.0f32;
                let mut raw_cols = 0.0f32;
                let mut zoom_lines = 0.0f32;
                let mut alt_mod = false;
                for ev in &i.events {
                    if let egui::Event::MouseWheel {
                        unit,
                        delta,
                        modifiers,
                        ..
                    } = ev
                    {
                        let lines = match unit {
                            egui::MouseWheelUnit::Line => delta.y,
                            egui::MouseWheelUnit::Point => delta.y / char_h,
                            egui::MouseWheelUnit::Page => delta.y * rows as f32,
                        };
                        let hcols = match unit {
                            egui::MouseWheelUnit::Line => delta.x,
                            egui::MouseWheelUnit::Point => delta.x / char_w,
                            egui::MouseWheelUnit::Page => delta.x * cols as f32,
                        };
                        if modifiers.ctrl || modifiers.command {
                            zoom_lines += lines;
                        } else {
                            raw_lines += lines;
                            raw_cols += hcols;
                            if modifiers.alt {
                                alt_mod = true;
                            }
                        }
                    }
                }
                (i.smooth_scroll_delta.y, raw_lines, raw_cols, zoom_lines, alt_mod)
            });
            let alt = self.parser.screen().alternate_screen();
            if raw != 0.0 {
                log::debug!(
                    "term scroll: alt={alt} report_mouse={report_mouse} mmode={mmode:?} \
                     menc={menc:?} app_cursor={} raw={raw:.3} smooth={smooth:.2} char_h={char_h:.2} \
                     sb_before={} accum_before={:.3}",
                    self.parser.screen().application_cursor(),
                    self.scrollback,
                    self.local_scroll_accum,
                );
            }
            if zoom != 0.0 {
                // 一次滚轮缺口 = 一级字号；不吃惯性尾巴
                self.font_size = (self.font_size + zoom.signum() * 1.0).clamp(8.0, 32.0);
                crate::store::save_term_font(self.font_size);
                self.local_scroll_accum = 0.0; // 缩放不该顺带把余量带进回滚
                self.wheel_accum = 0.0;
                self.wheel_accum_x = 0.0;
            } else if report_mouse {
                self.local_scroll_accum = 0.0; // 切换路径：旧余量不该带到鼠标上报语义里
                // X10 (`?9` Press) 协议不支持滚轮与修饰键位
                if mmode != vt100::MouseProtocolMode::Press {
                    let steps = self.wheel_steps(raw);
                    let steps_x = self.wheel_steps_x(raw_x);
                    if steps != 0 || steps_x != 0 {
                        if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                            let (r, c) = cell_at(p);
                            let mod_bits = if wheel_alt { 8u8 } else { 0 };
                            if steps != 0 {
                                let cb = (if steps > 0 { 64 } else { 65 }) + mod_bits;
                                for _ in 0..steps.abs() {
                                    encode_mouse(menc, cb, c, r, true, &mut mouse_out);
                                }
                            }
                            if steps_x != 0 {
                                let cb = (if steps_x > 0 { 66 } else { 67 }) + mod_bits;
                                for _ in 0..steps_x.abs() {
                                    encode_mouse(menc, cb, c, r, true, &mut mouse_out);
                                }
                            }
                        }
                    }
                }
            } else if alt
                && self.parser.screen().alternate_scroll()
                && mmode == vt100::MouseProtocolMode::None
            {
                // 备用屏幕且未显式关闭 `?1007`（Alternate Scroll Mode）、未开启鼠标上报时，
                // 将滚轮转换为方向键转发（less/man/htop 等）。按住 Shift 临时绕过鼠标上报时不走此路。
                self.local_scroll_accum = 0.0;
                self.wheel_accum_x = 0.0;
                let steps = self.wheel_steps(raw);
                if steps != 0 {
                    let app_cur = self.parser.screen().application_cursor();
                    let key = match (steps > 0, app_cur) {
                        (true, true) => b"\x1bOA".as_slice(),
                        (true, false) => b"\x1b[A".as_slice(),
                        (false, true) => b"\x1bOB".as_slice(),
                        (false, false) => b"\x1b[B".as_slice(),
                    };
                    for _ in 0..steps.abs() {
                        mouse_out.extend_from_slice(key);
                    }
                }
            } else if smooth != 0.0 && !alt {
                // 本地像素级回滚要的是连续平滑感，用 smooth_scroll_delta；但触控板/平滑滚轮
                // 的单帧增量常常小于半个字符高度，逐帧 round 会让这些小增量永远舍入成 0、
                // 白白丢掉（"滚了但纹丝不动"）。这里跨帧累计余量，凑够整行才真正移动
                // scrollback，不足一行的部分留到下一帧继续累加，方向反转时自然抵消。
                self.wheel_accum = 0.0;
                self.wheel_accum_x = 0.0;
                self.local_scroll_accum += smooth;
                let whole_lines = (self.local_scroll_accum / char_h).trunc() as i64;
                if whole_lines != 0 {
                    self.local_scroll_accum -= whole_lines as f32 * char_h;
                    let nb = (self.scrollback as i64 + whole_lines)
                        .clamp(0, DEFAULT_SCROLLBACK as i64) as usize;
                    self.parser.screen_mut().set_scrollback(nb);
                    let clamped = self.parser.screen().scrollback();
                    if clamped != nb {
                        self.local_scroll_accum = 0.0;
                    }
                    self.scrollback = clamped;
                    self.recompute_search_hl(); // 手动滚动：高亮跟随命中行（滚出视口才消失）
                }
            }
            if raw != 0.0 {
                log::debug!(
                    "term scroll: -> sb_after={} accum_after={:.3} max_sb={}",
                    self.scrollback,
                    self.local_scroll_accum,
                    {
                        let cur = self.scrollback;
                        self.parser.screen_mut().set_scrollback(usize::MAX);
                        let m = self.parser.screen().scrollback();
                        self.parser.screen_mut().set_scrollback(cur);
                        m
                    },
                );
            }
        }

        // 右侧滚动条几何：探测可回滚总行数（set MAX 读回再还原，仅改偏移不重排，开销很小）
        let max_sb = {
            let cur = self.scrollback;
            self.parser.screen_mut().set_scrollback(usize::MAX);
            let m = self.parser.screen().scrollback();
            self.parser.screen_mut().set_scrollback(cur);
            m
        };
        let sb_w = 8.0;
        let sb_track = Rect::from_min_max(egui::pos2(rect.right() - sb_w, rect.top()), rect.max);

        // Shift+右键：远端开着鼠标上报时转发给它（tmux / mc / vim 的右键菜单），其余右键
        // 都是本地菜单。与 xterm 惯例（Shift = 绕过上报）正好相反，但 iShell 的右键菜单承载
        // 复制 / 粘贴 / 查找，而 Claude Code 这类 TUI 开着上报却不处理右键，所以默认归本地。
        // 判据用事件自带的修饰键；释放只看这次是否转发过按下，不管 Shift 此刻还按不按着，
        // 否则先松 Shift 的话远端收不到释放。
        let mut right_fwd_click = false; // 这一帧是一次被转发的右键点击：本地菜单不弹
        if mmode != vt100::MouseProtocolMode::None || self.right_fwd {
            let term_layer = resp.layer_id;
            let ctx = ui.ctx().clone();
            let events = ui.input(|i| i.events.clone());
            let cur_mods = ui.input(|i| i.modifiers);
            for ev in &events {
                match ev {
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers,
                    } => {
                        let mut cb = 2u8;
                        if mmode != vt100::MouseProtocolMode::Press {
                            if modifiers.alt {
                                cb += 8;
                            }
                            if modifiers.ctrl {
                                cb += 16;
                            }
                        }
                        let (r, c) = cell_at(*pos);
                        if *pressed {
                            let on_top =
                                rect.contains(*pos) && ctx.layer_id_at(*pos) == Some(term_layer);
                            if modifiers.shift && mmode != vt100::MouseProtocolMode::None && on_top
                            {
                                self.right_fwd = true;
                                self.last_mouse_cell = (r, c);
                                encode_mouse(menc, cb, c, r, true, &mut mouse_out);
                            }
                        } else if self.right_fwd {
                            self.right_fwd = false;
                            right_fwd_click = true;
                            // 远端关闭鼠标上报（None）或处于 X10(Press) 时均不上报释放
                            if !matches!(
                                mmode,
                                vt100::MouseProtocolMode::None | vt100::MouseProtocolMode::Press
                            ) {
                                let rel = if menc == vt100::MouseProtocolEncoding::Sgr {
                                    cb
                                } else {
                                    3 + (cb - 2)
                                };
                                encode_mouse(menc, rel, c, r, false, &mut mouse_out);
                            }
                        }
                    }
                    // Shift+右键拖拽期间（Shift 仍按着，不走下方 report_mouse 分支）：补发右键移动事件
                    egui::Event::PointerMoved(pos)
                        if self.right_fwd
                            && !report_mouse
                            && matches!(
                                mmode,
                                vt100::MouseProtocolMode::ButtonMotion
                                    | vt100::MouseProtocolMode::AnyMotion
                            ) =>
                    {
                        let (r, c) = cell_at(*pos);
                        self.last_mouse_cell = (r, c);
                        let mut cb = 32 + 2u8;
                        if cur_mods.alt {
                            cb += 8;
                        }
                        if cur_mods.ctrl {
                            cb += 16;
                        }
                        if self.last_motion != Some((r, c, cb)) {
                            self.last_motion = Some((r, c, cb));
                            encode_mouse(menc, cb, c, r, true, &mut mouse_out);
                        }
                    }
                    _ => {}
                }
            }
        }

        if report_mouse {
            self.sb_dragging = false;
            // 转发鼠标按键/移动给远端。注意：这些事件取自全局输入队列（未经 egui 分层命中），
            // 故须自行判定终端是否为该点最上层——否则弹窗（如「新建连接」）盖在终端上时，
            // 在弹窗内点击/双击会被透传到背后的鼠标上报程序（vim/tmux/htop）。
            let term_layer = resp.layer_id;
            let ctx = ui.ctx().clone();
            let on_top =
                |pos: egui::Pos2| rect.contains(pos) && ctx.layer_id_at(pos) == Some(term_layer);
            let events = ui.input(|i| i.events.clone());
            let cur_mods = ui.input(|i| i.modifiers);
            for ev in &events {
                match ev {
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers,
                    } => {
                        let base = match button {
                            egui::PointerButton::Primary => 0u8,
                            egui::PointerButton::Middle => 1,
                            _ => continue,
                        };
                        // 按下必须落在终端上；释放必须配对在本终端内按下过的键（避免窗外按下拖入松开发孤立释放）。
                        if (*pressed && !on_top(*pos))
                            || (!*pressed && !self.held_btns.held(base))
                        {
                            continue;
                        }
                        let (r, c) = cell_at(*pos); // 终端外的位置钳到边缘格
                        let mut cb = base;
                        if mmode != vt100::MouseProtocolMode::Press {
                            if modifiers.alt {
                                cb += 8;
                            }
                            if modifiers.ctrl {
                                cb += 16;
                            }
                        }
                        if *pressed {
                            self.held_btns.press(base);
                            self.last_mouse_cell = (r, c);
                            encode_mouse(menc, cb, c, r, true, &mut mouse_out);
                        } else {
                            self.held_btns.release(base);
                            self.last_mouse_cell = (r, c);
                            // X10(Press) 模式不上报释放；SGR 用原按钮码，传统编码用 3
                            //（修饰键位照带，与 xterm 一致）
                            if mmode != vt100::MouseProtocolMode::Press {
                                let rel = if menc == vt100::MouseProtocolEncoding::Sgr {
                                    cb
                                } else {
                                    3 + (cb - base)
                                };
                                encode_mouse(menc, rel, c, r, false, &mut mouse_out);
                            }
                        }
                    }
                    egui::Event::PointerMoved(pos)
                        if on_top(*pos) || self.held_btns.any() || self.right_fwd =>
                    {
                        let motion_base = if self.held_btns.any() {
                            self.held_btns.motion_base()
                        } else if self.right_fwd {
                            Some(2)
                        } else {
                            None
                        };
                        let motion = mmode == vt100::MouseProtocolMode::AnyMotion
                            || (mmode == vt100::MouseProtocolMode::ButtonMotion
                                && motion_base.is_some());
                        if motion {
                            let (r, c) = cell_at(*pos);
                            self.last_mouse_cell = (r, c);
                            let mut cb = 32 + motion_base.unwrap_or(3);
                            if cur_mods.alt {
                                cb += 8;
                            }
                            if cur_mods.ctrl {
                                cb += 16;
                            }
                            if self.last_motion != Some((r, c, cb)) {
                                self.last_motion = Some((r, c, cb));
                                encode_mouse(menc, cb, c, r, true, &mut mouse_out);
                            }
                        }
                    }
                    _ => {}
                }
            }
        } else {
            // 离开鼠标上报（例如拖拽中途按下 Shift 切到本地选择）：若远端仍开着支持释放的鼠标模式，
            // 先为还按着的键补发释放事件，避免 vim/tmux 永久卡在拖拽态。
            if self.held_btns.any()
                && !matches!(
                    mmode,
                    vt100::MouseProtocolMode::None | vt100::MouseProtocolMode::Press
                )
            {
                let (r, c) = self.last_mouse_cell;
                for base in 0u8..3 {
                    if self.held_btns.held(base) {
                        let rel = if menc == vt100::MouseProtocolEncoding::Sgr {
                            base
                        } else {
                            3
                        };
                        encode_mouse(menc, rel, c, r, false, &mut mouse_out);
                    }
                }
            }
            self.held_btns = HeldButtons::default();
            if !self.right_fwd {
                self.last_motion = None;
            }
            // 拖动起点落在右侧滚动条上 → 拖滚动条；否则本地拖拽选择文本。
            // 拖拽需移动超过阈值才激活，此刻指针已离开真实按下点——路由判断（滚动条/文本）
            // 和选区锚点都必须用「按下位置」，否则起始处会被误判/漏选（与 editor.rs 的同类修法一致）。
            if resp.drag_started() {
                if let Some(p) = resp.interact_pointer_pos() {
                    let press = crate::ui::drag_press_pos(ui, p);
                    if max_sb > 0 && press.x >= sb_track.left() {
                        self.sb_dragging = true;
                    } else {
                        // 备用屏上同样允许本地选区（Claude Code 全屏模式 / vim / less 里按住
                        // Shift 拖选是复制屏幕文字的唯一办法）。选区跨进出备用屏会拿到陈旧
                        // 内容的问题，由 `ensure_cursor_after_alt` 在进出时清掉选区负责。
                        let (ar, ac) = cell_at(press);
                        let (cr, cc) = cell_at(p);
                        // 锚点/游标都换算成绝对历史行：之后滚动/新输出选区跟随内容
                        self.sel_anchor = Some((self.abs_of_view(ar), ac));
                        self.sel_cursor = Some((self.abs_of_view(cr), cc));
                    }
                }
            } else if resp.dragged() && !self.sb_dragging {
                if let Some(p) = resp.interact_pointer_pos() {
                    let (r, c) = cell_at(p);
                    self.sel_cursor = Some((self.abs_of_view(r), c));
                }
            }
            if self.sb_dragging {
                if let Some(p) = resp.interact_pointer_pos() {
                    let f = ((p.y - sb_track.top()) / sb_track.height().max(1.0)).clamp(0.0, 1.0);
                    let nb = (((1.0 - f) * max_sb as f32).round() as usize).min(max_sb);
                    self.scrollback = nb;
                    self.parser.screen_mut().set_scrollback(nb);
                    self.recompute_search_hl(); // 拖滚动条：高亮跟随命中行
                }
            }
            if resp.drag_stopped() {
                self.sb_dragging = false;
            }
            // 三击选整行 / 双击选词 / 单击清选区（本地选择模式）
            if resp.triple_clicked() {
                if let Some(p) = resp.interact_pointer_pos() {
                    let (r, _) = cell_at(p);
                    let a = self.abs_of_view(r);
                    self.sel_anchor = Some((a, 0));
                    self.sel_cursor = Some((a, self.cols.saturating_sub(1)));
                }
            } else if resp.double_clicked() {
                if let Some(p) = resp.interact_pointer_pos() {
                    let (r, c) = cell_at(p);
                    if let Some((c0, c1)) = self.word_range_at(r, c) {
                        let a = self.abs_of_view(r);
                        self.sel_anchor = Some((a, c0));
                        self.sel_cursor = Some((a, c1));
                    }
                }
            } else if resp.clicked() && !self.sb_dragging {
                self.clear_selection();
            }
        }

        self.paint_terminal(
            ui,
            PaintParams {
                rect,
                resp: &resp,
                font: &font,
                glyph_h,
                char_w,
                char_h,
                cell,
                ppp,
                focused: eff_focused,
                widget_focused: focused,
                report_mouse,
                max_sb,
                sb_w,
                sb_track,
            },
        );

        // 键盘输入
        let mut out = if focused {
            self.collect_input(ui)
        } else {
            Vec::new()
        };

        // 键盘复制/粘贴由 collect_input 内的 Copy/Cut/Paste 事件处理（egui 会把
        // Ctrl+C/X/V 转成这些事件而不再下发按键）。这里只处理右键菜单。
        let mut do_copy = false;
        let mut do_paste = false;
        let mut do_find = false;
        let mut start_log = false;
        let local_menu = |ui: &mut egui::Ui| {
            ui.set_min_width(170.0); // 菜单宽度足些，看着舒服
                                     // 菜单项不换行（否则英文较长的「Highlight ERROR/WARN」会折行，复选框被挤到两行正中）
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            let sel = self.has_selection();
            if ui
                .add_enabled(sel, egui::Button::new(crate::i18n::tr("复制", "Copy")))
                .clicked()
            {
                do_copy = true;
                ui.close();
            }
            if ui.button(crate::i18n::tr("粘贴", "Paste")).clicked() {
                do_paste = true;
                ui.close();
            }
            ui.separator();
            // 查找终端内容（等价快捷键 Ctrl+Shift+F；放菜单里更易发现、且不受桌面快捷键占用影响）
            if ui
                .button(format!(
                    "{}  {}",
                    egui_phosphor::regular::MAGNIFYING_GLASS,
                    crate::i18n::tr("查找…  (Ctrl+Shift+F)", "Find…  (Ctrl+Shift+F)")
                ))
                .clicked()
            {
                do_find = true;
                ui.close();
            }
            ui.separator();
            // 在文件列表中显示终端当前目录：已知 cwd 直接跳；未知则请求 App 弹确认框注入 OSC 7。
            if ui
                .button(crate::i18n::tr(
                    "在文件列表中显示当前目录",
                    "Show current dir in files",
                ))
                .clicked()
            {
                match self.osc7_cwd.clone() {
                    Some(c) => self.reveal_cwd = Some(c),
                    None => self.inject_request = true,
                }
                ui.close();
            }
            // 「启用 AI 配对」「立即注入 MCP 连接环境」曾经在这里。都已去掉：MCP 连接信息由各 worker
            // 在连接时自己登记到服务器上（`ssh/mcp_session.rs`），不需要、也不该让用户在菜单里点。
            //
            // 「配置 AI 完成通知」则相反，必须由用户显式点：它要**改对方机器上的配置文件**
            // （`~/.claude/settings.json`），不像 token 注入那样只是设个环境变量、关掉终端
            // 就没了。程序不该在用户不知情时动他的 AI 配置——尤其同一台服务器可能被多台
            // 电脑的 iShell 连着。所以做成一条注入到终端里的安装命令：你看得见它执行了什么，
            // 也留了备份。
            if ui
                .button(crate::i18n::tr(
                    "配置 AI 完成通知…",
                    "Set up AI completion alerts…",
                ))
                .on_hover_text(crate::i18n::tr(
                    "往这台机器的 Claude Code 配置里加两个 hook：任务完成 / 需要你确认时，\
                     发一条 OSC 9 通知，iShell 会显示成右上角卡片。\n\
                     命令会打进本终端，你能看清它做了什么；原配置自动备份为 settings.json.bak。\n\
                     需要对端有 python3。codex 自带 OSC 9 通知，不需要这一步。",
                    "Adds two hooks to Claude Code's config on THIS machine: on task completion / \
                     when it needs you, emit an OSC 9 notification that iShell shows as a card.\n\
                     The command is typed into this terminal so you can see exactly what it does; \
                     the old config is backed up to settings.json.bak.\n\
                     Needs python3 on the far side. codex emits OSC 9 natively — not needed there.",
                ))
                .clicked()
            {
                self.notify_setup_request = true;
                ui.close();
            }
            // 只有本次构建真的内嵌了代理二进制时才显示（见 mcp_embed / build.rs）。
            if crate::mcp_embed::has_embedded()
                && ui
                    .button(crate::i18n::tr(
                        "安装 AI 控制代理到这台服务器…",
                        "Install the AI control agent on this server…",
                    ))
                    .on_hover_text(crate::i18n::tr(
                        "把 ishell-mcp 传到这台服务器的 ~/.ishell-mcp/bin/ 并置可执行位——AI 跑在\n\
                         服务器上时，代理必须和它同机。\n\
                         代理二进制是和本 iShell 一起编出来的，版本天然一致，不会再遇到\n\
                         「版本不一致，请重新部署」。\n\
                         传完会把注册命令打进本终端（不自动执行）。",
                        "Uploads ishell-mcp to ~/.ishell-mcp/bin/ on this server and makes it\n\
                         executable — when the AI runs on the server, the agent must run there too.\n\
                         The binary ships inside this iShell build, so the versions always match and\n\
                         you will not hit the version-mismatch/redeploy error.\n\
                         The register command is then typed into this terminal (not executed).",
                    ))
                    .clicked()
            {
                self.deploy_agent_request = true;
                ui.close();
            }
            ui.separator();
            // 终端配色：多套主题（深/浅/近白/柔和深/经典浅），选中即全局同步并存盘
            ui.menu_button(crate::i18n::tr("终端配色", "Terminal theme"), |ui| {
                ui.set_min_width(120.0);
                for (i, (zh, en)) in TERM_THEMES.iter().enumerate() {
                    let i = i as u8;
                    if ui
                        .selectable_label(self.theme == i, crate::i18n::tr(zh, en))
                        .clicked()
                    {
                        term_theme().store(i, std::sync::atomic::Ordering::Relaxed);
                        crate::store::save_term_theme(i);
                        self.theme = i;
                        ui.close();
                    }
                }
            });
            // 高亮 ERROR/WARN：改成与「终端配色」一致的二级菜单（是 / 否）
            ui.menu_button(
                crate::i18n::tr("高亮 ERROR/WARN", "Highlight ERROR/WARN"),
                |ui| {
                    ui.set_min_width(90.0);
                    if ui
                        .selectable_label(self.highlight, crate::i18n::tr("是", "Yes"))
                        .clicked()
                    {
                        self.highlight = true;
                        ui.close();
                    }
                    if ui
                        .selectable_label(!self.highlight, crate::i18n::tr("否", "No"))
                        .clicked()
                    {
                        self.highlight = false;
                        ui.close();
                    }
                },
            );
            // 「强制 X11」已移至左侧监控栏的右键菜单，避免 shell 右键项过多
            ui.separator();
            // 会话日志录制
            if self.log_file.is_some() {
                if ui
                    .button(crate::i18n::tr("停止录制日志", "Stop recording"))
                    .clicked()
                {
                    self.log_file = None;
                    ui.close();
                }
            } else if ui
                .button(crate::i18n::tr("录制会话日志…", "Record session log…"))
                .clicked()
            {
                start_log = true;
                ui.close();
            }
        };
        // 必须**每帧**调用，且不能以 `report_mouse` 为条件：egui 的弹出菜单是即时模式，只有
        // 调用了才会画。`report_mouse` 里读的是当帧的 Shift 状态——以它为条件的话，Shift+右键
        // 打开菜单后一松 Shift 去点菜单项，下一帧就不再调用，菜单当场消失。
        // 被转发给远端的那次右键不弹本地菜单（菜单已经开着的话本来就是左键 / 别处的点击关它）
        if !(right_fwd_click && resp.secondary_clicked()) {
            resp.context_menu(local_menu);
        }
        if start_log {
            // 原生文件对话框是**同步**的（Linux 上 rfd 走 xdg-portal + pollster），而这里就在事件循环线程上：
            // 用户翻目录的那十几秒界面一帧都不出。圈起来，免得卡死看门狗把它误判成卡死。
            let _stall_guard = crate::stall::blocking();
            if let Some(path) = rfd::FileDialog::new()
                .set_file_name("session.log")
                .save_file()
            {
                if let Ok(f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                {
                    self.log_file = Some(f);
                }
            }
        }
        if do_copy {
            if let Some(t) = self.selected_text() {
                ui.ctx().copy_text(t);
            }
        }
        if do_paste {
            match self.read_clipboard() {
                Some(t) => {
                    // 与键盘粘贴共用同一输入行影子追踪规则（含未开 bracketed paste 的多行粘贴保护）
                    self.record_paste_line(&t);
                    out.extend_from_slice(&self.wrap_paste(t.as_bytes()))
                }
                // 剪贴板里没有文本：可能是一张图（截图工具刚截的），走「落地成文件再贴路径」。
                None => self.grab_clipboard_image(),
            }
        }
        // 右键菜单「查找」：无则打开并聚焦输入框，已开则把焦点定位到输入框
        if do_find {
            match &mut self.find {
                Some(f) => f.focus = true,
                None => {
                    self.find = Some(Find {
                        focus: true,
                        ..Default::default()
                    })
                }
            }
        }
        // 复制/粘贴（尤其右键菜单）后焦点会丢失，重新聚焦终端，免得还要再点一下
        if do_copy || do_paste {
            resp.request_focus();
        }
        // 有键盘输入/粘贴时回到底部：用户上滚看历史后，一旦打字就应跳回最新（与常见终端一致）。
        // 仅对键盘/粘贴产生的字节生效；鼠标上报(mouse_out)不触发。
        if !out.is_empty() && self.scrollback != 0 {
            self.scrollback = 0;
            self.parser.screen_mut().set_scrollback(0);
        }
        // 右键菜单粘贴、鼠标上报都是用户亲手往远端送的字节，却不经过键盘事件循环——
        // 不记的话 `never_typed` 仍为真：刚连上就右键粘贴一条 `ssh 别的主机`，停在密码
        // 提示符时自动注入的 `cd` 会被打进密码框。
        if do_paste || !mouse_out.is_empty() {
            self.note_user_input();
        }
        // 鼠标上报字节（若有）与 DEC ?1004 焦点上报（焦点事件不触发 scrollback 归零或用户输入时钟）：
        // 获得焦点（\x1b[I）必须排在同帧键盘/鼠标事件之前，失去焦点（\x1b[O）排在之后。
        out.extend_from_slice(&mouse_out);
        if !focus_out.is_empty() {
            if eff_focused {
                focus_out.extend_from_slice(&out);
                return focus_out;
            }
            out.extend_from_slice(&focus_out);
        }
        out
    }
}

#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;

/// 场景测试层：真 bash + 真 PTY 跑一遍 AI 命令链路，见文件头的说明。
#[cfg(test)]
#[path = "shell_integration_tests.rs"]
mod shell_integration_tests;
