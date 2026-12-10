use crate::term::BufWrite as _;
use unicode_width::UnicodeWidthChar as _;

const MODE_APPLICATION_KEYPAD: u16 = 0b0000_0000_0001;
const MODE_APPLICATION_CURSOR: u16 = 0b0000_0000_0010;
const MODE_HIDE_CURSOR: u16 = 0b0000_0000_0100;
const MODE_ALTERNATE_SCREEN: u16 = 0b0000_0000_1000;
const MODE_BRACKETED_PASTE: u16 = 0b0000_0001_0000;
/// DECAWM 关闭时置位：行末不再自动折行，改为覆盖末列（xterm `CSI ? 7 l`）。
const MODE_NO_AUTOWRAP: u16 = 0b0000_0010_0000;
/// 焦点上报开启时置位（xterm `CSI ? 1004 h`）。
const MODE_FOCUS_REPORTING: u16 = 0b0000_0100_0000;
/// 备用屏滚轮模拟方向键关闭时置位（xterm `CSI ? 1007 l`；默认开启）。
const MODE_NO_ALTERNATE_SCROLL: u16 = 0b0000_1000_0000;
/// ishell 补丁：DEC 私有模式 `?2027h`（Unicode grapheme clustering）。默认关闭以严格匹配 POSIX `wcwidth()`，
/// 避免与 readline/zsh/tmux/vim 发生光标宽度错位；远端显式开启 `?2027h` 后才启用 ZWJ/肤色/VS16 合并。
const MODE_GRAPHEME_CLUSTERING: u16 = 0b0001_0000_0000;

/// Cursor style configured via `DECSCUSR` (`CSI Ps SP q`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Default)]
pub enum CursorShape {
    /// Terminal default cursor style (`Ps = 0`).
    #[default]
    Default,
    /// Blinking block cursor (`Ps = 1`).
    BlinkingBlock,
    /// Steady block cursor (`Ps = 2`).
    SteadyBlock,
    /// Blinking underline cursor (`Ps = 3`).
    BlinkingUnderline,
    /// Steady underline cursor (`Ps = 4`).
    SteadyUnderline,
    /// Blinking vertical bar cursor (`Ps = 5`).
    BlinkingBar,
    /// Steady vertical bar cursor (`Ps = 6`).
    SteadyBar,
}

/// The xterm mouse handling mode currently in use.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Default)]
pub enum MouseProtocolMode {
    /// Mouse handling is disabled.
    #[default]
    None,

    /// Mouse button events should be reported on button press. Also known as
    /// X10 mouse mode.
    Press,

    /// Mouse button events should be reported on button press and release.
    /// Also known as VT200 mouse mode.
    PressRelease,

    // Highlight,
    /// Mouse button events should be reported on button press and release, as
    /// well as when the mouse moves between cells while a button is held
    /// down.
    ButtonMotion,

    /// Mouse button events should be reported on button press and release,
    /// and mouse motion events should be reported when the mouse moves
    /// between cells regardless of whether a button is held down or not.
    AnyMotion,
    // DecLocator,
}

/// The encoding to use for the enabled [`MouseProtocolMode`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Default)]
pub enum MouseProtocolEncoding {
    /// Default single-printable-byte encoding.
    #[default]
    Default,

    /// UTF-8-based encoding.
    Utf8,

    /// SGR-like encoding.
    Sgr,
    // Urxvt,
}

/// Represents the overall terminal state.
#[derive(Clone, Debug)]
pub struct Screen {
    grid: crate::grid::Grid,
    alternate_grid: crate::grid::Grid,

    attrs: crate::attrs::Attrs,

    modes: u16,
    mouse_protocol_mode: MouseProtocolMode,
    mouse_protocol_encoding: MouseProtocolEncoding,
    cursor_shape: CursorShape,
    last_printed: Option<char>,
    g0_acs: bool,
    g1_acs: bool,
    use_g1: bool,
    /// ishell 补丁：清回滚 / RIS 完整重置的单调代数（ED 3 / ESC c），供宿主清空全部选区与 OSC 8 链接。
    reset_gen: u64,
    /// ishell 补丁：主屏整屏擦除（独立 ED 2，如 bash Ctrl-L）的单调代数，仅清除可见视口内的选区与链接，保留回滚历史。
    screen_erase_gen: u64,
}

impl Screen {
    pub(crate) fn new(
        size: crate::grid::Size,
        scrollback_len: usize,
    ) -> Self {
        let mut grid = crate::grid::Grid::new(size, scrollback_len);
        grid.allocate_rows();
        Self {
            grid,
            alternate_grid: crate::grid::Grid::new(size, 0),

            attrs: crate::attrs::Attrs::default(),

            modes: 0,
            mouse_protocol_mode: MouseProtocolMode::default(),
            mouse_protocol_encoding: MouseProtocolEncoding::default(),
            cursor_shape: CursorShape::default(),
            last_printed: None,
            g0_acs: false,
            g1_acs: false,
            use_g1: false,
            reset_gen: 0,
            screen_erase_gen: 0,
        }
    }

    /// ishell 补丁：清回滚 / RIS 完整重置单调递增代数。
    #[must_use]
    pub fn reset_gen(&self) -> u64 {
        self.reset_gen
    }

    /// ishell 补丁：主屏独立 ED 2 整屏擦除的单调递增代数。
    #[must_use]
    pub fn screen_erase_gen(&self) -> u64 {
        self.screen_erase_gen
    }

    /// Resizes the terminal.
    pub fn set_size(&mut self, rows: u16, cols: u16) {
        self.grid.set_size(crate::grid::Size { rows, cols });
        self.alternate_grid
            .set_size(crate::grid::Size { rows, cols });
    }

    /// Returns the current size of the terminal.
    ///
    /// The return value will be (rows, cols).
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        let size = self.grid().size();
        (size.rows, size.cols)
    }

    /// Scrolls to the given position in the scrollback.
    ///
    /// This position indicates the offset from the top of the screen, and
    /// should be `0` to put the normal screen in view.
    ///
    /// This affects the return values of methods called on the screen: for
    /// instance, `screen.cell(0, 0)` will return the top left corner of the
    /// screen after taking the scrollback offset into account.
    ///
    /// The value given will be clamped to the actual size of the scrollback.
    pub fn set_scrollback(&mut self, rows: usize) {
        self.grid_mut().set_scrollback(rows);
    }

    /// Returns the current position in the scrollback.
    ///
    /// This position indicates the offset from the top of the screen, and is
    /// `0` when the normal screen is in view.
    #[must_use]
    pub fn scrollback(&self) -> usize {
        self.grid().scrollback()
    }

    /// ishell 补丁：当前保留的历史行数（达到 scrollback 上限后封顶）。
    #[must_use]
    pub fn scrollback_rows(&self) -> usize {
        self.grid().scrollback_rows()
    }

    /// ishell 补丁：累计推入过的历史总行数（单调递增，修剪不减）。
    /// 「历史绝对坐标」锚定内容用：abs = scrollback_total - scrollback() + view_row。
    #[must_use]
    pub fn scrollback_total(&self) -> usize {
        self.grid().scrollback_total()
    }

    /// Returns the text contents of the terminal.
    ///
    /// This will not include any formatting information, and will be in plain
    /// text format.
    #[must_use]
    pub fn contents(&self) -> String {
        let mut contents = String::new();
        self.write_contents(&mut contents);
        contents
    }

    fn write_contents(&self, contents: &mut String) {
        self.grid().write_contents(contents);
    }

    /// Returns the text contents of the terminal by row, restricted to the
    /// given subset of columns.
    ///
    /// This will not include any formatting information, and will be in plain
    /// text format.
    ///
    /// Newlines will not be included.
    pub fn rows(
        &self,
        start: u16,
        width: u16,
    ) -> impl Iterator<Item = String> + '_ {
        self.grid().visible_rows().map(move |row| {
            let mut contents = String::new();
            row.write_contents(&mut contents, start, width, false);
            contents
        })
    }

    /// Returns the text contents of the terminal logically between two cells.
    /// This will include the remainder of the starting row after `start_col`,
    /// followed by the entire contents of the rows between `start_row` and
    /// `end_row`, followed by the beginning of the `end_row` up until
    /// `end_col`. This is useful for things like determining the contents of
    /// a clipboard selection.
    #[must_use]
    pub fn contents_between(
        &self,
        start_row: u16,
        start_col: u16,
        end_row: u16,
        end_col: u16,
    ) -> String {
        match start_row.cmp(&end_row) {
            std::cmp::Ordering::Less => {
                let (_, cols) = self.size();
                let mut contents = String::new();
                for (i, row) in self
                    .grid()
                    .visible_rows()
                    .enumerate()
                    .skip(usize::from(start_row))
                    .take(usize::from(end_row) - usize::from(start_row) + 1)
                {
                    if i == usize::from(start_row) {
                        row.write_contents(
                            &mut contents,
                            start_col,
                            cols - start_col,
                            false,
                        );
                        if !row.wrapped() {
                            contents.push('\n');
                        }
                    } else if i == usize::from(end_row) {
                        row.write_contents(&mut contents, 0, end_col, false);
                    } else {
                        row.write_contents(&mut contents, 0, cols, false);
                        if !row.wrapped() {
                            contents.push('\n');
                        }
                    }
                }
                contents
            }
            std::cmp::Ordering::Equal => {
                if start_col < end_col {
                    self.rows(start_col, end_col - start_col)
                        .nth(usize::from(start_row))
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            }
            std::cmp::Ordering::Greater => String::new(),
        }
    }

    /// Return escape codes sufficient to reproduce the entire contents of the
    /// current terminal state. This is a convenience wrapper around
    /// [`contents_formatted`](Self::contents_formatted) and
    /// [`input_mode_formatted`](Self::input_mode_formatted).
    #[must_use]
    pub fn state_formatted(&self) -> Vec<u8> {
        let mut contents = vec![];
        self.write_contents_formatted(&mut contents);
        self.write_input_mode_formatted(&mut contents);
        contents
    }

    /// Return escape codes sufficient to turn the terminal state of the
    /// screen `prev` into the current terminal state. This is a convenience
    /// wrapper around [`contents_diff`](Self::contents_diff) and
    /// [`input_mode_diff`](Self::input_mode_diff).
    #[must_use]
    pub fn state_diff(&self, prev: &Self) -> Vec<u8> {
        let mut contents = vec![];
        self.write_contents_diff(&mut contents, prev);
        self.write_input_mode_diff(&mut contents, prev);
        contents
    }

    /// Returns the formatted visible contents of the terminal.
    ///
    /// Formatting information will be included inline as terminal escape
    /// codes. The result will be suitable for feeding directly to a raw
    /// terminal parser, and will result in the same visual output.
    #[must_use]
    pub fn contents_formatted(&self) -> Vec<u8> {
        let mut contents = vec![];
        self.write_contents_formatted(&mut contents);
        contents
    }

    fn write_contents_formatted(&self, contents: &mut Vec<u8>) {
        crate::term::HideCursor::new(self.hide_cursor()).write_buf(contents);
        let prev_attrs = self.grid().write_contents_formatted(contents);
        self.attrs.write_escape_code_diff(contents, &prev_attrs);
    }

    /// Returns the formatted visible contents of the terminal by row,
    /// restricted to the given subset of columns.
    ///
    /// Formatting information will be included inline as terminal escape
    /// codes. The result will be suitable for feeding directly to a raw
    /// terminal parser, and will result in the same visual output.
    ///
    /// You are responsible for positioning the cursor before printing each
    /// row, and the final cursor position after displaying each row is
    /// unspecified.
    // the unwraps in this method shouldn't be reachable
    #[allow(clippy::missing_panics_doc)]
    pub fn rows_formatted(
        &self,
        start: u16,
        width: u16,
    ) -> impl Iterator<Item = Vec<u8>> + '_ {
        let mut wrapping = false;
        self.grid().visible_rows().enumerate().map(move |(i, row)| {
            // number of rows in a grid is stored in a u16 (see Size), so
            // visible_rows can never return enough rows to overflow here
            let i = i.try_into().unwrap();
            let mut contents = vec![];
            row.write_contents_formatted(
                &mut contents,
                start,
                width,
                i,
                wrapping,
                None,
                None,
            );
            if start == 0 && width == self.grid.size().cols {
                wrapping = row.wrapped();
            }
            contents
        })
    }

    /// Returns a terminal byte stream sufficient to turn the visible contents
    /// of the screen described by `prev` into the visible contents of the
    /// screen described by `self`.
    ///
    /// The result of rendering `prev.contents_formatted()` followed by
    /// `self.contents_diff(prev)` should be equivalent to the result of
    /// rendering `self.contents_formatted()`. This is primarily useful when
    /// you already have a terminal parser whose state is described by `prev`,
    /// since the diff will likely require less memory and cause less
    /// flickering than redrawing the entire screen contents.
    #[must_use]
    pub fn contents_diff(&self, prev: &Self) -> Vec<u8> {
        let mut contents = vec![];
        self.write_contents_diff(&mut contents, prev);
        contents
    }

    fn write_contents_diff(&self, contents: &mut Vec<u8>, prev: &Self) {
        if self.hide_cursor() != prev.hide_cursor() {
            crate::term::HideCursor::new(self.hide_cursor())
                .write_buf(contents);
        }
        let prev_attrs = self.grid().write_contents_diff(
            contents,
            prev.grid(),
            prev.attrs,
        );
        self.attrs.write_escape_code_diff(contents, &prev_attrs);
    }

    /// Returns a sequence of terminal byte streams sufficient to turn the
    /// visible contents of the subset of each row from `prev` (as described
    /// by `start` and `width`) into the visible contents of the corresponding
    /// row subset in `self`.
    ///
    /// You are responsible for positioning the cursor before printing each
    /// row, and the final cursor position after displaying each row is
    /// unspecified.
    // the unwraps in this method shouldn't be reachable
    #[allow(clippy::missing_panics_doc)]
    pub fn rows_diff<'a>(
        &'a self,
        prev: &'a Self,
        start: u16,
        width: u16,
    ) -> impl Iterator<Item = Vec<u8>> + 'a {
        self.grid()
            .visible_rows()
            .zip(prev.grid().visible_rows())
            .enumerate()
            .map(move |(i, (row, prev_row))| {
                // number of rows in a grid is stored in a u16 (see Size), so
                // visible_rows can never return enough rows to overflow here
                let i = i.try_into().unwrap();
                let mut contents = vec![];
                row.write_contents_diff(
                    &mut contents,
                    prev_row,
                    start,
                    width,
                    i,
                    false,
                    false,
                    crate::grid::Pos { row: i, col: start },
                    crate::attrs::Attrs::default(),
                );
                contents
            })
    }

    /// Returns terminal escape sequences sufficient to set the current
    /// terminal's input modes.
    ///
    /// Supported modes are:
    /// * application keypad
    /// * application cursor
    /// * bracketed paste
    /// * xterm mouse support
    #[must_use]
    pub fn input_mode_formatted(&self) -> Vec<u8> {
        let mut contents = vec![];
        self.write_input_mode_formatted(&mut contents);
        contents
    }

    fn write_input_mode_formatted(&self, contents: &mut Vec<u8>) {
        crate::term::ApplicationKeypad::new(
            self.mode(MODE_APPLICATION_KEYPAD),
        )
        .write_buf(contents);
        crate::term::ApplicationCursor::new(
            self.mode(MODE_APPLICATION_CURSOR),
        )
        .write_buf(contents);
        crate::term::BracketedPaste::new(self.mode(MODE_BRACKETED_PASTE))
            .write_buf(contents);
        crate::term::MouseProtocolMode::new(
            self.mouse_protocol_mode,
            MouseProtocolMode::None,
        )
        .write_buf(contents);
        crate::term::MouseProtocolEncoding::new(
            self.mouse_protocol_encoding,
            MouseProtocolEncoding::Default,
        )
        .write_buf(contents);
    }

    /// Returns terminal escape sequences sufficient to change the previous
    /// terminal's input modes to the input modes enabled in the current
    /// terminal.
    #[must_use]
    pub fn input_mode_diff(&self, prev: &Self) -> Vec<u8> {
        let mut contents = vec![];
        self.write_input_mode_diff(&mut contents, prev);
        contents
    }

    fn write_input_mode_diff(&self, contents: &mut Vec<u8>, prev: &Self) {
        if self.mode(MODE_APPLICATION_KEYPAD)
            != prev.mode(MODE_APPLICATION_KEYPAD)
        {
            crate::term::ApplicationKeypad::new(
                self.mode(MODE_APPLICATION_KEYPAD),
            )
            .write_buf(contents);
        }
        if self.mode(MODE_APPLICATION_CURSOR)
            != prev.mode(MODE_APPLICATION_CURSOR)
        {
            crate::term::ApplicationCursor::new(
                self.mode(MODE_APPLICATION_CURSOR),
            )
            .write_buf(contents);
        }
        if self.mode(MODE_BRACKETED_PASTE) != prev.mode(MODE_BRACKETED_PASTE)
        {
            crate::term::BracketedPaste::new(self.mode(MODE_BRACKETED_PASTE))
                .write_buf(contents);
        }
        crate::term::MouseProtocolMode::new(
            self.mouse_protocol_mode,
            prev.mouse_protocol_mode,
        )
        .write_buf(contents);
        crate::term::MouseProtocolEncoding::new(
            self.mouse_protocol_encoding,
            prev.mouse_protocol_encoding,
        )
        .write_buf(contents);
    }

    /// Returns terminal escape sequences sufficient to set the current
    /// terminal's drawing attributes.
    ///
    /// Supported drawing attributes are:
    /// * fgcolor
    /// * bgcolor
    /// * bold
    /// * dim
    /// * italic
    /// * underline
    /// * inverse
    ///
    /// This is not typically necessary, since
    /// [`contents_formatted`](Self::contents_formatted) will leave
    /// the current active drawing attributes in the correct state, but this
    /// can be useful in the case of drawing additional things on top of a
    /// terminal output, since you will need to restore the terminal state
    /// without the terminal contents necessarily being the same.
    #[must_use]
    pub fn attributes_formatted(&self) -> Vec<u8> {
        let mut contents = vec![];
        self.write_attributes_formatted(&mut contents);
        contents
    }

    fn write_attributes_formatted(&self, contents: &mut Vec<u8>) {
        crate::term::ClearAttrs.write_buf(contents);
        self.attrs.write_escape_code_diff(
            contents,
            &crate::attrs::Attrs::default(),
        );
    }

    /// Returns the current cursor position of the terminal.
    ///
    /// The return value will be (row, col).
    #[must_use]
    pub fn cursor_position(&self) -> (u16, u16) {
        let pos = self.grid().pos();
        (pos.row, pos.col)
    }

    /// Returns terminal escape sequences sufficient to set the current
    /// cursor state of the terminal.
    ///
    /// This is not typically necessary, since
    /// [`contents_formatted`](Self::contents_formatted) will leave
    /// the cursor in the correct state, but this can be useful in the case of
    /// drawing additional things on top of a terminal output, since you will
    /// need to restore the terminal state without the terminal contents
    /// necessarily being the same.
    ///
    /// Note that the bytes returned by this function may alter the active
    /// drawing attributes, because it may require redrawing existing cells in
    /// order to position the cursor correctly (for instance, in the case
    /// where the cursor is past the end of a row). Therefore, you should
    /// ensure to reset the active drawing attributes if necessary after
    /// processing this data, for instance by using
    /// [`attributes_formatted`](Self::attributes_formatted).
    #[must_use]
    pub fn cursor_state_formatted(&self) -> Vec<u8> {
        let mut contents = vec![];
        self.write_cursor_state_formatted(&mut contents);
        contents
    }

    fn write_cursor_state_formatted(&self, contents: &mut Vec<u8>) {
        crate::term::HideCursor::new(self.hide_cursor()).write_buf(contents);
        self.grid()
            .write_cursor_position_formatted(contents, None, None);

        // we don't just call write_attributes_formatted here, because that
        // would still be confusing - consider the case where the user sets
        // their own unrelated drawing attributes (on a different parser
        // instance) and then calls cursor_state_formatted. just documenting
        // it and letting the user handle it on their own is more
        // straightforward.
    }

    /// Returns the [`Cell`](crate::Cell) object at the given location in the
    /// terminal, if it exists.
    #[must_use]
    pub fn cell(&self, row: u16, col: u16) -> Option<&crate::Cell> {
        self.grid().visible_cell(crate::grid::Pos { row, col })
    }

    /// Returns whether the text in row `row` should wrap to the next line.
    #[must_use]
    pub fn row_wrapped(&self, row: u16) -> bool {
        self.grid()
            .visible_row(row)
            .is_some_and(crate::row::Row::wrapped)
    }

    /// Returns whether the alternate screen is currently in use.
    #[must_use]
    pub fn alternate_screen(&self) -> bool {
        self.mode(MODE_ALTERNATE_SCREEN)
    }

    /// Returns whether the terminal should be in application keypad mode.
    #[must_use]
    pub fn application_keypad(&self) -> bool {
        self.mode(MODE_APPLICATION_KEYPAD)
    }

    /// Returns whether the terminal should be in application cursor mode.
    #[must_use]
    pub fn application_cursor(&self) -> bool {
        self.mode(MODE_APPLICATION_CURSOR)
    }

    /// Returns whether the terminal should be in hide cursor mode.
    #[must_use]
    pub fn hide_cursor(&self) -> bool {
        self.mode(MODE_HIDE_CURSOR)
    }

    /// Returns whether the terminal should be in bracketed paste mode.
    #[must_use]
    pub fn bracketed_paste(&self) -> bool {
        self.mode(MODE_BRACKETED_PASTE)
    }

    /// Returns the currently active [`MouseProtocolMode`].
    #[must_use]
    pub fn mouse_protocol_mode(&self) -> MouseProtocolMode {
        self.mouse_protocol_mode
    }

    /// Returns the currently active [`MouseProtocolEncoding`].
    #[must_use]
    pub fn mouse_protocol_encoding(&self) -> MouseProtocolEncoding {
        self.mouse_protocol_encoding
    }

    /// Returns the currently active foreground color.
    #[must_use]
    pub fn fgcolor(&self) -> crate::Color {
        self.attrs.fgcolor
    }

    /// Returns the currently active background color.
    #[must_use]
    pub fn bgcolor(&self) -> crate::Color {
        self.attrs.bgcolor
    }

    /// Returns whether newly drawn text should be rendered with the bold text
    /// attribute.
    #[must_use]
    pub fn bold(&self) -> bool {
        self.attrs.bold()
    }

    /// Returns whether newly drawn text should be rendered with the dim text
    /// attribute.
    #[must_use]
    pub fn dim(&self) -> bool {
        self.attrs.dim()
    }

    /// Returns whether newly drawn text should be rendered with the italic
    /// text attribute.
    #[must_use]
    pub fn italic(&self) -> bool {
        self.attrs.italic()
    }

    /// Returns whether newly drawn text should be rendered with the
    /// underlined text attribute.
    #[must_use]
    pub fn underline(&self) -> bool {
        self.attrs.underline()
    }

    /// Returns whether newly drawn text should be rendered with the inverse
    /// text attribute.
    #[must_use]
    pub fn inverse(&self) -> bool {
        self.attrs.inverse()
    }

    /// Returns whether newly drawn text should blink.
    #[must_use]
    pub fn blink(&self) -> bool {
        self.attrs.blink()
    }

    /// Returns whether newly drawn text should be rendered struck through.
    #[must_use]
    pub fn strikethrough(&self) -> bool {
        self.attrs.strikethrough()
    }

    /// Returns whether newly drawn text should use a double underline.
    #[must_use]
    pub fn double_underline(&self) -> bool {
        self.attrs.double_underline()
    }

    /// Returns whether newly drawn text should use a curly underline.
    #[must_use]
    pub fn curly_underline(&self) -> bool {
        self.attrs.curly_underline()
    }

    /// Returns whether newly drawn text is concealed (SGR 8).
    #[must_use]
    pub fn hidden(&self) -> bool {
        self.attrs.hidden()
    }

    /// Returns whether newly drawn text has an overline (SGR 53).
    #[must_use]
    pub fn overline(&self) -> bool {
        self.attrs.overline()
    }

    /// Returns whether focus-in/focus-out reporting (`CSI ? 1004 h`) is enabled.
    #[must_use]
    pub fn focus_reporting(&self) -> bool {
        self.mode(MODE_FOCUS_REPORTING)
    }

    /// Returns whether alternate-screen wheel-to-arrow scrolling (`CSI ? 1007`) is enabled.
    #[must_use]
    pub fn alternate_scroll(&self) -> bool {
        !self.mode(MODE_NO_ALTERNATE_SCROLL)
    }

    /// Returns whether auto-wrap (`DECAWM`, `CSI ? 7`) is enabled.
    #[must_use]
    pub fn autowrap(&self) -> bool {
        !self.mode(MODE_NO_AUTOWRAP)
    }

    /// Returns whether Unicode grapheme clustering (`CSI ? 2027 h`) is enabled.
    #[must_use]
    pub fn grapheme_clustering(&self) -> bool {
        self.mode(MODE_GRAPHEME_CLUSTERING)
    }

    /// Returns the currently active `DECSCUSR` cursor shape.
    #[must_use]
    pub fn cursor_shape(&self) -> CursorShape {
        self.cursor_shape
    }

    /// Returns the active scrolling region `(top, bottom)` (0-based inclusive).
    #[must_use]
    pub fn scroll_region(&self) -> (u16, u16) {
        self.grid().scroll_region()
    }

    /// Returns whether `DECOM` origin mode (`CSI ? 6 h`) is enabled on the active grid.
    #[must_use]
    pub fn origin_mode(&self) -> bool {
        self.grid().origin_mode()
    }

    /// Returns the active grid's BCE erase attributes (background color only).
    fn bce_attrs(&self) -> crate::attrs::Attrs {
        self.attrs.bce()
    }

    pub(crate) fn grid(&self) -> &crate::grid::Grid {
        if self.mode(MODE_ALTERNATE_SCREEN) {
            &self.alternate_grid
        } else {
            &self.grid
        }
    }

    fn grid_mut(&mut self) -> &mut crate::grid::Grid {
        if self.mode(MODE_ALTERNATE_SCREEN) {
            &mut self.alternate_grid
        } else {
            &mut self.grid
        }
    }

    fn enter_alternate_grid(&mut self) {
        self.grid_mut().set_scrollback(0);
        self.set_mode(MODE_ALTERNATE_SCREEN);
        self.alternate_grid.allocate_rows();
    }

    fn exit_alternate_grid(&mut self) {
        self.clear_mode(MODE_ALTERNATE_SCREEN);
    }

    fn save_cursor(&mut self) {
        let attrs = self.attrs;
        let no_autowrap = self.mode(MODE_NO_AUTOWRAP);
        let charset = (self.g0_acs, self.g1_acs, self.use_g1);
        self.grid_mut().save_cursor(attrs, no_autowrap, charset);
    }

    fn restore_cursor(&mut self) {
        let (attrs, no_autowrap, (g0, g1, use_g1)) =
            self.grid_mut().restore_cursor();
        self.attrs = attrs;
        if no_autowrap {
            self.set_mode(MODE_NO_AUTOWRAP);
        } else {
            self.clear_mode(MODE_NO_AUTOWRAP);
        self.clear_mode(MODE_GRAPHEME_CLUSTERING);
        }
        self.g0_acs = g0;
        self.g1_acs = g1;
        self.use_g1 = use_g1;
    }

    fn set_mode(&mut self, mode: u16) {
        self.modes |= mode;
    }

    fn clear_mode(&mut self, mode: u16) {
        self.modes &= !mode;
    }

    fn mode(&self, mode: u16) -> bool {
        self.modes & mode != 0
    }

    fn set_mouse_mode(&mut self, mode: MouseProtocolMode) {
        self.mouse_protocol_mode = mode;
    }

    fn clear_mouse_mode(&mut self, mode: MouseProtocolMode) {
        if self.mouse_protocol_mode == mode {
            self.mouse_protocol_mode = MouseProtocolMode::default();
        }
    }

    fn set_mouse_encoding(&mut self, encoding: MouseProtocolEncoding) {
        self.mouse_protocol_encoding = encoding;
    }

    fn clear_mouse_encoding(&mut self, encoding: MouseProtocolEncoding) {
        if self.mouse_protocol_encoding == encoding {
            self.mouse_protocol_encoding = MouseProtocolEncoding::default();
        }
    }
}

impl Screen {
    pub(crate) fn text(&mut self, c: char) {
        let acs = if self.use_g1 { self.g1_acs } else { self.g0_acs };
        let c = if acs { map_dec_special_graphics(c) } else { c };
        let pos = self.grid().pos();
        let size = self.grid().size();
        let attrs = self.attrs;
        let bce = self.bce_attrs();

        let width = c.width();
        if width.is_none() && (u32::from(c)) < 256 {
            // don't even try to draw control characters
            return;
        }
        // 仅在远端显式开启 DEC 私有模式 `?2027h`（grapheme clustering）时合并 Emoji ZWJ / 肤色修饰符，
        // 默认关闭以与 POSIX wcwidth() 严格一致（不引起 readline/zsh/tmux 光标错位）；
        // 且仅允许 Emoji / Pictographic 参与 ZWJ 合并，避免误合并天城文/阿拉伯文等正常脚本的 ZWJ。
        let grapheme = self.mode(MODE_GRAPHEME_CLUSTERING);
        let is_skin_tone = grapheme && ('\u{1F3FB}'..='\u{1F3FF}').contains(&c);
        let is_zwj_cont = grapheme
            && is_emoji_zwj_part(c)
            && self.prev_cell_ends_with_emoji_zwj(pos);
        if pos.col > 0 && (is_skin_tone || is_zwj_cont) {
            if let Some(prev_col) = self.prev_cell_col(pos) {
                if let Some(prev_cell) = self.grid_mut().drawing_cell_mut(
                    crate::grid::Pos {
                        row: pos.row,
                        col: prev_col,
                    },
                ) {
                    if (is_skin_tone && prev_cell.has_contents()) || is_zwj_cont {
                        if prev_cell.append(c) {
                            return;
                        }
                    }
                }
            }
        }
        let width: u16 = width
            .unwrap_or(1)
            .try_into()
            // width() can only return 0, 1, or 2
            .unwrap();
        if width > size.cols {
            return;
        }
        if width > 0 {
            self.last_printed = Some(c);
        }

        let mut wrap = false;
        if pos.col > size.cols - width {
            if self.mode(MODE_NO_AUTOWRAP) {
                // DECAWM off：挤在末列覆盖，不换行
                self.grid_mut().col_set(size.cols - width);
            } else {
                let last_cell = self
                    .grid()
                    .drawing_cell(crate::grid::Pos {
                        row: pos.row,
                        col: size.cols - 1,
                    })
                    .unwrap();
                // ishell 补丁：宽字符因为行尾只剩一格而被推到下一行，同样是自动折行
                //（末格是空的，原判据因此不认）。不标记的话，这一行会被当成硬换行：复制中文
                // 长行在这里多出一个换行，查找与缩放重排也把它当成两行。
                let pushed_wide = width == 2 && pos.col == size.cols - 1;
                if last_cell.has_contents()
                    || last_cell.is_wide_continuation()
                    || pushed_wide
                {
                    wrap = true;
                }
                if pushed_wide {
                    // Clear stale contents in the skipped last column before wrapping.
                    if let Some(row) = self.grid_mut().drawing_row_mut(pos.row)
                    {
                        row.erase(size.cols - 1, bce);
                    }
                }
            }
        }
        self.grid_mut().col_wrap(width, wrap, bce);
        let pos = self.grid().pos();

        if width == 0 {
            if pos.col > 0 {
                let prev_col = if self
                    .grid()
                    .drawing_cell(crate::grid::Pos {
                        row: pos.row,
                        col: pos.col - 1,
                    })
                    .is_some_and(crate::Cell::is_wide_continuation)
                {
                    pos.col - 2
                } else {
                    pos.col - 1
                };
                let should_upgrade_wide = grapheme
                    && c == '\u{FE0F}'
                    && pos.col < size.cols
                    && self
                        .grid()
                        .drawing_cell(crate::grid::Pos {
                            row: pos.row,
                            col: prev_col,
                        })
                        .is_some_and(|cell| {
                            !cell.is_wide()
                                && is_emoji_presentation_upgrade(cell.contents())
                        });
                if let Some(prev_cell) = self.grid_mut().drawing_cell_mut(
                    crate::grid::Pos {
                        row: pos.row,
                        col: prev_col,
                    },
                ) {
                    prev_cell.append(c);
                    if should_upgrade_wide {
                        prev_cell.set_wide(true);
                    }
                }
                if should_upgrade_wide {
                    let cont_attrs = *self
                        .grid()
                        .drawing_cell(crate::grid::Pos {
                            row: pos.row,
                            col: prev_col,
                        })
                        .unwrap()
                        .attrs();
                    if let Some(row) = self.grid_mut().drawing_row_mut(pos.row)
                    {
                        row.clear_wide(pos.col);
                        if let Some(cont) = row.get_mut(pos.col) {
                            cont.clear(cont_attrs);
                            cont.set_wide_continuation(true);
                        }
                    }
                    self.grid_mut().col_inc(1);
                }
            } else if pos.row > 0 {
                let prev_row = self
                    .grid()
                    .drawing_row(pos.row - 1)
                    .unwrap();
                if prev_row.wrapped() {
                    let mut prev_cell = self
                        .grid_mut()
                        .drawing_cell_mut(crate::grid::Pos {
                            row: pos.row - 1,
                            col: size.cols - 1,
                        })
                        .unwrap();
                    if prev_cell.is_wide_continuation() && size.cols >= 2 {
                        prev_cell = self
                            .grid_mut()
                            .drawing_cell_mut(crate::grid::Pos {
                                row: pos.row - 1,
                                col: size.cols - 2,
                            })
                            .unwrap();
                    }
                    prev_cell.append(c);
                }
            }
        } else {
            if self
                .grid()
                .drawing_cell(pos)
                .unwrap()
                .is_wide_continuation()
            {
                let prev_cell = self
                    .grid_mut()
                    .drawing_cell_mut(crate::grid::Pos {
                        row: pos.row,
                        col: pos.col - 1,
                    })
                    .unwrap();
                let old_attrs = *prev_cell.attrs();
                prev_cell.clear(old_attrs);
            }

            if self.grid().drawing_cell(pos).unwrap().is_wide() {
                let next_cell = self
                    .grid_mut()
                    .drawing_cell_mut(crate::grid::Pos {
                        row: pos.row,
                        col: pos.col + 1,
                    })
                    .unwrap();
                let old_attrs = *next_cell.attrs();
                next_cell.set(' ', old_attrs);
            }

            let cell = self.grid_mut().drawing_cell_mut(pos).unwrap();
            cell.set(c, attrs);
            self.grid_mut().col_inc(1);
            if width > 1 {
                let pos = self.grid().pos();
                if self.grid().drawing_cell(pos).unwrap().is_wide() {
                    let next_next_pos = crate::grid::Pos {
                        row: pos.row,
                        col: pos.col + 1,
                    };
                    let next_next_cell =
                        self.grid_mut().drawing_cell_mut(next_next_pos).unwrap();
                    let old_attrs = *next_next_cell.attrs();
                    next_next_cell.clear(old_attrs);
                    if next_next_pos.col == size.cols - 1 {
                        self.grid_mut()
                            .drawing_row_mut(pos.row)
                            .unwrap()
                            .wrap(false);
                    }
                }
                let next_cell = self.grid_mut().drawing_cell_mut(pos).unwrap();
                next_cell.clear(attrs);
                next_cell.set_wide_continuation(true);
                self.grid_mut().col_inc(1);
            }
        }
    }

    fn prev_cell_col(&self, pos: crate::grid::Pos) -> Option<u16> {
        if pos.col == 0 {
            return None;
        }
        let col = pos.col - 1;
        if self
            .grid()
            .drawing_cell(crate::grid::Pos { row: pos.row, col })
            .is_some_and(crate::Cell::is_wide_continuation)
        {
            col.checked_sub(1)
        } else {
            Some(col)
        }
    }

    fn prev_cell_ends_with_emoji_zwj(&self, pos: crate::grid::Pos) -> bool {
        let Some(col) = self.prev_cell_col(pos) else {
            return false;
        };
        self.grid()
            .drawing_cell(crate::grid::Pos { row: pos.row, col })
            .is_some_and(|cell| {
                let s = cell.contents();
                s.ends_with('\u{200D}')
                    && s.chars().next().is_some_and(is_emoji_zwj_part)
            })
    }

    // control codes

    pub(crate) fn bs(&mut self) {
        self.grid_mut().col_dec(1);
    }

    pub(crate) fn tab(&mut self) {
        self.grid_mut().col_tab();
    }

    pub(crate) fn lf(&mut self) {
        let bce = self.bce_attrs();
        self.grid_mut().row_inc_scroll(1, bce);
    }

    pub(crate) fn ind(&mut self) {
        self.lf();
    }

    pub(crate) fn nel(&mut self) {
        self.cr();
        self.lf();
    }

    pub(crate) fn shift_in(&mut self) {
        self.use_g1 = false;
    }

    pub(crate) fn shift_out(&mut self) {
        self.use_g1 = true;
    }

    pub(crate) fn set_g0_acs(&mut self, acs: bool) {
        self.g0_acs = acs;
    }

    pub(crate) fn set_g1_acs(&mut self, acs: bool) {
        self.g1_acs = acs;
    }

    pub(crate) fn vt(&mut self) {
        self.lf();
    }

    pub(crate) fn ff(&mut self) {
        self.lf();
    }

    pub(crate) fn cr(&mut self) {
        self.grid_mut().col_set(0);
    }

    // escape codes

    // ESC 7
    pub(crate) fn decsc(&mut self) {
        self.save_cursor();
    }

    // ESC 8
    pub(crate) fn decrc(&mut self) {
        self.restore_cursor();
    }

    // ESC =
    pub(crate) fn deckpam(&mut self) {
        self.set_mode(MODE_APPLICATION_KEYPAD);
    }

    // ESC >
    pub(crate) fn deckpnm(&mut self) {
        self.clear_mode(MODE_APPLICATION_KEYPAD);
    }

    // ESC M
    pub(crate) fn ri(&mut self) {
        let bce = self.bce_attrs();
        self.grid_mut().row_dec_scroll(1, bce);
    }

    // ESC c
    pub(crate) fn ris(&mut self) {
        let next_gen = self.reset_gen.wrapping_add(1);
        let next_erase = self.screen_erase_gen.wrapping_add(1);
        *self = Self::new(self.grid.size(), self.grid.scrollback_len());
        self.reset_gen = next_gen;
        self.screen_erase_gen = next_erase;
    }

    // csi codes

    // CSI @
    pub(crate) fn ich(&mut self, count: u16) {
        let bce = self.bce_attrs();
        self.grid_mut().insert_cells(count, bce);
    }

    // CSI A
    pub(crate) fn cuu(&mut self, offset: u16) {
        self.grid_mut().row_dec_clamp(offset);
    }

    // CSI B
    pub(crate) fn cud(&mut self, offset: u16) {
        self.grid_mut().row_inc_clamp(offset);
    }

    // CSI C
    pub(crate) fn cuf(&mut self, offset: u16) {
        self.grid_mut().col_inc_clamp(offset);
    }

    // CSI D
    pub(crate) fn cub(&mut self, offset: u16) {
        self.grid_mut().col_dec(offset);
    }

    // CSI E
    pub(crate) fn cnl(&mut self, offset: u16) {
        self.grid_mut().col_set(0);
        self.grid_mut().row_inc_clamp(offset);
    }

    // CSI F
    pub(crate) fn cpl(&mut self, offset: u16) {
        self.grid_mut().col_set(0);
        self.grid_mut().row_dec_clamp(offset);
    }

    // CSI G
    pub(crate) fn cha(&mut self, col: u16) {
        self.grid_mut().col_set(col - 1);
    }

    // CSI H
    pub(crate) fn cup(&mut self, (row, col): (u16, u16)) {
        self.grid_mut().set_pos(crate::grid::Pos {
            row: row - 1,
            col: col - 1,
        });
    }

    // CSI J
    pub(crate) fn ed(
        &mut self,
        mode: u16,
        mut unhandled: impl FnMut(&mut Self),
    ) {
        let attrs = self.bce_attrs();
        match mode {
            0 => self.grid_mut().erase_all_forward(attrs),
            1 => self.grid_mut().erase_all_backward(attrs),
            2 => {
                self.grid_mut().erase_all(attrs);
                if !self.alternate_screen() {
                    self.screen_erase_gen = self.screen_erase_gen.wrapping_add(1);
                }
            }
            3 => {
                self.grid_mut().clear_scrollback();
                self.reset_gen = self.reset_gen.wrapping_add(1);
            }
            _ => unhandled(self),
        }
    }

    // CSI ? J
    pub(crate) fn decsed(
        &mut self,
        mode: u16,
        unhandled: impl FnMut(&mut Self),
    ) {
        self.ed(mode, unhandled);
    }

    // CSI K
    pub(crate) fn el(
        &mut self,
        mode: u16,
        mut unhandled: impl FnMut(&mut Self),
    ) {
        let attrs = self.bce_attrs();
        match mode {
            0 => self.grid_mut().erase_row_forward(attrs),
            1 => self.grid_mut().erase_row_backward(attrs),
            2 => self.grid_mut().erase_row(attrs),
            _ => unhandled(self),
        }
    }

    // CSI ? K
    pub(crate) fn decsel(
        &mut self,
        mode: u16,
        unhandled: impl FnMut(&mut Self),
    ) {
        self.el(mode, unhandled);
    }

    // CSI L
    pub(crate) fn il(&mut self, count: u16) {
        let bce = self.bce_attrs();
        self.grid_mut().insert_lines(count, bce);
    }

    // CSI M
    pub(crate) fn dl(&mut self, count: u16) {
        let bce = self.bce_attrs();
        self.grid_mut().delete_lines(count, bce);
    }

    // CSI P
    pub(crate) fn dch(&mut self, count: u16) {
        let bce = self.bce_attrs();
        self.grid_mut().delete_cells(count, bce);
    }

    // CSI S
    pub(crate) fn su(&mut self, count: u16) {
        let bce = self.bce_attrs();
        self.grid_mut().scroll_up(count, bce);
    }

    // CSI T
    pub(crate) fn sd(&mut self, count: u16) {
        let bce = self.bce_attrs();
        self.grid_mut().scroll_down(count, bce);
    }

    // CSI X
    pub(crate) fn ech(&mut self, count: u16) {
        let attrs = self.bce_attrs();
        self.grid_mut().erase_cells(count, attrs);
    }

    // CSI I
    pub(crate) fn cht(&mut self, count: u16) {
        self.grid_mut().col_tab_forward(count);
    }

    // CSI Z
    pub(crate) fn cbt(&mut self, count: u16) {
        self.grid_mut().col_tab_backward(count);
    }

    // CSI b (REP — repeat preceding graphic character)
    pub(crate) fn rep(&mut self, count: u16) {
        let Some(c) = self.last_printed else {
            return;
        };
        let size = self.grid().size();
        let cap = usize::from(size.rows).saturating_mul(usize::from(size.cols));
        let n = usize::from(count).min(cap);
        for _ in 0..n {
            self.text(c);
        }
    }

    // CSI Ps SP q (DECSCUSR)
    pub(crate) fn decscusr(&mut self, style: u16) {
        self.cursor_shape = match style {
            0 => CursorShape::Default,
            1 => CursorShape::BlinkingBlock,
            2 => CursorShape::SteadyBlock,
            3 => CursorShape::BlinkingUnderline,
            4 => CursorShape::SteadyUnderline,
            5 => CursorShape::BlinkingBar,
            6 => CursorShape::SteadyBar,
            _ => return,
        };
    }

    // CSI ! p (DECSTR — soft terminal reset)
    pub(crate) fn decstr(&mut self) {
        self.attrs = crate::attrs::Attrs::default();
        self.clear_mode(MODE_HIDE_CURSOR);
        self.clear_mode(MODE_APPLICATION_CURSOR);
        self.clear_mode(MODE_APPLICATION_KEYPAD);
        self.clear_mode(MODE_NO_AUTOWRAP);
        self.clear_mode(MODE_GRAPHEME_CLUSTERING);
        self.g0_acs = false;
        self.g1_acs = false;
        self.use_g1 = false;
        self.cursor_shape = CursorShape::Default;
        self.last_printed = None;
        self.grid_mut().reset_margins_and_saved();
    }

    // CSI d
    pub(crate) fn vpa(&mut self, row: u16) {
        self.grid_mut().row_set(row - 1);
    }

    // CSI ? h
    pub(crate) fn decset(
        &mut self,
        params: &vte::Params,
        mut unhandled: impl FnMut(&mut Self),
    ) {
        for param in params {
            match param {
                [1] => self.set_mode(MODE_APPLICATION_CURSOR),
                [6] => self.grid_mut().set_origin_mode(true),
                [7] => self.clear_mode(MODE_NO_AUTOWRAP), // DECAWM on（默认）
                [9] => self.set_mouse_mode(MouseProtocolMode::Press),
                [25] => self.clear_mode(MODE_HIDE_CURSOR),
                [47] => self.enter_alternate_grid(),
                [1000] => {
                    self.set_mouse_mode(MouseProtocolMode::PressRelease);
                }
                [1002] => {
                    self.set_mouse_mode(MouseProtocolMode::ButtonMotion);
                }
                [1003] => self.set_mouse_mode(MouseProtocolMode::AnyMotion),
                [1004] => self.set_mode(MODE_FOCUS_REPORTING),
                [1005] => {
                    self.set_mouse_encoding(MouseProtocolEncoding::Utf8);
                }
                [1006] => {
                    self.set_mouse_encoding(MouseProtocolEncoding::Sgr);
                }
                [1007] => self.clear_mode(MODE_NO_ALTERNATE_SCROLL),
                [1047] => {
                    // 进备用屏（不清屏、不存光标）；老程序 / screen 用这条。
                    self.enter_alternate_grid();
                }
                [1048] => self.decsc(),
                [1049] => {
                    if !self.alternate_screen() {
                        self.decsc();
                        self.alternate_grid.clear();
                        self.enter_alternate_grid();
                    }
                }
                [2004] => self.set_mode(MODE_BRACKETED_PASTE),
                [2027] => self.set_mode(MODE_GRAPHEME_CLUSTERING),
                _ => unhandled(self),
            }
        }
    }

    // CSI ? l
    pub(crate) fn decrst(
        &mut self,
        params: &vte::Params,
        mut unhandled: impl FnMut(&mut Self),
    ) {
        for param in params {
            match param {
                [1] => self.clear_mode(MODE_APPLICATION_CURSOR),
                [6] => self.grid_mut().set_origin_mode(false),
                [7] => self.set_mode(MODE_NO_AUTOWRAP), // DECAWM off
                [9] => self.clear_mouse_mode(MouseProtocolMode::Press),
                [25] => self.set_mode(MODE_HIDE_CURSOR),
                [47] => {
                    self.exit_alternate_grid();
                }
                [1000] => {
                    self.clear_mouse_mode(MouseProtocolMode::PressRelease);
                }
                [1002] => {
                    self.clear_mouse_mode(MouseProtocolMode::ButtonMotion);
                }
                [1003] => {
                    self.clear_mouse_mode(MouseProtocolMode::AnyMotion);
                }
                [1004] => self.clear_mode(MODE_FOCUS_REPORTING),
                [1005] => {
                    self.clear_mouse_encoding(MouseProtocolEncoding::Utf8);
                }
                [1006] => {
                    self.clear_mouse_encoding(MouseProtocolEncoding::Sgr);
                }
                [1007] => self.set_mode(MODE_NO_ALTERNATE_SCROLL),
                [1047] => {
                    // 退出备用屏并清空备用缓冲（xterm 行为）
                    self.exit_alternate_grid();
                    self.alternate_grid.clear();
                }
                [1048] => self.decrc(),
                [1049] => {
                    if self.alternate_screen() {
                        self.exit_alternate_grid();
                        self.alternate_grid.clear();
                        self.decrc();
                    }
                }
                [2004] => self.clear_mode(MODE_BRACKETED_PASTE),
                [2027] => self.clear_mode(MODE_GRAPHEME_CLUSTERING),
                _ => unhandled(self),
            }
        }
    }

    // CSI m
    pub(crate) fn sgr(
        &mut self,
        params: &vte::Params,
        mut unhandled: impl FnMut(&mut Self),
    ) {
        if params.is_empty() {
            self.attrs = crate::attrs::Attrs::default();
            return;
        }

        let mut iter = params.iter();

        macro_rules! next_param {
            () => {
                match iter.next() {
                    Some(n) => n,
                    _ => return,
                }
            };
        }

        loop {
            match next_param!() {
                [0] => self.attrs = crate::attrs::Attrs::default(),
                [1] => self.attrs.set_bold(),
                [2] => self.attrs.set_dim(),
                [3] => self.attrs.set_italic(true),
                [4] | [4, 1 | 4 | 5] => self.attrs.set_underline(true),
                [4, 0] | [24] => self.attrs.set_underline(false),
                [4, 2] | [21] => self.attrs.set_double_underline(true),
                [4, 3] => self.attrs.set_curly_underline(true),
                [5 | 6] => self.attrs.set_blink(true), // 慢/快闪烁
                [7] => self.attrs.set_inverse(true),
                [8] => self.attrs.set_hidden(true),
                [9] => self.attrs.set_strikethrough(true),
                [22] => self.attrs.set_normal_intensity(),
                [23] => self.attrs.set_italic(false),
                [25] => self.attrs.set_blink(false),
                [27] => self.attrs.set_inverse(false),
                [28] => self.attrs.set_hidden(false),
                [29] => self.attrs.set_strikethrough(false),
                [53] => self.attrs.set_overline(true),
                [55] => self.attrs.set_overline(false),
                [n] if (30..=37).contains(n) => {
                    if let Some(v) = u16_to_u8(*n) {
                        self.attrs.fgcolor = crate::Color::Idx(v - 30);
                    }
                }
                [38, 2, r, g, b] | [38, 2, _, r, g, b, ..] => {
                    if let (Some(r), Some(g), Some(b)) =
                        (u16_to_u8(*r), u16_to_u8(*g), u16_to_u8(*b))
                    {
                        self.attrs.fgcolor = crate::Color::Rgb(r, g, b);
                    }
                }
                [38, 5, i] => {
                    if let Some(i) = u16_to_u8(*i) {
                        self.attrs.fgcolor = crate::Color::Idx(i);
                    }
                }
                [38] => match next_param!() {
                    [2] => {
                        if let (Some(&[r]), Some(&[g]), Some(&[b])) =
                            (iter.next(), iter.next(), iter.next())
                        {
                            if let (Some(r), Some(g), Some(b)) =
                                (u16_to_u8(r), u16_to_u8(g), u16_to_u8(b))
                            {
                                self.attrs.fgcolor = crate::Color::Rgb(r, g, b);
                            }
                        } else {
                            return;
                        }
                    }
                    [5] => {
                        if let Some(&[i]) = iter.next() {
                            if let Some(i) = u16_to_u8(i) {
                                self.attrs.fgcolor = crate::Color::Idx(i);
                            }
                        } else {
                            return;
                        }
                    }
                    _ => unhandled(self),
                },
                [39] => {
                    self.attrs.fgcolor = crate::Color::Default;
                }
                [n] if (40..=47).contains(n) => {
                    if let Some(v) = u16_to_u8(*n) {
                        self.attrs.bgcolor = crate::Color::Idx(v - 40);
                    }
                }
                [48, 2, r, g, b] | [48, 2, _, r, g, b, ..] => {
                    if let (Some(r), Some(g), Some(b)) =
                        (u16_to_u8(*r), u16_to_u8(*g), u16_to_u8(*b))
                    {
                        self.attrs.bgcolor = crate::Color::Rgb(r, g, b);
                    }
                }
                [48, 5, i] => {
                    if let Some(i) = u16_to_u8(*i) {
                        self.attrs.bgcolor = crate::Color::Idx(i);
                    }
                }
                [48] => match next_param!() {
                    [2] => {
                        if let (Some(&[r]), Some(&[g]), Some(&[b])) =
                            (iter.next(), iter.next(), iter.next())
                        {
                            if let (Some(r), Some(g), Some(b)) =
                                (u16_to_u8(r), u16_to_u8(g), u16_to_u8(b))
                            {
                                self.attrs.bgcolor = crate::Color::Rgb(r, g, b);
                            }
                        } else {
                            return;
                        }
                    }
                    [5] => {
                        if let Some(&[i]) = iter.next() {
                            if let Some(i) = u16_to_u8(i) {
                                self.attrs.bgcolor = crate::Color::Idx(i);
                            }
                        } else {
                            return;
                        }
                    }
                    _ => unhandled(self),
                },
                [49] => {
                    self.attrs.bgcolor = crate::Color::Default;
                }
                // SGR 58 (underline color): consume color sub-params cleanly so
                // trailing `2`/`5`/`0` do not corrupt dim/blink/reset state.
                [58] => match next_param!() {
                    [2] => {
                        let _ = (iter.next(), iter.next(), iter.next());
                    }
                    [5] => {
                        let _ = iter.next();
                    }
                    _ => {}
                },
                [58, _, ..] | [59] => {}
                [n] if (90..=97).contains(n) => {
                    if let Some(v) = u16_to_u8(*n) {
                        self.attrs.fgcolor = crate::Color::Idx(v - 82);
                    }
                }
                [n] if (100..=107).contains(n) => {
                    if let Some(v) = u16_to_u8(*n) {
                        self.attrs.bgcolor = crate::Color::Idx(v - 92);
                    }
                }
                _ => unhandled(self),
            }
        }
    }

    // CSI r
    pub(crate) fn decstbm(&mut self, (top, bottom): (u16, u16), explicit: bool) {
        self.grid_mut()
            .set_scroll_region(top - 1, bottom - 1, explicit);
    }
}

fn map_dec_special_graphics(c: char) -> char {
    match c {
        '_' => ' ',
        '`' => '◆',
        'a' => '▒',
        'b' => '␉',
        'c' => '␌',
        'd' => '␍',
        'e' => '␊',
        'f' => '°',
        'g' => '±',
        'h' => '␤',
        'i' => '␋',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        _ => c,
    }
}

fn is_emoji_zwj_part(c: char) -> bool {
    matches!(
        c,
        '\u{231A}'..='\u{231B}'
            | '\u{23E9}'..='\u{23F3}'
            | '\u{23F8}'..='\u{23FA}'
            | '\u{2600}'..='\u{27BF}'
            | '\u{2B05}'..='\u{2B07}'
            | '\u{2B1B}'..='\u{2B1C}'
            | '\u{2B50}'
            | '\u{2B55}'
            | '\u{1F000}'..='\u{1FAFF}'
    )
}

fn is_emoji_presentation_upgrade(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    matches!(
        first,
        '\u{00A9}'
            | '\u{00AE}'
            | '\u{203C}'
            | '\u{2049}'
            | '\u{2122}'
            | '\u{2139}'
            | '\u{2194}'..='\u{2199}'
            | '\u{21A9}'..='\u{21AA}'
            | '\u{231A}'..='\u{231B}'
            | '\u{2328}'
            | '\u{23CF}'
            | '\u{23E9}'..='\u{23F3}'
            | '\u{23F8}'..='\u{23FA}'
            | '\u{24C2}'
            | '\u{25AA}'..='\u{25AB}'
            | '\u{25B6}'
            | '\u{25C0}'
            | '\u{25FB}'..='\u{25FE}'
            | '\u{2600}'..='\u{27BF}'
            | '\u{2934}'..='\u{2935}'
            | '\u{2B05}'..='\u{2B07}'
            | '\u{2B1B}'..='\u{2B1C}'
            | '\u{2B50}'
            | '\u{2B55}'
            | '\u{3030}'
            | '\u{303D}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{1F000}'..='\u{1FAFF}'
    )
}

fn u16_to_u8(i: u16) -> Option<u8> {
    if i > u16::from(u8::MAX) {
        None
    } else {
        // safe because we just ensured that the value fits in a u8
        Some(i.try_into().unwrap())
    }
}
