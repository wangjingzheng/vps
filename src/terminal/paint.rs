//! 终端单元格着色、关键字高亮与 URL 检测。

use egui::{Color32, FontId, Rect, Stroke, TextFormat, Vec2};

use super::theme::TermColors;

pub(super) fn vt_color(c: vt100::Color, default: Color32, tc: &TermColors) -> Color32 {
    match c {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => xterm256(i, tc),
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

/// 关键字高亮规则（小写匹配子串 -> 颜色）。red=错误，orange=警告。
const HL_RULES: &[(&str, Color32)] = &[
    ("error", Color32::from_rgb(0xd0, 0x40, 0x40)),
    ("fatal", Color32::from_rgb(0xd0, 0x40, 0x40)),
    ("panic", Color32::from_rgb(0xd0, 0x40, 0x40)),
    ("fail", Color32::from_rgb(0xd0, 0x40, 0x40)),
    // "warning" 放在 "warn" 之前，确保整词都被着色（否则子串匹配只染前 4 个字符）
    ("warning", Color32::from_rgb(0xc8, 0x8a, 0x20)),
    ("warn", Color32::from_rgb(0xc8, 0x8a, 0x20)),
];

/// 行内容哈希：URL / 关键字高亮缓存的键。逐格喂入与 find_row_urls / highlight_colors
/// 完全一致的字符序列（续格跳过、宽字符取首字符、空 cell 记空格）+ 列宽——哈希相同
/// 必然对应相同的扫描输入，无需再构建 String 验证。64 位碰撞率对装饰性高亮可忽略。
pub(super) fn row_content_hash(screen: &vt100::Screen, row: u16, cols: u16) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut col = 0u16;
    while col < cols {
        let wide = screen.cell(row, col).is_some_and(|c| c.is_wide());
        match screen.cell(row, col) {
            Some(c) if c.is_wide_continuation() => {}
            Some(c) => c.contents().chars().next().unwrap_or(' ').hash(&mut h),
            None => ' '.hash(&mut h),
        }
        col += if wide { 2 } else { 1 };
    }
    cols.hash(&mut h);
    h.finish()
}

/// 软换行逻辑行哈希：供 `url_cache` 做键。复用本帧预计算的 `row_hashes`（每行仅扫一次单元格），
/// 避免满屏软换行时每行重复哈希上下最多 17 行造成 ~17× CPU 开销。
pub(super) fn row_url_cache_key(
    screen: &vt100::Screen,
    row_hashes: &[u64],
    row: u16,
    cols: u16,
) -> u64 {
    use std::hash::{Hash, Hasher};
    const SPAN: u16 = 8;
    let rows = screen.size().0.min(row_hashes.len() as u16);
    let mut first = row;
    while first > 0 && row - first < SPAN && screen.row_wrapped(first - 1) {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < rows && last - row < SPAN && screen.row_wrapped(last) {
        last += 1;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (row - first).hash(&mut h);
    (last - first).hash(&mut h);
    cols.hash(&mut h);
    for r in first..=last {
        row_hashes[r as usize].hash(&mut h);
        screen.row_wrapped(r).hash(&mut h);
    }
    h.finish()
}

/// 计算一行各单元格的高亮覆盖色（None=不覆盖）。关键字为 ASCII，按 1 列/字符。
pub(super) fn highlight_colors(
    screen: &vt100::Screen,
    row: u16,
    cols: u16,
) -> Vec<Option<Color32>> {
    let mut chars: Vec<(u16, char)> = Vec::new();
    let mut col = 0u16;
    while col < cols {
        let wide = screen.cell(row, col).is_some_and(|c| c.is_wide());
        match screen.cell(row, col) {
            Some(c) if c.is_wide_continuation() => {}
            Some(c) => chars.push((col, c.contents().chars().next().unwrap_or(' '))),
            None => chars.push((col, ' ')),
        }
        col += if wide { 2 } else { 1 };
    }
    let text: String = chars.iter().map(|(_, c)| *c).collect();
    // 用 ASCII 小写：保持字节长度 1:1，使 `lower` 的字节偏移在 `text` 上同样有效——
    // 避免 to_lowercase() 改变长度（如 İ→i̇、ẞ→ß）后 text[..start] 落到非字符边界而 panic。
    // 关键字（HL_RULES）均为 ASCII，ASCII 折叠已足够。
    let lower = text.to_ascii_lowercase();
    let mut out = vec![None; cols as usize];
    for (kw, color) in HL_RULES {
        let mut from = 0;
        while let Some(rel) = lower[from..].find(kw) {
            let start = from + rel;
            let start_char = text[..start].chars().count();
            for k in 0..kw.chars().count() {
                if let Some(&(c, _)) = chars.get(start_char + k) {
                    out[c as usize] = Some(*color);
                }
            }
            from = start + kw.len();
        }
    }
    out
}

/// 可点击 URL 的匹配正则（一次性编译）：常见协议 + 裸 `www.`。
/// 末尾在 `find_row_urls` 里再统一裁掉句读符号（. , ; : ! ? ) ] }）。
fn url_regex() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // (?i) 协议不区分大小写；正文取到空白或明显分隔符为止。
        // 只识别可安全交给浏览器的 scheme（与 open_url 白名单一致）：
        // ssh/sftp/file 等不再高亮——点击它们会触发本地协议处理器，终端输出不可信。
        // \b 防子串误匹配（如 sftp:// 中间的 ftp://）
        //
        // 两处为中文环境做的调整：
        // - 开头用 ASCII 单词边界 `(?-u:\b)`。默认的 Unicode `\b` 把汉字也算作单词字符，
        //   「详见https://…」这种紧贴汉字的链接两侧都是单词字符、没有边界，整条认不出来。
        // - 正文遇到全角标点即止。「见 https://a.com，然后重试」不能把逗号和后面的汉字
        //   吞进链接里（路径里的汉字本身是允许的）。
        regex::Regex::new(
            r#"(?i)(?-u:\b)(?:(?:https?|ftps?)://|www\.)[^\s"'<>`|，。；：！？、（）【】《》「」『』“”‘’…]+"#,
        )
        .unwrap()
    })
}

/// 在一行里查找链接，返回 (起列, 止列(含), url)。列号按屏幕单元格计。
/// 支持 http(s)/ftp(s)/ssh/sftp/file 协议与裸 `www.`（后者自动补 https://）。
pub(super) fn find_row_urls(
    screen: &vt100::Screen,
    row: u16,
    cols: u16,
) -> Vec<(u16, u16, String)> {
    // 链接可能被终端折到下一行：沿软换行把这一行所在的整条逻辑行拼起来再找，然后只取落在
    // 本行上的那一段——这样每一行上的格子都指向**完整**的链接（否则第一行点开的是半截，
    // 后面几行根本不可点）。上下各最多扩 8 行，够一条很长的链接，也给扫描量封了顶。
    const SPAN: u16 = 8;
    let rows = screen.size().0;
    let mut first = row;
    while first > 0 && row - first < SPAN && screen.row_wrapped(first - 1) {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < rows && last - row < SPAN && screen.row_wrapped(last) {
        last += 1;
    }
    // 逐字符记录 (行, 起始列, 字符)；宽字符续格跳过
    let mut chars: Vec<(u16, u16, char)> = Vec::new();
    for r in first..=last {
        let mut col = 0u16;
        while col < cols {
            let cell = screen.cell(r, col);
            let wide = cell.is_some_and(|c| c.is_wide());
            match cell {
                Some(c) if c.is_wide_continuation() => {}
                // 软换行行末尾空着的那一格是「宽字符放不下」留的，不是文字里的空格
                Some(c) if c.contents().is_empty() && r != last && col + 1 == cols => {}
                Some(c) => chars.push((r, col, c.contents().chars().next().unwrap_or(' '))),
                None => chars.push((r, col, ' ')),
            }
            col += if wide { 2 } else { 1 };
        }
    }
    if chars.is_empty() {
        return Vec::new();
    }
    let text: String = chars.iter().map(|(_, _, c)| *c).collect();
    urls_in_text(&text)
        .into_iter()
        .filter_map(|(start_char, ulen, url)| {
            let end = (start_char + ulen).min(chars.len());
            let mut on_row = chars[start_char.min(end)..end]
                .iter()
                .filter(|(r, _, _)| *r == row)
                .map(|(_, c, _)| *c);
            let sc = on_row.next()?;
            let mut ec = on_row.next_back().unwrap_or(sc);
            // URL 末尾落在宽字符（如中文路径）时，覆盖右半续格避免末字半边不可点
            if screen.cell(row, ec).is_some_and(|c| c.is_wide()) && ec + 1 < cols {
                ec += 1;
            }
            Some((sc, ec, url))
        })
        .collect()
}

/// 裁掉链接末尾不属于它的句读：`. , ; : ! ?` 一律裁；右括号只裁**落单**的——成对的括号
/// 是链接的一部分（`…/wiki/Rust_(programming_language)`），链接外面包着的那一个才不是
///（`(see https://a.com/x)`）。
fn trim_url_tail(mut s: &str) -> &str {
    loop {
        let Some(last) = s.chars().next_back() else {
            return s;
        };
        let drop = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' | ']' | '}' => {
                let open = match last {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                s.matches(last).count() > s.matches(open).count()
            }
            _ => false,
        };
        if !drop {
            return s;
        }
        s = &s[..s.len() - last.len_utf8()];
    }
}

/// 在一段文本里找链接，返回 (起始字符下标, 字符数, url)。
pub(super) fn urls_in_text(text: &str) -> Vec<(usize, usize, String)> {
    let mut urls = Vec::new();
    for m in url_regex().find_iter(text) {
        let trimmed = trim_url_tail(m.as_str());
        let ulen = trimmed.chars().count();
        if ulen == 0 {
            continue;
        }
        let start_char = text[..m.start()].chars().count();
        // 裸 www. 补全协议，便于浏览器直接打开
        let url = if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("www.") {
            format!("https://{trimmed}")
        } else {
            trimmed.to_string()
        };
        urls.push((start_char, ulen, url));
    }
    urls
}

/// 判断背景是否属于浅色主题（按 BT.601 相对亮度 > 50%）。
fn is_light_bg(c: Color32) -> bool {
    (c.r() as u32 * 299 + c.g() as u32 * 587 + c.b() as u32 * 114) > 128_000
}

/// 线性插值两个 RGB 颜色（`t=0` 取 `a`，`t=1` 取 `b`），保留 `a` 的 alpha。
pub(super) fn lerp_rgb(a: Color32, b: Color32, t: f32) -> Color32 {
    let mix = |x: u8, y: u8| -> u8 {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        a.a(),
    )
}

/// 解析单元格的「前景色」（未反显前）：先按 xterm 惯例对 ANSI 0..7 做 Bold 升亮，
/// 深色主题下对其余颜色略提亮（浅色主题不做提亮以免文字发灰发白）。
fn resolved_fg_before_inverse(c: &vt100::Cell, tc: &TermColors) -> Color32 {
    let raw = c.fgcolor();
    let mut fg = vt_color(raw, tc.fg, tc);
    if c.bold() && !c.dim() {
        fg = match raw {
            vt100::Color::Idx(i) if i < 8 => vt_color(vt100::Color::Idx(i + 8), tc.fg, tc),
            _ if !is_light_bg(tc.bg) => brighten_rgb(fg, 1.18),
            _ => fg,
        };
    }
    fg
}

/// 计算单元格的背景填充色（默认且未反显时返回 `TRANSPARENT`）。
fn cell_bg_color(c: &vt100::Cell, tc: &TermColors) -> Color32 {
    if c.inverse() {
        resolved_fg_before_inverse(c, tc)
    } else {
        vt_color(c.bgcolor(), Color32::TRANSPARENT, tc)
    }
}

pub(super) fn cell_format(c: &vt100::Cell, font: &FontId, tc: &TermColors) -> TextFormat {
    // 先解析原前景（含 Bold 升亮），再做反显交换，避免 Bold+Inverse 错误提亮背景色
    let fg_before = resolved_fg_before_inverse(c, tc);
    let bg_before = vt_color(c.bgcolor(), tc.bg, tc);
    let (mut fg, cell_bg) = if c.inverse() {
        (bg_before, fg_before)
    } else {
        (fg_before, bg_before)
    };
    // Dim：向当前单元格背景色混合 45%，深色主题与浅色主题（暖米/纸白）均表现为对比度降低
    if c.dim() {
        fg = lerp_rgb(fg, cell_bg, 0.45);
    }
    let mut f = TextFormat {
        font_id: font.clone(),
        color: fg,
        ..Default::default()
    };
    if c.underline() || c.double_underline() || c.curly_underline() {
        // 宽度保持 1；双下划线与波浪下划线由 ui_paint 细化绘制
        f.underline = Stroke::new(1.0, fg);
    }
    f
}

/// 闪烁相位：约 2Hz；用于 SGR 5/6 与闪烁光标。
pub(super) fn blink_phase_visible() -> bool {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
        / 500)
        % 2
        == 0
}

/// 按比例调整 RGB（用于深色主题 bold 提亮等），保持 alpha。
pub(super) fn brighten_rgb(c: Color32, factor: f32) -> Color32 {
    let scale = |v: u8| -> u8 { ((v as f32 * factor).round()).clamp(0.0, 255.0) as u8 };
    Color32::from_rgba_unmultiplied(scale(c.r()), scale(c.g()), scale(c.b()), c.a())
}

/// 绘制一行的非默认背景色：合并相邻同色单元格为单个矩形，减少绘制调用并消除列间微缝。
pub(super) fn paint_row_backgrounds(
    painter: &egui::Painter,
    screen: &vt100::Screen,
    row: u16,
    cols: u16,
    origin: egui::Pos2,
    cell: Vec2,
    tc: &TermColors,
) {
    let flush = |start_col: u16, end_col: u16, bg: Color32| {
        let pos = origin + Vec2::new(start_col as f32 * cell.x, row as f32 * cell.y);
        let w = (end_col - start_col) as f32 * cell.x;
        painter.rect_filled(Rect::from_min_size(pos, Vec2::new(w, cell.y)), 0.0, bg);
    };
    let mut run: Option<(u16, Color32)> = None;
    let mut col = 0u16;
    while col < cols {
        let Some(c) = screen.cell(row, col) else {
            if let Some((s, bg)) = run.take() {
                flush(s, col, bg);
            }
            col += 1;
            continue;
        };
        let step = if c.is_wide() && col + 1 < cols { 2 } else { 1 };
        let bg = cell_bg_color(c, tc);
        if bg == Color32::TRANSPARENT {
            if let Some((s, prev)) = run.take() {
                flush(s, col, prev);
            }
        } else if let Some((s, prev)) = run {
            if prev != bg {
                flush(s, col, prev);
                run = Some((col, bg));
            }
        } else {
            run = Some((col, bg));
        }
        col += step;
    }
    if let Some((s, bg)) = run {
        flush(s, cols, bg);
    }
}

/// 几何像素级绘制 Box Drawing（`U+2500..=U+257F`）、Block Elements（`U+2580..=U+259F`）
/// 与 Powerline 三角/折线（`U+E0B0..=U+E0B3`），铺满精确单元格边界 `[min, max]`，消除字体
/// 行高（1.2×）造成的竖线断节与色块缝隙。已绘制返回 `true`。
pub(super) fn paint_geometric_glyph(
    painter: &egui::Painter,
    ch: char,
    r: Rect,
    color: Color32,
    ppp: f32,
) -> bool {
    let snap = |v: f32| (v * ppp).round() / ppp;
    let px = (1.0 / ppp).max(0.5);
    let x0 = r.min.x;
    let x1 = r.max.x;
    let y0 = r.min.y;
    let y1 = r.max.y;
    let w = x1 - x0;
    let h = y1 - y0;
    let cx = snap((x0 + x1) * 0.5);
    let cy = snap((y0 + y1) * 0.5);
    let light = snap(1.0f32.max(px)).max(px);
    let heavy = snap(2.0f32.max(px * 2.0)).max(light * 2.0);

    // 1) Block Elements & Shades (U+2580..=U+259F)
    match ch {
        '\u{2580}' => {
            painter.rect_filled(Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, cy)), 0.0, color);
            return true;
        }
        '\u{2581}'..='\u{2588}' => {
            let n = (ch as u32 - 0x2580) as f32;
            let top = if ch == '\u{2588}' { y0 } else { snap(y1 - h * (n / 8.0)) };
            painter.rect_filled(Rect::from_min_max(egui::pos2(x0, top), egui::pos2(x1, y1)), 0.0, color);
            return true;
        }
        '\u{2589}'..='\u{258F}' => {
            let n = (0x2590 - ch as u32) as f32;
            let right = snap(x0 + w * (n / 8.0));
            painter.rect_filled(Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(right, y1)), 0.0, color);
            return true;
        }
        '\u{2590}' => {
            painter.rect_filled(Rect::from_min_max(egui::pos2(cx, y0), egui::pos2(x1, y1)), 0.0, color);
            return true;
        }
        '\u{2591}' | '\u{2592}' | '\u{2593}' => {
            let alpha = match ch {
                '\u{2591}' => 0.25,
                '\u{2592}' => 0.50,
                _ => 0.75,
            };
            painter.rect_filled(r, 0.0, color.gamma_multiply(alpha));
            return true;
        }
        '\u{2594}' => {
            let bot = snap(y0 + h / 8.0);
            painter.rect_filled(Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, bot)), 0.0, color);
            return true;
        }
        '\u{2595}' => {
            let left = snap(x1 - w / 8.0);
            painter.rect_filled(Rect::from_min_max(egui::pos2(left, y0), egui::pos2(x1, y1)), 0.0, color);
            return true;
        }
        '\u{2596}'..='\u{259F}' => {
            // bit0=TL, bit1=TR, bit2=BL, bit3=BR
            let mask: u8 = match ch {
                '\u{2596}' => 0b0100,
                '\u{2597}' => 0b1000,
                '\u{2598}' => 0b0001,
                '\u{2599}' => 0b1101,
                '\u{259A}' => 0b1001,
                '\u{259B}' => 0b0111,
                '\u{259C}' => 0b1011,
                '\u{259D}' => 0b0010,
                '\u{259E}' => 0b0110,
                _ => 0b1110,
            };
            if mask & 0b0001 != 0 {
                painter.rect_filled(Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(cx, cy)), 0.0, color);
            }
            if mask & 0b0010 != 0 {
                painter.rect_filled(Rect::from_min_max(egui::pos2(cx, y0), egui::pos2(x1, cy)), 0.0, color);
            }
            if mask & 0b0100 != 0 {
                painter.rect_filled(Rect::from_min_max(egui::pos2(x0, cy), egui::pos2(cx, y1)), 0.0, color);
            }
            if mask & 0b1000 != 0 {
                painter.rect_filled(Rect::from_min_max(egui::pos2(cx, cy), egui::pos2(x1, y1)), 0.0, color);
            }
            return true;
        }
        // Powerline triangles / chevrons
        '\u{E0B0}' => {
            painter.add(egui::Shape::convex_polygon(
                vec![egui::pos2(x0, y0), egui::pos2(x1, cy), egui::pos2(x0, y1)],
                color,
                Stroke::NONE,
            ));
            return true;
        }
        '\u{E0B1}' => {
            let st = Stroke::new(light, color);
            painter.line_segment([egui::pos2(x0, y0), egui::pos2(x1, cy)], st);
            painter.line_segment([egui::pos2(x1, cy), egui::pos2(x0, y1)], st);
            return true;
        }
        '\u{E0B2}' => {
            painter.add(egui::Shape::convex_polygon(
                vec![egui::pos2(x1, y0), egui::pos2(x0, cy), egui::pos2(x1, y1)],
                color,
                Stroke::NONE,
            ));
            return true;
        }
        '\u{E0B3}' => {
            let st = Stroke::new(light, color);
            painter.line_segment([egui::pos2(x1, y0), egui::pos2(x0, cy)], st);
            painter.line_segment([egui::pos2(x0, cy), egui::pos2(x1, y1)], st);
            return true;
        }
        // Rounded box corners (╭ ╮ ╰ ╯)
        '\u{256D}' | '\u{256E}' | '\u{256F}' | '\u{2570}' => {
            let rad = (w * 0.42).min(h * 0.42).max(light);
            let st = Stroke::new(light, color);
            let (p0, ctrl, p2, ext1, ext2) = match ch {
                // ╭: right & down
                '\u{256D}' => (
                    egui::pos2(cx, cy + rad),
                    egui::pos2(cx, cy),
                    egui::pos2(cx + rad, cy),
                    [egui::pos2(cx, cy + rad), egui::pos2(cx, y1)],
                    [egui::pos2(cx + rad, cy), egui::pos2(x1, cy)],
                ),
                // ╮: left & down
                '\u{256E}' => (
                    egui::pos2(cx - rad, cy),
                    egui::pos2(cx, cy),
                    egui::pos2(cx, cy + rad),
                    [egui::pos2(x0, cy), egui::pos2(cx - rad, cy)],
                    [egui::pos2(cx, cy + rad), egui::pos2(cx, y1)],
                ),
                // ╯: left & up
                '\u{256F}' => (
                    egui::pos2(cx - rad, cy),
                    egui::pos2(cx, cy),
                    egui::pos2(cx, cy - rad),
                    [egui::pos2(x0, cy), egui::pos2(cx - rad, cy)],
                    [egui::pos2(cx, y0), egui::pos2(cx, cy - rad)],
                ),
                // ╰: right & up
                _ => (
                    egui::pos2(cx, cy - rad),
                    egui::pos2(cx, cy),
                    egui::pos2(cx + rad, cy),
                    [egui::pos2(cx, y0), egui::pos2(cx, cy - rad)],
                    [egui::pos2(cx + rad, cy), egui::pos2(x1, cy)],
                ),
            };
            painter.line_segment(ext1, st);
            painter.line_segment(ext2, st);
            let mut pts = Vec::with_capacity(5);
            for step in 0..=4 {
                let t = step as f32 / 4.0;
                let u = 1.0 - t;
                let x = u * u * p0.x + 2.0 * u * t * ctrl.x + t * t * p2.x;
                let y = u * u * p0.y + 2.0 * u * t * ctrl.y + t * t * p2.y;
                pts.push(egui::pos2(x, y));
            }
            painter.add(egui::Shape::line(pts, st));
            return true;
        }
        // Diagonals (╱ ╲ ╳)
        '\u{2571}' | '\u{2572}' | '\u{2573}' => {
            let st = Stroke::new(light, color);
            if matches!(ch, '\u{2571}' | '\u{2573}') {
                painter.line_segment([egui::pos2(x0, y1), egui::pos2(x1, y0)], st);
            }
            if matches!(ch, '\u{2572}' | '\u{2573}') {
                painter.line_segment([egui::pos2(x0, y0), egui::pos2(x1, y1)], st);
            }
            return true;
        }
        // Dashed horizontal / vertical (┄┅┆┇┈┉┊┋)
        '\u{2504}'..='\u{250B}' | '\u{254C}'..='\u{254F}' => {
            let (horiz, segs, thick) = match ch {
                '\u{2504}' => (true, 3usize, light),
                '\u{2505}' => (true, 3, heavy),
                '\u{2506}' => (false, 3, light),
                '\u{2507}' => (false, 3, heavy),
                '\u{2508}' => (true, 4, light),
                '\u{2509}' => (true, 4, heavy),
                '\u{250A}' => (false, 4, light),
                '\u{250B}' => (false, 4, heavy),
                '\u{254C}' => (true, 2, light),
                '\u{254D}' => (true, 2, heavy),
                '\u{254E}' => (false, 2, light),
                _ => (false, 2, heavy),
            };
            let half = thick * 0.5;
            for k in 0..segs {
                let f0 = k as f32 / segs as f32;
                let f1 = (k as f32 + 0.65) / segs as f32;
                let seg = if horiz {
                    Rect::from_min_max(
                        egui::pos2(x0 + w * f0, cy - half),
                        egui::pos2(x0 + w * f1, cy + half),
                    )
                } else {
                    Rect::from_min_max(
                        egui::pos2(cx - half, y0 + h * f0),
                        egui::pos2(cx + half, y0 + h * f1),
                    )
                };
                painter.rect_filled(seg, 0.0, color);
            }
            return true;
        }
        _ => {}
    }

    // 2) Standard Box Drawing arms (left, right, up, down)
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Arm {
        N,
        L,
        H,
        D,
    }
    use Arm::{D, H, L, N};
    let Some((left, right, up, down)) = (match ch {
        '\u{2500}' => Some((L, L, N, N)),
        '\u{2501}' => Some((H, H, N, N)),
        '\u{2502}' => Some((N, N, L, L)),
        '\u{2503}' => Some((N, N, H, H)),
        '\u{250C}' => Some((N, L, N, L)),
        '\u{250D}' => Some((N, H, N, L)),
        '\u{250E}' => Some((N, L, N, H)),
        '\u{250F}' => Some((N, H, N, H)),
        '\u{2510}' => Some((L, N, N, L)),
        '\u{2511}' => Some((H, N, N, L)),
        '\u{2512}' => Some((L, N, N, H)),
        '\u{2513}' => Some((H, N, N, H)),
        '\u{2514}' => Some((N, L, L, N)),
        '\u{2515}' => Some((N, H, L, N)),
        '\u{2516}' => Some((N, L, H, N)),
        '\u{2517}' => Some((N, H, H, N)),
        '\u{2518}' => Some((L, N, L, N)),
        '\u{2519}' => Some((H, N, L, N)),
        '\u{251A}' => Some((L, N, H, N)),
        '\u{251B}' => Some((H, N, H, N)),
        '\u{251C}' => Some((N, L, L, L)),
        '\u{251D}' => Some((N, H, L, L)),
        '\u{251E}' => Some((N, L, H, L)),
        '\u{251F}' => Some((N, L, L, H)),
        '\u{2520}' => Some((N, L, H, H)),
        '\u{2521}' => Some((N, H, H, L)),
        '\u{2522}' => Some((N, H, L, H)),
        '\u{2523}' => Some((N, H, H, H)),
        '\u{2524}' => Some((L, N, L, L)),
        '\u{2525}' => Some((H, N, L, L)),
        '\u{2526}' => Some((L, N, H, L)),
        '\u{2527}' => Some((L, N, L, H)),
        '\u{2528}' => Some((L, N, H, H)),
        '\u{2529}' => Some((H, N, H, L)),
        '\u{252A}' => Some((H, N, L, H)),
        '\u{252B}' => Some((H, N, H, H)),
        '\u{252C}' => Some((L, L, N, L)),
        '\u{252D}' => Some((H, L, N, L)),
        '\u{252E}' => Some((L, H, N, L)),
        '\u{252F}' => Some((H, H, N, L)),
        '\u{2530}' => Some((L, L, N, H)),
        '\u{2531}' => Some((H, L, N, H)),
        '\u{2532}' => Some((L, H, N, H)),
        '\u{2533}' => Some((H, H, N, H)),
        '\u{2534}' => Some((L, L, L, N)),
        '\u{2535}' => Some((H, L, L, N)),
        '\u{2536}' => Some((L, H, L, N)),
        '\u{2537}' => Some((H, H, L, N)),
        '\u{2538}' => Some((L, L, H, N)),
        '\u{2539}' => Some((H, L, H, N)),
        '\u{253A}' => Some((L, H, H, N)),
        '\u{253B}' => Some((H, H, H, N)),
        '\u{253C}' => Some((L, L, L, L)),
        '\u{253D}' => Some((H, L, L, L)),
        '\u{253E}' => Some((L, H, L, L)),
        '\u{253F}' => Some((H, H, L, L)),
        '\u{2540}' => Some((L, L, H, L)),
        '\u{2541}' => Some((L, L, L, H)),
        '\u{2542}' => Some((L, L, H, H)),
        '\u{2543}' => Some((H, L, H, L)),
        '\u{2544}' => Some((L, H, H, L)),
        '\u{2545}' => Some((H, L, L, H)),
        '\u{2546}' => Some((L, H, L, H)),
        '\u{2547}' => Some((H, H, H, L)),
        '\u{2548}' => Some((H, H, L, H)),
        '\u{2549}' => Some((H, L, H, H)),
        '\u{254A}' => Some((L, H, H, H)),
        '\u{254B}' => Some((H, H, H, H)),
        // Double & mixed double-single lines
        '\u{2550}' => Some((D, D, N, N)),
        '\u{2551}' => Some((N, N, D, D)),
        '\u{2552}' => Some((N, D, N, L)),
        '\u{2553}' => Some((N, L, N, D)),
        '\u{2554}' => Some((N, D, N, D)),
        '\u{2555}' => Some((D, N, N, L)),
        '\u{2556}' => Some((L, N, N, D)),
        '\u{2557}' => Some((D, N, N, D)),
        '\u{2558}' => Some((N, D, L, N)),
        '\u{2559}' => Some((N, L, D, N)),
        '\u{255A}' => Some((N, D, D, N)),
        '\u{255B}' => Some((D, N, L, N)),
        '\u{255C}' => Some((L, N, D, N)),
        '\u{255D}' => Some((D, N, D, N)),
        '\u{255E}' => Some((N, D, L, L)),
        '\u{255F}' => Some((N, L, D, D)),
        '\u{2560}' => Some((N, D, D, D)),
        '\u{2561}' => Some((D, N, L, L)),
        '\u{2562}' => Some((L, N, D, D)),
        '\u{2563}' => Some((D, N, D, D)),
        '\u{2564}' => Some((D, D, N, L)),
        '\u{2565}' => Some((L, L, N, D)),
        '\u{2566}' => Some((D, D, N, D)),
        '\u{2567}' => Some((D, D, L, N)),
        '\u{2568}' => Some((L, L, D, N)),
        '\u{2569}' => Some((D, D, D, N)),
        '\u{256A}' => Some((D, D, L, L)),
        '\u{256B}' => Some((L, L, D, D)),
        '\u{256C}' => Some((D, D, D, D)),
        // Half-lines
        '\u{2574}' => Some((L, N, N, N)),
        '\u{2575}' => Some((N, N, L, N)),
        '\u{2576}' => Some((N, L, N, N)),
        '\u{2577}' => Some((N, N, N, L)),
        '\u{2578}' => Some((H, N, N, N)),
        '\u{2579}' => Some((N, N, H, N)),
        '\u{257A}' => Some((N, H, N, N)),
        '\u{257B}' => Some((N, N, N, H)),
        '\u{257C}' => Some((L, H, N, N)),
        '\u{257D}' => Some((N, N, L, H)),
        '\u{257E}' => Some((H, L, N, N)),
        '\u{257F}' => Some((N, N, H, L)),
        _ => None,
    }) else {
        return false;
    };

    let dgap = snap(1.5f32.max(light * 1.5)).max(light + px);
    let v_half = if up == H || down == H {
        heavy * 0.5
    } else if up == D || down == D {
        dgap + light * 0.5
    } else {
        light * 0.5
    };
    let h_half = if left == H || right == H {
        heavy * 0.5
    } else if left == D || right == D {
        dgap + light * 0.5
    } else {
        light * 0.5
    };

    let draw_h = |a: Arm, ax0: f32, ax1: f32, is_left: bool| match a {
        N => {}
        L | H => {
            let half = if a == H { heavy * 0.5 } else { light * 0.5 };
            let (s0, s1) = if is_left {
                (ax0, (ax1 + v_half).min(x1))
            } else {
                ((ax0 - v_half).max(x0), ax1)
            };
            painter.rect_filled(
                Rect::from_min_max(egui::pos2(s0, cy - half), egui::pos2(s1, cy + half)),
                0.0,
                color,
            );
        }
        D => {
            let lh = light * 0.5;
            // 上/下双线按竖臂存在与否分别在拐角处收口，保证双线拐角无交叉溢出
            let top_end = if is_left {
                if up == D { cx - dgap + lh } else { cx + v_half }
            } else if up == D {
                cx + dgap - lh
            } else {
                cx - v_half
            };
            let bot_end = if is_left {
                if down == D { cx - dgap + lh } else { cx + v_half }
            } else if down == D {
                cx + dgap - lh
            } else {
                cx - v_half
            };
            let (t0, t1) = if is_left { (ax0, top_end) } else { (top_end, ax1) };
            let (b0, b1) = if is_left { (ax0, bot_end) } else { (bot_end, ax1) };
            painter.rect_filled(
                Rect::from_min_max(egui::pos2(t0, cy - dgap - lh), egui::pos2(t1, cy - dgap + lh)),
                0.0,
                color,
            );
            painter.rect_filled(
                Rect::from_min_max(egui::pos2(b0, cy + dgap - lh), egui::pos2(b1, cy + dgap + lh)),
                0.0,
                color,
            );
        }
    };

    let draw_v = |a: Arm, ay0: f32, ay1: f32, is_up: bool| match a {
        N => {}
        L | H => {
            let half = if a == H { heavy * 0.5 } else { light * 0.5 };
            let (s0, s1) = if is_up {
                (ay0, (ay1 + h_half).min(y1))
            } else {
                ((ay0 - h_half).max(y0), ay1)
            };
            painter.rect_filled(
                Rect::from_min_max(egui::pos2(cx - half, s0), egui::pos2(cx + half, s1)),
                0.0,
                color,
            );
        }
        D => {
            let lh = light * 0.5;
            let left_end = if is_up {
                if left == D { cy - dgap + lh } else { cy + h_half }
            } else if left == D {
                cy + dgap - lh
            } else {
                cy - h_half
            };
            let right_end = if is_up {
                if right == D { cy - dgap + lh } else { cy + h_half }
            } else if right == D {
                cy + dgap - lh
            } else {
                cy - h_half
            };
            let (l0, l1) = if is_up { (ay0, left_end) } else { (left_end, ay1) };
            let (r0, r1) = if is_up { (ay0, right_end) } else { (right_end, ay1) };
            painter.rect_filled(
                Rect::from_min_max(egui::pos2(cx - dgap - lh, l0), egui::pos2(cx - dgap + lh, l1)),
                0.0,
                color,
            );
            painter.rect_filled(
                Rect::from_min_max(egui::pos2(cx + dgap - lh, r0), egui::pos2(cx + dgap + lh, r1)),
                0.0,
                color,
            );
        }
    };

    draw_h(left, x0, cx, true);
    draw_h(right, cx, x1, false);
    draw_v(up, y0, cy, true);
    draw_v(down, cy, y1, false);
    true
}

/// xterm 256 色板（0..15 取当前终端配色的 ANSI 表）。
pub(super) fn xterm256(i: u8, tc: &TermColors) -> Color32 {
    match i {
        0..=15 => {
            let (r, g, b) = tc.ansi[i as usize];
            Color32::from_rgb(r, g, b)
        }
        16..=231 => {
            let i = i - 16;
            let r = i / 36;
            let g = (i % 36) / 6;
            let b = i % 6;
            let conv = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Color32::from_rgb(conv(r), conv(g), conv(b))
        }
        _ => {
            let v = 8 + (i - 232) * 10;
            Color32::from_rgb(v, v, v)
        }
    }
}
