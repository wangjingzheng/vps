//! Terminal UI painting helpers used by `Terminal::ui`.

use egui::{Color32, FontId, Rect, Response, Stroke, Vec2};

use super::{
    osc::open_url,
    paint::{
        blink_phase_visible, cell_format, find_row_urls, highlight_colors, lerp_rgb,
        paint_geometric_glyph, paint_row_backgrounds, row_content_hash, vt_color,
    },
    theme::TermColors,
    Terminal,
};

/// 仅对中日韩全角字形应用 `CJK_SCALE` 缩放，Emoji 保持原字号不缩小。
fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

/// 波浪下划线（SGR 4:3）：用于 nvim/helix/LSP 拼写与诊断提示。
fn paint_curly_underline(painter: &egui::Painter, x: f32, width: f32, y: f32, color: Color32) {
    let segs = ((width / 3.0).round() as usize).max(2);
    let step = width / segs as f32;
    let amp = 1.1f32;
    let mut pts = Vec::with_capacity(segs + 1);
    for i in 0..=segs {
        let px = x + i as f32 * step;
        let py = if i % 2 == 0 { y - amp } else { y + amp };
        pts.push(egui::pos2(px, py));
    }
    painter.add(egui::Shape::line(pts, Stroke::new(1.0, color)));
}

/// 把 `r` 平移进 `bounds` 里（尺寸不变）。见下面 IME 上报处的说明。
pub(super) fn clamp_rect_into(r: Rect, bounds: Rect) -> Rect {
    let x = r
        .min
        .x
        .clamp(bounds.min.x, (bounds.max.x - r.width()).max(bounds.min.x));
    let y = r
        .min
        .y
        .clamp(bounds.min.y, (bounds.max.y - r.height()).max(bounds.min.y));
    Rect::from_min_size(egui::pos2(x, y), r.size())
}

/// 算出这一帧要上报给输入法的矩形。
///
/// `follow == false` 时返回一个**与光标位置无关**的恒定矩形。winit 只在坐标真的变了时才发
/// `XSetICValues`（同步 XIM 请求，Xlib 无超时地等输入法回复），恒定上报等于一条都不发，
/// 那条会把画界面的线程冻住的路径就不存在了。见 `store::load_ime_follow_caret`。
pub(super) fn ime_rect(follow: bool, caret: egui::Pos2, area: Rect, cell: Vec2) -> Rect {
    let pos = if follow { caret } else { area.min };
    clamp_rect_into(Rect::from_min_size(pos, cell), area)
}

pub(super) struct PaintParams<'a> {
    pub(super) rect: Rect,
    pub(super) resp: &'a Response,
    pub(super) font: &'a FontId,
    pub(super) glyph_h: f32,
    pub(super) char_w: f32,
    pub(super) char_h: f32,
    pub(super) cell: Vec2,
    pub(super) ppp: f32,
    /// 视觉焦点（控件持焦且 OS 窗口聚焦）：决定光标实心/空心与预编辑显示。
    pub(super) focused: bool,
    /// 控件持焦（不随 OS 失焦关闭 IME）：避免 Alt+Tab 反复触发 X11 `XDestroyIC/XCreateIC` 同步卡死。
    pub(super) widget_focused: bool,
    pub(super) report_mouse: bool,
    pub(super) max_sb: usize,
    pub(super) sb_w: f32,
    pub(super) sb_track: Rect,
}

impl Terminal {
    pub(super) fn paint_terminal(&mut self, ui: &egui::Ui, params: PaintParams<'_>) {
        let PaintParams {
            rect,
            resp,
            font,
            glyph_h,
            char_w,
            char_h,
            cell,
            ppp,
            focused,
            widget_focused,
            report_mouse,
            max_sb,
            sb_w,
            sb_track,
        } = params;

        let tc = TermColors::by_index(self.theme);
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, tc.bg);

        let sel = self.ordered_selection();
        let screen = self.parser.screen();
        // 视图第 0 行对应的绝对历史行（选区坐标反算的基准）
        let view_top = screen.scrollback_total() - screen.scrollback();
        // origin 也吸附到物理像素网格，使每个单元格都落在整数像素上（配合上面 char_w/char_h 吸附）
        let origin = egui::pos2(
            (rect.min.x * ppp).round() / ppp,
            (rect.min.y * ppp).round() / ppp,
        );

        // 每帧仅预计算一次各行内容哈希，同时供 `url_cache`（软换行拼接键）与 `hl_cache` 复用，
        // 避免满屏长折行时每行重扫上下 17 行导致 ~18× CPU 开销。
        let allow_hl = self.highlight && !screen.alternate_screen();
        let row_hashes: Vec<u64> = if !report_mouse || allow_hl {
            (0..self.rows)
                .map(|r| row_content_hash(screen, r, self.cols))
                .collect()
        } else {
            Vec::new()
        };

        // 可见行中的链接：用于悬停下划线 + 点击打开（鼠标上报模式下让位给 TUI）。
        // 行内容缓存：命中后跳过每帧逐行的正则扫描（此前是满帧率时的主要 CPU 热点）。
        let mut link_rects: Vec<(Rect, String)> = Vec::new();
        if !report_mouse {
            for row in 0..self.rows {
                // OSC 8 显式超链接优先于正则 URL：当显示文本为省略号截断的 URL 时，
                // 悬停与点击应命中完整的 OSC 8 目标而非被正则截断的半截地址。
                for (sc, ec, url) in self.osc8_links_for_row(row) {
                    let x0 = origin.x + sc as f32 * char_w;
                    let x1 = origin.x + (ec as f32 + 1.0) * char_w;
                    let y = origin.y + row as f32 * char_h;
                    link_rects.push((
                        Rect::from_min_max(egui::pos2(x0, y), egui::pos2(x1, y + char_h)),
                        url.clone(),
                    ));
                }
                let h = super::paint::row_url_cache_key(screen, &row_hashes, row, self.cols);
                if self.url_cache.len() >= 1024 && !self.url_cache.contains_key(&h) {
                    self.url_cache.clear();
                }
                let urls = self
                    .url_cache
                    .entry(h)
                    .or_insert_with(|| find_row_urls(screen, row, self.cols));
                for (sc, ec, url) in urls.iter() {
                    let x0 = origin.x + *sc as f32 * char_w;
                    let x1 = origin.x + (*ec as f32 + 1.0) * char_w;
                    let y = origin.y + row as f32 * char_h;
                    link_rects.push((
                        Rect::from_min_max(egui::pos2(x0, y), egui::pos2(x1, y + char_h)),
                        url.clone(),
                    ));
                }
            }
        }
        let hover_pos = ui
            .input(|i| i.pointer.hover_pos())
            .filter(|p| rect.contains(*p));

        let mut any_blink = false;
        let blink_visible = blink_phase_visible();

        for row in 0..self.rows {
            let y = origin.y + row as f32 * char_h;
            // 先绘制该行的背景块（处理非默认底色）
            paint_row_backgrounds(&painter, screen, row, self.cols, origin, cell, &tc);
            // 搜索命中行高亮（整行淡黄底，取主题 WARN 色保持一致）
            if self.search_hl == Some(row) {
                let w = crate::theme::Palette::WARN;
                painter.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(origin.x, y),
                        egui::pos2(rect.right(), y + char_h),
                    ),
                    0.0,
                    Color32::from_rgba_unmultiplied(w.r(), w.g(), w.b(), 90),
                );
            }
            // 选区高亮（半透明，文字仍可见）。选区存的是绝对历史行：按当前 scrollback
            // 偏移反算每个可视行的绝对行号再匹配——滚动/新输出后高亮跟随内容移动。
            if let Some(((sr, sc), (er, ec))) = sel {
                let abs = view_top + row as usize;
                if abs >= sr && abs <= er {
                    let c0 = if abs == sr { sc } else { 0 };
                    let c1 = if abs == er {
                        ec
                    } else {
                        self.cols.saturating_sub(1)
                    };
                    // 边界落在宽字符的半格上时把整个字画进高亮：与复制结果一致
                    //（起点在右半格 → 补上左半格；终点在左半格 → 补上右半格）
                    let c0 = if c0 > 0
                        && screen
                            .cell(row, c0)
                            .is_some_and(|c| c.is_wide_continuation())
                    {
                        c0 - 1
                    } else {
                        c0
                    };
                    let c1 = if screen.cell(row, c1).is_some_and(|c| c.is_wide()) {
                        c1 + 1
                    } else {
                        c1
                    };
                    let x0 = origin.x + c0 as f32 * char_w;
                    let x1 = origin.x + (c1 as f32 + 1.0) * char_w;
                    let a = crate::theme::Palette::ACCENT;
                    painter.rect_filled(
                        Rect::from_min_max(egui::pos2(x0, y), egui::pos2(x1, y + char_h)),
                        0.0,
                        Color32::from_rgba_unmultiplied(a.r(), a.g(), a.b(), 80),
                    );
                }
            }
            // 逐格绘制字形：固定网格定位，避免 CJK / 宽字符的字形步进破坏对齐。
            // 关键字高亮仅在主屏启用，且只覆盖未显式着色的默认文本，不污染 TUI 或 ANSI 彩色日志。
            let hl = if allow_hl {
                let h = row_hashes[row as usize];
                if self.hl_cache.len() >= 1024 && !self.hl_cache.contains_key(&h) {
                    self.hl_cache.clear();
                }
                self.hl_cache
                    .entry(h)
                    .or_insert_with(|| highlight_colors(screen, row, self.cols))
                    .clone()
            } else {
                Vec::new()
            };
            for col in 0..self.cols {
                let Some(c) = screen.cell(row, col) else {
                    continue;
                };
                if c.is_wide_continuation() {
                    continue;
                }
                let s = c.contents();
                if c.blink() {
                    any_blink = true;
                }
                let has_decor = c.underline()
                    || c.double_underline()
                    || c.curly_underline()
                    || c.strikethrough()
                    || c.overline();
                let is_space = s.is_empty() || s.bytes().all(|b| b == b' ');
                if is_space && !has_decor {
                    continue;
                }
                // SGR 8 隐藏 / SGR 5-6 闪烁半周期不画字（保留背景与修饰线）
                let hide_glyph = c.hidden() || (c.blink() && !blink_visible);
                let fmt = cell_format(c, font, &tc);
                let unstyled = c.fgcolor() == vt100::Color::Default
                    && c.bgcolor() == vt100::Color::Default
                    && !c.inverse();
                let color = if unstyled {
                    hl.get(col as usize).copied().flatten().unwrap_or(fmt.color)
                } else {
                    fmt.color
                };
                let x = origin.x + col as f32 * char_w;
                let cell_w = if c.is_wide() { 2.0 * char_w } else { char_w };
                if !hide_glyph && !is_space {
                    let mut chars = s.chars();
                    let single_ch = match (chars.next(), chars.next()) {
                        (Some(ch), None) => Some(ch),
                        _ => None,
                    };
                    let cell_rect = Rect::from_min_size(egui::pos2(x, y), Vec2::new(cell_w, char_h));
                    let painted_geo = !c.is_wide()
                        && single_ch.is_some_and(|ch| {
                            paint_geometric_glyph(&painter, ch, cell_rect, color, ppp)
                        });
                    if !painted_geo {
                        if c.is_wide() {
                            let use_cjk_scale = s.chars().next().is_some_and(is_cjk_char);
                            let wfont = if use_cjk_scale {
                                FontId::monospace(self.font_size / crate::theme::CJK_SCALE)
                            } else {
                                font.clone()
                            };
                            painter.text(
                                egui::pos2(x + char_w, y + char_h / 2.0),
                                egui::Align2::CENTER_CENTER,
                                s,
                                wfont,
                                color,
                            );
                        } else {
                            painter.text(
                                egui::pos2(x, y + char_h / 2.0),
                                egui::Align2::LEFT_CENTER,
                                s,
                                font.clone(),
                                color,
                            );
                        }
                    }
                }
                if fmt.underline.width > 0.0 {
                    let uy = y + (char_h + glyph_h) / 2.0 - 1.0;
                    if c.curly_underline() {
                        paint_curly_underline(&painter, x, cell_w, uy, fmt.underline.color);
                    } else {
                        painter.hline(x..=(x + cell_w), uy, fmt.underline);
                        if c.double_underline() {
                            painter.hline(
                                x..=(x + cell_w),
                                uy + 2.0,
                                Stroke::new(1.0, fmt.underline.color),
                            );
                        }
                    }
                }
                if c.strikethrough() {
                    let mid = y + char_h / 2.0;
                    painter.hline(x..=(x + cell_w), mid, Stroke::new(1.0, color));
                }
                if c.overline() {
                    painter.hline(x..=(x + cell_w), y + 1.0, Stroke::new(1.0, color));
                }
            }
        }

        // 悬停链接：按住 Ctrl（macOS 上是 Cmd，系统把 Ctrl+click 转成右键）才变成可点。
        let mod_click = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
        if mod_click {
            if let Some(p) = hover_pos {
                if let Some((r, _)) = link_rects.iter().find(|(r, _)| r.contains(p)) {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    let uy = (origin.y + ((r.top() - origin.y) / char_h).round() * char_h)
                        + (char_h + glyph_h) / 2.0
                        - 1.0;
                    painter.hline(
                        r.left()..=r.right(),
                        uy,
                        Stroke::new(1.0, crate::theme::Palette::ACCENT),
                    );
                }
            }
        }
        // 打开按下时指针下的那条链接。`clicked()` 报的是松开帧，用松开位置会在
        // 从链接 A 拖到链接 B 时打开 B。
        if mod_click && resp.clicked() {
            let url = ui.input(|i| i.pointer.press_origin()).and_then(|p| {
                link_rects
                    .iter()
                    .find(|(r, _)| r.contains(p))
                    .map(|(_, u)| u.clone())
            });
            if let Some(url) = url {
                open_url(&url);
            }
        }

        // 光标：支持 DECSCUSR（块/下划线/竖线及闪烁），聚焦时反色绘制块光标下字符。
        // 失焦时珊瑚色描边，避免点到文件栏/侧栏或切出窗口后光标看似「消失」。
        if !screen.hide_cursor() && self.scrollback == 0 {
            let (cr, cc) = self.cursor_cell();
            let cc = if cc > 0
                && screen
                    .cell(cr, cc)
                    .is_some_and(|c| c.is_wide_continuation())
            {
                cc - 1
            } else {
                cc
            };
            let on_wide = screen.cell(cr, cc).is_some_and(|c| c.is_wide());
            let cpos = origin + Vec2::new(cc as f32 * char_w, cr as f32 * char_h);
            let csize = if on_wide {
                Vec2::new(cell.x * 2.0, cell.y)
            } else {
                cell
            };
            let crect = Rect::from_min_size(cpos, csize);
            let shape = screen.cursor_shape();
            let cursor_blinks = matches!(
                shape,
                vt100::CursorShape::BlinkingBlock
                    | vt100::CursorShape::BlinkingUnderline
                    | vt100::CursorShape::BlinkingBar
            );
            if focused && cursor_blinks {
                any_blink = true;
            }
            if !focused {
                painter.rect_stroke(
                    crect,
                    1.0,
                    Stroke::new(1.2, crate::theme::Palette::ACCENT.gamma_multiply(0.8)),
                    egui::StrokeKind::Inside,
                );
            } else if !cursor_blinks || blink_visible {
                match shape {
                    vt100::CursorShape::BlinkingUnderline
                    | vt100::CursorShape::SteadyUnderline => {
                        let urect = Rect::from_min_max(
                            egui::pos2(crect.min.x, (crect.max.y - 2.0).max(crect.min.y)),
                            crect.max,
                        );
                        painter.rect_filled(
                            urect,
                            0.0,
                            crate::theme::Palette::ACCENT.gamma_multiply(0.95),
                        );
                    }
                    vt100::CursorShape::BlinkingBar | vt100::CursorShape::SteadyBar => {
                        let brect = Rect::from_min_max(
                            crect.min,
                            egui::pos2((crect.min.x + 2.0).min(crect.max.x), crect.max.y),
                        );
                        painter.rect_filled(
                            brect,
                            0.0,
                            crate::theme::Palette::ACCENT.gamma_multiply(0.95),
                        );
                    }
                    vt100::CursorShape::Default
                    | vt100::CursorShape::BlinkingBlock
                    | vt100::CursorShape::SteadyBlock => {
                        let (inv_bg, inv_fg) = match screen.cell(cr, cc) {
                            Some(c) => {
                                let raw_fg = vt_color(c.fgcolor(), tc.fg, &tc);
                                let raw_bg = vt_color(c.bgcolor(), tc.bg, &tc);
                                let (eff_fg, eff_bg) = if c.inverse() {
                                    (raw_bg, raw_fg)
                                } else {
                                    (raw_fg, raw_bg)
                                };
                                // 默认底或前后景同色时回退强调色，保证块光标清晰可见
                                if eff_bg == tc.bg || eff_fg == eff_bg {
                                    (crate::theme::Palette::ACCENT.gamma_multiply(0.85), tc.bg)
                                } else {
                                    (eff_fg, eff_bg)
                                }
                            }
                            None => (crate::theme::Palette::ACCENT.gamma_multiply(0.85), tc.bg),
                        };
                        painter.rect_filled(crect, 1.0, inv_bg);
                        if let Some(c) = screen.cell(cr, cc) {
                            let ch = c.contents();
                            if !c.hidden() && !ch.is_empty() && !c.is_wide_continuation() {
                                let mut chars = ch.chars();
                                let single_ch = match (chars.next(), chars.next()) {
                                    (Some(x), None) => Some(x),
                                    _ => None,
                                };
                                let painted_geo = !c.is_wide()
                                    && single_ch.is_some_and(|x| {
                                        paint_geometric_glyph(&painter, x, crect, inv_fg, ppp)
                                    });
                                if !painted_geo && !ch.bytes().all(|b| b == b' ') {
                                    if c.is_wide() {
                                        let use_cjk_scale =
                                            ch.chars().next().is_some_and(is_cjk_char);
                                        let wfont = if use_cjk_scale {
                                            FontId::monospace(
                                                self.font_size / crate::theme::CJK_SCALE,
                                            )
                                        } else {
                                            font.clone()
                                        };
                                        painter.text(
                                            cpos + Vec2::new(char_w, char_h * 0.5),
                                            egui::Align2::CENTER_CENTER,
                                            ch,
                                            wfont,
                                            inv_fg,
                                        );
                                    } else {
                                        painter.text(
                                            cpos + Vec2::new(0.0, char_h * 0.5),
                                            egui::Align2::LEFT_CENTER,
                                            ch,
                                            font.clone(),
                                            inv_fg,
                                        );
                                    }
                                }
                            }
                            if c.underline() || c.double_underline() || c.curly_underline() {
                                let uy = cpos.y + (char_h + glyph_h) / 2.0 - 1.0;
                                if c.curly_underline() {
                                    paint_curly_underline(
                                        &painter,
                                        cpos.x,
                                        csize.x,
                                        uy,
                                        inv_fg,
                                    );
                                } else {
                                    painter.hline(
                                        cpos.x..=(cpos.x + csize.x),
                                        uy,
                                        Stroke::new(1.0, inv_fg),
                                    );
                                    if c.double_underline() {
                                        painter.hline(
                                            cpos.x..=(cpos.x + csize.x),
                                            uy + 2.0,
                                            Stroke::new(1.0, inv_fg),
                                        );
                                    }
                                }
                            }
                            if c.strikethrough() {
                                painter.hline(
                                    cpos.x..=(cpos.x + csize.x),
                                    cpos.y + char_h * 0.5,
                                    Stroke::new(1.0, inv_fg),
                                );
                            }
                            if c.overline() {
                                painter.hline(
                                    cpos.x..=(cpos.x + csize.x),
                                    cpos.y + 1.0,
                                    Stroke::new(1.0, inv_fg),
                                );
                            }
                        }
                    }
                }
            }
        }

        // 启用 IME（中文 / fcitx 等输入法）：聚焦时上报输入区，并把候选框定位到光标处。
        // 否则平台不会在终端上激活输入法，导致无法输入中文。
        //
        // 上报的矩形**钳进终端可见区**。往回翻历史时光标会滚到视口之外，报一个视口外的
        // 位置有两个后果：候选窗飘到屏幕别处；更要紧的是这个位置在滚动时每帧都在变，而
        // 每一次变化在 X11 上都是一次 `XSetICValues`——同步的 XIM 往返，Xlib 发出去就阻塞
        // 等 fcitx 回复且**没有超时**。钳住之后光标一出视口这个值就恒定，滚动期间不再产生
        // 任何 XIM 往返，也就少了一批「正卡在往返里而 fcitx 恰好没了」的机会窗口。
        // IME 启用跟随控件持焦（而非窗口焦点）：Alt+Tab 失焦时不撤销 `o.ime`，避免 X11 反复
        // `XDestroyIC`/`XCreateIC` 同步阻塞卡死；但窗口失焦时固定不跟随光标移动，避免后台输出
        // 移动光标时发送同步 `XSetICValues`。预编辑仅在窗口真聚焦时绘制。
        if widget_focused {
            let (cr, cc) = self.cursor_cell();
            let ipos = origin + Vec2::new(cc as f32 * char_w, cr as f32 * char_h);
            let follow = focused && crate::store::load_ime_follow_caret();
            let irect = ime_rect(follow, ipos, rect, cell);
            ui.ctx().output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    rect: irect,
                    cursor_rect: irect,
                });
            });
            // 在光标处显示 IME 预编辑（组字中的拼音/候选），铺底 + 下划线以便辨识。
            // 与光标同门：上滚看历史时不画在历史内容上（光标本身已有 scrollback==0 门）。
            if focused && !self.ime_preedit.is_empty() && self.scrollback == 0 {
                let font = egui::FontId::monospace(self.font_size / crate::theme::CJK_SCALE);
                let galley = painter.layout_no_wrap(self.ime_preedit.clone(), font, tc.fg);
                let bg = clamp_rect_into(Rect::from_min_size(ipos, galley.size()), rect);
                painter.rect_filled(bg, 2.0, lerp_rgb(tc.bg, tc.fg, 0.14));
                painter.galley(bg.min, galley, tc.fg);
                painter.hline(
                    bg.x_range(),
                    bg.max.y - 1.0,
                    Stroke::new(1.0, crate::theme::Palette::ACCENT),
                );
            }
        }

        // 右侧滚动条（仅有可回滚历史时显示）：滑块高=视口/总量，位置由 scrollback 决定（0=底/最新）。
        if max_sb > 0 {
            let handle_h = scroll_handle_h(sb_track.height(), self.rows, max_sb);
            let pos_frac = 1.0 - (self.scrollback as f32 / max_sb as f32);
            let handle_top = sb_track.top() + (sb_track.height() - handle_h) * pos_frac;
            let handle = Rect::from_min_size(
                egui::pos2(sb_track.left() + 1.0, handle_top),
                Vec2::new(sb_w - 2.0, handle_h),
            );
            let hovered = hover_pos.is_some_and(|p| sb_track.contains(p));
            // 暖灰滑块，与全局暖色调一致
            let col = if self.sb_dragging {
                egui::Color32::from_rgb(114, 109, 97)
            } else if hovered {
                egui::Color32::from_rgb(144, 138, 124)
            } else {
                egui::Color32::from_rgb(179, 173, 159)
            };
            painter.rect_filled(handle, 3.0, col);
        }

        // SGR 闪烁或闪烁光标：有任一闪烁元素时按半周期重绘（已在主渲染循环中顺带统计）
        if any_blink {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(500));
        }
    }
}

/// 滚动条滑块高度：按「视口 / 总量」占比，最小 24pt。
pub(super) fn scroll_handle_h(track_h: f32, rows: u16, max_sb: usize) -> f32 {
    let total = rows as f32 + max_sb as f32;
    // 不能写 `.clamp(24.0, track_h)`：轨道比 24pt 还矮时 min > max，f32::clamp 直接 panic
    (track_h * (rows as f32 / total)).max(24.0).min(track_h.max(0.0))
}
