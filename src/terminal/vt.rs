//! VT 序列化与 UTF-8 拼包辅助。

pub(super) fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// 剥掉 ANSI 转义（CSI/OSC/简单双字节），`\r` 一律丢弃（换行只留 `\n`），供 AI 捕获的
/// 命令输出转成干净纯文本。只做常见序列的宽松跳过，不追求对所有转义严格合法性校验。
pub(super) fn strip_ansi_to_text(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    // CSI：ESC [ 参数... 终止字节 (0x40..=0x7e)
                    chars.next();
                    for c2 in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c2) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC：ESC ] ... BEL 或 ESC \
                    chars.next();
                    while let Some(&c2) = chars.peek() {
                        // OSC 里的 ESC：`ESC \` 是收尾；别的 ESC 打断这条 OSC（同
                        // osc_sequences / vte），留给外层当一条新序列处理
                        if c2 == '\x1b' {
                            let mut ahead = chars.clone();
                            ahead.next();
                            if ahead.peek() == Some(&'\\') {
                                chars.next();
                                chars.next();
                            }
                            break;
                        }
                        chars.next();
                        // BEL 收尾；CAN / SUB 打断序列，后面的内容回到正文
                        if matches!(c2, '\x07' | '\x18' | '\x1a') {
                            break;
                        }
                    }
                }
                // 字符串类序列（DCS / SOS / PM / APC）：负载一直到 ST（`ESC \`）或 CAN/SUB，
                // 不认 BEL（tmux 透传内含 BEL 终止的 OSC）。对 `tmux;` 透传识别成对 `ESC ESC`。
                Some('P' | 'X' | '^' | '_') => {
                    let kind = chars.next();
                    let is_tmux =
                        kind == Some('P') && chars.clone().take(5).eq("tmux;".chars());
                    while let Some(c2) = chars.next() {
                        if matches!(c2, '\x18' | '\x1a') {
                            break;
                        }
                        if c2 == '\x1b' {
                            if is_tmux && chars.peek() == Some(&'\x1b') {
                                chars.next();
                                continue;
                            }
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                }
                // 选字符集等带中间字节的序列是**三**字节：`ESC ( B`。只跳两字节的话，
                // `tput sgr0` 每次复位都会在输出里留下一个 `B`。
                Some('(' | ')' | '*' | '+' | '-' | '.' | '/' | '#' | '%' | ' ') => {
                    chars.next();
                    chars.next();
                }
                // `ESC ESC`：第二个 ESC 才是下一个序列的开头，不能当成第二字节吞掉
                Some('\x1b') => {}
                Some(_) => {
                    chars.next(); // 简单双字节转义（如 ESC=、ESC7），跳过第二个字符
                }
                None => {}
            }
            continue;
        }
        if c == '\r' {
            continue;
        }
        // 其它 C0 控制字符（含哨兵用的 \x1e）一律丢弃，只留可打印文本和换行/制表符
        if (c as u32) < 0x20 && c != '\n' && c != '\t' {
            continue;
        }
        out.push(c);
    }
    out
}

/// 一个单元格的可序列化属性（用于 resize 重排时还原颜色/字形）。
#[derive(Clone, Copy, PartialEq)]
struct CellAttrs {
    fg: vt100::Color,
    bg: vt100::Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    double_underline: bool,
    curly_underline: bool,
    blink: bool,
    strikethrough: bool,
    inverse: bool,
    hidden: bool,
    overline: bool,
}

impl CellAttrs {
    const DEFAULT: CellAttrs = CellAttrs {
        fg: vt100::Color::Default,
        bg: vt100::Color::Default,
        bold: false,
        dim: false,
        italic: false,
        underline: false,
        double_underline: false,
        curly_underline: false,
        blink: false,
        strikethrough: false,
        inverse: false,
        hidden: false,
        overline: false,
    };
    fn of(c: &vt100::Cell) -> Self {
        Self {
            fg: c.fgcolor(),
            bg: c.bgcolor(),
            bold: c.bold(),
            dim: c.dim(),
            italic: c.italic(),
            underline: c.underline(),
            double_underline: c.double_underline(),
            curly_underline: c.curly_underline(),
            blink: c.blink(),
            strikethrough: c.strikethrough(),
            inverse: c.inverse(),
            hidden: c.hidden(),
            overline: c.overline(),
        }
    }
    /// 生成「自包含」的 SGR：先 reset(0) 再追加非默认属性，无需跟踪上一状态的开关位。
    fn sgr(&self) -> Vec<u8> {
        let mut p: Vec<String> = vec!["0".into()];
        if self.bold {
            p.push("1".into());
        }
        if self.dim {
            p.push("2".into());
        }
        if self.italic {
            p.push("3".into());
        }
        if self.curly_underline {
            p.push("4:3".into());
        } else if self.double_underline {
            // 21 同时置下划线与双下划线（vt100 的 set_double_underline 就是这么做的）
            p.push("21".into());
        } else if self.underline {
            p.push("4".into());
        }
        if self.blink {
            p.push("5".into());
        }
        if self.inverse {
            p.push("7".into());
        }
        if self.hidden {
            p.push("8".into());
        }
        if self.strikethrough {
            p.push("9".into());
        }
        if self.overline {
            p.push("53".into());
        }
        push_sgr_color(&mut p, self.fg, true);
        push_sgr_color(&mut p, self.bg, false);
        format!("\x1b[{}m", p.join(";")).into_bytes()
    }
}

/// 把一个颜色追加为 SGR 参数（前景 fg=true / 背景 fg=false）。
fn push_sgr_color(p: &mut Vec<String>, c: vt100::Color, fg: bool) {
    let (base, bright, ext) = if fg {
        (30u16, 90u16, 38u16)
    } else {
        (40, 100, 48)
    };
    match c {
        vt100::Color::Default => {}
        vt100::Color::Idx(i) => {
            if i < 8 {
                p.push((base + i as u16).to_string());
            } else if i < 16 {
                p.push((bright + (i as u16 - 8)).to_string());
            } else {
                p.push(format!("{ext};5;{i}"));
            }
        }
        vt100::Color::Rgb(r, g, b) => p.push(format!("{ext};2;{r};{g};{b}")),
    }
}

/// 解析器当前「画笔」的 SGR（之后写入的字符会带的属性）。全是默认值时返回空。
pub(super) fn pen_sgr(screen: &vt100::Screen) -> Vec<u8> {
    let pen = CellAttrs {
        fg: screen.fgcolor(),
        bg: screen.bgcolor(),
        bold: screen.bold(),
        dim: screen.dim(),
        italic: screen.italic(),
        underline: screen.underline(),
        double_underline: screen.double_underline(),
        curly_underline: screen.curly_underline(),
        blink: screen.blink(),
        strikethrough: screen.strikethrough(),
        inverse: screen.inverse(),
        hidden: screen.hidden(),
        overline: screen.overline(),
    };
    if pen == CellAttrs::DEFAULT {
        Vec::new()
    } else {
        pen.sgr()
    }
}

/// 把可见屏第 `row` 行序列化为带 SGR 的字节（裁掉行尾无背景空白；空行返回空 Vec）。
/// 行内属性变化时插入自包含 SGR，行尾补 `\x1b[0m`，使各行互不影响。
pub(super) fn serialize_row(screen: &vt100::Screen, row: u16, cols: u16) -> Vec<u8> {
    serialize_cells(screen, row, 0, row_content_end(screen, row, cols))
}

/// 该行最后一个有内容的列(+1)。不把行尾 BCE 彩色空单元格当内容：否则窗口变窄重排时，
/// 每条带背景色的整行（如 git diff/delta）都会把行尾空白折出一行额外的实心色块。
fn row_content_end(screen: &vt100::Screen, row: u16, cols: u16) -> u16 {
    let mut last = 0u16;
    for c in 0..cols {
        if screen.cell(row, c).is_some_and(|cell| cell.has_contents()) {
            last = c + 1;
        }
    }
    last
}

/// 把一行在第 `at` 列处切成两半分别序列化：前半 `[0, at)`、后半 `[at, 行尾内容)`。
/// 给回流时定位光标用——前半**不裁空白**（空着的格子补空格），重放完前半，光标就正好
/// 停在第 `at` 列上。
pub(super) fn serialize_row_split(
    screen: &vt100::Screen,
    row: u16,
    cols: u16,
    at: u16,
) -> (Vec<u8>, Vec<u8>) {
    let end = row_content_end(screen, row, cols);
    let at = at.min(cols);
    (
        serialize_cells(screen, row, 0, at),
        serialize_cells(screen, row, at, end),
    )
}

/// 序列化一行的 `[from, to)` 列。范围为空返回空 Vec。
fn serialize_cells(screen: &vt100::Screen, row: u16, from: u16, to: u16) -> Vec<u8> {
    if to <= from {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = CellAttrs::DEFAULT; // 起点解析器状态为默认（上一段尾已 reset）
    let mut col = from;
    while col < to {
        let Some(cell) = screen.cell(row, col) else {
            out.push(b' ');
            col += 1;
            continue;
        };
        if cell.is_wide_continuation() {
            col += 1; // 宽字符占位列，跳过（宽字符本体已在前一列输出）
            continue;
        }
        let a = CellAttrs::of(cell);
        if a != cur {
            out.extend_from_slice(&a.sgr());
            cur = a;
        }
        let s = cell.contents();
        if s.is_empty() {
            out.push(b' ');
        } else {
            out.extend_from_slice(s.as_bytes());
        }
        col += 1;
    }
    out.extend_from_slice(b"\x1b[0m");
    out
}

/// 若字节流结尾是一个**不完整**的多字节 UTF-8 序列，返回需要暂存的尾字节数；否则 0。
/// 用于避免一个 UTF-8 字符被拆分在两次 `feed` 之间导致乱码。
pub(super) fn incomplete_utf8_tail(b: &[u8]) -> usize {
    let mut cont = 0usize; // 已统计的连续字节（0b10xxxxxx）数量
    let mut i = b.len();
    while i > 0 && cont < 3 {
        i -= 1;
        let byte = b[i];
        if byte & 0b1100_0000 == 0b1000_0000 {
            cont += 1; // 连续字节，继续往前找首字节
            continue;
        }
        // 找到序列首字节（或单字节）：按首字节判断该序列需要的总长度
        let need = if byte & 0b1000_0000 == 0 {
            0 // ASCII，单字节，完整
        } else if byte & 0b1110_0000 == 0b1100_0000 {
            1 // 2 字节
        } else if byte & 0b1111_0000 == 0b1110_0000 {
            2 // 3 字节（绝大多数中文）
        } else if byte & 0b1111_1000 == 0b1111_0000 {
            3 // 4 字节
        } else {
            0 // 非法首字节，按完整处理，交给解析器
        };
        // 还差连续字节 -> 把「首字节 + 已有连续字节」整体暂存
        return if need > cont { cont + 1 } else { 0 };
    }
    0
}

#[cfg(test)]
mod utf8_tail_tests {
    use super::incomplete_utf8_tail;
    #[test]
    fn detects_split_multibyte() {
        // "你"=E4 BD A0：完整应为 0；缺尾则需暂存
        assert_eq!(incomplete_utf8_tail(&[0xE4, 0xBD, 0xA0]), 0);
        assert_eq!(incomplete_utf8_tail(&[0xE4, 0xBD]), 2); // 缺 1 个连续字节
        assert_eq!(incomplete_utf8_tail(&[0xE4]), 1); // 只有首字节
        assert_eq!(incomplete_utf8_tail(b"abc"), 0); // 纯 ASCII
        assert_eq!(incomplete_utf8_tail(&[0x41, 0xE4, 0xBD, 0xA0]), 0); // A + 完整"你"
    }
}

/// 缓冲区结尾若停在一条**未完成的 CSI**（`ESC [` 之后还没等到 0x40..0x7e 的终结字节）里，
/// 返回它的起始下标；否则 None。只认长度在 `cap` 以内的——调用方只关心 `ESC[2J`/`ESC[3J`
/// 这类 4 字节短序列，长参数 CSI 攒着没意义，交给 vt100 自己的状态机即可。
///
/// 结尾的裸 `ESC` 也算（还不知道它是哪类序列的开头）。OSC(`ESC ]`)/DCS(`ESC P` 等)**不归它管**：
/// 那些由 `unterminated_string_tail` + `notice_tail` 单独处理，且那条路径只留副本、不扣字节。
pub(super) fn incomplete_csi_tail(data: &[u8], cap: usize) -> Option<usize> {
    let mut i = 0;
    while i < data.len() {
        if data[i] != 0x1b {
            i += 1;
            continue;
        }
        let start = i;
        match data.get(i + 1) {
            // 结尾的裸 ESC：下一个字节还没到，无从判断类型
            None => return (data.len() - start <= cap).then_some(start),
            Some(b'[') => {
                i += 2;
                let mut terminated = false;
                while i < data.len() {
                    let b = data[i];
                    if b == 0x1b {
                        terminated = true;
                        break;
                    }
                    i += 1;
                    if (0x40..=0x7e).contains(&b) || matches!(b, 0x18 | 0x1a) {
                        terminated = true;
                        break;
                    }
                }
                if !terminated {
                    return (data.len() - start <= cap).then_some(start);
                }
            }
            // OSC / DCS 负载里碰巧出现的 `ESC [` 不是 CSI。序列没结束就整段留给 vt100，
            // 不能把负载尾部抠进 csi_pending，否则下一包会把它拼成真查询。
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
                            None => {} // ST 前半未闭合
                            Some(_) => terminated = true, // 非 ST ESC 中止 OSC，从该 ESC 重扫
                        }
                        break;
                    }
                    i += 1;
                }
                if !terminated {
                    return None;
                }
            }
            Some(b'P' | b'X' | b'^' | b'_') => match super::osc::skip_dcs_payload(data, i + 2) {
                Some(next) => i = next,
                None => return None,
            },
            Some(0x1b) => i += 1,
            Some(_) => i += 2,
        }
    }
    None
}

#[cfg(test)]
mod csi_tail_tests {
    use super::incomplete_csi_tail;

    const CAP: usize = 16;

    #[test]
    fn detects_a_csi_cut_in_the_middle() {
        // `ESC [ 2` —— 还差终结字节 J
        assert_eq!(incomplete_csi_tail(b"abc\x1b[2", CAP), Some(3));
        assert_eq!(incomplete_csi_tail(b"\x1b[", CAP), Some(0));
        assert_eq!(incomplete_csi_tail(b"\x1b", CAP), Some(0));
    }

    #[test]
    fn complete_sequences_are_not_held() {
        assert_eq!(incomplete_csi_tail(b"\x1b[2J", CAP), None);
        assert_eq!(incomplete_csi_tail(b"\x1b[31mred", CAP), None);
        assert_eq!(incomplete_csi_tail(b"plain text", CAP), None);
        assert_eq!(incomplete_csi_tail(b"", CAP), None);
    }

    /// OSC / DCS 不归它管——那两类由 notice_tail 处理，且**不扣字节**。
    /// 要是这里也把它们扣下来，两套机制会互相打架。
    #[test]
    fn osc_and_dcs_are_left_alone() {
        assert_eq!(incomplete_csi_tail(b"\x1b]9;hi", CAP), None);
        assert_eq!(incomplete_csi_tail(b"\x1bPtmux;", CAP), None);
        // 负载内部的半截 CSI 也不能抠出来
        assert_eq!(incomplete_csi_tail(b"\x1bPpayload\x1b[6", CAP), None);
    }

    /// 超过上限的长 CSI 不攒：识别 `ESC[2J`/`ESC[3J` 用不上，攒着只会无界增长。
    #[test]
    fn overlong_incomplete_csi_is_not_held() {
        let mut v = b"\x1b[".to_vec();
        v.extend(std::iter::repeat_n(b'1', CAP + 5));
        assert_eq!(incomplete_csi_tail(&v, CAP), None);
    }
}
