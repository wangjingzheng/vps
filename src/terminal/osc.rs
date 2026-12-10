//! OSC 7 解析与 URL 打开。

pub(crate) fn open_url(url: &str) {
    // 终端输出内容不可信：先做 scheme 白名单（避免 file:// 打开本地任意文件、
    // 或恶意注册协议触发任意处理器）；裸 www. 补 https。
    let normalized = if url.to_ascii_lowercase().starts_with("www.") {
        format!("https://{url}")
    } else {
        url.to_string()
    };
    let lower = normalized.to_ascii_lowercase();
    const ALLOWED: [&str; 4] = ["http://", "https://", "ftp://", "ftps://"];
    if !ALLOWED.iter().any(|p| lower.starts_with(p)) {
        log::warn!("拒绝打开非白名单 scheme 的 URL：{url}");
        return;
    }
    let url = normalized.as_str();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    // Windows：不经 cmd（`cmd /C start` 会解释 URL 中的 & ^ 等元字符，恶意 URL 可
    // 触发本地命令）；rundll32 的 FileProtocolHandler 以单参数接收 URL，无 shell 解释。
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
}

/// 解析 OSC 7（`ESC ] 7 ; file://host/path BEL|ST`），返回最后一个上报的本地路径。
/// 运行时走 `scan_osc_effects`；这个函数只给单测对照。
#[cfg(test)]
pub(super) fn parse_osc7(data: &[u8]) -> Option<String> {
    let pat = b"\x1b]7;";
    let mut result = None;
    let mut i = 0;
    while i + pat.len() <= data.len() {
        let Some(rel) = data[i..].windows(pat.len()).position(|w| w == pat) else {
            break;
        };
        let start = i + rel + pat.len();
        let mut end = start;
        while end < data.len() {
            if data[end] == 0x07 || (data[end] == 0x1b && data.get(end + 1) == Some(&b'\\')) {
                break;
            }
            end += 1;
        }
        if end >= data.len() {
            break; // 序列不完整
        }
        if let Ok(s) = std::str::from_utf8(&data[start..end]) {
            if let Some(rest) = s.strip_prefix("file://") {
                // 去掉 host 段，取从第一个 '/' 起的路径并做 percent 解码
                if let Some(slash) = rest.find('/') {
                    result = Some(percent_decode(&rest[slash..]));
                }
            }
        }
        i = end + 1;
    }
    result
}

/// 解析 OSC 52 剪贴板序列（`ESC ] 52 ; <选择器> ; <base64> BEL|ST`），返回选择器为 `c`
/// （系统剪贴板）的解码文本列表；空负载表示「清剪贴板」（返回空串）。
///
/// 这是 TUI 程序（opencode/nvim/tmux 等）往**用户系统剪贴板**写东西的标准通道，也是
/// 远端主机上的程序**唯一**可用的通道（本机程序能直接访问 OS 剪贴板，远端的只能经
/// 终端转发）。iShell 此前不支持它——远端 TUI 里的「复制」因此全部失灵（实测 opencode
/// 内复制无反应）。`carried`：终止符落在已扫前缀里的序列上一轮已处理过，跳过。
///
/// 三个刻意的取舍：
/// - **`?`（查询）不响应**：回读等于把剪贴板内容吐给远端——剪贴板常含密码/密钥，绝
///   不能被一问一答骗走（alacritty 同款取舍；kitty 的授权询问模式超出这里的威胁模型）。
/// - 选择器只认 `c`（clipboard）：`s`/`p`/`q`/`0`-`7`（primary/secondary/剪贴板池）在
///   现代桌面上大多无对应物，忽略。
/// - base64 容错：先剥空白（tmux 透传常把负载折行）再解，单条解不开就跳过不波及其它。
#[cfg(test)]
pub(super) fn parse_osc52(data: &[u8], carried: usize) -> Vec<String> {
    scan_osc_effects(data, carried, None).clipboards
}

/// shell 集成（OSC 133）事件：命令开始执行 / 命令结束并带退出码。
///
/// 这是 iTerm2/VSCode/kitty 的「semantic prompt」协议里我们用得到的两条。对 iShell 的
/// 意义：AI 命令的完成检测不必再往 tty 里**多打一行哨兵**——标记由 shell 自己在执行前/
/// 打印提示符时发出，任何读 stdin 的程序（cat/REPL）都吃不掉它，回显也不必吞。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Osc133 {
    /// `OSC 133;C` —— 命令开始执行（输出从这里起算）。
    CommandStart,
    /// `OSC 133;D;<code>` —— 命令结束，带退出码。缺省/解析不出退出码时给 `None`。
    CommandEnd(Option<i32>),
}

/// 解析一块字节里的 OSC 133 事件，返回 `(序列在 data 中的起始下标, 事件)`，按出现顺序。
///
/// `carried`：终止符落在已扫前缀里的序列上一轮已处理过，跳过。
/// `A`（提示符开始）/`B`（提示符结束）我们用不到，直接忽略——只认 C 与 D，少一条依赖。
#[cfg(test)]
pub(super) fn parse_osc133(data: &[u8], carried: usize, token: Option<&str>) -> Vec<(usize, Osc133)> {
    scan_osc_effects(data, carried, token).osc133
}

/// 解析一条 `133;` 之后的负载。字段以 `;` 分隔：首段是类别（C / D），D 的第二段是退出码
///（可省略），其余是 `key=value` 选项。**必须带 `aid=<token>` 且与 `token` 相符**才认——
/// 没登记过 token（没注入过我们的片段）时一律不认。见 `Terminal::set_integration_token`。
fn osc133_event(rest: &[u8], token: Option<&str>) -> Option<Osc133> {
    let token = token?;
    let rest = std::str::from_utf8(rest).ok()?;
    let mut parts = rest.split(';');
    let kind = parts.next()?;
    let mut code = None;
    let mut authentic = false;
    for (i, p) in parts.enumerate() {
        match p.split_once('=') {
            Some(("aid", v)) => authentic = v == token,
            Some(_) => {}
            // D 的第一个裸字段是退出码
            None if i == 0 => code = p.trim().parse::<i32>().ok(),
            None => {}
        }
    }
    if !authentic {
        return None;
    }
    match kind {
        "C" => Some(Osc133::CommandStart),
        "D" => Some(Osc133::CommandEnd(code)),
        _ => None,
    }
}

/// `OSC 9` 的这段负载（已去掉 `9;` 前缀）是不是 ConEmu 的**进度条**上报，而不是通知。
///
/// `OSC 9;4;<state>;<percent>` 是 ConEmu / Windows Terminal 的进度协议，如今 cargo、
/// ripgrep、winget 等一大批工具都在发（结束时还会补一条 `9;4;0;0` 清零）。把它当通知放行
/// 有两层后果，第二层才是真正难受的：
///   1. 弹出一条正文是 `4;1;50` 的莫名其妙的桌面通知；
///   2. `feed()` 紧接着会把 `ai_cli_seen` 置真——**此后这个标签的所有裸 BEL 都开始提醒**，
///      而裸 BEL 和 shell 补全失败、readline 报错发的是同一个字节。也就是说在一个普通
///      shell 标签里跑一次 `cargo build`，就把这个标签变成了「每次补全失败都弹提醒」，
///      正是 `push_bel_notice` 注释里说「这个功能此前难用的根因」要防的那件事。
///
/// 判据刻意只认 `4`（进度），不泛化成「首段是数字就跳过」：iTerm2 式的 `OSC 9;<正文>`
/// 通知正文是自由文本，真有人发一条以数字加分号开头的通知（`9;404;not found`）也不该被
/// 吞掉。将来若发现 `9;9;<cwd>`（ConEmu 设置工作目录，Windows 上 clink 会发）之类也误报，
/// 再按同样方式逐个加，不要改成通配。
fn is_conemu_progress(payload: &str) -> bool {
    matches!(payload.split(';').next(), Some("4")) && payload.contains(';')
}

/// 枚举数据块里的完整 OSC 序列：(序列起始, 负载起始(ESC]x; 的 `x` 处), 负载结束(BEL/ST 前))。
/// 跳过从 `start`（`ESC P`/`X`/`^`/`_` 之后）开始的 DCS / SOS / PM / APC 负载，返回终止符
/// 之后的下标；尚未终止返回 `None`。
///
/// 对 `tmux;` 透传块特别识别成对的 `ESC ESC`（内层转义的 ESC），避免内层 ST（`ESC ESC \`）
/// 被误判成外层 DCS 的结束符导致提前截断。
pub(super) fn skip_dcs_payload(data: &[u8], start: usize) -> Option<usize> {
    let is_tmux = data[start..].starts_with(b"tmux;");
    let mut i = start;
    while i < data.len() {
        match data[i] {
            0x18 | 0x1a => return Some(i + 1),
            0x1b => match data.get(i + 1) {
                Some(&0x1b) if is_tmux => i += 2,
                Some(&b'\\') => return Some(i + 2),
                Some(_) => i += 1,
                None => return None,
            },
            _ => i += 1,
        }
    }
    None
}

/// 剥掉 tmux 透传（`ESC P tmux; ... ESC \`）中的双 ESC 转义：`ESC ESC` -> `ESC`。
fn unescape_tmux_dcs(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut i = 0;
    while i < payload.len() {
        if payload[i] == 0x1b && payload.get(i + 1) == Some(&0x1b) {
            out.push(0x1b);
            i += 2;
        } else {
            out.push(payload[i]);
            i += 1;
        }
    }
    out
}

/// 统计**转义序列之外**的 BEL（0x07）数量。OSC 序列本身以 BEL 终止（`ESC]9;...\x07`），
/// 直接 `contains(0x07)` 会把通知序列的终止符误当成响铃。
pub(super) fn count_bel(data: &[u8]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            0x1b => {
                // 跳过整段转义序列：OSC（到 BEL/ST）、CSI（到终结字节）、ESC+单字节
                match data.get(i + 1) {
                    Some(b']') => {
                        i += 2;
                        while i < data.len() {
                            if data[i] == 0x07 {
                                i += 1;
                                break;
                            }
                            // CAN / SUB 打断序列（解析器如此），后面的内容回到正文
                            if matches!(data[i], 0x18 | 0x1a) {
                                i += 1;
                                break;
                            }
                            if data[i] == 0x1b {
                                if data.get(i + 1) == Some(&b'\\') {
                                    i += 2;
                                } // 否则 OSC 被这个 ESC 打断，从它重新扫
                                break;
                            }
                            i += 1;
                        }
                    }
                    Some(b'[') => {
                        i += 2;
                        while i < data.len() {
                            if data[i] == 0x1b {
                                break;
                            }
                            let done = (0x40..=0x7e).contains(&data[i])
                                || matches!(data[i], 0x18 | 0x1a);
                            i += 1;
                            if done {
                                break;
                            }
                        }
                    }
                    // DCS / SOS / PM / APC：同属「字符串类」转义序列，一律以 ST(`ESC \`) 收尾，
                    // 内容可以是任意字节——**包括 BEL**。tmux 透传内层成对 ESC 由 `skip_dcs_payload` 处理。
                    Some(b'P' | b'X' | b'^' | b'_') => match skip_dcs_payload(data, i + 2) {
                        Some(next) => i = next,
                        None => break,
                    },
                    // `ESC ESC`：第二个 ESC 才是下一个序列的开头
                    Some(0x1b) => i += 1,
                    _ => i += 2,
                }
            }
            0x07 => {
                n += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    n
}

/// 若缓冲区结尾停在一条**未终止的字符串类转义序列**里，返回它的起始下标。
///
/// 「字符串类」指 OSC(`ESC ]`) 与 DCS/SOS/PM/APC(`ESC P/X/^/_`)：它们的内容可以是任意
/// 字节（**包括 BEL**），必须靠终止符划界。调用方据此把这一截留到下一个数据块前面再扫，
/// 避免一条被 SSH 分包切断的通知既丢了通知、又把它的 BEL 终止符误记成响铃。
///
/// 结尾只有一个孤零零的 `ESC` 也算——它后面是什么类型的序列还不知道，同样得留着。
///
/// CSI(`ESC [`) 不在此列：它的参数/中间字节都落在 0x20–0x3f，终结字节落在 0x40–0x7e，
/// 无论怎么切断都不可能有 0x07 混在里面，留不留都不影响响铃计数。
pub(super) fn unterminated_string_tail(data: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < data.len() {
        if data[i] != 0x1b {
            i += 1;
            continue;
        }
        let start = i;
        match data.get(i + 1) {
            None => return Some(start), // 结尾的裸 ESC
            Some(b']') => {
                i += 2;
                let mut terminated = false;
                while i < data.len() {
                    if matches!(data[i], 0x07 | 0x18 | 0x1a) {
                        i += 1;
                        terminated = true;
                        break;
                    }
                    if data[i] == 0x1b {
                        match data.get(i + 1) {
                            Some(b'\\') => {
                                i += 2;
                                terminated = true;
                            }
                            None => {} // ST 的后半个字节还没到
                            Some(_) => terminated = true, // OSC 被别的转义序列打断，从这个 ESC 重判
                        }
                        break;
                    }
                    i += 1;
                }
                if !terminated {
                    return Some(start);
                }
            }
            Some(b'P' | b'X' | b'^' | b'_') => match skip_dcs_payload(data, i + 2) {
                Some(next) => i = next,
                None => return Some(start),
            },
            // CSI 与 ESC+单字节：不可能藏 BEL，跳过即可（见上文）
            Some(b'[') => {
                i += 2;
                while i < data.len() {
                    if data[i] == 0x1b {
                        break;
                    }
                    let fin = (0x40..=0x7e).contains(&data[i])
                        || matches!(data[i], 0x18 | 0x1a);
                    i += 1;
                    if fin {
                        break;
                    }
                }
            }
            Some(0x1b) => i += 1,
            _ => i += 2,
        }
    }
    None
}

/// 简单 percent 解码（%XX -> 字节）。
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// 在**字符串类转义之外**找子串：跳过 OSC / DCS / SOS / PM / APC 的负载。
///
/// `feed` 里对 `ESC[2J`/`ESC[3J`/`ESC[6n` 等的识别若用裸 `find_sub`，会把 DCS 透传
/// （tmux）或 OSC 负载里碰巧出现的同款字节当成真清屏/真查询——重建解析器、清
/// scrollback、甚至回一条远端没要的 CPR。与 `count_bel` 同一套跳过规则。
pub(super) fn find_sub_outside_string_escapes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        if hay[i] != 0x1b {
            if hay[i..].starts_with(needle) {
                return Some(i);
            }
            i += 1;
            continue;
        }
        // 起点就是 needle（CSI 查询/清屏都是 ESC 开头）——在跳过序列之前先匹配。
        if hay[i..].starts_with(needle) {
            return Some(i);
        }
        match hay.get(i + 1) {
            Some(b']') => {
                i += 2;
                while i < hay.len() {
                    if matches!(hay[i], 0x07 | 0x18 | 0x1a) {
                        i += 1;
                        break;
                    }
                    if hay[i] == 0x1b {
                        if hay.get(i + 1) == Some(&b'\\') {
                            i += 2;
                        } // 否则 OSC 被这个 ESC 打断，从它重新扫
                        break;
                    }
                    i += 1;
                }
            }
            Some(b'P' | b'X' | b'^' | b'_') => match skip_dcs_payload(hay, i + 2) {
                Some(next) => i = next,
                None => break,
            },
            Some(b'[') => {
                i += 2;
                while i < hay.len() {
                    if hay[i] == 0x1b {
                        break;
                    }
                    let done = (0x40..=0x7e).contains(&hay[i])
                        || matches!(hay[i], 0x18 | 0x1a);
                    i += 1;
                    if done {
                        break;
                    }
                }
            }
            // `ESC ESC …`：前一个 ESC 被后一个打断，后一个才是序列的开头——只跳过一个字节
            Some(0x1b) => i += 1,
            Some(_) => i += 2,
            None => break,
        }
    }
    None
}

/// 上一包结束时还开着一条 DCS / SOS / PM / APC（保留在 `scan[..carried]` 开头）：
/// 返回新块 `scan[carried..]` 开头有多少字节仍属于这条未闭合序列的负载（含终止符）。
/// 整块都未收尾则返回 `scan.len() - carried`。
pub(super) fn dcs_payload_prefix(scan: &[u8], carried: usize) -> usize {
    match skip_dcs_payload(scan, 2) {
        Some(end) => end.saturating_sub(carried),
        None => scan.len().saturating_sub(carried),
    }
}

/// 一次扫描完 feed 关心的全部 OSC 副作用，避免热路径上对同一缓冲
/// 反复全量扫描（通知 / 52 / 133 / 标题 / 颜色查询 / OSC 7 原先各自走一遍）。
#[derive(Default)]
pub(super) struct OscEffects {
    pub cwd: Option<String>,
    pub title: Option<String>,
    /// `(osc_code, st_terminated)`：10=前景，11=背景，12=光标色；按查询终止符回 BEL 或 ST。
    pub color_queries: Vec<(u8, bool)>,
    pub notifies: Vec<(Option<String>, String)>,
    pub clipboards: Vec<String>,
    pub osc133: Vec<(usize, Osc133)>,
}

fn split_once_byte(slice: &[u8], delim: u8) -> Option<(&[u8], &[u8])> {
    let idx = slice.iter().position(|&b| b == delim)?;
    Some((&slice[..idx], &slice[idx + 1..]))
}

fn apply_osc_payload(
    seq_start: usize,
    seq_end: usize,
    payload: &[u8],
    st_terminated: bool,
    osc133_token: Option<&str>,
    out: &mut OscEffects,
) {
    use base64::Engine as _;

    // OSC 7 cwd
    if let Some(rest) = payload.strip_prefix(b"7;") {
        if let Ok(s) = std::str::from_utf8(rest) {
            if let Some(rest) = s.strip_prefix("file://") {
                if let Some(slash) = rest.find('/') {
                    // 这个目录来自远端输出（不可信），之后会被拼进 `cd '…'` 自动敲回
                    // shell。带控制字符（^U、回车、ESC…）的一律不认——正常路径里不会有。
                    let cwd = percent_decode(&rest[slash..]);
                    if !cwd.chars().any(|c| c.is_control()) {
                        out.cwd = Some(cwd);
                    }
                }
            }
        }
    }

    // OSC 0/2 title（后者覆盖前者）
    if let Some(title) = payload
        .strip_prefix(b"0;")
        .or_else(|| payload.strip_prefix(b"2;"))
    {
        if let Ok(s) = std::str::from_utf8(title) {
            out.title = Some(s.to_string());
        }
    }

    // OSC 10/11/12 颜色查询（支持 `10;?`、`11;?`、`12;?` 及链式 `10;?;?` / `10;?;?;?`）
    if let Some((head, rest)) = split_once_byte(payload, b';') {
        if let Ok(base) = std::str::from_utf8(head).unwrap_or("").parse::<u8>() {
            if matches!(base, 10..=12) {
                for (idx, part) in rest.split(|&b| b == b';').enumerate() {
                    let Ok(offset) = u8::try_from(idx) else {
                        break;
                    };
                    if offset > 2 {
                        break;
                    }
                    if part == b"?" {
                        if let Some(code) = base.checked_add(offset) {
                            if matches!(code, 10..=12) {
                                out.color_queries.push((code, st_terminated));
                            }
                        }
                    }
                }
            }
        }
    }

    // OSC 9 / 777 notify
    if let Some(rest) = payload.strip_prefix(b"9;") {
        if let Ok(s) = std::str::from_utf8(rest) {
            let s = s.trim();
            if !s.is_empty() && !is_conemu_progress(s) {
                out.notifies.push((None, s.to_string()));
            }
        }
    } else if let Some(rest) = payload.strip_prefix(b"777;notify;") {
        if let Ok(s) = std::str::from_utf8(rest) {
            let (title, body) = match s.split_once(';') {
                Some((t, b)) => (t.trim(), b.trim()),
                None => (s.trim(), ""),
            };
            if !title.is_empty() || !body.is_empty() {
                out.notifies.push((
                    if title.is_empty() {
                        None
                    } else {
                        Some(title.to_string())
                    },
                    body.to_string(),
                ));
            }
        }
    }

    // OSC 52 clipboard（超长载荷提前拦截；空选择器或含 `c` 均接受；容忍无 `=` padding 的 base64）
    if let Some(rest) = payload.strip_prefix(b"52;") {
        if let Some((sel, data_b64)) = split_once_byte(rest, b';') {
            let wants_clipboard = sel.is_empty() || sel.contains(&b'c');
            if wants_clipboard && data_b64 != b"?" && data_b64.len() <= 2 * 1024 * 1024 {
                if data_b64.is_empty() {
                    out.clipboards.push(String::new());
                } else {
                    let cleaned: Vec<u8> = data_b64
                        .iter()
                        .copied()
                        .filter(|b| !b.is_ascii_whitespace())
                        .collect();
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(&cleaned)
                        .or_else(|_| {
                            base64::engine::general_purpose::STANDARD_NO_PAD.decode(&cleaned)
                        });
                    if let Ok(bytes) = decoded {
                        if let Ok(s) = String::from_utf8(bytes) {
                            out.clipboards.push(s);
                        }
                    }
                }
            }
        }
    }

    // OSC 133
    if let Some(rest) = payload.strip_prefix(b"133;") {
        match osc133_event(rest, osc133_token) {
            // C 的位置取**序列末尾**：它之前的一切（含这条标记自己）都不算命令输出。
            // 取起始位置的话，标记被包边界切开时后半截会留在捕获缓冲里、混进输出。
            Some(Osc133::CommandStart) => out.osc133.push((seq_end, Osc133::CommandStart)),
            Some(ev) => out.osc133.push((seq_start, ev)),
            None => {}
        }
    }
}

fn scan_osc_effects_into(
    data: &[u8],
    carried: usize,
    osc133_token: Option<&str>,
    allow_tmux: bool,
    out: &mut OscEffects,
) {
    let mut i = 0;
    while i < data.len() {
        if data[i] != 0x1b {
            i += 1;
            continue;
        }
        let start = i;
        match data.get(i + 1) {
            Some(b']') => {
                let body = start + 2;
                let mut end = body;
                let mut aborted = false;
                let mut st_terminated = false;
                while end < data.len() {
                    match data[end] {
                        0x07 => break,
                        0x18 | 0x1a => {
                            aborted = true;
                            end += 1;
                            break;
                        }
                        0x1b => match data.get(end + 1) {
                            Some(b'\\') => {
                                st_terminated = true;
                                break;
                            }
                            Some(_) => {
                                aborted = true;
                                break;
                            }
                            None => end = data.len(),
                        },
                        _ => end += 1,
                    }
                }
                if aborted {
                    i = end;
                    continue;
                }
                if end >= data.len() {
                    break;
                }
                let seq_end = end + if st_terminated { 2 } else { 1 };
                if seq_end > carried {
                    apply_osc_payload(
                        start,
                        seq_end,
                        &data[body..end],
                        st_terminated,
                        osc133_token,
                        out,
                    );
                }
                i = seq_end;
            }
            Some(&kind @ (b'P' | b'X' | b'^' | b'_')) => {
                let Some(next) = skip_dcs_payload(data, start + 2) else {
                    break;
                };
                // 完整闭合的 tmux 透传块：解开内层双 ESC 转义后复扫 OSC（支持 ST 终止的 OSC 52/9 等）
                if allow_tmux
                    && kind == b'P'
                    && next > carried
                    && next >= start + 9
                    && data[start + 2..].starts_with(b"tmux;")
                    && &data[next - 2..next] == b"\x1b\\"
                {
                    let inner = unescape_tmux_dcs(&data[start + 7..next - 2]);
                    scan_osc_effects_into(&inner, 0, None, false, out);
                }
                i = next;
            }
            Some(b'[') => {
                i += 2;
                while i < data.len() {
                    if data[i] == 0x1b {
                        break;
                    }
                    let done = (0x40..=0x7e).contains(&data[i])
                        || matches!(data[i], 0x18 | 0x1a);
                    i += 1;
                    if done {
                        break;
                    }
                }
            }
            Some(0x1b) => i += 1,
            Some(_) => i += 2,
            None => break,
        }
    }
}

pub(super) fn scan_osc_effects(
    data: &[u8],
    carried: usize,
    osc133_token: Option<&str>,
) -> OscEffects {
    let mut out = OscEffects::default();
    scan_osc_effects_into(data, carried, osc133_token, true, &mut out);
    out
}

/// OSC 0/2 窗口标题：返回本块里**最后一条**完整标题（空串表示远端清标题）。
#[cfg(test)]
pub(super) fn parse_osc_title(data: &[u8], carried: usize) -> Option<String> {
    scan_osc_effects(data, carried, None).title
}

/// OSC 10/11/12 颜色查询号列表（10=前景，11=背景，12=光标色）。
#[cfg(test)]
pub(super) fn parse_osc_color_queries(data: &[u8], carried: usize) -> Vec<u8> {
    scan_osc_effects(data, carried, None)
        .color_queries
        .into_iter()
        .map(|(code, _)| code)
        .collect()
}

/// 把 8-bit RGB 编成 xterm 常用的 `rgb:RRRR/GGGG/BBBB`（每分量 16-bit，字节复制到高低位），
/// 并沿用原查询的终止符（ST 或 BEL）。
pub(super) fn osc_rgb_reply(osc: u8, r: u8, g: u8, b: u8, st_terminated: bool) -> Vec<u8> {
    let term = if st_terminated { "\x1b\\" } else { "\x07" };
    format!(
        "\x1b]{};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}{}",
        osc, r, r, g, g, b, b, term
    )
    .into_bytes()
}

#[cfg(test)]
mod string_escape_scan_tests {
    use super::{find_sub_outside_string_escapes, parse_osc_color_queries, parse_osc_title};

    #[test]
    fn clear_inside_dcs_is_not_found() {
        let dcs = b"\x1bPtmux;\x1b[2J\x1b[3J\x1b\\";
        assert!(find_sub_outside_string_escapes(dcs, b"\x1b[2J").is_none());
        assert!(find_sub_outside_string_escapes(dcs, b"\x1b[3J").is_none());
    }

    #[test]
    fn clear_after_dcs_is_still_found() {
        let data = b"\x1bPpayload\x1b\\\x1b[2J\x1b[3J";
        assert_eq!(find_sub_outside_string_escapes(data, b"\x1b[2J"), Some(11));
        assert_eq!(find_sub_outside_string_escapes(data, b"\x1b[3J"), Some(15));
    }

    /// OSC 负载里不能有 ESC：vte 0.15 的 `advance_osc_string` 遇到 0x1B 就结束这条 OSC、
    /// 转入 Escape 状态，后面的 `[6n` 是一条真查询（解析器照样执行它）。扫描器跟着解析器走；
    /// 真正当负载跳过的是 BEL / ST 之前的普通字节。
    #[test]
    fn an_escape_inside_an_osc_ends_it_like_the_parser_does() {
        let osc = b"\x1b]9;oops\x1b[6n\x07";
        assert_eq!(find_sub_outside_string_escapes(osc, b"\x1b[6n"), Some(8));
        let plain = b"\x1b]9;oops [6n\x07\x1b[0m";
        assert!(find_sub_outside_string_escapes(plain, b"[6n").is_none());
    }

    #[test]
    fn osc_title_and_color_query_helpers() {
        assert_eq!(
            parse_osc_title(b"\x1b]0;hello\x07\x1b]2;world\x07", 0).as_deref(),
            Some("world")
        );
        assert_eq!(
            parse_osc_color_queries(b"\x1b]10;?\x07\x1b]11;?\x1b\\", 0),
            vec![10, 11]
        );
    }
}
