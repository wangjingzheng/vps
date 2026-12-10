//! Remote byte feed, scrollback collection, and resize reflow helpers.

use std::io::Write;

use super::{
    osc::{
        count_bel, dcs_payload_prefix, find_sub_outside_string_escapes, osc_rgb_reply,
        scan_osc_effects, skip_dcs_payload, unterminated_string_tail, Osc133,
    },
    theme::TermColors,
    vt::{find_sub, incomplete_utf8_tail, serialize_row, serialize_row_split, strip_ansi_to_text},
    CaptureMode, Terminal, DEFAULT_SCROLLBACK,
};

/// AI 捕获缓冲上限：超过后从前端裁掉最早的部分（兜底极端长输出，不做无界增长）。
const AI_CAPTURE_CAP: usize = 4 * 1024 * 1024;

/// 看门狗：一帧超过 250ms 还没等到 `2026l`（程序崩溃/结束标记丢失），下一包到达或定时心跳
/// 把半帧强刷给解析器——宁可画半帧也不能让画面永久冻结；250ms 兼顾跨海高延迟 SSH 链路。
const SYNC_WATCHDOG: std::time::Duration = std::time::Duration::from_millis(250);
/// 帧缓冲软上限：超出强制刷掉，内存有界（正常帧几 KB，1 MiB 是极宽裕的兜底）。
/// 「软」在检查点——只在「本块没找到 2026l」时量一次，故峰值可达上限 + 一个 feed
/// 块（drain 预算 2 MiB，实测 SSH 块约 32 KB），仍有界。
pub(super) const SYNC_BUF_CAP: usize = 1024 * 1024;

#[derive(Clone, Copy)]
enum ReplyKind {
    Cpr,
    Decxcpr,
    DsrOk,
    Da,
    Da2,
    XtVersion,
    WinSizeChars,
    Decrqm(u16),
}

/// 控制流切分事件：CSI 查询应答，或 OSC 8 超链接起止。
enum StreamEvent {
    Query {
        at: usize,
        kind: ReplyKind,
        len: usize,
    },
    Osc8 {
        at: usize,
        len: usize,
        url: Option<String>,
    },
}

enum Osc8Term {
    Terminated(usize, usize),
    /// 遇到 CAN/SUB 或非 ST 的 ESC（与 vte/osc_sequences 同口径）：OSC 8 被中止，从 `resume` 继续扫。
    Aborted(usize),
    Unterminated,
}

/// 第一条 BEL / ST（`ESC \`）或中止符相对 `body` 的位置。
///
/// 除 BEL/ST 外，CAN(0x18)、SUB(0x1a) 以及非 `\` 跟随的 ESC 都会中止未闭合 OSC，
/// 避免残缺 OSC 8 一路吞掉后续可见文本与 `CSI 6n` 等终端查询。
fn osc8_terminator(body: &[u8]) -> Osc8Term {
    let mut i = 0;
    while i < body.len() {
        match body[i] {
            0x07 => return Osc8Term::Terminated(i, i + 1),
            0x18 | 0x1a => return Osc8Term::Aborted(i + 1),
            0x1b => match body.get(i + 1) {
                Some(&b'\\') => return Osc8Term::Terminated(i, i + 2),
                Some(_) => return Osc8Term::Aborted(i),
                None => return Osc8Term::Unterminated, // 末尾单个 ESC 可能是跨块的 ST 前半
            },
            _ => i += 1,
        }
    }
    Osc8Term::Unterminated
}

enum Osc8Scan {
    /// 完整且带参数分号的 OSC 8。
    Link {
        at: usize,
        len: usize,
        url: Option<String>,
    },
    /// 看见 `ESC]8;` 但还没有 BEL/ST。`at` 是引导字节的起点。
    Unterminated { at: usize },
}

/// 从左到右看 OSC 8。已终止但缺参数分号的（常见笔误 `\e]8;http://x\a`）或被 CAN/SUB/ESC
/// 中止的直接跳过，不当成超链接，也不挡住它后面真正的 OSC 8 或查询序列。
fn scan_osc8(hay: &[u8]) -> Option<Osc8Scan> {
    let mut from = 0;
    while from < hay.len() {
        let rel = find_sub_outside_string_escapes(&hay[from..], b"\x1b]8;")?;
        let at = from + rel;
        let body_at = at + 4;
        let (content_end, seq_end) = match osc8_terminator(&hay[body_at..]) {
            Osc8Term::Terminated(ce, se) => (ce, se),
            Osc8Term::Aborted(resume) => {
                from = body_at + resume;
                continue;
            }
            Osc8Term::Unterminated => return Some(Osc8Scan::Unterminated { at }),
        };
        let content = &hay[body_at..body_at + content_end];
        if let Some(semi) = content.iter().position(|&b| b == b';') {
            let uri = &content[semi + 1..];
            let url = if uri.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(uri).into_owned())
            };
            return Some(Osc8Scan::Link {
                at,
                len: body_at + seq_end - at,
                url,
            });
        }
        from = body_at + seq_end;
    }
    None
}

fn find_next_osc8(hay: &[u8]) -> Option<(usize, usize, Option<String>)> {
    match scan_osc8(hay)? {
        Osc8Scan::Link { at, len, url } => Some((at, len, url)),
        Osc8Scan::Unterminated { .. } => None,
    }
}

fn find_next_stream_event(hay: &[u8], queries: &[(&[u8], ReplyKind)]) -> Option<StreamEvent> {
    let q = find_next_query(hay, queries);
    let o = find_next_osc8(hay);
    match (q, o) {
        (None, None) => None,
        (Some((at, kind, len)), None) => Some(StreamEvent::Query { at, kind, len }),
        (None, Some((at, len, url))) => Some(StreamEvent::Osc8 { at, len, url }),
        (Some((qa, kind, len)), Some((oa, olen, url))) => {
            if qa <= oa {
                Some(StreamEvent::Query { at: qa, kind, len })
            } else {
                Some(StreamEvent::Osc8 {
                    at: oa,
                    len: olen,
                    url,
                })
            }
        }
    }
}

/// 第二个 `;` 还没出现时，OSC 8 参数段的暂存上限。缺分号就一直扣到缓冲区末尾会把后续输出整段冻住。
const OSC8_PARAM_CAP: usize = 512;
/// 已有 URI、还没等到 BEL/ST 时的暂存上限。超限放弃这条链接，字节照常进解析器。
const OSC8_URI_CAP: usize = 8 * 1024;

/// `rest` 末尾若是查询或 OSC 8 的真前缀 / 未终止序列，暂存起来等下一包拼完。
fn incomplete_stream_keep(rest: &[u8], queries: &[(&[u8], ReplyKind)]) -> usize {
    let mut keep = incomplete_query_keep(rest, queries);
    // 完整 OSC 8 已被消费；这里只处理「看得见开头但没收尾」或「半截前缀」。
    // 已经遇到 BEL/ST 的序列（哪怕缺分号、不是超链接）不算未完成，不能再整段扣住。
    match scan_osc8(rest) {
        Some(Osc8Scan::Unterminated { at }) => {
            let pending = rest.len() - at;
            let body = &rest[at + 4..];
            let cap = if body.contains(&b';') {
                OSC8_URI_CAP
            } else {
                OSC8_PARAM_CAP
            };
            if pending <= cap {
                keep = keep.max(pending);
            }
        }
        Some(Osc8Scan::Link { .. }) => {}
        None => {
            // 前缀落在未终止的 DCS/APC 负载里时不算：包边界切在负载内的 `\x1b`
            // 上，扣进 query_tail 会把下一块开头的 `[6n` 拼成假 CPR，或把 `]8;`
            // 拼成假 OSC 8。与 `incomplete_query_keep` 同一道守卫，但 OSC 8 自己的
            // 引导字节就是这段未终止序列的起点，起点上的前缀必须留下。
            let open = unterminated_string_tail(rest);
            const P: &[u8] = b"\x1b]8;";
            for n in 1..P.len() {
                if rest.len() >= n && rest.ends_with(&P[..n]) {
                    let at = rest.len() - n;
                    if open.is_some_and(|start| at > start) {
                        continue;
                    }
                    keep = keep.max(n);
                }
            }
        }
    }
    keep
}

/// 未完成且已超过暂存上限的 OSC 8 起点。这种序列不能再扣着，也不能原样喂进 vt100。
fn abandoned_osc8(rest: &[u8]) -> Option<usize> {
    let Osc8Scan::Unterminated { at } = scan_osc8(rest)? else {
        return None;
    };
    let pending = rest.len() - at;
    let body = &rest[at + 4..];
    let cap = if body.contains(&b';') {
        OSC8_URI_CAP
    } else {
        OSC8_PARAM_CAP
    };
    (pending > cap).then_some(at)
}

/// 剥离字节块中顶层的 DCS / SOS / PM / APC（`ESC P`/`X`/`^`/`_`）负载：
/// 若 `bytes` 末尾正好落在 `ESC P tmux;` 的未完整前缀上（1..=6 字节，例如 `\x1bP`、`\x1bPtm`），
/// 返回该前缀起始下标，供调用方暂存到下一包再决定是否按 tmux 透传剥离。
fn incomplete_tmux_dcs_prefix(bytes: &[u8]) -> Option<usize> {
    const PREFIX: &[u8] = b"\x1bPtmux;";
    let max_len = bytes.len().min(PREFIX.len() - 1);
    for len in (1..=max_len).rev() {
        if bytes.ends_with(&PREFIX[..len]) {
            return Some(bytes.len() - len);
        }
    }
    None
}

/// 剥离 `ESC P tmux; ... ESC \` 透传块：只有 tmux 透传会在 DCS 负载里包含双写 `ESC ESC`，
/// 会令 `vte` 在 `DcsPassthrough` 中提前跳出并误执行内层序列；其它普通 DCS / SOS / PM / APC
/// （如 sixel / Kitty APC）交由 `vte` 原生消费，既不受 1 MiB 缓冲上限影响（不会在超限时泄露
/// 乱码），遇到未收尾后紧跟的非 ST `ESC`（如彩色提示符或 `ESC c`）也能按 VT500 规范立即恢复。
///
/// 剥离后在原地补一字节 CAN (`0x18`)，若其前紧邻一条未闭合 OSC/CSI 则与原 `ESC` 一样将其安全中止，
/// 在 Ground 状态下无任何副作用。绝大多数不含 tmux 透传的普通输出走零拷贝 `Cow::Borrowed`。
fn strip_tmux_dcs_payloads(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if !bytes.windows(7).any(|w| w == b"\x1bPtmux;") {
        return std::borrow::Cow::Borrowed(bytes);
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b']') => {
                // OSC 原样保留（遇到非 ST 的 ESC 会中止 OSC）
                out.push(0x1b);
                out.push(b']');
                i += 2;
                while i < bytes.len() {
                    if matches!(bytes[i], 0x07 | 0x18 | 0x1a) {
                        out.push(bytes[i]);
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b {
                        if bytes.get(i + 1) == Some(&b'\\') {
                            out.push(0x1b);
                            out.push(b'\\');
                            i += 2;
                        }
                        break;
                    }
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            Some(b'P') if bytes[i..].starts_with(b"\x1bPtmux;") => {
                out.push(0x18);
                match skip_dcs_payload(bytes, i + 2) {
                    Some(next) => i = next,
                    None => break,
                }
            }
            Some(b'[') => {
                out.push(0x1b);
                out.push(b'[');
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x1b {
                        break;
                    }
                    let b = bytes[i];
                    out.push(b);
                    i += 1;
                    if (0x40..=0x7e).contains(&b) || matches!(b, 0x18 | 0x1a) {
                        break;
                    }
                }
            }
            Some(0x1b) => {
                out.push(0x1b);
                i += 1;
            }
            Some(&b) => {
                out.push(0x1b);
                out.push(b);
                i += 2;
            }
            None => {
                out.push(0x1b);
                i += 1;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// 在字符串类转义之外找最早的 `DECRQM`（`ESC [ ? Ps $ p`），返回 `(起始下标, mode, 总长度)`。
fn find_next_decrqm(hay: &[u8]) -> Option<(usize, u16, usize)> {
    let mut i = 0;
    while i + 5 < hay.len() {
        if hay[i] != 0x1b {
            i += 1;
            continue;
        }
        match hay.get(i + 1) {
            Some(b'[') => {
                if hay.get(i + 2) == Some(&b'?') {
                    let mut j = i + 3;
                    let digit_start = j;
                    while j < hay.len() && hay[j].is_ascii_digit() && j - digit_start < 5 {
                        j += 1;
                    }
                    if j > digit_start
                        && hay.get(j) == Some(&b'$')
                        && hay.get(j + 1) == Some(&b'p')
                    {
                        if let Ok(mode) = std::str::from_utf8(&hay[digit_start..j])
                            .unwrap_or("")
                            .parse::<u16>()
                        {
                            return Some((i, mode, j + 2 - i));
                        }
                    }
                }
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
                        }
                        break;
                    }
                    i += 1;
                }
            }
            Some(b'P' | b'X' | b'^' | b'_') => match skip_dcs_payload(hay, i + 2) {
                Some(next) => i = next,
                None => break,
            },
            Some(0x1b) => i += 1,
            Some(_) => i += 2,
            None => break,
        }
    }
    None
}

/// 在字符串类转义之外查找包含 `2026` 的 DEC 私有模式切换序列（支持单独 `ESC[?2026h`/`l`
/// 以及复合参数如 `ESC[?2026;25l`）。返回 `(起点, 序列总长度, 剥离 2026 后剩余的等价序列)`。
fn find_sync_marker(hay: &[u8], want_enable: bool) -> Option<(usize, usize, Option<Vec<u8>>)> {
    let want_final = if want_enable { b'h' } else { b'l' };
    let mut i = 0;
    while i + 7 < hay.len() {
        if hay[i] != 0x1b {
            i += 1;
            continue;
        }
        match hay.get(i + 1) {
            Some(b'[') => {
                if hay.get(i + 2) == Some(&b'?') {
                    let mut j = i + 3;
                    while j < hay.len() && (hay[j].is_ascii_digit() || hay[j] == b';') {
                        j += 1;
                    }
                    if hay.get(j) == Some(&want_final) {
                        let params = &hay[i + 3..j];
                        if params.split(|&b| b == b';').any(|p| p == b"2026") {
                            let rest_parts: Vec<&[u8]> = params
                                .split(|&b| b == b';')
                                .filter(|&p| !p.is_empty() && p != b"2026")
                                .collect();
                            let remainder = if rest_parts.is_empty() {
                                None
                            } else {
                                let mut seq = Vec::with_capacity(j + 1 - i);
                                seq.extend_from_slice(b"\x1b[?");
                                for (idx, part) in rest_parts.iter().enumerate() {
                                    if idx > 0 {
                                        seq.push(b';');
                                    }
                                    seq.extend_from_slice(part);
                                }
                                seq.push(want_final);
                                Some(seq)
                            };
                            return Some((i, j + 1 - i, remainder));
                        }
                    }
                }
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
                        }
                        break;
                    }
                    i += 1;
                }
            }
            Some(b'P' | b'X' | b'^' | b'_') => match skip_dcs_payload(hay, i + 2) {
                Some(next) => i = next,
                None => break,
            },
            Some(0x1b) => i += 1,
            Some(_) => i += 2,
            None => break,
        }
    }
    None
}

/// 在 `hay` 里找最早出现的查询；同起点取更长匹配（`ESC[0c` 优先于 `ESC[c`）。
/// 在 OSC/DCS 负载内的同款字节不算——见 `find_sub_outside_string_escapes`。
fn find_next_query(
    hay: &[u8],
    queries: &[(&[u8], ReplyKind)],
) -> Option<(usize, ReplyKind, usize)> {
    let mut best: Option<(usize, ReplyKind, usize)> = None;
    for &(pat, kind) in queries {
        if let Some(at) = find_sub_outside_string_escapes(hay, pat) {
            let better = match best {
                None => true,
                Some((bat, _, blen)) => at < bat || (at == bat && pat.len() > blen),
            };
            if better {
                best = Some((at, kind, pat.len()));
            }
        }
    }
    if let Some((at, mode, len)) = find_next_decrqm(hay) {
        let better = match best {
            None => true,
            Some((bat, _, blen)) => at < bat || (at == bat && len > blen),
        };
        if better {
            best = Some((at, ReplyKind::Decrqm(mode), len));
        }
    }
    best
}

/// 检查 `rest` 末尾是否是未完成的 `DECRQM`（`ESC [ ? <1..=5位数字> [$]`）前缀。
fn incomplete_decrqm_keep(rest: &[u8], open: Option<usize>) -> usize {
    let min_start = rest.len().saturating_sub(9);
    for at in min_start..rest.len() {
        if rest[at] != 0x1b {
            continue;
        }
        if open.is_some_and(|start| at >= start) {
            continue;
        }
        let tail = &rest[at..];
        if tail == b"\x1b" || tail == b"\x1b[" || tail == b"\x1b[?" {
            return tail.len();
        }
        if let Some(after) = tail.strip_prefix(b"\x1b[?") {
            let digits = after.strip_suffix(b"$").unwrap_or(after);
            if !digits.is_empty()
                && digits.len() <= 5
                && digits.iter().all(|b| b.is_ascii_digit())
            {
                return tail.len();
            }
        }
    }
    0
}

/// `rest` 末尾若是任一查询的真前缀，暂存起来等下一包拼完。
///
/// 前缀落在未终止的 OSC/DCS 负载里时不算：包边界切在负载内部的 `\x1b[6` 上，
/// 抽进 `query_tail` 会把下一块开头的 `n` 拼成假 CPR，同时把原序列撕开。
fn incomplete_query_keep(rest: &[u8], queries: &[(&[u8], ReplyKind)]) -> usize {
    let open = unterminated_string_tail(rest);
    let mut keep = incomplete_decrqm_keep(rest, open);
    for &(pat, _) in queries {
        for n in 1..pat.len() {
            if rest.len() >= n && rest.ends_with(&pat[..n]) {
                let at = rest.len() - n;
                if open.is_some_and(|start| at >= start) {
                    continue;
                }
                keep = keep.max(n);
            }
        }
    }
    keep
}

impl Terminal {
    /// 处理终端输出，并为需要终端主动应答的查询生成回写字节。
    ///
    /// - DSR `CSI 6 n` / `CSI ? 6 n` → CPR / DECXCPR（尊重 DECOM 原点模式与列钳制）
    /// - DSR `CSI 5 n` → `CSI 0 n`（终端就绪）
    /// - DA1 `CSI c` / `CSI 0 c` → `CSI ? 1 ; 2 c`
    /// - DA2 `CSI > c` / `CSI > 0 c` → `CSI > 1 ; 10 ; 0 c`
    /// - XTVERSION `CSI > q` / `CSI > 0 q` → `DCS > | iShell <ver> ST`
    /// - XTWINOPS `CSI 18 t` → `CSI 8 ; rows ; cols t`
    /// - DECRQM `CSI ? Ps $ p` → `CSI ? Ps ; Pm $ y`
    /// - OSC 8 超链接：不喂给 vt100，按光标区间记入 `osc8_spans` 供点击
    ///
    /// 查询必须与输出严格按序处理，不能整批 process 完后才读光标。
    fn process_with_replies(&mut self, bytes: &[u8]) -> Vec<u8> {
        /// 已知的「终端应主动应答」固定查询；按出现位置最早者优先，同位置取最长匹配。
        const QUERIES: &[(&[u8], ReplyKind)] = &[
            (b"\x1b[6n", ReplyKind::Cpr),
            (b"\x1b[?6n", ReplyKind::Decxcpr),
            (b"\x1b[5n", ReplyKind::DsrOk),
            (b"\x1b[0c", ReplyKind::Da),
            (b"\x1b[c", ReplyKind::Da),
            (b"\x1b[>0c", ReplyKind::Da2),
            (b"\x1b[>c", ReplyKind::Da2),
            (b"\x1b[>0q", ReplyKind::XtVersion),
            (b"\x1b[>q", ReplyKind::XtVersion),
            (b"\x1b[18t", ReplyKind::WinSizeChars),
        ];

        let mut data = std::mem::take(&mut self.query_tail);
        data.extend_from_slice(bytes);
        let mut replies = Vec::new();
        let mut pos = 0;

        while let Some(ev) = find_next_stream_event(&data[pos..], QUERIES) {
            match ev {
                StreamEvent::Query { at, kind, len } => {
                    let query_at = pos + at;
                    self.parser.process(&data[pos..query_at]);
                    // 查询序列自身不喂给 vt100，但若前面有一条未闭合 OSC，按 VT100 规则查询开头的
                    // ESC 应当中止该 OSC；补一字节 CAN(0x18) 让解析器回到 Ground（Ground 下无副作用）。
                    self.parser.process(b"\x18");
                    match kind {
                        ReplyKind::Cpr | ReplyKind::Decxcpr => {
                            let screen = self.parser.screen();
                            let (mut row, col) = screen.cursor_position();
                            let col = col.min(self.cols.saturating_sub(1));
                            if screen.origin_mode() {
                                row = row.saturating_sub(screen.scroll_region().0);
                            }
                            let prefix = if matches!(kind, ReplyKind::Decxcpr) {
                                "?"
                            } else {
                                ""
                            };
                            replies.extend_from_slice(
                                format!("\x1b[{prefix}{};{}R", row + 1, col + 1).as_bytes(),
                            );
                        }
                        ReplyKind::DsrOk => replies.extend_from_slice(b"\x1b[0n"),
                        ReplyKind::Da => replies.extend_from_slice(b"\x1b[?1;2c"),
                        ReplyKind::Da2 => replies.extend_from_slice(b"\x1b[>1;10;0c"),
                        ReplyKind::XtVersion => {
                            replies.extend_from_slice(
                                format!("\x1bP>|iShell {}\x1b\\", env!("CARGO_PKG_VERSION"))
                                    .as_bytes(),
                            );
                        }
                        ReplyKind::WinSizeChars => {
                            replies.extend_from_slice(
                                format!("\x1b[8;{};{}t", self.rows, self.cols).as_bytes(),
                            );
                        }
                        ReplyKind::Decrqm(mode) => {
                            let screen = self.parser.screen();
                            let status: u8 = match mode {
                                1 => {
                                    if screen.application_cursor() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                6 => {
                                    if screen.origin_mode() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                7 => {
                                    if screen.autowrap() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                25 => {
                                    if !screen.hide_cursor() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                47 | 1047 | 1049 => {
                                    if screen.alternate_screen() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                1000 => {
                                    if screen.mouse_protocol_mode()
                                        == vt100::MouseProtocolMode::PressRelease
                                    {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                1002 => {
                                    if screen.mouse_protocol_mode()
                                        == vt100::MouseProtocolMode::ButtonMotion
                                    {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                1003 => {
                                    if screen.mouse_protocol_mode()
                                        == vt100::MouseProtocolMode::AnyMotion
                                    {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                1004 => {
                                    if screen.focus_reporting() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                1005 => {
                                    if screen.mouse_protocol_encoding()
                                        == vt100::MouseProtocolEncoding::Utf8
                                    {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                1006 => {
                                    if screen.mouse_protocol_encoding()
                                        == vt100::MouseProtocolEncoding::Sgr
                                    {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                1007 => {
                                    if screen.alternate_scroll() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                2004 => {
                                    if screen.bracketed_paste() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                2027 => {
                                    if screen.grapheme_clustering() {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                2026 => {
                                    if self.sync_active {
                                        1
                                    } else {
                                        2
                                    }
                                }
                                _ => 0,
                            };
                            replies.extend_from_slice(
                                format!("\x1b[?{mode};{status}$y").as_bytes(),
                            );
                        }
                    }
                    pos = query_at + len;
                }
                StreamEvent::Osc8 { at, len, url } => {
                    let osc_at = pos + at;
                    self.parser.process(&data[pos..osc_at]);
                    self.parser.process(b"\x18");
                    self.apply_osc8(url);
                    pos = osc_at + len;
                }
            }
        }

        let rest = &data[pos..];
        if let Some(at) = abandoned_osc8(rest) {
            // 超限的未完成 OSC 8：引导字节丢掉，余下当普通输出。若整段喂给 vt100，
            // 解析器会停在 OSC 里，把后面的输出一直吞到 BEL/ST。
            // 余下那段的尾部仍可能是半截查询，要走同一套暂存，否则下一包的 CPR 对不上。
            self.parser.process(&rest[..at]);
            let body = if at + 4 < rest.len() {
                &rest[at + 4..]
            } else {
                &[]
            };
            let keep = incomplete_stream_keep(body, QUERIES);
            let split = body.len() - keep;
            self.parser.process(&body[..split]);
            self.query_tail.extend_from_slice(&body[split..]);
        } else {
            let keep = incomplete_stream_keep(rest, QUERIES);
            self.parser.process(&rest[..rest.len() - keep]);
            self.query_tail
                .extend_from_slice(&rest[rest.len() - keep..]);
        }
        replies
    }

    /// 当前视图行上的 OSC 8 区间 `(start_col, end_col 含, url)`。备用屏不返回主屏链接。
    pub(super) fn osc8_links_for_row(&self, row: u16) -> Vec<(u16, u16, String)> {
        let screen = self.parser.screen();
        if screen.alternate_screen() {
            return Vec::new();
        }
        let abs = screen.scrollback_total() - screen.scrollback() + row as usize;
        self.osc8_spans
            .iter()
            .filter(|s| s.0 == abs)
            .map(|s| (s.1, s.2, s.3.clone()))
            .collect()
    }

    /// OSC 8：开始/切换链接时记下光标锚点；结束（空 URI）或切换时把锚点→当前光标收成绝对行区间。
    /// 备用屏的绝对行与主屏不是同一套坐标，这里直接丢弃，避免 vim/less 第 n 行点到主屏旧链接。
    fn apply_osc8(&mut self, url: Option<String>) {
        if self.parser.screen().alternate_screen() {
            self.osc8_url = None;
            self.osc8_anchor = None;
            return;
        }
        self.finish_osc8_span();
        if let Some(u) = url {
            if u.is_empty() {
                self.osc8_url = None;
                self.osc8_anchor = None;
                return;
            }
            let (row, col) = self.parser.screen().cursor_position();
            let abs = self.parser.screen().scrollback_total() + row as usize;
            self.osc8_url = Some(u);
            self.osc8_anchor = Some((abs, col));
        } else {
            self.osc8_url = None;
            self.osc8_anchor = None;
        }
    }

    /// OSC 通知限速：每秒最多 5 条，多的丢弃。
    fn notice_allowed(&mut self) -> bool {
        const PER_SECOND: u32 = 5;
        let now = std::time::Instant::now();
        if now.duration_since(self.notice_window.0).as_secs_f32() >= 1.0 {
            self.notice_window = (now, 0);
        }
        self.notice_window.1 += 1;
        self.notice_window.1 <= PER_SECOND
    }

    fn finish_osc8_span(&mut self) {
        let Some(url) = self.osc8_url.clone() else {
            return;
        };
        let Some((start_abs, start_col)) = self.osc8_anchor else {
            return;
        };
        let (er, ec) = self.parser.screen().cursor_position();
        let mut end_abs = self.parser.screen().scrollback_total() + er as usize;
        // 光标在下一行第 0 列：硬换行落点，这一格还没写入。不能 saturating_sub 成 0
        // 把空列算进点击区；链接停在上一行，再裁掉行尾没写过的空格。
        let mut end_excl = ec as usize;
        if end_abs > start_abs && ec == 0 {
            end_abs -= 1;
            end_excl = self.cols as usize;
        }
        if end_abs < start_abs || (end_abs == start_abs && end_excl <= start_col as usize) {
            self.osc8_anchor = None;
            return;
        }
        let total = self.parser.screen().scrollback_total();
        let saved_sb = self.parser.screen().scrollback();
        // 只有最后 CAP 行留得下（见循环后的封顶）。没闭合的链接可能跨过几十万行输出才收束
        //（`ls --hyperlink` 被 Ctrl+C 打断就会留下），不能为中间每一行都克隆一份 URL。
        const CAP: usize = 256;
        let first_abs = start_abs.max(end_abs.saturating_sub(CAP - 1));
        for abs in first_abs..=end_abs {
            let sc = if abs == start_abs { start_col } else { 0 };
            let mut excl = if abs == end_abs {
                end_excl
            } else {
                self.cols as usize
            };
            // 行尾空格裁剪必须读到这一绝对行本身。用户正回看历史时 scrollback
            // 偏移会让 `cell()` 指到别的行，可见窗口公式对不上就把旧内容算进可点区。
            if let Some(view_row) = self.osc8_row_on_screen(abs, total) {
                let screen = self.parser.screen();
                while excl > sc as usize {
                    let col = (excl - 1) as u16;
                    let cell = screen.cell(view_row, col);
                    if cell.is_some_and(|c| c.is_wide_continuation()) {
                        break;
                    }
                    let empty = cell.map(|c| c.contents().is_empty()).unwrap_or(true);
                    if empty {
                        excl -= 1;
                    } else {
                        break;
                    }
                }
            }
            if excl > sc as usize {
                self.osc8_spans
                    .push((abs, sc, (excl - 1) as u16, url.clone()));
            }
        }
        self.parser.screen_mut().set_scrollback(saved_sb);
        // 容量封顶，丢掉最旧的
        if self.osc8_spans.len() > CAP {
            let drop = self.osc8_spans.len() - CAP;
            self.osc8_spans.drain(..drop);
        }
        self.osc8_anchor = None;
    }

    /// 把绝对行 `abs` 摆进 `cell()` 能读到的那一屏，返回可见行号。
    /// 活屏行强制 scrollback=0（光标坐标就是这套）；已经滚进历史的行则把该行顶到第 0 行。
    fn osc8_row_on_screen(&mut self, abs: usize, total: usize) -> Option<u16> {
        if abs >= total {
            let row = (abs - total) as u16;
            if row >= self.rows {
                return None;
            }
            self.parser.screen_mut().set_scrollback(0);
            return Some(row);
        }
        let want = total - abs;
        self.parser.screen_mut().set_scrollback(want);
        let sb = self.parser.screen().scrollback();
        let top = self.parser.screen().scrollback_total().saturating_sub(sb);
        (top == abs).then_some(0)
    }

    /// 推进 AI 命令捕获：追加本块字节，再按模式判定「命令是否已结束」。
    ///
    /// - 集成模式：`OSC 133;C` 把它之前的字节（命令行回显、上一个提示符）从缓冲里丢掉，
    ///   `D;<code>` 收束成结果。收不到 C 也能在 D 收束（bash<4.4 无 PS4/PS0 时的降级）。
    /// - 哨兵模式：老办法，在缓冲里找哨兵前缀 + 退出码。
    ///
    /// `events` 的下标是相对 `scan`（含上一块留下的 `carried` 前缀）的，这里换算回本块
    /// `bytes` 里的下标；落在 carried 里的事件属于上一块残尾，按 0 处理（缓冲里没有它）。
    fn capture_progress(&mut self, bytes: &[u8], events: &[(usize, Osc133)], carried: usize) {
        // 借用 `cap` 之前读出来：收束判据要用它（见 `CaptureMode::Integration`）。
        // 本块里的 `C` 已经在调用方（`feed`）更新过这个标记，顺序不会反。
        let c_supported = self.shell_integration_c;
        let Some(cap) = &mut self.ai_capture else {
            return;
        };
        let base = cap.buf.len();
        cap.buf.extend_from_slice(bytes);
        // 借用检查：结果先落在局部量上，`cap` 的可变借用结束后再写回 self 的两个字段。
        let done: Option<(i32, String)> = match &mut cap.mode {
            CaptureMode::Sentinel { prefix } => find_sub(&cap.buf, prefix).and_then(|p0| {
                let after = p0 + prefix.len();
                let p1 = find_sub(&cap.buf[after..], b"\x1e")?;
                let code = std::str::from_utf8(&cap.buf[after..after + p1])
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(-1);
                Some((code, Self::capture_text(&cap.buf[..p0], cap.truncated)))
            }),
            CaptureMode::Integration { started } => {
                // 同一块里可能既有 C 又有 D：按出现顺序处理，每次 drain 之后后续下标左移
                // `removed` 个字节。事件下标相对 `scan`，换算成「本次追加前的 buf 长度 +
                // 它在 bytes 里的位置」，再减去已经 drain 掉的量。
                let mut removed = 0usize;
                let mut done = None;
                for (at_scan, ev) in events {
                    let idx = (base + at_scan.saturating_sub(carried))
                        .saturating_sub(removed)
                        .min(cap.buf.len());
                    match ev {
                        Osc133::CommandStart => {
                            // 命令开始执行：此前的是命令行回显/上一个提示符，不算本次输出。
                            cap.buf.drain(..idx);
                            removed += idx;
                            *started = true;
                            cap.truncated = false;
                        }
                        Osc133::CommandEnd(code) => {
                            if c_supported && !*started {
                                // 杂散 D（没有配对的 C）：不是本次运行的结束，跳过。空行、
                                // 以及 shell 在我们打的命令**之前**先跑完的那一行都会发它。
                                // 见 `CaptureMode::Integration`。
                                continue;
                            }
                            // 退出码缺省（shell 只发了 `133;D`）按 -1 上报，与哨兵模式一致。
                            done = Some((
                                code.unwrap_or(-1),
                                Self::capture_text(&cap.buf[..idx], cap.truncated),
                            ));
                            break;
                        }
                    }
                }
                done
            }
        };
        if let Some(result) = done {
            self.ai_done = Some(result);
            self.ai_capture = None;
            return;
        }
        // 兜底：命令迟迟不结束、输出持续增长时只保留最近一段，避免无界内存增长。
        if let Some(cap) = &mut self.ai_capture {
            if cap.buf.len() > AI_CAPTURE_CAP {
                let keep = AI_CAPTURE_CAP / 2;
                let drop = cap.buf.len() - keep;
                cap.buf.drain(..drop);
                cap.truncated = true;
            }
        }
    }

    fn capture_text(raw: &[u8], truncated: bool) -> String {
        let text = strip_ansi_to_text(raw);
        if truncated {
            format!("[输出过长，已截断保留末尾部分]\n{text}")
        } else {
            text
        }
    }

    /// 把到达字节与吞除队列的**队首**记录做前缀匹配，命中后出队（同字节继续与新的队首
    /// 比较），把匹配命中的回显字节从输出里抹掉。
    ///
    /// 真实内容里偶然出现和队首记录开头相同的字节时，会先暂存（`pending`）当作「可能是
    /// 目标回显」而不立即输出；一旦后续字节证明只是巧合（失配），把暂存字节原样还给真实
    /// 输出，并从当前字节重新判断是否是新一轮匹配的开头——不清记录本身（否则真正的目标
    /// 回显到达时也不会被吞了），只重置匹配进度，继续等目标出现。
    fn strip_echo(&mut self, input: &[u8]) -> Vec<u8> {
        // 队首等不到回显就会把后面排队的全堵死（理由与后果见 `ECHO_ARM_TTL`）。每块字节
        // 检查一次（不是每字节——`Instant::now()` 不该进内层循环）：只丢**一个字节都没匹配上**
        // 的队首，匹配到一半的不动（那是真回显正在分块到达）。
        while self
            .echo_queue
            .front()
            .is_some_and(|a| a.pos == 0 && a.head_since.elapsed() >= super::ECHO_ARM_TTL)
        {
            let dropped = self.echo_queue.pop_front();
            log::warn!(
                "回显吞除队首 {:?} 超时未见回显，丢弃以免堵住队列",
                dropped.map(|a| String::from_utf8_lossy(&a.expect)
                    .chars()
                    .take(40)
                    .collect::<String>())
            );
            if let Some(next) = self.echo_queue.front_mut() {
                next.head_since = std::time::Instant::now(); // 它才刚成为队首，寿命从现在算
            }
        }
        let mut out = std::mem::take(&mut self.echo_orphan_pending);
        out.reserve(input.len());
        'bytes: for &b in input {
            while let Some(arm) = self.echo_queue.front_mut() {
                if arm.pos < arm.expect.len() {
                    if b == arm.expect[arm.pos] {
                        arm.pos += 1;
                        arm.pending.push(b);
                        arm.newlines_swallowed = 0; // 匹配推进了，折行计数清零
                        if arm.pos >= arm.expect.len() {
                            // 命令体已吞完（下面的 tail 阶段接着吞回车换行）
                            arm.pending.clear(); // 确认命中，暂存字节真正吞掉
                        }
                        continue 'bytes;
                    }
                    if (b == b'\r' || b == b'\n') && arm.pos > 0 {
                        // 部分匹配中：容忍终端自动折行，但有上限——真实输出偶发命中
                        // expect 首字节后用户敲回车时，无限吞换行会把行黏死且卡住队列。
                        // 必须把吞掉的 \r/\n 也暂存进 pending：命中时会随 pending 一起清掉，
                        // 失配/超限自愈时才能完整还原，不丢 \r（阶梯错位）或 \n（黏行）。
                        if arm.newlines_swallowed < super::ECHO_PARTIAL_NEWLINE_CAP {
                            arm.newlines_swallowed += 1;
                            arm.pending.push(b);
                            continue 'bytes;
                        }
                        // 超限：按失配自愈——暂存字节 + 当前换行还给真实输出，重置进度
                        out.append(&mut arm.pending);
                        out.push(b);
                        arm.pos = 0;
                        arm.newlines_swallowed = 0;
                        continue 'bytes;
                    }
                    // 失配：先把暂存的疑似字节还给真实输出（之前只是巧合的部分匹配），
                    // 再看这个字节本身是不是新一轮匹配的开头。
                    out.append(&mut arm.pending);
                    arm.pos = 0;
                    arm.newlines_swallowed = 0;
                    if b == arm.expect[0] {
                        arm.pos = 1;
                        arm.pending.push(b);
                        if arm.pos >= arm.expect.len() {
                            // 这条命令只有一个字节：这一个字节本身就已经是完整匹配，
                            // 需要立即确认命中，否则它会卡在「已匹配完但暂存没清」的
                            // 状态里，既不会被吞掉，也不会被当成正常字节输出。
                            arm.pending.clear();
                        }
                    } else {
                        out.push(b);
                    }
                    continue 'bytes;
                }
                // tail 阶段：吞掉紧随的 \r\n；第一个非换行字节放行并让本条出队，
                // 同字节继续与队列里的下一条比较（它可能就是下一条命令回显的开头）。
                if b == b'\r' || b == b'\n' {
                    continue 'bytes;
                }
                self.echo_queue.pop_front();
                if let Some(next) = self.echo_queue.front_mut() {
                    next.head_since = std::time::Instant::now(); // 从成为队首起算寿命
                }
                continue;
            }
            out.push(b);
        }
        out
    }

    /// 收集终端全部行文本（含回滚缓冲）以及该行是否软折到下一行。会临时改动 scrollback 并复原。
    pub(super) fn collect_rows(&mut self) -> Vec<(String, bool)> {
        let saved = self.parser.screen().scrollback();
        self.parser.screen_mut().set_scrollback(usize::MAX);
        let sb = self.parser.screen().scrollback();
        let rows = self.rows as usize;
        let cols = self.cols;
        let mut lines: Vec<(String, bool)> = Vec::new();
        let mut off = sb;
        loop {
            self.parser.screen_mut().set_scrollback(off);
            let start_idx = sb - off;
            let texts: Vec<String> = self.parser.screen().rows(0, cols).collect();
            for (k, line) in texts.into_iter().enumerate() {
                let idx = start_idx + k;
                if idx >= lines.len() {
                    let wrapped = self.parser.screen().row_wrapped(k as u16);
                    lines.push((line, wrapped));
                }
            }
            if off == 0 {
                break;
            }
            off = off.saturating_sub(rows);
        }
        self.parser.screen_mut().set_scrollback(saved);
        lines
    }

    /// 收集终端全部行文本（含回滚缓冲）。会临时改动 scrollback 并复原。
    pub(super) fn collect_lines(&mut self) -> Vec<String> {
        self.collect_rows().into_iter().map(|(s, _)| s).collect()
    }

    /// 把整个缓冲（回滚 + 可见屏）连同颜色/属性序列化为带 SGR 的字节流（行间 `\r\n`）。
    /// 供 resize 重排使用：vt100 的 `set_size` 不回流（缩小截断底部、放大底部补空白），
    /// 重建解析器并重放这段字节即可让内容按新宽度回流（颜色/粗体等属性保留）。
    ///
    /// 返回 `(光标之前, 光标之后)` 两段：重放完前一段，新解析器的光标就停在原来那个字符上——
    /// 调用方记下这个位置，重放完后一段再把光标放回去。不这样做的话，回流完光标一律落在
    /// 内容末尾：正在命令行中间编辑时拖一下窗口，光标就跑到行尾去了。
    fn serialize_buffer(&mut self) -> (Vec<u8>, Vec<u8>) {
        let saved = self.parser.screen().scrollback();
        self.parser.screen_mut().set_scrollback(usize::MAX);
        let sb = self.parser.screen().scrollback();
        let rows = self.rows as usize;
        let cols = self.cols;
        // 光标所在行的全局行索引，以及它在行内的列（落在宽字符的续格上时取这个字的起始格）
        let (cur_row, cur_col) = self.parser.screen().cursor_position();
        let cur_idx = sb + cur_row as usize;
        let mut cur_split: (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
        // 按「全局行索引」去重收集每行的序列化字节（与 collect_lines 同样的遍历方式）
        // 每行连同它的软换行标志：软换行的行与下一行本是同一条逻辑行
        let mut lines: Vec<(Vec<u8>, bool)> = Vec::new();
        let mut off = sb;
        loop {
            self.parser.screen_mut().set_scrollback(off);
            let start_idx = sb - off;
            {
                let screen = self.parser.screen();
                for r in 0..rows {
                    let idx = start_idx + r;
                    if idx < lines.len() {
                        continue;
                    }
                    if idx == cur_idx {
                        let on_cont = cur_col > 0
                            && screen
                                .cell(r as u16, cur_col)
                                .is_some_and(|c| c.is_wide_continuation());
                        let at = if on_cont { cur_col - 1 } else { cur_col };
                        cur_split = serialize_row_split(screen, r as u16, cols, at);
                    }
                    lines.push((
                        serialize_row(screen, r as u16, cols),
                        screen.row_wrapped(r as u16),
                    ));
                }
            }
            if off == 0 {
                break;
            }
            off = off.saturating_sub(rows);
        }
        self.parser.screen_mut().set_scrollback(saved);
        // 去掉末尾空行（多为放大补出的空白/未用行），重放后内容自然贴底。光标所在行及其
        // 之前的不裁：光标停在最后一行内容下面的空行上时（刚输出完、提示符还没来），那几个
        // 空行是真实存在的位置。
        while lines.len() > cur_idx + 1 && lines.last().is_some_and(|(l, _)| l.is_empty()) {
            lines.pop();
        }
        let (mut before, mut after) = (Vec::new(), Vec::new());
        let mut joined = false; // 上一行是软换行：这一行接在它后面，不补换行
        for (i, (line, wrapped)) in lines.iter().enumerate() {
            let out = if i <= cur_idx {
                &mut before
            } else {
                &mut after
            };
            // 软换行处不写换行，重放时由新宽度重新折行——这才是真正的回流。一律写换行的话，
            // 变宽后折开的长命令 / 链接接不回去；宽字符折行（行尾留一格空）的行更是会在
            // 中间多出一个硬换行。
            if i > 0 && !joined {
                out.extend_from_slice(b"\r\n");
            }
            if i == cur_idx {
                before.extend_from_slice(&cur_split.0);
                after.extend_from_slice(&cur_split.1);
            } else {
                out.extend_from_slice(line);
            }
            joined = *wrapped;
        }
        (before, after)
    }

    /// 喂入来自远程的原始字节。
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        // 「疑似前台任务」判定信号：任何远端到达都算输出（含回显/查询应答——
        // 注入式操作自身的回显会让 1s 窗口内判 busy，恰好挡住连点，可接受）
        self.last_output_at = Some(std::time::Instant::now());
        // 注入命令的回显吞除（仅当有待吞内容时）
        let stripped;
        let bytes: &[u8] = if !self.echo_queue.is_empty() {
            stripped = self.strip_echo(bytes);
            &stripped
        } else {
            bytes
        };
        // AI/MCP 命令完成检测：见 `capture_progress`（在下面 `scan` 算好之后调用——
        // 集成模式要用同一份 OSC 扫描结果）。捕获是纯只读追加，不影响渲染/日志。
        // 会话日志：原样落盘（可用 cat 回放）
        if let Some(f) = &mut self.log_file {
            let _ = f.write_all(bytes);
        }
        // 通知类扫描（OSC 7 / OSC 9/777 / 裸 BEL）统一在 `scan` 上做，而不是直接看 `bytes`。
        //
        // `feed` 是按 SSH 通道包调用的，一条转义序列完全可能被拆在两个包里。拆断时：
        // 通知本身丢掉（`osc_sequences` 找不到终止符就跳过），而**下一块**开头那半截会被
        // 当成普通文本扫描，其中给 OSC 收尾的那个 BEL 就成了「真响铃」——于是通知没弹、
        // 反倒多出一条内容不对的响铃提醒。和刚修掉的 tmux DCS 那个 bug 是同一类。
        //
        // 做法：把上一块结尾那段**未终止的字符串类转义序列**原样留到本块前面再扫。这不会
        // 重复计数——`count_bel` 对未终止的 OSC/DCS 是一路吃到缓冲区末尾且不计数的，
        // 留下来的那截里本来就没有算过的 BEL。喂给 vt100 的仍是原始 `bytes`（它自己跨
        // `process()` 维护状态机，不需要这份帮助）。
        //
        // 8KB 上限：未终止序列会让尾巴每块都变长（后面的全算在这段序列"里面"），到顶就
        // 整段丢弃、下一块从干净状态重扫，内存有界。不在 `ESC[3J` 重建解析器时清空——
        // 清屏并不会终止一条正在传输的 OSC，清了反而会丢掉本来能拼完整的通知。
        //
        // 上限要容得下一条正常的长序列：远端 nvim/tmux 的「复制」走 OSC 52，负载是 base64，
        // 几 KB 的选区就超过 8KB、几十 KB 就跨好几个 SSH 包——上限太小时前半截被丢、后半截
        // 找不到开头，那次复制静默失败。
        const NOTICE_TAIL_CAP: usize = 1024 * 1024;
        let joined: Vec<u8>;
        let tail = std::mem::take(&mut self.notice_tail);
        // 留下来的这截**上一轮已经扫过**了。对响铃无所谓（未终止序列不计数），但对通知有所谓：
        // 一条已经终止的 OSC 可能整个躺在这截里（典型是包在未终止 DCS 里的 tmux 透传通知），
        // 不告诉扫描跳过它，同一条通知会弹两次。终止符落在 `carried` 前缀里的序列必须略过。
        let carried = tail.len();
        let scan: &[u8] = if tail.is_empty() {
            bytes
        } else {
            joined = [tail.as_slice(), bytes].concat();
            &joined
        };
        // 上一包结束时还开着的字符串类序列（留在 tail 里的那条）：记下它的类型，下面要用
        let open_kind = (tail.len() >= 2 && tail[0] == 0x1b).then(|| tail[1]);
        let mut abandon_osc = false;
        self.notice_tail = match unterminated_string_tail(scan) {
            Some(at) if scan.len() - at <= NOTICE_TAIL_CAP => scan[at..].to_vec(),
            // 超过上限仍没收尾：我们这边放弃这条序列。解析器那边也要放弃——vte 会把一条
            // OSC 整条攒在内存里、没有上限，而且只要它还陷在里面，后面的输出就全被吞掉。
            Some(at) => {
                abandon_osc = scan.get(at + 1) == Some(&b']');
                Vec::new()
            }
            None => Vec::new(),
        };
        // 一次扫完 OSC 副作用（cwd / 标题 / 颜色查询 / 通知 / 剪贴板 / 133），
        // 避免热路径对同一缓冲反复全量扫描。
        let osc = scan_osc_effects(scan, carried, self.osc133_token.as_deref());
        if let Some(p) = osc.cwd {
            self.osc7_cwd = Some(p);
        }
        if let Some(t) = osc.title {
            self.window_title = if t.is_empty() { None } else { Some(t) };
        }
        let mut osc_color_replies = Vec::new();
        if !osc.color_queries.is_empty() {
            let tc = TermColors::by_index(self.theme);
            for (n, st) in osc.color_queries {
                let c = match n {
                    10 | 12 => tc.fg,
                    11 => tc.bg,
                    _ => continue,
                };
                osc_color_replies.extend(osc_rgb_reply(n, c.r(), c.g(), c.b(), st));
            }
        }
        // OSC 9/777 桌面通知（codex 走这条、`printf '\e]9;done\a'` 类脚本也是）。
        // **不设门槛**：发这个序列本身就是程序在明确要求"提醒用户"，不像裸 BEL 那样含糊。
        for (title, body) in osc.notifies {
            // 会主动发通知的程序，其后续的裸 BEL 也值得提醒（同一个程序在说同一件事）。
            self.ai_cli_seen = true;
            // iShell 自己装的 hook 会把类别写在标题位（见 NOTICE_TAG_*）；这类标题是内部
            // 标记，不该显示给用户，取出类别后就丢掉。别人发的通知没有标记——一律当
            // 「需要人干涉」，宁可多提醒也不漏掉真正等着你的那条。
            let kind = match title.as_deref() {
                Some(super::NOTICE_TAG_DONE) => super::NoticeKind::Done,
                Some(super::NOTICE_TAG_NEED) => super::NoticeKind::Need,
                _ => super::NoticeKind::Untagged,
            };
            let title = match title.as_deref() {
                Some(super::NOTICE_TAG_DONE) | Some(super::NOTICE_TAG_NEED) => None,
                _ => title,
            };
            // 通知序列来自远端输出，不可信：限速，免得一段刷屏变成成千上万条桌面通知
            if self.notice_allowed() {
                self.notices.push(super::TermNotice { title, body, kind });
            }
        }
        // OSC 52 剪贴板（opencode/nvim/tmux 等 TUI 的「复制」走这条；远端程序的唯一通道）。
        // 同一块里有多条时只写最后一条，避免反复触发系统剪贴板 IPC。
        if let Some(text) = osc.clipboards.into_iter().last() {
            self.set_clipboard_from_osc52(text);
        }
        // shell 集成（OSC 133）：见过一条就说明片段生效了，AI 命令的完成检测据此改走集成
        // 判据（不再多打哨兵行）。事件同时驱动正在进行的捕获。
        let osc133 = osc.osc133;
        if !osc133.is_empty() {
            self.shell_integration = true;
            // 见过一次 `C` 就说明这个 shell 发得出它（bash ≥ 4.4 的 PS0 / zsh 的 preexec）。
            // 此后「没有 C 的 D」就只能是杂散的，见 `CaptureMode::Integration`。
            if osc133.iter().any(|(_, e)| *e == Osc133::CommandStart) {
                self.shell_integration_c = true;
            }
        }
        self.capture_progress(bytes, &osc133, carried);
        // BEL 响铃：Claude Code 等 AI CLI 等待确认/任务完成时的标准提示信号。
        // 只统计转义序列之外的 BEL（OSC 通知序列自身的 BEL 终止符不算响铃）。
        // 预览在 process 之后取（那时响铃前的提示文本已上屏）。
        let bel = count_bel(scan) > 0;
        // 合并上次暂存的不完整 UTF-8 前缀，并把本次结尾不完整的多字节序列暂存到下次，
        // 避免一个中文字符被拆在两个数据块里导致乱码。
        let mut data = std::mem::take(&mut self.utf8_pending);
        // csi_pending 排在最前：它是上一块结尾被扣下来的半截 CSI，必须原样接回去
        if !self.csi_pending.is_empty() {
            let mut merged = std::mem::take(&mut self.csi_pending);
            merged.extend_from_slice(&data);
            data = merged;
        }
        // 上一包留下一条没收尾的 DCS / SOS / PM / APC：这一包开头那截仍是它的负载。负载里
        // 碰巧出现的查询或 `2026l` 不能当真——先从 `data` 头部剥离并直接送入解析器/同步缓冲，
        // 之后再对剩余字节做 `incomplete_csi_tail`，避免 DCS 续片尾巴被错扣进 `csi_pending`。
        let open_is_tmux = scan.starts_with(b"\x1bPtmux;");
        let open_maybe_tmux = open_kind == Some(b'P')
            && scan.len() < 7
            && b"\x1bPtmux;".starts_with(scan);
        let dcs_closed = matches!(open_kind, Some(b'P' | b'X' | b'^' | b'_'))
            && skip_dcs_payload(scan, 2).is_some();
        let payload_lead = match open_kind {
            Some(b'P' | b'X' | b'^' | b'_') => data.len() + dcs_payload_prefix(scan, carried),
            _ => 0,
        };
        data.extend_from_slice(bytes);
        let hold = incomplete_utf8_tail(&data);
        let split = data.len() - hold;
        self.utf8_pending = data[split..].to_vec();
        data.truncate(split);
        // 仍在 `ESC P tmux;` 的未完整头部（如逐字节拆包时的 `\x1bP` / `\x1bPtm`）：
        // 暂存到 `csi_pending` 等下一字节再判定是否为 tmux 透传，避免过早把 `\x1bPt` 喂进 vte
        // 之后又剥掉它的终止符 `ESC \`。
        if open_maybe_tmux {
            self.csi_pending = data;
            return osc_color_replies;
        }
        let lead = payload_lead.min(data.len());
        // 上一包未闭合的 `ESC P tmux;` 续片必须丢弃（避免内层双 ESC 令 vte 提前跳出并误执行）；
        // 普通 DCS / SOS / PM / APC（sixel / Kitty APC 等）：
        // - 若本包收到了真实终止符（ST/CAN/SUB）：发一字节 CAN 给 vte 安全退出 DCS（不让负载里
        //   碰巧出现的 `\x1b[3J` 在 vte 里误清回滚）；
        // - 若本包尚未闭合（超 1 MiB sixel 进行中，或未收尾 `ESC P` 后紧跟彩色提示符/`ESC c`）：
        //   将续片原样交给 vte，由 vte 以 O(1) 状态吞掉长 sixel 并在遇非 ST ESC 时立即恢复显示。
        if lead > 0 && !open_is_tmux {
            // 与改动前保持一致：将续片原样交给 vte（孤立 `ESC P` 后紧跟的彩色提示符、
            // `ESC[32mhello ESC]0;t ESC\` 等会在 vte 遇首个非 ST ESC 时立即退出 DCS 并正常渲染，
            // 超 1 MiB sixel 则由 vte 在 DcsPassthrough 里 O(1) 静默吸收）。
            // 唯一例外：若 `dcs_closed` 且负载内碰巧含 `ESC[3J`，滤掉这 4 字节避免 vt100 的 ED 3
            // 误清历史回滚（见 `a_string_payload_continued_in_the_next_packet_is_still_payload`）。
            let stripped;
            let to_feed: &[u8] = if dcs_closed && data[..lead].windows(4).any(|w| w == b"\x1b[3J") {
                stripped = strip_ed3_bytes(&data[..lead]);
                &stripped
            } else {
                &data[..lead]
            };
            if self.sync_active {
                self.sync_buf.extend_from_slice(to_feed);
                if self.sync_buf.len() >= SYNC_BUF_CAP {
                    let _ = self.flush_sync();
                }
            } else {
                self.parser.process(to_feed);
            }
        }
        let mut tail_end = data.len();
        // 结尾若停在半截 CSI 里（如跨包的 `ESC[?2026h`/`l`、`DECRQM` 等）或半截 `ESC P tmux;` 头，
        // 把它扣下来留到下一块。vt100 自己能处理被切断的 CSI，扣下来只是把它推迟一块喂进去，渲染结果不变。
        const CSI_TAIL_CAP: usize = 16;
        if let Some(at) = super::vt::incomplete_csi_tail(&data[lead..tail_end], CSI_TAIL_CAP)
            .or_else(|| incomplete_tmux_dcs_prefix(&data[lead..tail_end]))
        {
            self.csi_pending = data[lead + at..tail_end].to_vec();
            tail_end = lead + at;
        }
        let bytes = strip_tmux_dcs_payloads(&data[lead..tail_end]);
        let bytes: &[u8] = &bytes;
        if bytes.is_empty() && !abandon_osc {
            return osc_color_replies;
        }

        let prev_total = self.parser.screen().scrollback_total();
        let prev_reset = self.parser.screen().reset_gen();
        let prev_erase = self.parser.screen().screen_erase_gen();
        let mut replies = osc_color_replies;
        replies.extend(self.process_with_sync(bytes));
        if abandon_osc {
            if self.sync_active {
                self.sync_buf.push(0x18);
            } else {
                self.parser.process(b"\x18"); // CAN：让解析器丢掉那条攒了一半的 OSC
            }
        }
        // 区分清回滚 / RIS（reset_gen）与独立主屏整屏擦除（ED 2，screen_erase_gen）：
        // - ED 3 / RIS：清空全部选区与全部 OSC 8 链接；
        // - 独立 ED 2（如 bash Ctrl-L）：只清可见视口内（abs >= scrollback_total）的选区与链接，
        //   保留回滚历史里的选区与超链接。
        if self.parser.screen().reset_gen() != prev_reset
            || self.parser.screen().scrollback_total() < prev_total
        {
            self.sel_anchor = None;
            self.sel_cursor = None;
            self.osc8_spans.clear();
            self.osc8_url = None;
            self.osc8_anchor = None;
            self.refresh_search();
        } else if self.parser.screen().screen_erase_gen() != prev_erase {
            let view_top = self.parser.screen().scrollback_total();
            self.osc8_spans.retain(|s| s.0 < view_top);
            if self.osc8_anchor.is_some_and(|(r, _)| r >= view_top) {
                self.osc8_url = None;
                self.osc8_anchor = None;
            }
            if self.sel_anchor.is_some_and(|(r, _)| r >= view_top)
                || self.sel_cursor.is_some_and(|(r, _)| r >= view_top)
            {
                self.sel_anchor = None;
                self.sel_cursor = None;
            }
            self.refresh_search();
        }
        // 回看历史时 vt100 会随新输出自增偏移，把视口钉在用户正在看的内容上。我们自己记的
        // 偏移要跟上：不同步的话，下一帧绘制前「探测最大回滚再还原」会用旧值把它拨回去，
        // 画面就随着新输出一行行滑走了。
        self.scrollback = self.parser.screen().scrollback();
        // 内容上移了，查找高亮（记的是屏幕行）要跟着它那一行走
        if self.find.is_some() {
            self.recompute_search_hl();
        }
        self.ensure_cursor_after_alt();
        if bel {
            self.push_bel_notice();
        }
        replies
    }

    /// 把一段「普通字节」喂给 vt100（帧外的输出、以及攒齐后的一次性整帧），返回查询应答。
    /// `ED 3`（`CSI 3 J` 清回滚缓冲）已由 `vendor/vt100` 原生实现，无需再重建解析器。
    fn process_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.process_with_replies(bytes)
    }

    /// 同步输出（模式 2026）分发：按帧标记把字节流切成「普通段」和「帧」。
    /// 普通段立即喂；帧内容攒进 `sync_buf`，直到 `2026l` 才由 `flush_sync` 一次性整帧
    /// 喂给解析器——对 vt100 来说一帧就是一次顺序 process，中间态不存在于任何
    /// 「两次 paint 之间」，`ui_paint` 因此无需任何改动。
    /// 支持单独 `ESC[?2026h`/`l` 以及复合私有模式如 `ESC[?2026;25l`。
    fn process_with_sync(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut replies = Vec::new();
        // 看门狗：上一帧一直没等到 `2026l`，先把超时的半帧刷掉再继续。
        if self.sync_active && self.sync_since.elapsed() >= SYNC_WATCHDOG {
            log::debug!(
                "同步帧看门狗触发：{}ms 未等到 2026l，强刷半帧",
                self.sync_since.elapsed().as_millis()
            );
            replies.extend(self.flush_sync());
        }
        let mut rest = bytes;
        while !rest.is_empty() {
            // 帧内只找结束标记（2026l）；帧外只找开始标记（2026h）。
            let want_enable = !self.sync_active;
            match find_sync_marker(rest, want_enable) {
                Some((pos, len, remainder)) => {
                    let (head, tail) = rest.split_at(pos);
                    rest = &tail[len..];
                    if self.sync_active {
                        self.sync_buf.extend_from_slice(head);
                        if let Some(rem) = remainder {
                            self.sync_buf.extend_from_slice(&rem);
                        }
                        replies.extend(self.flush_sync());
                    } else {
                        if !head.is_empty() {
                            replies.extend(self.process_bytes(head));
                        }
                        self.sync_active = true;
                        self.sync_since = std::time::Instant::now();
                        if let Some(rem) = remainder {
                            self.sync_buf.extend_from_slice(&rem);
                        }
                    }
                }
                None => {
                    if self.sync_active {
                        self.sync_buf.extend_from_slice(rest);
                        if self.sync_buf.len() >= SYNC_BUF_CAP {
                            log::debug!(
                                "同步帧缓冲超上限（{} 字节），强制刷掉",
                                self.sync_buf.len()
                            );
                            replies.extend(self.flush_sync());
                        }
                    } else {
                        replies.extend(self.process_bytes(rest));
                    }
                    break;
                }
            }
        }
        replies
    }

    /// 把攒下的一整帧（或被看门狗/上限逼出的半帧）整体喂给 vt100 并复位同步状态。
    /// `process_bytes` 期间保持 `sync_active = true`，确保帧内缓冲的 `DECRQM 2026` 查到真实状态 `1`。
    fn flush_sync(&mut self) -> Vec<u8> {
        let frame = std::mem::take(&mut self.sync_buf);
        let replies = if frame.is_empty() {
            Vec::new()
        } else {
            self.process_bytes(&frame)
        };
        self.sync_active = false;
        replies
    }

    /// 定时兜底：远端帧中静默挂起时，不必等下一包到达才触发看门狗。
    /// UI 每帧 / 心跳路径调用；到期则强刷半帧并返回可能的查询应答。
    pub fn tick_sync_watchdog(&mut self) -> Vec<u8> {
        if self.sync_active && self.sync_since.elapsed() >= SYNC_WATCHDOG {
            log::debug!(
                "同步帧看门狗（定时）触发：{}ms 未等到 2026l，强刷半帧",
                self.sync_since.elapsed().as_millis()
            );
            let prev_total = self.parser.screen().scrollback_total();
            let prev_reset = self.parser.screen().reset_gen();
            let prev_erase = self.parser.screen().screen_erase_gen();
            let replies = self.flush_sync();
            if self.parser.screen().reset_gen() != prev_reset
                || self.parser.screen().scrollback_total() < prev_total
            {
                self.sel_anchor = None;
                self.sel_cursor = None;
                self.osc8_spans.clear();
                self.osc8_url = None;
                self.osc8_anchor = None;
                self.refresh_search();
            } else if self.parser.screen().screen_erase_gen() != prev_erase {
                let view_top = self.parser.screen().scrollback_total();
                self.osc8_spans.retain(|s| s.0 < view_top);
                if self.osc8_anchor.is_some_and(|(r, _)| r >= view_top) {
                    self.osc8_url = None;
                    self.osc8_anchor = None;
                }
                if self.sel_anchor.is_some_and(|(r, _)| r >= view_top)
                    || self.sel_cursor.is_some_and(|(r, _)| r >= view_top)
                {
                    self.sel_anchor = None;
                    self.sel_cursor = None;
                }
                self.refresh_search();
            }
            self.scrollback = self.parser.screen().scrollback();
            if self.find.is_some() {
                self.recompute_search_hl();
            }
            self.ensure_cursor_after_alt();
            replies
        } else {
            Vec::new()
        }
    }

    /// 若正在攒同步帧，返回距看门狗还剩多久（供 `request_repaint_after`）。
    pub fn sync_watchdog_remaining(&self) -> Option<std::time::Duration> {
        if !self.sync_active {
            return None;
        }
        Some(SYNC_WATCHDOG.saturating_sub(self.sync_since.elapsed()))
    }

    /// 丢弃未完成的同步帧（断线重连时调用）。半帧属于已死的会话：重连后看门狗会把
    /// 滞留的旧字节刷进新会话屏幕（新连接的第一包必然远超 100ms），与其画一帧死内容，
    /// 不如清掉——回滚历史保留不动，只清 `sync_buf`/`sync_active` 这两个瞬时状态。
    pub fn reset_sync(&mut self) {
        self.sync_buf.clear();
        self.sync_active = false;
    }

    /// BEL 响铃 → 生成一条待上报通知，预览取光标所在行文本（确认菜单/提示语常在这行）。
    ///
    /// 只在本标签跑过 AI CLI 时才生成（见 `Terminal::ai_cli_seen`）：裸 BEL 和 shell 补全
    /// 失败、readline 报错发的是同一个字节，不加这道门每个标签都会不停弹提醒——那正是这个
    /// 功能此前难用的根因。
    fn push_bel_notice(&mut self) {
        if !self.ai_cli_seen {
            return;
        }
        // 光标行属于当前屏幕区：用户回看历史时 scrollback 偏移会让 cell() 读到
        // 错误的历史行——临时归零偏移再读，读后恢复。
        let saved = self.parser.screen().scrollback();
        self.parser.screen_mut().set_scrollback(0);
        let (row, _) = self.parser.screen().cursor_position();
        let mut line = String::new();
        let screen = self.parser.screen();
        for col in 0..self.cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let ch = cell.contents();
            line.push_str(if ch.is_empty() { " " } else { ch });
        }
        self.parser.screen_mut().set_scrollback(saved);
        let preview: String = line.trim().chars().take(80).collect();
        self.notices.push(super::TermNotice {
            title: None,
            body: preview,
            // 如实上报为「裸响铃」。App 层不会为它弹通知——理由见 NoticeKind::Bell。
            kind: super::NoticeKind::Bell,
        });
    }

    /// 离开备用屏（如退出 vim/less/htop）时，确保光标恢复可见——有些程序异常退出（被 Ctrl+C/
    /// 断线打断）会漏发「显示光标」(`ESC[?25h`)，导致回到 shell 后光标一直不显示（「光标丢失」）。
    /// 进出备用屏时一并清掉本地选区：选区绝对行锚定主屏历史，在 alt 屏上拖选/退出后复制会
    /// 拿到陈旧主屏内容。
    fn ensure_cursor_after_alt(&mut self) {
        let alt = self.parser.screen().alternate_screen();
        if self.prev_alt != alt {
            self.sel_anchor = None;
            self.sel_cursor = None;
            // 进行中的 OSC 8 锚在主屏坐标上；进备用屏后光标不再属于那段链接。
            if alt {
                self.osc8_url = None;
                self.osc8_anchor = None;
            }
        }
        if self.prev_alt && !alt && self.parser.screen().hide_cursor() {
            self.parser.process(b"\x1b[?25h");
        }
        self.prev_alt = alt;
    }

    /// 普通屏重建解析器（见 `resize`）时，鼠标上报/应用键盘/应用光标键/括号粘贴等私有模式
    /// 不属于「屏幕内容」，`serialize_buffer` 不会带上它们；远端程序（尤其是不切备用屏、
    /// 靠自己重绘实现内部滚动的 TUI，如 codex/claude code 这类 chat CLI）并不知道 iShell
    /// 内部悄悄重建了一次解析器，也就不会重新发送这些模式的开启序列——不主动补回的话，一次
    /// 窗口缩放就会把已经开启的鼠标上报静默清空，此后滚轮/按键行为全都对不上远端预期（曾出现
    /// 「codex 里滚动一次、缩放窗口后再也滚不动，且看到的是进入 codex 之前的历史」）。
    /// 这里把旧解析器当前生效的模式换算成等价的开启转义序列，喂给新解析器，效果等同于远端
    /// 重新发了一遍——不改变新解析器"从头历史重放"这个既有设计，只是把旁路状态一并接上。
    fn mode_restore_bytes(old: &vt100::Screen) -> Vec<u8> {
        // 当前的文字属性（颜色、粗体……）也是要带过去的状态：程序设了红色之后窗口缩了一下
        // 或清了一次屏，接下来的输出仍应是红色。
        let mut out = super::vt::pen_sgr(old);
        if old.application_keypad() {
            out.extend_from_slice(b"\x1b=");
        }
        if old.application_cursor() {
            out.extend_from_slice(b"\x1b[?1h");
        }
        if old.bracketed_paste() {
            out.extend_from_slice(b"\x1b[?2004h");
        }
        if old.hide_cursor() {
            out.extend_from_slice(b"\x1b[?25l");
        }
        if !old.autowrap() {
            out.extend_from_slice(b"\x1b[?7l");
        }
        if old.focus_reporting() {
            out.extend_from_slice(b"\x1b[?1004h");
        }
        if !old.alternate_scroll() {
            out.extend_from_slice(b"\x1b[?1007l");
        }
        if old.grapheme_clustering() {
            out.extend_from_slice(b"\x1b[?2027h");
        }
        match old.cursor_shape() {
            vt100::CursorShape::Default => {}
            vt100::CursorShape::BlinkingBlock => out.extend_from_slice(b"\x1b[1 q"),
            vt100::CursorShape::SteadyBlock => out.extend_from_slice(b"\x1b[2 q"),
            vt100::CursorShape::BlinkingUnderline => out.extend_from_slice(b"\x1b[3 q"),
            vt100::CursorShape::SteadyUnderline => out.extend_from_slice(b"\x1b[4 q"),
            vt100::CursorShape::BlinkingBar => out.extend_from_slice(b"\x1b[5 q"),
            vt100::CursorShape::SteadyBar => out.extend_from_slice(b"\x1b[6 q"),
        }
        match old.mouse_protocol_mode() {
            vt100::MouseProtocolMode::None => {}
            vt100::MouseProtocolMode::Press => out.extend_from_slice(b"\x1b[?9h"),
            vt100::MouseProtocolMode::PressRelease => out.extend_from_slice(b"\x1b[?1000h"),
            vt100::MouseProtocolMode::ButtonMotion => out.extend_from_slice(b"\x1b[?1002h"),
            vt100::MouseProtocolMode::AnyMotion => out.extend_from_slice(b"\x1b[?1003h"),
        }
        match old.mouse_protocol_encoding() {
            vt100::MouseProtocolEncoding::Default => {}
            vt100::MouseProtocolEncoding::Utf8 => out.extend_from_slice(b"\x1b[?1005h"),
            vt100::MouseProtocolEncoding::Sgr => out.extend_from_slice(b"\x1b[?1006h"),
        }
        out
    }

    /// 调整逻辑尺寸（字符行列）。返回是否真的变化。
    ///
    /// 普通屏用「重排」：vt100 的 `set_size` 不回流——缩小直接截断底部行（最新内容/提示符丢失，
    /// 且不进回滚），放大则在底部补空白（内容贴顶、底部留白），导致「缩小再放大底部不恢复」。
    /// 这里序列化整缓冲 → 按新尺寸重建解析器 → 重放，使内容按新宽度回流并贴底（保留颜色/属性）。
    /// 全屏程序（alt-screen）无回滚、会被远端 SIGWINCH 全量重绘，直接 `set_size` 即可。
    pub fn resize(&mut self, cols: u16, rows: u16) -> bool {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return false;
        }
        let alt = self.parser.screen().alternate_screen();
        if alt || (rows > self.rows && cols == self.cols) {
            // 备用屏由应用收到 SIGWINCH 后自行重绘。普通屏放高时也必须直接扩容：如果把
            // scrollback 序列化后按更高的视口重放，历史行会被吸回可见区；Codex 等 TUI
            // 随后的清屏重绘会覆盖这些行，表现为 max scrollback 在缩小再放大后归零。
            // 直接 set_size 会保留既有 scrollback，只在底部增加空白，远端重绘后即可填满。
            self.cols = cols;
            self.rows = rows;
            self.parser.screen_mut().set_size(rows, cols);
            if alt {
                // 备用屏缩放后旧选区坐标可能越界
                self.sel_anchor = None;
                self.sel_cursor = None;
            }
        } else {
            let prev_sb = self.scrollback;
            let (before, after) = self.serialize_buffer();
            let old_screen = self.parser.screen();
            let restore = Self::mode_restore_bytes(old_screen);
            let (old_top, old_bot) = old_screen.scroll_region();
            let old_origin = old_screen.origin_mode();
            let same_height = rows == self.rows;
            // 同时变高又改了宽度：宽度变了必须回流（直接 set_size 会把每行右侧截掉、不进历史），
            // 但不能按更高的视口重放（见上面的说明：历史行会被吸回可见区）。所以按**原来的
            // 行数**和新宽度回流，再原地加高——加出来的是底部空白，回滚缓冲原样保留。
            let reflow_rows = rows.min(self.rows);
            let old_grapheme = old_screen.grapheme_clustering();
            let mut np = vt100::Parser::new(reflow_rows, cols, DEFAULT_SCROLLBACK);
            if old_grapheme {
                np.process(b"\x1b[?2027h");
            }
            // 重放到光标处，记下它的绝对位置（累计历史行数 + 屏幕行）；再重放光标之后的内容
            //（可能把屏幕往上顶），最后按新的累计行数换算回屏幕行，把光标放回去。
            np.process(&before);
            let (r, mut c) = np.screen().cursor_position();
            let mut cursor_abs = np.screen().scrollback_total() + r as usize;
            // 前一段恰好写满一行：光标此刻「悬」在行尾等着折行（报出来的列是最后一列，而那
            // 一格刚被写过）。它真正的位置是下一行行首——后一段的第一个字符就落在那里。
            //（这个状态下 vt100 报的列可能是最后一列，也可能是越过最后一列的那个位置）
            let hanging = c + 1 >= cols
                && np
                    .screen()
                    .cell(r, cols - 1)
                    .is_some_and(|x| x.has_contents() || x.is_wide_continuation());
            // 仅当 after 是软换行续接（非以硬换行 `\r\n` 开头）时才将悬挂光标推到下一行首
            if hanging && !after.is_empty() && !after.starts_with(b"\r\n") {
                cursor_abs += 1;
                c = 0;
            }
            np.process(&after);
            // 仅在高度不变时还原 DECSTBM/DECOM，且必须在定位光标之前恢复（DECSTBM/DECOM 会归位光标）；
            // 全屏滚动区下的 DECOM (?6h) 也必须独立还原。
            let margins_changed = same_height && (old_top != 0 || old_bot + 1 != rows);
            let mut restored_origin = false;
            if margins_changed {
                np.process(format!("\x1b[{};{}r", old_top + 1, old_bot + 1).as_bytes());
            }
            if same_height && old_origin {
                np.process(b"\x1b[?6h");
                restored_origin = true;
            }
            // 悬在行尾、后面又没有内容（且未因还原边距/原点模式而移动光标）：解析器自己停的位置就是对的，不用挪
            if !(hanging && after.is_empty()) || restored_origin || margins_changed {
                let mut row = cursor_abs.saturating_sub(np.screen().scrollback_total());
                if restored_origin {
                    row = row.saturating_sub(old_top as usize);
                }
                np.process(format!("\x1b[{};{}H", row + 1, c + 1).as_bytes());
            }
            np.process(&restore);
            if rows > reflow_rows {
                np.screen_mut().set_size(rows, cols);
            }
            self.parser = np;
            self.cols = cols;
            self.rows = rows;
            // 保留回看位置（按新缓冲的最大可回看行数钳制），避免 resize 一律跳回底部
            self.parser.screen_mut().set_scrollback(usize::MAX);
            let max_sb = self.parser.screen().scrollback();
            let nb = prev_sb.min(max_sb);
            self.parser.screen_mut().set_scrollback(nb);
            self.scrollback = nb;
            // 选区/搜索高亮跨回流坐标会错位 → 清掉（回看位置仍保留）
            self.sel_anchor = None;
            self.sel_cursor = None;
            self.search_hl = None;
            self.osc8_spans.clear();
            self.osc8_url = None;
            self.osc8_anchor = None;
            self.refresh_search(); // 回流后行坐标变了，查找命中要重算
        }
        true
    }
}

/// 从已闭合 DCS 续片中剔除 4 字节 `ESC[3J`（ED 3），防止 DCS 负载里碰巧出现的清回滚序列
/// 在 `vt100` 里误清空历史；其它内容（如孤立 `ESC P` 后紧跟的彩色正文与 OSC）原样透传给 vte。
fn strip_ed3_bytes(slice: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(slice.len());
    let mut i = 0;
    while i < slice.len() {
        if slice[i..].starts_with(b"\x1b[3J") {
            i += 4;
        } else {
            out.push(slice[i]);
            i += 1;
        }
    }
    out
}
