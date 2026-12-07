use tokio::sync::mpsc::UnboundedSender;

use crate::proto::UiCommand;

/// 传输列表的状态筛选。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum XferFilter {
    All,
    Active,
    Done,
    Failed,
}

/// UI 侧的一条传输记录。
pub(super) struct Transfer {
    pub(super) id: u64,
    pub(super) name: String,
    pub(super) dir: crate::proto::TransferDir,
    /// 重发规格（用于断线重连续传 / 手动重试）；演示记录为 None
    pub(super) spec: Option<super::XferSpec>,
    /// 因断线被中断、等待重连后自动续传
    pub(super) paused: bool,
    pub(super) done: u64,
    pub(super) total: u64,
    /// None=进行中，Some(true/false)=完成/失败
    pub(super) ok: Option<bool>,
    /// 是否因冲突策略 `ConflictPolicy::Skip` 被跳过（供剪切不删源与传输窗隐藏「删除本地文件」使用）
    pub(super) skipped: bool,
    /// 下载到的本地路径（用于「打开所在文件夹」）
    pub(super) local: Option<String>,
    /// 完成/失败原因（点击状态可展开查看）
    pub(super) message: String,
    /// 是否展开显示失败原因
    pub(super) show_err: bool,
    /// 实时速度（字节/秒，指数平滑）
    pub(super) speed: f64,
    /// 上次采样的已传字节数与时刻（用于计算速度）
    pub(super) last_done: u64,
    pub(super) last_t: Option<std::time::Instant>,
    /// 进行中的阶段提示（如「打包中…」「解包中…」「等待源端…」「直传中…」）；非空时在详情行替代字节读数
    pub(super) note: String,
    /// 排队等待态（如跨服务器中转的目标端，正等源端下载完成）：显示「等待」而非进度数字
    pub(super) queued: bool,
    /// 模式徽标（如「直传」）：显示在文件大小之后，标注传输方式；空串不显示
    pub(super) tag: String,
    /// 是否为跨服务器中转的临时下载行（禁止在传输窗里「删除文件并移除」误删中转目录）
    pub(super) is_relay: bool,
    /// 建立时刻。传输浮窗把同一服务器多个会话的列表合并展示，需要一个**跨会话可比**的
    /// 排序键——`id` 是每个会话各自的计数器，跨会话没有可比性；靠会话顺序更不行，
    /// `same_server_idxs` 把当前活动会话排在最前，那会让同一份传输在不同标签下顺序不同。
    pub(super) started_at: std::time::Instant,
}

/// 合并列表的排序：全局新→旧；同刻（同一帧批量建立的多文件传输）用 `(uid, id)` 兜成全序。
///
/// 必须是**全序且与「当前是哪个标签」无关**：否则同一份传输在两个标签下顺序不同，再叠加
/// 显示条数上限，两个标签就会保留不同的子集——看起来就是「同一台服务器的下载列表不共享」。
pub(super) fn xfer_order(
    (ua, ta): (u64, &Transfer),
    (ub, tb): (u64, &Transfer),
) -> std::cmp::Ordering {
    tb.started_at
        .cmp(&ta.started_at)
        .then(ua.cmp(&ub))
        .then(tb.id.cmp(&ta.id))
}

impl Transfer {
    /// 新建一条「进行中」的传输记录（note/queued 默认空，speed 等计量字段归零）。
    pub(super) fn new(
        id: u64,
        name: String,
        dir: crate::proto::TransferDir,
        total: u64,
        local: Option<String>,
        spec: Option<super::XferSpec>,
    ) -> Self {
        Transfer {
            id,
            name,
            dir,
            spec,
            paused: false,
            done: 0,
            total,
            ok: None,
            skipped: false,
            local,
            message: String::new(),
            show_err: false,
            speed: 0.0,
            last_done: 0,
            last_t: None,
            note: String::new(),
            queued: false,
            tag: String::new(),
            is_relay: false,
            started_at: std::time::Instant::now(),
        }
    }
}

/// 文件传输子系统的聚合状态（剪贴板 / 待确认粘贴 / 跨服务器中转 / 直传）。
/// 从 App 抽出的内聚字段组，配套 transfers.rs 里的方法。
#[derive(Default)]
pub(super) struct Transfers {
    /// 文件剪贴板（跨 tab 共享）：复制/剪切的源项
    pub(super) file_clip: Option<FileClip>,
    /// 待确认的粘贴（剪切 或 跨服务器：执行前二次确认）
    pub(super) pending_paste: Option<PendingPaste>,
    /// 跨服务器中转任务（下载→上传→可选删源）
    pub(super) relays: Vec<Relay>,
    /// 中转临时目录去重计数
    pub(super) relay_seq: u64,
    /// 粘贴确认弹框里「直传/中转」互斥选择的当前值（false=中转，默认更安全）
    pub(super) confirm_direct: bool,
    /// 进行中的直传任务追踪（成功删源/刷新；失败弹回退）
    pub(super) direct_jobs: Vec<DirectJob>,
    /// 直传失败、待确认「转中转」的计划 + 原因（队列：多个失败依次弹，避免同帧互相覆盖）
    pub(super) pending_direct_fallback: Vec<DirectFallback>,
    /// 直传目标不在本机 known_hosts：待用户确认首次 TOFU（在源机 accept-new）后再执行
    pub(super) pending_direct_hostkey: Option<PendingPaste>,
    /// 本机↔远端传输追踪：一端是本机会话时不走中转/直连，直接在远端 peer 上 Upload/Download，
    /// 这里追踪那条传输，完成后做剪切删源 / 刷新本机落地目录。
    pub(super) local_xfers: Vec<LocalPeerXfer>,
}

/// 命令片段库状态（从 App 抽出的内聚字段组）。
#[derive(Default)]
pub(super) struct Snippets {
    /// 片段浮窗是否显示
    pub(super) show: bool,
    /// 浮窗刚打开（本帧跳过"点击外部关闭"判定）
    pub(super) just_opened: bool,
    /// 片段数据
    pub(super) list: Vec<crate::store::Snippet>,
    /// 正在编辑的片段索引（None = 新建）
    pub(super) editing: Option<usize>,
    /// 编辑表单缓冲
    pub(super) name: String,
    pub(super) cmd: String,
    pub(super) run: bool,
}

/// App 级文件剪贴板（跨 tab 共享）。
pub(super) struct FileClip {
    /// (绝对路径, 是否目录)
    pub(super) items: Vec<(String, bool)>,
    /// true=剪切（粘贴时移动），false=复制
    pub(super) is_cut: bool,
    pub(super) src_uid: u64,
    pub(super) src_user: String,
    pub(super) src_host: String,
    pub(super) src_port: u16,
    /// 源会话跳板机 (host, port)：区分通过不同跳板机访问的同名内网目标（如 10.0.0.1:22）
    pub(super) src_jump: Option<(String, u16)>,
    pub(super) src_label: String,
    /// 源会话是否为本机 PTY 会话（复制时记下，粘贴到远端时据此走「直接 Upload」而非中转）。
    pub(super) src_local: bool,
}

/// 待确认的粘贴计划（剪切，或跨服务器复制/剪切，执行前二次确认）。
#[derive(Clone)]
pub(super) struct PendingPaste {
    pub(super) items: Vec<(String, bool)>,
    pub(super) is_cut: bool,
    /// 源与目标是否不同服务器（需经本地中转或直传）
    pub(super) cross: bool,
    pub(super) src_uid: u64,
    pub(super) dest_uid: u64,
    /// 源目录（被复制/剪切项的所在目录，用于确认弹框展示）
    pub(super) src_dir: String,
    pub(super) dest_dir: String,
    pub(super) src_label: String,
    pub(super) dest_label: String,
    /// 跨服务器时是否走「直传」（true=源主机直推目标；false=经本地中转）。一级确认后才据传输方式设定。
    pub(super) direct: bool,
    /// 源 / 目标是否为本机会话。恰好一端为本机时（本机↔远端）不走中转/直连，直接在远端 peer
    /// 上做 Upload/Download（本机文件本就在 iShell 宿主机上）。两端皆本机则是同机 `!cross` 复制。
    pub(super) src_local: bool,
    pub(super) dest_local: bool,
}

/// 本机↔远端传输的善后追踪：远端 peer 上那条 Upload/Download 完成后，剪切则删源、
/// 远端→本机则刷新本机落地目录（本机不像远端上传那样能靠 TransferDone.refresh_dir 自动刷新）。
pub(super) struct LocalPeerXfer {
    /// 跑 Upload/Download 的会话 uid（远端 peer）
    pub(super) xfer_uid: u64,
    /// 该会话里的传输 id
    pub(super) xfer_id: u64,
    pub(super) is_cut: bool,
    /// 剪切成功后从这个会话删源（远端源=远端会话；本机源=本机会话）
    pub(super) del_uid: u64,
    pub(super) del_path: String,
    /// 成功后需刷新目录的会话 uid（本机下载落地目录）；0 = 不刷新（远端上传会自动刷新）
    pub(super) refresh_uid: u64,
    pub(super) refresh_dir: String,
}

/// 直传任务追踪（App 侧）：源会话里一条直传传输（id）的归属与善后信息。
/// 成功 → 剪切则删源 + 刷新目标目录；失败 → 弹「转中转」提醒。
pub(super) struct DirectJob {
    /// 源会话里的传输 id（真实数据通路在此）
    pub(super) id: u64,
    /// 目标会话里的「镜像」进度行 id（直传数据不经 B，App 据源端进度同步显示）
    pub(super) mir_id: u64,
    pub(super) src_uid: u64,
    pub(super) dest_uid: u64,
    /// 源目录（回退中转确认弹框展示用）
    pub(super) src_dir: String,
    pub(super) dest_dir: String,
    pub(super) is_cut: bool,
    /// 原始条目（失败回退中转、或剪切删源时用）
    pub(super) items: Vec<(String, bool)>,
    pub(super) src_label: String,
    pub(super) dest_label: String,
    /// 发起直传时的冲突策略（纵深防御：Skip 下绝不删源）
    pub(super) policy: crate::proto::ConflictPolicy,
    /// 用户主动取消（经取消按钮标记）：失败收尾时据此跳过「转中转」提醒，避免误弹
    pub(super) cancelled: bool,
}

/// 直传失败后，等待用户确认「转中转」的计划 + 失败原因。
pub(super) struct DirectFallback {
    pub(super) plan: PendingPaste,
    pub(super) reason: String,
}

/// 跨服务器中转任务：源会话下载到本地临时 → 目标会话上传 →（剪切则删源）。
pub(super) struct Relay {
    pub(super) src_path: String,
    pub(super) is_dir: bool,
    pub(super) src_uid: u64,
    pub(super) dest_uid: u64,
    pub(super) dest_dir: String,
    pub(super) is_cut: bool,
    pub(super) tmp: std::path::PathBuf,
    pub(super) phase: RelayPhase,
    /// 目标会话里预占的上传传输 id（粘贴时即登记「等待」占位行，源端下载完才真正发起上传）
    pub(super) up_id: u64,
    /// 源端下载阶段是否跳过过任何条目（如外部符号链接/特殊项）：剪切时为 true 绝不删源。
    pub(super) dl_skipped: bool,
}

/// 中转任务阶段：保存对应会话里的传输 id，用于轮询完成状态。
pub(super) enum RelayPhase {
    Down(u64),
    Up(u64),
}

/// 键盘交互认证的一组待回答提示（每项 (提示文本, 是否回显) + 用户输入缓冲）。
pub(super) struct KbdPrompt {
    pub(super) name: String,
    pub(super) instructions: String,
    /// (提示文本, 是否回显)
    pub(super) prompts: Vec<(String, bool)>,
    /// 与 prompts 等长的回答缓冲
    pub(super) answers: Vec<String>,
}

/// 进程详情小窗状态。
pub(super) struct ProcPopup {
    pub(super) pid: u32,
    pub(super) name: String,
    pub(super) cpu: f32,
    pub(super) mem: f32,
    pub(super) pos: egui::Pos2,
    pub(super) cmd: String,
    pub(super) cwd: String,
    pub(super) exe: String,
    /// 最近一次复制的时刻（ctx 时间，秒），用于短暂显示「已复制」
    pub(super) copied_t: Option<f64>,
    /// 是否处于「强制结束」二次确认态：kill 按钮先置此标志，确认后才真正下发 KillProc
    pub(super) confirm_kill: bool,
    /// 打开弹窗时所属会话的 uid——kill 据此定位会话，避免切会话后误 kill 别的主机
    pub(super) uid: u64,
}

/// UI 侧的一条端口转发记录。
pub(super) struct ForwardEntry {
    pub(super) id: u64,
    pub(super) label: String,
    pub(super) status: String,
    pub(super) ok: bool,
    /// 结构化参数：用于「编辑」时把该条回填到表单，以及本地端口占用检测。
    pub(super) bind_host: String,
    pub(super) bind_port: u16,
    pub(super) kind: crate::proto::ForwardKind,
    /// 自动反向隧道条目的角色；手动添加的转发为 None
    pub(super) auto: Option<AutoRole>,
    /// 自动隧道：端口被占用，正在清理旧连接或等待释放
    pub(super) waiting: bool,
    /// 自动隧道：建立这条隧道的连接在服务器上的进程（重连时用来认出旧连接）
    pub(super) server_proc: Option<crate::proto::ServerProc>,
}

/// 自动反向隧道条目：持有（真的去建）或待命（同服务器另一个标签在持有）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AutoRole {
    Holder,
    Standby,
}

/// 端口转发管理窗口的 UI 状态（从 App 抽出的内聚字段组）。
#[derive(Default)]
pub(super) struct ForwardUi {
    /// 管理窗口是否显示
    pub(super) show: bool,
    /// 浮窗刚打开（本帧跳过"点击外部关闭"判定）
    pub(super) just_opened: bool,
    /// 待删除确认的转发 id（行内二次确认）
    pub(super) confirm_del: Option<u64>,
    /// 新增/编辑转发表单
    pub(super) form: ForwardForm,
    /// 正在编辑的转发 id（Some=编辑模式）
    pub(super) editing: Option<u64>,
    /// 表单内联校验错误（端口占用/参数无效等）
    pub(super) error: Option<String>,
    /// 非回环绑定待二次确认的转发规格（确认后才真正添加）
    pub(super) pending_open_bind: Option<crate::proto::ForwardSpec>,
}

/// "新增转发"表单状态。
pub(super) struct ForwardForm {
    /// 0 = 本地转发，1 = 动态 SOCKS5，2 = 远端转发 (-R)
    pub(super) kind: usize,
    pub(super) bind: String,
    pub(super) local_port: String,
    pub(super) target_host: String,
    pub(super) target_port: String,
}

impl Default for ForwardForm {
    fn default() -> Self {
        Self {
            kind: 0,
            bind: "127.0.0.1".into(),
            local_port: String::new(),
            target_host: String::new(),
            target_port: String::new(),
        }
    }
}

/// 一个编辑器标签（含来源服务器，用于回写）。
/// 文档标签内容（PDF / Word）：挂在 EditorTab 上，Some 时该标签渲染文档查看器
/// 而非文本编辑器；占位/进度/失败/关闭全部复用编辑器标签框架。
pub(super) enum DocKind {
    /// PDF：远端 poppler 逐页渲染为 PNG，本地页缓存 + 前后预取
    Pdf {
        /// 总页数（就位时已知，恒 >0）
        pages: u32,
        /// 当前页（1 基）
        cur: u32,
        /// 缩放；0 = 适应窗口宽
        zoom: f32,
        /// 页缓存（小 LRU：按插入序淘汰最旧）
        cache: Vec<(u32, egui::TextureHandle, egui::Vec2)>,
        /// 在途渲染请求的页码
        pending: std::collections::HashSet<u32>,
        /// 渲染或解码失败的页码（防止失败后每帧无限重发 pdftoppm SSH 命令风暴）
        failed: std::collections::HashSet<u32>,
        /// 上次滚动连续翻页时刻（冷却 0.3s，防滚轮惯性连环翻页）
        flip_at: f64,
        /// 全文查找：输入、开关、命中 (页码, 片段)、当前命中序号、在途标志、失败消息
        search: String,
        search_open: bool,
        hits: Vec<(u32, String)>,
        hit_sel: usize,
        searching: bool,
        search_msg: Option<String>,
    },
    /// Word(docx)：本地解析的重排阅读视图
    Docx {
        doc: crate::ui::docx::Doc,
        /// 内嵌图片纹理（media 名 → 纹理）
        images: std::collections::HashMap<String, egui::TextureHandle>,
        /// 各内容块上一帧实测高度（视口裁剪用：屏幕外块直接占位跳过渲染）
        heights: Vec<f32>,
        /// 本地查找：输入、开关、命中块索引、当前命中序号、待滚动目标块
        search: String,
        search_open: bool,
        hits: Vec<usize>,
        hit_sel: usize,
        scroll_to: Option<usize>,
    },
}

/// 编辑器保存流程的类型化状态机，取代旧的 saving/save_conflict/close_on_saved/save_rev
/// 布尔量组合——那些组合能表达非法状态（如「保存中且冲突」）。此枚举保证任一时刻
/// 至多处于一个合法状态。保存进度/动画字段（save_at 等）是展示层，另行保留。
pub(super) enum SaveState {
    /// 空闲：无在途保存、无未决冲突。
    Idle,
    /// 已发出 WriteFile、等待结果。rev=发出时的修订签名 (vver, 编码, 行尾)，
    /// 收到 FileSaved 且签名一致才算已保存；close_after=完成后是否关闭标签。
    Saving {
        rev: (u64, String, crate::proto::Eol),
        close_after: bool,
    },
    /// 检测到外部改动（未写入），显示冲突横幅，等用户选择覆盖/取消。
    Conflict,
}

pub(super) struct EditorTab {
    pub(super) editor: crate::ui::editor::Editor,
    /// 所属会话标题（仅用于标签显示）
    pub(super) server: String,
    /// 所属会话稳定唯一 id（身份匹配用：保存/冲突/去重，避免同名会话串台）
    pub(super) uid: u64,
    pub(super) cmd_tx: UnboundedSender<UiCommand>,
    /// 该编辑器固定的 TextEdit Id（关闭时据此清理 egui 状态/撤销历史）
    pub(super) text_id: egui::Id,
    /// 稳定唯一的标签身份（创建时取当初那次 ReadFile 请求的 id，此后永久不变，
    /// 不像 load_id 那样加载完就清空）：保存请求（WriteFile）用它做 id，收到的
    /// FileSaved/FileSaveFailed/FileSaveConflict 按这个 id 匹配回这个标签，
    /// 不再仅靠 path 字符串——避免同一路径同时有编辑器手动保存和 AI write_file
    /// 两路请求时响应张冠李戴。
    pub(super) tid: u64,
    /// 下载中关联的 ReadFile id（Some=加载中占位，None=已就绪）；以及下载进度
    pub(super) load_id: Option<u64>,
    pub(super) load_done: u64,
    pub(super) load_total: u64,
    /// 保存流程状态机（见 SaveState）。
    pub(super) save: SaveState,
    /// 保存动画起始时刻（ctx 时间，秒）：驱动标签底部珊瑚线「绿扫→珊瑚扫」表示已保存；None=无动画
    pub(super) save_at: Option<f64>,
    /// 保存写入进度（done/total 字节）：驱动绿扫跟随实际上传速度
    pub(super) save_done: u64,
    pub(super) save_total: u64,
    /// 跟随模式（tail -f）状态：下次读取的字节偏移（u64::MAX=待初始化）、
    /// 是否有在途请求、上次轮询时刻。注意：跟随期间**不更新 mtime**——外部对文件
    /// 中间的修改无法检测，保留旧 mtime 让保存走冲突确认，避免静默覆盖他人修改。
    pub(super) tail_offset: u64,
    pub(super) tail_pending: bool,
    pub(super) tail_last: f64,
    /// Some = 文档标签（PDF/Word 查看器）；None = 常规文本编辑器
    pub(super) doc: Option<DocKind>,
    /// 跟随模式跨块解码缓冲：上一块末尾不完整的多字节字符原始字节，与下一块拼接
    ///（否则 UTF-8/GBK 字符跨 512KB 分块边界会变替换字符并永久丢失原始字节）
    pub(super) tail_carry: Vec<u8>,
    /// 文件在磁盘上的字节数（打开时 / 上次保存后）；None = 还不知道。跟随模式从这里接着读，
    /// 这样「打开文件」到「开启跟随」之间新增的内容不会缺一段。
    pub(super) file_size: Option<u64>,
    /// 正在「按编码重新打开」（重新读取中）：失败时保留标签与原内容，而不是像首次加载
    /// 失败那样把占位标签移除。
    pub(super) reopening: bool,
    /// 绿扫完成、进入「珊瑚扫回」阶段的起始时刻（ctx 时间）；None=仍在绿扫阶段
    pub(super) save_done_at: Option<f64>,
    /// 本次在途保存的唯一操作 id（每次 begin_save 递增分配，作为 WriteFile.id 下发；
    /// worker 回报的 FileSaved/FileSaveFailed/FileSaveConflict 按它匹配回本标签）。
    /// 0 = 当前无在途保存。超时判定后置 0：迟到的旧事件因匹配不到任何标签而被安全丢弃，
    /// 不会误更新一个可能已关闭 / 已重试保存的标签（重试会分配一个新的 save_op）。
    pub(super) save_op: u64,
    /// 在途保存的截止时刻（stall 超时：每收到一次写入进度就顺延，见 process_editor_save_events）。
    /// None = 无在途保存。到点仍未收到结果 → 判定保存超时，转空闲失败态并收尾动画。
    pub(super) save_deadline: Option<std::time::Instant>,
}

/// 「按编码重新打开」用的请求 id：取自高位区间，与各会话的 `next_xfer`（从 1 递增）和
/// MCP 文件操作的 id（纳秒时间戳，< 2^63）都不会相撞。
static NEXT_REOPEN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 63);

impl EditorTab {
    /// 开启跟随（tail -f）：从文件「打开时 / 上次保存后」的大小接着读。
    ///
    /// 原先从开启那一刻的文件末尾读起（相当于 `tail -f -n 0`），于是打开文件之后、开启
    /// 跟随之前写入的内容不在缓冲里，中间无声无息地缺了一段。大小未知时退回旧做法。
    /// 调用方保证：无未保存修改、不在加载中。
    pub(super) fn start_follow(&mut self, now: f64) {
        self.editor.follow = true;
        self.tail_offset = self.file_size.unwrap_or(u64::MAX);
        self.tail_carry.clear();
        self.tail_pending = true;
        self.tail_last = now;
        let _ = self.cmd_tx.send(UiCommand::TailFile {
            path: self.editor.path.clone(),
            offset: self.tail_offset,
        });
    }

    /// 一次已判超时的保存其实成功了（迟到的 `FileSaved`）。远端现在是那次写入的内容，而
    /// 不知道它是哪个版本——按「与远端不一致」处理：宁可多提示一次未保存，也不能在用户撤销回
    /// 打开时的内容后把标签判成干净（那样远端那份就再也存不回去了）。mtime 照样回填，否则
    /// 下一次保存必然被判成「文件已被外部修改」。
    pub(super) fn note_late_save(&mut self, mtime: u32, size: u64) {
        self.editor.note_saved_mtime(mtime);
        self.file_size = Some(size);
        self.editor.note_remote_diverged();
    }

    /// 收到一次跟随读取的回包。`from` 是那次读取的起点：与当前位置不符的是过时回包（超时
    /// 重发后，新旧两个回包都会到，两者起点相同），整个丢掉——否则同一段内容追加两次。
    pub(super) fn apply_tail_reply(
        &mut self,
        from: u64,
        data: &[u8],
        offset: u64,
        truncated: bool,
    ) {
        if from != self.tail_offset {
            return;
        }
        self.tail_pending = false;
        self.tail_offset = offset;
        if !self.editor.follow {
            return; // 已关闭跟随：丢弃迟到的数据
        }
        if truncated {
            self.tail_carry.clear(); // 旧文件残留的半个字符不能拼到新内容前面
                                     // 只在状态栏提示，不往缓冲里写字：写进去的话，退出跟随后再保存，
                                     // 这行提示就成了文件内容。
            self.editor.set_status(crate::i18n::tr(
                "文件被截断/轮转，其后为新文件的内容",
                "File was truncated/rotated; what follows is the new file",
            ));
        }
        if !data.is_empty() {
            // 跨块解码：与上一块留下的尾字节拼接，再把本块末尾「还没读完」的部分
            //（被切开的多字节字符、可能是 CRLF 前一半的 \r）留到下一块。
            let mut bytes = std::mem::take(&mut self.tail_carry);
            bytes.extend_from_slice(data);
            let enc = crate::textcodec::encoding_for(self.editor.encoding());
            let keep = crate::textcodec::tail_carry_len(enc, &bytes);
            self.tail_carry = bytes.split_off(bytes.len() - keep);
            if !bytes.is_empty() {
                let (cow, _) = enc.decode_without_bom_handling(&bytes);
                let txt = cow.replace("\r\n", "\n");
                self.editor.append_tail(&txt);
            }
        }
    }

    /// 按指定编码重新读取文件（自动探测猜错了编码时用）。只在「没有未保存的修改、不在
    /// 跟随、不在加载」时进行——重新读取会换掉整个缓冲。返回是否已发起。
    pub(super) fn begin_reopen(&mut self, encoding: String) -> bool {
        if self.doc.is_some() || self.load_id.is_some() || self.editor.follow || self.editor.dirty()
        {
            return false;
        }
        let id = NEXT_REOPEN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.load_id = Some(id);
        self.load_done = 0;
        self.load_total = 0;
        self.reopening = true;
        self.editor.set_loading(true);
        let _ = self.cmd_tx.send(UiCommand::ReadFile {
            id,
            path: self.editor.path.clone(),
            force: true, // 已经打开过的文件：不再受软上限 / 二进制检测约束
            encoding: Some(encoding),
        });
        true
    }

    /// 重新读取失败：把原来的内容放回来。
    pub(super) fn cancel_reopen(&mut self) {
        self.load_id = None;
        self.reopening = false;
        self.editor.set_loading(false);
    }
}

/// 保存超时阈值（stall 超时：自最后一次写入进度起算）。略高于底层 SFTP 单请求 20s 超时
/// （见 auth.rs `sftp.set_timeout(20)`），让「SFTP 层超时 → FileSaveFailed」这条能给出精确
/// 失败原因的路径在常态下优先生效；此处仅兜底 TCP 静默失联（Windows 休眠唤醒 / Wi-Fi 切换 /
/// VPN 抖动）导致 spawn 出去的 handle_fs_op 长期不返回、标签永久卡在「保存中」的场景。
pub(super) const SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 全局单调递增的保存操作 id 分配器（见 EditorTab::save_op）。每次 begin_save 取一个新值，
/// 保证任一在途保存的 id 全局唯一——迟到事件据此被可靠地识别、丢弃。
static SAVE_OP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl EditorTab {
    /// 保存进行中（已发 WriteFile、未收到结果）——期间屏蔽再次保存。
    pub(super) fn is_saving(&self) -> bool {
        matches!(self.save, SaveState::Saving { .. })
    }
    /// 存在未决的外部改动冲突（显示横幅）。
    pub(super) fn is_conflict(&self) -> bool {
        matches!(self.save, SaveState::Conflict)
    }
    /// 用户是否要求「保存成功后关闭标签」（仅在保存中有意义）。FSM 不变式，测试覆盖。
    #[allow(dead_code)]
    pub(super) fn wants_close(&self) -> bool {
        matches!(
            self.save,
            SaveState::Saving {
                close_after: true,
                ..
            }
        )
    }
    /// 进入「保存中」：记录发出时的修订签名与是否保存后关闭，并分配本次保存的唯一
    /// `save_op`（供随后的 WriteFile.id 使用）+ 设定 stall 超时截止时刻。
    /// 注意：调用方必须在 begin_save **之后**再发送 WriteFile，且 `id` 取本方法赋好的 `self.save_op`。
    pub(super) fn begin_save(&mut self, close_after: bool) {
        self.save = SaveState::Saving {
            rev: self.editor.save_rev(),
            close_after,
        };
        self.save_op = SAVE_OP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.save_deadline = Some(std::time::Instant::now() + SAVE_TIMEOUT);
    }
    /// 若处于保存中，标记「完成后关闭」（用于保存进行时用户点『保存并关闭』）。
    pub(super) fn request_close_on_saved(&mut self) {
        if let SaveState::Saving { close_after, .. } = &mut self.save {
            *close_after = true;
        }
    }
}

/// 编辑器窗口的共享状态（主窗口与 deferred viewport 回调共用，见 App::editor_state）。
#[derive(Default)]
pub(super) struct EditorState {
    pub(super) tabs: Vec<EditorTab>,
    /// 当前激活标签
    pub(super) active: usize,
    /// 上次渲染的激活标签（用于切换后滚到可视区）
    pub(super) shown: usize,
    /// 一次性请求：新开/切换后把编辑器窗口置前并聚焦
    pub(super) focus: bool,
    /// 「关闭全部」时若有未保存修改，弹确认框
    pub(super) close_confirm: bool,
    /// 关闭单个「脏」标签前的确认：记的是标签的 `text_id` 而不是下标——弹窗开着的时候
    /// 别的标签可能被移除（另一个「保存并关闭」完成、加载失败）或拖动重排，下标会指到
    /// 另一个标签上，「不保存」就关错了。
    pub(super) close_tab_confirm: Option<egui::Id>,
    /// 关闭标签后请求主循环归还内存（trim）
    pub(super) trim_request: bool,
    /// 标签拖动重排状态（仿主窗口）：拖动索引 / 抓取偏移 / 内容总宽缓存
    pub(super) tab_drag: Option<usize>,
    pub(super) tab_grab_dx: f32,
    pub(super) tab_total_w: f32,
    /// 已判定「保存超时」的保存操作 id 墓碑（有界滚动窗口）。迟到的真实
    /// FileSaved/FileSaveFailed/FileSaveConflict 若命中此表即识别为「超时后的迟到事件」直接丢弃，
    /// 不再据其更新标签状态（标签可能已被用户关闭 / 已重试保存）。仿 mcp_bridge::file_op_tombstones。
    pub(super) save_tombstones: std::collections::VecDeque<u64>,
    /// 编辑器窗口 IME sticky（独立 OS 窗口有自己的 egui-winit allow_ime 状态）。
    pub(super) ime_sticky: Option<egui::output::IMEOutput>,
}

impl EditorState {
    /// 待确认关闭的标签现在的下标；标签已不在则顺手清掉确认。
    pub(super) fn confirm_tab_index(&mut self) -> Option<usize> {
        let id = self.close_tab_confirm?;
        let idx = self.tabs.iter().position(|t| t.text_id == id);
        if idx.is_none() {
            self.close_tab_confirm = None;
        }
        idx
    }

    /// 某会话下有未保存修改的编辑器标签数。
    pub(super) fn dirty_tabs_for_session(&self, uid: u64) -> usize {
        self.tabs
            .iter()
            .filter(|t| t.uid == uid && t.doc.is_none() && t.editor.dirty())
            .count()
    }

    /// 移除指定标签：修正 active、可选保存光标、清理 egui TextEditState，并请求 trim。
    pub(super) fn remove_tab_at(&mut self, ctx: &egui::Context, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        let closed = self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() && !self.tabs.is_empty() {
            self.active = self.tabs.len() - 1;
        }
        if closed.doc.is_none() && closed.load_id.is_none() {
            crate::store::save_cursor_line(
                &format!("{}|{}", closed.server, closed.editor.path),
                closed.editor.caret_line(),
            );
        }
        ctx.data_mut(|d| d.remove::<egui::text_edit::TextEditState>(closed.text_id));
        self.tab_drag = None;
        if self.tabs.is_empty() || !self.tabs.iter().any(|t| t.editor.dirty()) {
            self.close_confirm = false;
        }
        let _ = self.confirm_tab_index();
        self.trim_request = true;
        true
    }

    /// 关闭全部标签并清理各自的 TextEdit 内存状态；请求 trim。
    pub(super) fn close_all(&mut self, ctx: &egui::Context) {
        for tab in self.tabs.drain(..) {
            ctx.data_mut(|d| d.remove::<egui::text_edit::TextEditState>(tab.text_id));
        }
        self.active = 0;
        self.close_confirm = false;
        self.close_tab_confirm = None;
        self.tab_drag = None;
        self.trim_request = true;
    }

    /// 会话关闭时丢掉该会话的全部编辑器标签（含未保存）。
    /// 无 egui Context：跳过 TextEditState 细清，靠 `trim_request` 在下一帧收口。
    pub(super) fn drop_tabs_for_session(&mut self, uid: u64) {
        let before = self.tabs.len();
        let active_id = self.tabs.get(self.active).map(|t| t.text_id);
        self.tabs.retain(|t| t.uid != uid);
        if self.tabs.len() == before {
            return;
        }
        if self.tabs.is_empty() {
            self.active = 0;
            self.close_confirm = false;
        } else if let Some(aid) = active_id {
            self.active = self
                .tabs
                .iter()
                .position(|t| t.text_id == aid)
                .unwrap_or_else(|| self.active.min(self.tabs.len() - 1));
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.tab_drag = None;
        // 仅当被确认的标签属于已关闭会话时才清掉，保留其他会话正在弹出的确认框
        let _ = self.confirm_tab_index();
        if !self.tabs.iter().any(|t| t.editor.dirty()) {
            self.close_confirm = false;
        }
        self.trim_request = true;
    }
}

/// 标签组的切换菜单：锚在标签下方，`opened_pass` 用来忽略打开它的那一下点击。
#[derive(Clone, Copy)]
pub(super) struct TabMenu {
    pub(super) root_uid: u64,
    pub(super) anchor: egui::Pos2,
    pub(super) opened_pass: u64,
}

/// 主窗口会话标签条的拖拽重排 + 滚动状态（从 App 抽出的内聚字段组）。
#[derive(Default)]
pub(super) struct TabBar {
    /// 正在拖拽排序的标签源索引
    pub(super) drag: Option<usize>,
    /// 拖拽起点在标签内的横向抓取偏移（让被拖标签跟手而不跳到光标处）
    pub(super) grab_dx: f32,
    /// 标签条总宽缓存（用于撑出横向滚动内容宽度）
    pub(super) total_w: f32,
    /// 请求把激活标签滚动到可视区（新建/点击/Ctrl+Tab 切换时置位）
    pub(super) scroll_to_active: bool,
}

/// 进程/GPU 详情小窗状态（从 App 抽出的内聚字段组）。
#[derive(Default)]
pub(super) struct Popups {
    /// 进程详情小窗
    pub(super) proc: Option<ProcPopup>,
    pub(super) proc_just_opened: bool,
    /// GPU 详情小窗（仅记录弹出位置，数据每帧从活动会话取）
    pub(super) gpu: Option<egui::Pos2>,
    pub(super) gpu_just_opened: bool,
}

/// 看图工具窗口状态（从 App 抽出的内聚字段组）。
#[derive(Default)]
pub(super) struct ImageView {
    /// 已打开的图片标签
    pub(super) tabs: Vec<ImageTab>,
    /// 当前激活标签下标
    pub(super) active: usize,
    /// 一次性请求：新开/切换后把看图窗口置前并聚焦
    pub(super) focus: bool,
    /// 上次渲染时的激活标签（用于侦测切换后滚到可视区）
    pub(super) shown: usize,
    /// 标签拖动重排状态（仿主窗口）
    pub(super) tab_drag: Option<usize>,
    pub(super) grab_dx: f32,
    pub(super) total_w: f32,
}

impl ImageView {
    /// 移除指定图片标签并修正 active 下标。
    pub(super) fn remove_tab_at(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() && !self.tabs.is_empty() {
            self.active = self.tabs.len() - 1;
        }
        true
    }
}

pub(super) struct ImageTab {
    /// 所属会话标题（仅显示）
    pub(super) server: String,
    /// 所属会话稳定唯一 id（身份匹配用）
    pub(super) uid: u64,
    pub(super) path: String,
    pub(super) tex: egui::TextureHandle,
    /// 原始字节（用于「另存为」，保留源格式/质量）
    pub(super) data: Vec<u8>,
    /// 原始像素尺寸
    pub(super) size: egui::Vec2,
    /// 缩放系数；0 表示「首帧自动适应窗口」
    pub(super) zoom: f32,
    /// 平移偏移（像素）
    pub(super) offset: egui::Vec2,
}

/// 自检截图状态。
pub(super) struct Shot {
    pub(super) path: String,
    pub(super) deadline: std::time::Instant,
    pub(super) requested: bool,
}

#[cfg(test)]
mod save_fsm_tests {
    use super::*;

    fn tab() -> EditorTab {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        EditorTab {
            editor: crate::ui::editor::Editor::new("/t.txt".into(), "hi\n".into()),
            server: String::new(),
            uid: 1,
            cmd_tx: tx,
            text_id: egui::Id::new(0u8),
            tid: 1,
            load_id: None,
            load_done: 0,
            load_total: 0,
            save: SaveState::Idle,
            save_at: None,
            save_done: 0,
            save_total: 0,
            tail_offset: u64::MAX,
            tail_pending: false,
            tail_last: 0.0,
            doc: None,
            tail_carry: Vec::new(),
            file_size: None,
            reopening: false,
            save_done_at: None,
            save_op: 0,
            save_deadline: None,
        }
    }

    /// 超时后迟到的保存成功：远端已是那次写入的内容。撤销回打开时的内容也不能算干净。
    #[test]
    fn a_late_save_keeps_the_tab_dirty_after_undoing_to_the_opened_content() {
        let mut t = tab();
        t.editor.set_encoding("GBK".into());
        t.editor.set_encoding("UTF-8".into()); // 改回打开时的样子
        assert!(!t.editor.dirty());
        t.note_late_save(42, 3);
        assert!(t.editor.dirty(), "远端是迟到写入的内容，与编辑器不一致");
        assert_eq!(t.editor.mtime(), 42);
        assert_eq!(t.file_size, Some(3));
    }

    /// 跟随读取超时重发后，新旧两个回包都会到（起点相同）。只能追加一次。
    #[test]
    fn a_duplicate_tail_reply_is_not_appended_twice() {
        let mut t = tab();
        t.editor.follow = true;
        t.tail_offset = 3;
        t.tail_pending = true;
        t.apply_tail_reply(3, b"abc\n", 7, false);
        t.apply_tail_reply(3, b"abc\n", 7, false); // 重发那次的回包
        assert_eq!(
            t.editor.content.matches("abc").count(),
            1,
            "{:?}",
            t.editor.content
        );
        assert_eq!(t.tail_offset, 7);
        assert!(!t.tail_pending);
        // 起点对得上的下一块照常追加
        t.apply_tail_reply(7, b"def\n", 11, false);
        assert!(
            t.editor.content.ends_with("abc\ndef\n"),
            "{:?}",
            t.editor.content
        );
    }

    fn tab_with(uid: u64, id: u8, dirty: bool) -> EditorTab {
        let mut t = tab();
        t.uid = uid;
        t.text_id = egui::Id::new(id);
        if dirty {
            t.editor.set_encoding("GBK".into()); // 切编码即算有改动
        }
        t
    }

    /// 关闭确认弹窗开着时，排在前面的标签被移除（它的「保存并关闭」完成了）：
    /// 确认必须仍然指向原来那个标签，而不是顺位顶上来的下一个。
    #[test]
    fn close_confirmation_follows_the_tab_not_the_index() {
        let mut ed = EditorState {
            tabs: vec![
                tab_with(1, 1, true),
                tab_with(1, 2, true),
                tab_with(1, 3, true),
            ],
            ..Default::default()
        };
        ed.close_tab_confirm = Some(ed.tabs[1].text_id); // 对 B 弹了确认
        ed.tabs.remove(0); // A 存完关掉了
        let i = ed.confirm_tab_index().expect("B 还在");
        assert_eq!(
            ed.tabs[i].text_id,
            egui::Id::new(2u8),
            "确认指到了别的标签上"
        );
        ed.tabs.swap(0, 1); // 拖动重排
        let i = ed.confirm_tab_index().expect("B 还在");
        assert_eq!(ed.tabs[i].text_id, egui::Id::new(2u8));
        ed.tabs.retain(|t| t.text_id != egui::Id::new(2u8)); // B 自己没了
        assert_eq!(ed.confirm_tab_index(), None);
        assert_eq!(ed.close_tab_confirm, None);
    }

    fn tab_on_channel() -> (EditorTab, tokio::sync::mpsc::UnboundedReceiver<UiCommand>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut t = tab();
        t.cmd_tx = tx;
        (t, rx)
    }

    /// 开启跟随要从「打开时的文件大小」接着读，而不是从此刻的文件末尾——
    /// 否则打开之后、开启之前写入的内容不在缓冲里。
    #[test]
    fn follow_resumes_from_the_size_the_file_had_when_opened() {
        let (mut t, mut rx) = tab_on_channel();
        t.file_size = Some(1234);
        t.tail_carry = vec![0xE4]; // 上一次跟随留下的残余
        t.start_follow(1.0);
        assert!(t.editor.follow && t.tail_pending && t.tail_carry.is_empty());
        match rx.try_recv().expect("应发出读取请求") {
            UiCommand::TailFile { offset, .. } => assert_eq!(offset, 1234),
            _ => panic!("应是 TailFile"),
        }
        // 大小未知：退回「只取当前大小」的初始化
        let (mut t, mut rx) = tab_on_channel();
        t.start_follow(1.0);
        match rx.try_recv().expect("应发出读取请求") {
            UiCommand::TailFile { offset, .. } => assert_eq!(offset, u64::MAX),
            _ => panic!("应是 TailFile"),
        }
    }

    /// 「按编码重新打开」会换掉整个缓冲：有未保存修改 / 正在跟随 / 正在加载时不许做。
    /// 失败时标签和原内容都得还在。
    #[test]
    fn reopening_with_an_encoding_never_discards_unsaved_work() {
        let (mut t, mut rx) = tab_on_channel();
        t.editor.set_encoding("GBK".into()); // 有改动
        assert!(!t.begin_reopen("Big5".into()));
        assert!(rx.try_recv().is_err());

        let (mut t, _rx) = tab_on_channel();
        t.editor.follow = true;
        assert!(!t.begin_reopen("GBK".into()));

        let (mut t, mut rx) = tab_on_channel();
        assert!(t.begin_reopen("GBK".into()));
        assert!(t.reopening && t.load_id.is_some());
        assert!(!t.begin_reopen("Big5".into()), "读取中不重复发起");
        match rx.try_recv().expect("应发出读取请求") {
            UiCommand::ReadFile { id, encoding, .. } => {
                assert_eq!(Some(id), t.load_id);
                assert_eq!(encoding.as_deref(), Some("GBK"));
            }
            _ => panic!("应是 ReadFile"),
        }
        t.cancel_reopen();
        assert!(t.load_id.is_none() && !t.reopening);
        assert_eq!(t.editor.content, "hi\n", "失败后原内容还在");
    }

    #[test]
    fn dirty_tabs_are_counted_per_session() {
        let ed = EditorState {
            tabs: vec![
                tab_with(1, 1, true),
                tab_with(1, 2, false),
                tab_with(2, 3, true),
            ],
            ..Default::default()
        };
        assert_eq!(ed.dirty_tabs_for_session(1), 1);
        assert_eq!(ed.dirty_tabs_for_session(2), 1);
        assert_eq!(ed.dirty_tabs_for_session(9), 0);
    }

    #[test]
    fn save_state_transitions() {
        let mut t = tab();
        // 初始：空闲
        assert!(!t.is_saving() && !t.is_conflict() && !t.wants_close());
        // 进入保存中（无关闭意图）
        t.begin_save(false);
        assert!(t.is_saving() && !t.is_conflict() && !t.wants_close());
        // 保存中追加「完成后关闭」意图
        t.request_close_on_saved();
        assert!(t.wants_close());
        // 非保存中调用 request_close_on_saved 无效（不产生非法状态）
        t.save = SaveState::Idle;
        t.request_close_on_saved();
        assert!(!t.wants_close() && !t.is_saving());
        // 冲突：与 saving 互斥，且不携带关闭意图
        t.begin_save(true);
        t.save = SaveState::Conflict;
        assert!(t.is_conflict() && !t.is_saving() && !t.wants_close());
    }
}

#[cfg(test)]
mod xfer_order_tests {
    use super::*;
    use crate::proto::TransferDir;

    fn t(id: u64, name: &str, at: std::time::Instant) -> Transfer {
        let mut x = Transfer::new(id, name.into(), TransferDir::Download, 100, None, None);
        x.started_at = at;
        x
    }

    /// 用户报的现象：同一台服务器的两个标签，传输列表内容对不上、还显示不全。
    ///
    /// 根因是收集顺序跟着「当前是哪个标签」变（`same_server_idxs` 把活动会话排最前），
    /// 再叠加列表的条数上限，两个标签就各自留下不同的一批。这里模拟两个标签各自的收集
    /// 顺序，排完必须**完全一致**——包括被截断时留下的那一批。
    #[test]
    fn merged_order_is_identical_from_either_tab() {
        let t0 = std::time::Instant::now();
        let ms = |n| t0 + std::time::Duration::from_millis(n);
        // 会话 A(uid=1) 与 B(uid=2) 的传输交错发生
        let (a1, a2) = (t(1, "a-old", ms(10)), t(2, "a-new", ms(40)));
        let (b1, b2) = (t(1, "b-mid", ms(20)), t(2, "b-newest", ms(50)));

        // 站在标签 A：A 的会话排在前；站在标签 B：B 的会话排在前
        let mut from_a = vec![(1, &a1), (1, &a2), (2, &b1), (2, &b2)];
        let mut from_b = vec![(2, &b1), (2, &b2), (1, &a1), (1, &a2)];
        from_a.sort_by(|&x, &y| xfer_order(x, y));
        from_b.sort_by(|&x, &y| xfer_order(x, y));

        let names =
            |v: &Vec<(u64, &Transfer)>| v.iter().map(|(_, t)| t.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&from_a), names(&from_b), "两个标签的顺序必须一致");
        assert_eq!(
            names(&from_a),
            vec!["b-newest", "a-new", "b-mid", "a-old"],
            "应当是跨会话的全局新→旧"
        );
        // 截断也必须截出同一批（这正是「显示不全且两边不一样」的那一步）
        assert_eq!(names(&from_a)[..2], names(&from_b)[..2]);
    }

    /// 同一帧批量建立的多文件传输 `started_at` 可能相同，此时必须仍是全序，
    /// 否则列表每帧都在抖。
    #[test]
    fn simultaneous_transfers_still_have_a_total_order() {
        let at = std::time::Instant::now();
        let (x, y) = (t(7, "x", at), t(8, "y", at));
        assert_eq!(xfer_order((1, &x), (1, &y)), std::cmp::Ordering::Greater);
        assert_eq!(xfer_order((1, &x), (2, &y)), std::cmp::Ordering::Less);
        assert_eq!(xfer_order((1, &x), (1, &x)), std::cmp::Ordering::Equal);
    }
}
