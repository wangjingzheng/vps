//! Keyboard input collection and command history navigation.

use egui::Key;

use super::{keys::encode_key, Terminal};

pub(super) struct HistState {
    pub(super) prefix: String,
    pub(super) idx: usize,
}

impl Terminal {
    pub(super) fn collect_input(&mut self, ui: &egui::Ui) -> Vec<u8> {
        let mut out = Vec::new();
        let events: Vec<egui::Event> = ui.input(|i| i.events.clone());
        let shift = ui.input(|i| i.modifiers.shift);
        // 「Option 当 Meta 键」：按住 Alt 时丢掉 Text 事件，改由 encode_key 发 `ESC <char>`。
        // 不这样做的话，macOS 上 Option+B 会既产生文本 "∫"（Event::Text）又产生 Key 事件，
        // 两者都发出去就是双份输入；而终端用户要的是 Meta 语义（Alt+B = 按词后移）。
        // 排除 ctrl：Windows/Linux 的 AltGr 被报成 Ctrl+Alt，那是真的要输入字符（某些键盘
        // 布局靠它打 @、# 等），不能吞。
        let meta_held = ui.input(|i| i.modifiers.alt && !i.modifiers.ctrl);
        let alt = self.parser.screen().alternate_screen();
        if alt {
            self.input_line.clear();
            self.hist = None;
        }
        // 组字状态自愈的两个信号（判定放在循环后，见那里的说明）
        let ime_seen = events.iter().any(|e| matches!(e, egui::Event::Ime(_)));
        // 这一帧粘贴修饰键按着：之后的 V 松开才可能是被 egui 吞掉按下的粘贴（见 V 松开分支）
        if ui.input(|i| i.modifiers.command) {
            self.paste_chord = true;
        }
        let plain_text_seen = events.iter().any(|e| matches!(e, egui::Event::Text(_)));
        // 非美式键盘（Windows/Linux）的 AltGr 会报成 Ctrl+Alt 且同时产生 Event::Text 与 Event::Key；
        // 不依赖帧尾 `ui.input(|i| i.modifiers)`（同帧按放时帧尾修饰键已释放），直接按 Event::Key 自身
        // 的 `modifiers.ctrl && modifiers.alt` 配合本帧非空 Event::Text 判定，防止双重输入并注入控制字节。
        let altgr_text_seen = events
            .iter()
            .any(|e| matches!(e, egui::Event::Text(t) if !t.is_empty()));
        for ev in events {
            // 记录用户输入时刻：自动注入（如 MCP 配对 export）必须等用户停笔的安全信号
            match &ev {
                egui::Event::Text(_)
                | egui::Event::Paste(_)
                | egui::Event::Ime(egui::ImeEvent::Commit(_))
                | egui::Event::Key { pressed: true, .. } => {
                    self.last_input_at = Some(std::time::Instant::now());
                }
                _ => {}
            }
            // 按住修饰键之后又有了别的输入（打字、组字、别的快捷键）：那一次「按住」作废
            if matches!(
                &ev,
                egui::Event::Text(_)
                    | egui::Event::Paste(_)
                    | egui::Event::Ime(egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_))
                    | egui::Event::Key { pressed: true, .. }
            ) {
                self.paste_chord = false;
            }
            // 诊断（`RUST_LOG=ishell=trace` 可见）：把到达终端的按键/文本/IME 事件原样记下。
            // 输入法类问题（组字不显示、按 Shift 丢字等）光看现象必然靠猜——必须先知道
            // 「输入法到底发了什么、走的哪条通道」。只记这三类，鼠标移动等不记，避免刷屏。
            if log::log_enabled!(log::Level::Trace) {
                match &ev {
                    egui::Event::Text(t) => log::trace!("term ev: Text({t:?})"),
                    egui::Event::Ime(e) => log::trace!("term ev: Ime({e:?})"),
                    egui::Event::Key {
                        key,
                        pressed,
                        repeat,
                        modifiers,
                        ..
                    } => log::trace!(
                        "term ev: Key({key:?} pressed={pressed} repeat={repeat} mods={modifiers:?})"
                    ),
                    _ => {}
                }
            }
            match ev {
                egui::Event::Text(t) => {
                    if meta_held {
                        continue; // Alt 组合交给 encode_key 发 ESC 前缀形式，见上面 meta_held
                    }
                    self.clear_selection(); // 输入字符即取消选择（与按键分支一致）
                    if !alt {
                        if !self.input_untracked {
                            self.input_line.push_str(&t);
                        }
                        self.hist = None;
                    }
                    out.extend_from_slice(t.as_bytes());
                }
                egui::Event::Ime(egui::ImeEvent::Preedit(s)) => {
                    log::debug!("IME Preedit: {s:?}");
                    self.ime_preedit = s;
                }
                egui::Event::Ime(egui::ImeEvent::Commit(t)) => {
                    log::debug!("IME Commit: {t:?}");
                    self.ime_preedit.clear();
                    self.clear_selection(); // 与 Text 分支一致：输入字符即取消选择
                    if !alt {
                        if !self.input_untracked {
                            self.input_line.push_str(&t);
                        }
                        self.hist = None;
                    }
                    out.extend_from_slice(t.as_bytes());
                }
                egui::Event::Ime(egui::ImeEvent::Enabled)
                | egui::Event::Ime(egui::ImeEvent::Disabled) => {
                    log::debug!("IME enabled/disabled event");
                    self.ime_preedit.clear();
                }
                egui::Event::Paste(t) => {
                    // 记下「这一下 Ctrl+V 是有文本的」，供下面 V 松开时判断——见那段说明。
                    self.saw_text_paste = true;
                    self.record_paste_line(&t);
                    // bracketed paste：远端开了就套括号，否则多行内容会被逐行当成回车敲进去。
                    let wrapped = self.wrap_paste(t.as_bytes());
                    out.extend_from_slice(&wrapped);
                }
                // Ctrl+V 且剪贴板里**没有文本**（典型：刚截的一张图）。
                //
                // 这里为什么要靠「松开」而不是「按下」：egui-winit 在**按下**时就把 Ctrl+V
                // 认成粘贴命令，读一次剪贴板文本，然后 `return`——读不到文本（图片/空剪贴板）
                // 时它连 `Event::Key` 都不再往下发，终端于是彻底收不到这一下按键，
                // Claude Code 的「Ctrl+V 贴图」按下去毫无反应。而那段拦截写在 `if pressed`
                // 里面，**松开**的 Key 事件照常送达，所以这一下只能在松开时补。
                //
                // 补什么：剪贴板里真有图 → 交给 App 落地成文件（远端会话则上传），再把路径
                // 打进终端，AI CLI 认路径；连图都没有（空剪贴板）→ 发 0x16，也就是 Ctrl+V
                // 的原字节，跟普通终端一致（readline 的 quoted-insert）。
                egui::Event::Key {
                    key: Key::V,
                    pressed: false,
                    modifiers,
                    ..
                } => {
                    // 判据是「有 V 的松开、却没有 V 的按下」：按下被吞掉说明 egui 把它当成了
                    // 粘贴命令（Ctrl+V 或 Ctrl+Shift+V，`is_paste_command` 只看 command 不看
                    // shift）。**不能**改看松开时的 `modifiers.ctrl`——先松 Ctrl 还是先松 V
                    // 完全取决于用户手指，先松 Ctrl 的话这里读到的 ctrl 已经是 false 了。
                    // 组字期间拼音里打 v（如 nv/lv）松开 V 绝不能被误认成被吞掉的 Ctrl+V。
                    //
                    // 还要有粘贴修饰键：macOS 上 winit 对输入法接手的按键不发按下、却照发松开。
                    // 拼音的 ü 写作 v，手快时空格上屏先于 v 松开，就是一个「没有按下的 V 松开」；
                    // 这时组字已经结束（ime_preedit 已空），只看按下有没有到，会把这一下当成
                    // 粘贴，剪贴板里有图就自动贴出 [Image #1]。
                    let was_swallowed_paste =
                        !self.saw_v_press && (self.paste_chord || modifiers.command);
                    if was_swallowed_paste && !self.saw_text_paste && self.ime_preedit.is_empty() {
                        self.grab_clipboard_image();
                        // 连图都没有（空剪贴板）：非 macOS 下裸 Ctrl+V 按普通终端发 0x16；
                        // macOS 下这是 Cmd+V（系统粘贴键），空剪贴板不应往远端注入 Ctrl+V (0x16)。
                        if !cfg!(target_os = "macos")
                            && self.paste_image.is_none()
                            && !modifiers.shift
                        {
                            out.push(0x16);
                        }
                        // 这次粘贴的按下事件被 egui-winit 吞了，上面的输入时钟没记到
                        self.note_user_input();
                    }
                    self.saw_text_paste = false;
                    self.saw_v_press = false;
                    self.paste_chord = false;
                }
                egui::Event::Copy => {
                    let insert = physical_key_down(VK_INSERT);
                    if copy_event_copies(cfg!(target_os = "macos"), shift, insert) {
                        if let Some(t) = self.selected_text() {
                            ui.ctx().copy_text(t);
                        }
                    } else {
                        self.note_user_input();
                        out.push(0x03);
                        if !alt {
                            // Ctrl+C 让 shell 给出一个全新的空行：影子重新可信（同下方 Key::C
                            // 分支——Linux / Windows 上 Ctrl+C 走的是这里，那个分支走不到）
                            self.input_line.clear();
                            self.hist = None;
                            self.input_untracked = false;
                        }
                    }
                }
                egui::Event::Cut => {
                    let delete = physical_key_down(VK_DELETE);
                    let bytes = cut_event_bytes(cfg!(target_os = "macos"), shift, delete);
                    if !bytes.is_empty() {
                        self.note_user_input();
                        self.clear_selection();
                        if !alt {
                            self.untrack_input_line();
                        }
                        out.extend_from_slice(bytes);
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    // V 的按下到达了我们 = egui 没有把它当成粘贴命令吞掉（见上面的松开分支）。
                    // 必须放在 IME 组字判断之前：否则拼音输入 v（如 nv/lv）松开 V 时可能已上屏/清组字，
                    // `saw_v_press` 为 false 会把普通字母 v 误判成被吞掉的 Ctrl+V 贴图或发 0x16。
                    if key == Key::V {
                        self.saw_v_press = true;
                    }
                    // IME 组字期间普通按键归输入法处理（选词/退格/回车上屏），不得透传原始 Key 给远端；
                    // 但 Ctrl/Alt/Command 组合键（如 Ctrl+S/Ctrl+D/Ctrl+C/Ctrl+Z）保持透传，不改变既有快捷键行为。
                    // 若本帧未收到任何 IME 事件且用户按 Esc，清空可能因输入法崩溃残留的 preedit 以避免锁死键盘。
                    if !self.ime_preedit.is_empty() {
                        if modifiers.ctrl || modifiers.alt || modifiers.command {
                            if !ime_seen {
                                self.ime_preedit.clear();
                            }
                        } else if key == Key::Escape && !ime_seen {
                            self.ime_preedit.clear();
                            continue;
                        } else {
                            continue;
                        }
                    }
                    let plain =
                        !modifiers.ctrl && !modifiers.alt && !modifiers.command && !modifiers.shift;
                    let mouse_active =
                        self.parser.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None;
                    // Shift+选择键：主屏且远端未接管键盘/鼠标时做本地键盘选区（Shift+↑↓ 跨行选择
                    // 多行文本；远端程序开了应用光标/备用屏/bracketed paste/鼠标上报时透传——
                    // vim 里 Shift+↑ 是翻页，nano 里 Shift+方向是选区，不能拦）
                    if !alt
                        && modifiers.shift
                        && !modifiers.ctrl
                        && !modifiers.alt
                        && !modifiers.command
                        && !mouse_active
                        && !self.parser.screen().application_cursor()
                        && !self.parser.screen().bracketed_paste()
                        && matches!(
                            key,
                            Key::ArrowUp
                                | Key::ArrowDown
                                | Key::PageUp
                                | Key::PageDown
                                | Key::Home
                                | Key::End
                        )
                    {
                        self.shift_select(key);
                        continue;
                    }
                    // 其余按键取消选区（主流终端行为：键盘输入即撤销选择；鼠标点击处另有清除）
                    self.clear_selection();
                    // 裸上下键：默认走 iShell 的本地前缀历史（对普通 shell 提示符很好用）。但当前台
                    // 程序**自己在做行编辑**时绝不能拦，否则它的方向键功能（ipython 的补全菜单、
                    // vim 的光标移动、fzf 选择、主屏 TUI 如 claude/codex 等）全废。任一信号置位即透传：
                    //   · application_cursor（DECCKM）——vim/fzf/less 等会开；
                    //   · bracketed_paste——ipython/prompt_toolkit 与现代 readline 会开；
                    //   · mouse_active——主屏 TUI（claude/codex）会开。
                    if !alt
                        && plain
                        && !mouse_active
                        && !self.parser.screen().application_cursor()
                        && !self.parser.screen().bracketed_paste()
                        && matches!(key, Key::ArrowUp | Key::ArrowDown)
                    {
                        out.extend_from_slice(&self.history_nav(key == Key::ArrowUp));
                        continue;
                    }
                    // AltGr 已通过 Event::Text 输出字符：跳过后续输入行跟踪与控制码编码，避免误清 input_line 或注入控制字节
                    if altgr_text_seen && modifiers.ctrl && modifiers.alt {
                        continue;
                    }
                    if !alt {
                        match key {
                            // 只有「非 Shift/Alt 回车」才是提交（与 keys.rs 一致，Ctrl+Enter 也发 \r 执行命令）
                            Key::Enter if !modifiers.shift && !modifiers.alt => {
                                self.commit_line()
                            }
                            Key::Backspace if !modifiers.ctrl && !modifiers.alt => {
                                self.input_line.pop();
                                self.hist = None;
                            }
                            // Ctrl+C 让 shell 给出一个全新的空行：影子重新可信
                            Key::C if modifiers.ctrl => {
                                self.input_line.clear();
                                self.hist = None;
                                self.input_untracked = false;
                            }
                            Key::U if modifiers.ctrl => {
                                self.input_line.clear();
                                self.hist = None;
                            }
                            // 影子只会跟「在行尾追加 / 退格」。其它会改动或移动远端命令行的键
                            //（光标移动、删词、补全、远端自己的历史……）我们跟不了：从这里起
                            // 影子不可信，停用本地前缀历史，直到下一次回车 / Ctrl+C。
                            Key::ArrowLeft
                            | Key::ArrowRight
                            | Key::ArrowUp
                            | Key::ArrowDown
                            | Key::Home
                            | Key::End
                            | Key::Delete
                            | Key::Backspace
                            | Key::Tab => self.untrack_input_line(),
                            _ if modifiers.ctrl || modifiers.alt || modifiers.command => {
                                self.untrack_input_line()
                            }
                            _ => {}
                        }
                    }
                    encode_key(
                        key,
                        modifiers,
                        self.parser.screen().application_cursor(),
                        &mut out,
                    );
                }
                _ => {}
            }
        }
        // 组字状态自愈：本帧收到了普通文本输入，却一条 Ime 事件都没有。XIM 组字期间按键
        // 会被输入法过滤掉，能收到裸 `Text` 就说明组字已经不在了——输入法多半是半路没了
        // （fcitx 崩溃/重启、远程桌面会话切换），`Disabled` 永远不会来。不清的话，那截没
        // 提交的拼音会一直画在光标处，看起来像终端花了，而且用户重启输入法也擦不掉。
        if !ime_seen && plain_text_seen && !self.ime_preedit.is_empty() {
            self.ime_preedit.clear();
        }
        out
    }

    /// 键盘粘贴与右键粘贴共用的输入行影子追踪逻辑：未开 bracketed paste 的多行粘贴会直接触发执行，
    /// 必须放弃影子跟踪以免污染本地前缀历史。
    pub(super) fn record_paste_line(&mut self, text: &str) {
        if self.parser.screen().alternate_screen() {
            return;
        }
        if !self.parser.screen().bracketed_paste() && (text.contains('\r') || text.contains('\n')) {
            self.untrack_input_line();
        } else {
            if !self.input_untracked {
                self.input_line.push_str(text);
            }
            self.hist = None;
        }
    }

    fn untrack_input_line(&mut self) {
        self.input_untracked = true;
        self.input_line.clear();
        self.hist = None;
    }

    pub(super) fn history_nav(&mut self, up: bool) -> Vec<u8> {
        if self.input_line.is_empty() || self.input_untracked {
            self.hist = None;
            return if up {
                b"\x1b[A".to_vec()
            } else {
                b"\x1b[B".to_vec()
            };
        }
        let prefix = match &self.hist {
            Some(h) => h.prefix.clone(),
            None => self.input_line.clone(),
        };
        let start = self
            .hist
            .as_ref()
            .map(|h| h.idx as isize)
            .unwrap_or(self.history.len() as isize);
        if up {
            let mut i = start - 1;
            while i >= 0 {
                let cand = &self.history[i as usize];
                if cand.starts_with(&prefix) && cand != &self.input_line {
                    let m = cand.clone();
                    self.hist = Some(HistState {
                        prefix,
                        idx: i as usize,
                    });
                    return self.rewrite_line(&m);
                }
                i -= 1;
            }
            // 尚未进入本地历史导航且无匹配：把 Up 交给远端 shell/应用并放弃影子跟踪，
            // 避免远端换出整条历史命令后本地仍按旧 input_line 长度回退删字。
            if self.hist.is_none() {
                self.untrack_input_line();
                b"\x1b[A".to_vec()
            } else {
                Vec::new()
            }
        } else {
            // 尚未进入历史导航：Down 应交给远端（普通提示符）并放弃影子跟踪
            if self.hist.is_none() {
                self.untrack_input_line();
                return b"\x1b[B".to_vec();
            }
            let mut i = start + 1;
            while (i as usize) < self.history.len() {
                let cand = &self.history[i as usize];
                if cand.starts_with(&prefix) {
                    let m = cand.clone();
                    self.hist = Some(HistState {
                        prefix,
                        idx: i as usize,
                    });
                    return self.rewrite_line(&m);
                }
                i += 1;
            }
            self.hist = None;
            self.rewrite_line(&prefix.clone())
        }
    }

    pub(super) fn rewrite_line(&mut self, text: &str) -> Vec<u8> {
        let mut out = vec![0x05, 0x15];
        out.extend_from_slice(text.as_bytes());
        self.input_line = text.to_string();
        out
    }

    /// 刚敲的这行是不是回显在屏幕上了（光标前的文字以它的前半段以上结尾）。
    ///
    /// 本地历史只该收「在提示符上敲的命令」，而我们并不知道远端此刻是不是提示符——
    /// 能观察到的区别是回显：shell 会把敲的字显示出来，密码提示符（sudo / ssh / `read -s`）
    /// 不会。没回显的输入进了历史，之后前缀匹配按 ↑ 就会把密码明文打回命令行。
    ///
    /// 只要求前一半以上：网络慢、手快时最后几个字的回显可能还在路上。判不准时一律当作
    /// 没回显——少记一条历史的代价远小于泄露一次密码。
    fn input_echoed(&self) -> bool {
        let typed = self.input_line.trim_end();
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        // 光标前的文字：长命令会软折行，往上多带 3 行（软折处没有换行符，硬换行有，去掉）
        let before = screen
            .contents_between(row.saturating_sub(3), 0, row, col)
            .replace('\n', "");
        let before = before.trim_end();
        let mut ends: Vec<usize> = typed.char_indices().map(|(i, _)| i).skip(1).collect();
        ends.push(typed.len());
        let need = ends.len().div_ceil(2).max(1);
        ends[need - 1..]
            .iter()
            .rev()
            .any(|&e| before.ends_with(&typed[..e]))
    }

    pub(super) fn commit_line(&mut self) {
        // 本标签跑过 AI CLI → 此后允许裸 BEL 当通知（见 `Terminal::ai_cli_seen`）。
        if is_ai_cli_command(&self.input_line) {
            self.ai_cli_seen = true;
        }
        let candidate = !self.input_untracked
            && !self.input_line.trim().is_empty()
            // 带换行/控制字符的（未开 bracketed paste 的多行粘贴）不收：之后 ↑ 会把它原样
            // 重发，里面的换行等于替用户按了回车
            && !self.input_line.chars().any(|c| c.is_control());
        if candidate {
            let echoed = if self.scrollback != 0 {
                let saved = self.scrollback;
                self.parser.screen_mut().set_scrollback(0);
                let ok = self.input_echoed();
                self.parser.screen_mut().set_scrollback(saved);
                ok
            } else {
                self.input_echoed()
            };
            if echoed
                && self
                    .history
                    .last()
                    .map(|s| s != &self.input_line)
                    .unwrap_or(true)
            {
                self.history.push(self.input_line.clone());
                if self.history.len() > 500 {
                    self.history.remove(0);
                }
            }
        }
        self.input_line.clear();
        self.hist = None;
        self.input_untracked = false; // 新的一行，重新开始跟踪
    }
}

/// 已知的 AI CLI 可执行名。**只做 basename 精确匹配,不做子串/模糊匹配**——`q`、`amp`
/// 这类短名一旦用子串匹配会命中半数普通命令,把"仅 AI 标签提醒"直接废掉。
///
/// claude 与 codex 是实测过通知行为的:codex 发 OSC 9,Claude Code 只发裸 BEL
/// (`preferredNotifChannel` 在 Linux 上只有 `terminal_bell`)——正是后者让"哪个标签算 AI"
/// 变成必须回答的问题。其余几个是同类工具,按同一形状收录。
const AI_CLI_NAMES: &[&str] = &[
    "claude",
    "claude-code",
    "codex",
    "aider",
    "gemini",
    "cursor-agent",
];

/// 这条命令行是不是在启动一个 AI CLI。
///
/// 只看**解析出来的可执行名**:跳过前置的 `VAR=value` 环境赋值,跳过 `env`/`npx` 之类的
/// 包装器,再按最后一段路径名比对——`/usr/local/bin/claude`、`./claude`、`claude -c`、
/// `FOO=1 npx @anthropic-ai/claude-code` 都该算数。
pub(super) fn is_ai_cli_command(line: &str) -> bool {
    const WRAPPERS: &[&str] = &[
        "env", "command", "exec", "nohup", "npx", "bunx", "pnpx", "uvx", "time",
    ];
    for tok in line.split_whitespace() {
        // 前置环境赋值(`FOO=1 claude`):跳过继续看下一个词。要求 `=` 前非空且不含 `/`,
        // 免得把 `./a=b` 这种路径当成赋值。
        if let Some(eq) = tok.find('=') {
            if eq > 0 && !tok[..eq].contains('/') {
                continue;
            }
        }
        let name = tok.rsplit('/').next().unwrap_or(tok);
        if WRAPPERS.contains(&name) {
            continue;
        }
        // 第一个"既不是赋值也不是包装器"的词就是可执行名,判完即止——后面全是参数,
        // 再往下找会把 `git commit -m "ask claude"` 里的 claude 也算上。
        return AI_CLI_NAMES.contains(&name);
    }
    false
}

#[cfg(test)]
mod ai_cli_tests {
    use super::is_ai_cli_command;

    #[test]
    fn recognises_ai_cli_launches() {
        for line in [
            "claude",
            "claude -c",
            "codex",
            "/usr/local/bin/claude --resume",
            "./codex",
            "FOO=1 BAR=2 claude",
            "npx @anthropic-ai/claude-code",
            "env claude -c",
            "aider --model gpt-4",
        ] {
            assert!(is_ai_cli_command(line), "应识别为 AI CLI:{line:?}");
        }
    }

    /// 参数里出现 AI CLI 的名字不算——否则 `git commit -m "ask claude"` 会把普通标签
    /// 误标成 AI 标签,BEL 噪音又全回来了。
    #[test]
    fn does_not_fire_on_the_name_appearing_as_an_argument() {
        for line in [
            "",
            "ls",
            "git commit -m \"ask claude\"",
            "echo codex",
            "vim claude.py",
            "grep claude *.log",
            "which claude",
        ] {
            assert!(!is_ai_cli_command(line), "不该识别为 AI CLI:{line:?}");
        }
    }
}

// ——— 「复制 / 剪切」事件到底是哪个键触发的 ———
//
// egui-winit 把快捷键归并成 `Event::Copy` / `Event::Cut` 再交给我们，原始按键不再下发。
// 多数平台上它们只对应 Ctrl+C / Ctrl+X；但在 **Windows** 上，Ctrl+Insert 也算复制、
// Shift+Delete 也算剪切（`egui-winit` 的 `is_copy_command` / `is_cut_command`）。终端里
// Ctrl+C 是中断：不分辨的话，用户按 Ctrl+Insert 想复制，实际打断了正在跑的命令。
// 事件里没有按键信息，只能问系统这个键此刻是不是按着的。

const VK_INSERT: u16 = 45;
const VK_DELETE: u16 = 46;

#[cfg(windows)]
fn physical_key_down(vk: u16) -> bool {
    // 最高位 = 此刻按着。只读查询，没有任何前置条件。
    let state =
        unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(vk as i32) };
    (state as u16) & 0x8000 != 0
}

#[cfg(not(windows))]
fn physical_key_down(_vk: u16) -> bool {
    false
}

/// 收到 `Event::Copy`：是复制选区（true），还是把 Ctrl+C 当中断发给远端（false）。
/// macOS 上复制是 Cmd+C，与 Ctrl+C 无关；其它平台 Ctrl+Shift+C 是复制；
/// Windows 上 Ctrl+Insert 也是复制。
fn copy_event_copies(macos: bool, shift: bool, insert_down: bool) -> bool {
    macos || shift || insert_down
}

/// 收到 `Event::Cut` 时要发给远端的字节。终端里没有「剪切」：Ctrl+X 照发 0x18；
/// Windows 上由 Shift+Delete 触发的那次按原样发 Shift+Delete（`CSI 3;2~`）；
/// Ctrl+Shift+X 和 macOS 的 Cmd+X 不发。
fn cut_event_bytes(macos: bool, shift: bool, delete_down: bool) -> &'static [u8] {
    if delete_down {
        b"\x1b[3;2~"
    } else if macos || shift {
        b""
    } else {
        b"\x18"
    }
}

#[cfg(test)]
mod copy_cut_tests {
    use super::{copy_event_copies, cut_event_bytes};

    /// Windows 上 Ctrl+Insert 触发的「复制」必须是复制，不能当成 Ctrl+C 去打断远端的命令。
    #[test]
    fn ctrl_insert_copies_instead_of_interrupting() {
        assert!(copy_event_copies(false, false, true), "Ctrl+Insert");
        assert!(!copy_event_copies(false, false, false), "Ctrl+C 仍是中断");
        assert!(copy_event_copies(false, true, false), "Ctrl+Shift+C");
        assert!(copy_event_copies(true, false, false), "macOS Cmd+C");
    }

    #[test]
    fn shift_delete_is_sent_as_itself() {
        assert_eq!(cut_event_bytes(false, true, true), b"\x1b[3;2~", "Shift+Delete");
        assert_eq!(cut_event_bytes(false, false, false), b"\x18", "Ctrl+X");
        assert_eq!(cut_event_bytes(false, true, false), b"", "Ctrl+Shift+X");
        assert_eq!(cut_event_bytes(true, false, false), b"", "macOS Cmd+X");
    }
}
