# In-app help implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Non-technical friends can open a Chinese help guide from anywhere in iShell. The guide is offline, opens in its own window, and links to the same pages on GitHub, which include screenshots.

**Architecture:**
- Eight Markdown chapters in `docs/help/` are compiled in with `include_str!`. They are listed by a pure module, `src/help.rs`, which also handles chapter titles, online URLs, and link classification.
- A deferred viewport, `src/app/help_window.rs`, renders them with the existing `ui::markdown` previewer. Its state is a global `Mutex`, so any UI code can open it.
- `markdown::show` returns the clicked link instead of opening it. This lets the help window switch chapters in place.

**Tech Stack:** Rust, egui 0.34 (deferred viewports, `Modal`), pulldown-cmark through `ui::markdown`, egui_phosphor icons. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-10-in-app-help-design.md`

## Global Constraints

- Every UI string goes through `crate::i18n::tr(zh, en)`. Help content is Chinese only.
- Chapter files, in this order, with these exact titles (the first line `# …`):

  | File | Title |
  |---|---|
  | `01-before-you-start.md` | `开始之前` |
  | `02-first-connection.md` | `第一次连接服务器` |
  | `03-terminal-basics.md` | `在终端里操作` |
  | `04-claude-code.md` | `使用 Claude Code` |
  | `05-keep-your-session.md` | `断线不丢工作` |
  | `06-files.md` | `上传和下载文件` |
  | `07-claude-and-your-computer.md` | `让 Claude 操作我电脑上的文件` |
  | `08-faq.md` | `常见问题` |

- Online base: `https://github.com/wangjingzheng/vps/blob/feature/improvements/docs/help`.
- Example data in content is fictional only: host `203.0.113.10`, user `zhangsan`. Never use real IPs, usernames, fingerprints or key file names.
- Help viewport id: `egui::ViewportId::from_hash_of("ishell_help")`. Window title: `tr("iShell 使用帮助", "iShell Help")`.
- English UI note in the help window: `This help is currently available in Chinese only.`
- No images inside the app. Image references are added to chapters only once the image file exists (Task 7).
- Every commit ends with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. After each commit, run the README-notice reorder so `docs: note that this is an unofficial modified build of wqkx/ishell` stays on top:

  ```bash
  R=$(git log --format=%h --grep="unofficial modified build" -1)
  git branch -f backup-before-reorder
  git rebase -q --onto $R~1 $R && git cherry-pick $R >/dev/null
  git diff backup-before-reorder --quiet && echo IDENTICAL && git branch -D backup-before-reorder
  ```

- Test command for the whole crate: `cargo test --bin ishell 2>&1 | tail -3`. Baseline: 782 passed, 16 ignored.

## Review Focus

1. **The host-key confirmation `Modal` is up in the main window** (first connection). The help window must still scroll and switch chapters, because it is its own viewport. Checked in Task 8 manual acceptance.
2. **A help entry is clicked while the help window is already open.** Expected: one window comes to the front and switches chapter, not a second window. Tested in Task 3 at the state level (`open` twice).
3. **Odd links inside chapters**: `./08-faq.md#…`, image paths, `file://`, and a missing chapter. They must never reach the browser with a relative path. Only `http(s)` and `www.` links count as external. Tested in Task 1.
4. **Links in the editor's Markdown preview must still open in the browser** after `show` stops opening them itself. Tested in Task 2 at the call site.
5. **Closing the help window with the OS close button and reopening it**, also after switching language to English. Tested in Task 3 (frame-driven close request) and by manual acceptance.

---

### Task 1: Chapter table and link rules

**Files:**
- Create: `src/help.rs`
- Create: `docs/help/01-before-you-start.md` … `docs/help/08-faq.md`. Each stub is `# <title>\n\n（内容编写中）\n`.
- Modify: `src/main.rs`. Add `mod help;` next to the other `mod` lines.

**Interfaces:**
- Produces:
  - `pub(crate) struct Chapter { pub file: &'static str, pub source: &'static str }`
  - `pub(crate) static CHAPTERS: [Chapter; 8]`, where `source` is `include_str!("../docs/help/<file>")`
  - `pub(crate) fn title(source: &str) -> &str`: the first line starting with `# `, with that prefix removed and trimmed; `""` if there is none
  - `pub(crate) const ONLINE_BASE: &str`
  - `pub(crate) fn online_url(file: &str) -> String`
  - `pub(crate) enum LinkTarget { Chapter(usize), External(String), Ignore }` (derive `Debug, PartialEq`)
  - `pub(crate) fn classify_link(url: &str) -> LinkTarget`

- [ ] **Step 1: Write failing tests** in `#[cfg(test)] mod tests` of `src/help.rs`:

```rust
#[test]
fn chapters_are_the_eight_files_in_order() {
    let files: Vec<_> = CHAPTERS.iter().map(|c| c.file).collect();
    assert_eq!(files, ["01-before-you-start.md", "02-first-connection.md", "03-terminal-basics.md",
        "04-claude-code.md", "05-keep-your-session.md", "06-files.md",
        "07-claude-and-your-computer.md", "08-faq.md"]);
    let titles: Vec<_> = CHAPTERS.iter().map(|c| title(c.source)).collect();
    assert_eq!(titles, ["开始之前", "第一次连接服务器", "在终端里操作", "使用 Claude Code",
        "断线不丢工作", "上传和下载文件", "让 Claude 操作我电脑上的文件", "常见问题"]);
}
#[test]
fn every_chapter_renders_to_something() {
    for c in &CHAPTERS { assert!(!crate::ui::markdown::parse(c.source).is_empty(), "{}", c.file); }
}
#[test]
fn online_url_points_to_the_fork() {
    assert_eq!(online_url("02-first-connection.md"),
        "https://github.com/wangjingzheng/vps/blob/feature/improvements/docs/help/02-first-connection.md");
}
#[test]
fn links_switch_chapters_open_the_web_or_do_nothing() {
    assert_eq!(classify_link("02-first-connection.md"), LinkTarget::Chapter(1));
    assert_eq!(classify_link("./08-faq.md#钥匙串"), LinkTarget::Chapter(7));
    assert_eq!(classify_link("https://example.com/a"), LinkTarget::External("https://example.com/a".into()));
    assert_eq!(classify_link("www.example.com"), LinkTarget::External("www.example.com".into()));
    assert_eq!(classify_link("img/connect-form.png"), LinkTarget::Ignore);
    assert_eq!(classify_link("09-missing.md"), LinkTarget::Ignore);
    assert_eq!(classify_link("file:///etc/passwd"), LinkTarget::Ignore);
}
#[test]
fn title_without_heading_is_empty() { assert_eq!(title("正文\n"), ""); }
```

- [ ] **Step 2: Run** `cargo test --bin ishell help::tests 2>&1 | grep -E "^error|test result"`. Expected: compile errors for the missing `CHAPTERS`, `title`, etc.
- [ ] **Step 3: Implement** `src/help.rs` and the eight stub files.
  - `classify_link`:
    1. Lowercase prefixes `http://`, `https://` and `www.` become `External(url)` (the original string).
    2. For anything else, strip a leading `./` and any `#…` suffix. If the rest equals a chapter's `file`, return `Chapter(i)`.
    3. Otherwise return `Ignore`.
  - `CHAPTERS` and `ONLINE_BASE` are used from later tasks. Add `#[allow(dead_code)]` only if the compiler warns before Task 3 wires them up.
- [ ] **Step 4: Run** the same command. Expected: `test result: ok. 5 passed`.
- [ ] **Step 5: Commit** `feat(help): chapter table and link rules for the in-app help`, then reorder.

### Task 2: The Markdown previewer reports clicked links

**Files:**
- Modify: `src/ui/markdown_render.rs` (`paragraph`, `render_block`, `render_virtual`, `show`, and `table` if its cells handle links)
- Modify: `src/ui/editor/mod.rs:516`
- Test: new `#[cfg(test)] mod tests` in `src/ui/markdown_render.rs`

**Interfaces:**
- Produces: `pub fn show(ui: &mut egui::Ui, pv: &mut Preview, id_salt: egui::Id) -> Option<String>`. It returns the link clicked in this frame. The renderer no longer calls `open_url`.
- Mechanism: an explicit `clicked: &mut Option<String>` parameter threaded through `render_virtual` → `render_block` → `paragraph`, and through table cells if they use link hit-testing. No hidden global.
- The editor call site becomes `if let Some(url) = markdown::show(ui, &mut ed.md, …) { crate::terminal::open_url(&url); }`.

- [ ] **Step 1: Write failing tests.** Add a helper that runs one frame of a 400×300 `CentralPanel` calling `show` on a `Preview` synced to a given source, and returns `show`'s value.
  - `clicking_a_link_returns_it`:
    - Source: one paragraph, `"[" + "点这里打开说明".repeat(20) + "](https://example.com/x)"`. It wraps over several lines, so the point below is on link text.
    - Run 2 frames with no events.
    - Frame 3: `PointerMoved(pos2(200, 40))` and `PointerButton { pos: pos2(200, 40), button: Primary, pressed: true, modifiers: default }`.
    - Frame 4: `pressed: false`, same position.
    - Assert frame 4 returns `Some("https://example.com/x")`.
    - If (200, 40) misses on this layout, adjust y once and say so in the ledger.
  - `no_click_returns_none`: the same source with no events returns `None`.
- [ ] **Step 2: Run** `cargo test --bin ishell markdown_render::tests 2>&1 | grep -E "^error|test result"`. Expected: a compile error, because `show` returns `()`.
- [ ] **Step 3: Implement** the interface above and update the editor call site.
- [ ] **Step 4: Run** the same command. Expected: 2 passed. Then run `cargo test --bin ishell 2>&1 | tail -3`. Expected: all pass.
- [ ] **Step 5: Commit** `refactor(markdown): the previewer reports clicked links; callers open them`, then reorder.

### Task 3: The help window

**Files:**
- Create: `src/app/help_window.rs`
- Modify: `src/app/mod.rs`.
  - Add `mod help_window;`.
  - Add `pub(crate) use help_window::{open_help, HelpEntry};`.
  - Call `help_window::help_window(&ctx);` right after `about_window(&ctx);` (around line 646).

**Interfaces:**
- Consumes: `crate::help::{CHAPTERS, title, online_url, classify_link, LinkTarget}` (Task 1); `ui::markdown::{Preview, show}` returning `Option<String>` (Task 2).
- Produces:
  - `pub(crate) enum HelpEntry { Toolbar, Welcome, ConnectForm, Menu }`
  - `pub(crate) fn open_help(entry: HelpEntry)`: locks the global state and calls `HelpState::open`.
  - `struct HelpState { open: bool, current: usize, focus: bool, preview: Preview }` in `static HELP: LazyLock<Mutex<HelpState>>`.
  - `HelpState::open(&mut self, entry)` sets `open = true` and `focus = true`. It sets `current`:
    - `Welcome` → 0;
    - `ConnectForm` → 1;
    - `Toolbar` and `Menu` → unchanged (the last chapter viewed; 0 at start).
  - `HelpState::select(&mut self, i)`: sets `current` if `i < CHAPTERS.len()`.
  - `HelpState::follow(&mut self, url: &str) -> Option<String>`:
    - `Chapter(i)` → select and return `None`;
    - `External(u)` → `Some(u)` (the caller opens it);
    - `Ignore` → `None`.
  - `fn help_window_frame(vctx: &egui::Context, st: &mut HelpState, lang: crate::i18n::Lang)`. The caller passes `crate::i18n::current()`. Tests pass the language explicitly and **never call `crate::i18n::set`**: it is a process-wide atomic, and flipping it would race other tests that check Chinese strings in parallel.
    - A close request sets `open = false`. Use `lock_mutex` from `super::util` for the global.
    - When `focus` is set, send `ViewportCommand::Focus` and clear `focus`.
    - Left panel: chapter titles as selectable rows.
    - Top bar: the current title, and a right-aligned link `tr("在线查看（含截图）", "View online (with screenshots)")` that calls `crate::terminal::open_url(&online_url(file))`. When `lang` is `En`, add the English note.
    - Central: `preview.sync(source, current as u64)`, then `show`. A returned link goes to `follow`, and its `Some` goes to `open_url`.
  - `pub(crate) fn help_window(ctx)`:
    - Returns when not open.
    - Otherwise registers `show_viewport_deferred` with the help viewport id, inner size `[860, 620]`, minimum `[480, 320]`, and the window title.
    - The callback locks `HELP` and runs `help_window_frame`.

- [ ] **Step 1: Write failing tests.** Construct `HelpState` locally; do not use the global.
  - `each_entry_opens_its_chapter`:
    1. `open(Welcome)` → `current == 0`.
    2. `select(4)`, then `open(Toolbar)` → 4.
    3. `open(ConnectForm)` → 1.
    4. `open(Menu)` → 1.
  - `opening_again_refocuses_the_same_window`: `open(Menu)` twice → `open && focus`.
  - `chapter_links_switch_in_place_and_web_links_go_out`:
    - `follow("06-files.md")` → `None`, `current == 5`;
    - `follow("https://x.example/")` → `Some(..)`, `current` unchanged;
    - `follow("img/a.png")` → `None`, unchanged.
  - `os_close_request_closes_the_window`:
    - Run `help_window_frame` in `ctx.run` with `RawInput` whose `viewports` entry for `ViewportId::ROOT` has `events: vec![egui::ViewportEvent::Close]`.
    - Assert `!st.open`. Also run one frame per chapter with `Lang::Zh` and with `Lang::En`, without panicking.
- [ ] **Step 2: Run** `cargo test --bin ishell help_window 2>&1 | grep -E "^error|test result"`. Expected: compile errors.
- [ ] **Step 3: Implement** `src/app/help_window.rs` and the `mod.rs` wiring.
- [ ] **Step 4: Run** the same command. Expected: 4 passed. Then run the full suite; all pass.
- [ ] **Step 5: Commit** `feat(help): help window in its own OS window`, then reorder.

### Task 4: Entry points

**Files:**
- Modify: `src/app/layout_tabs.rs`. In the `right_to_left` block (line ~28), add the help button **first**, so it is rightmost: `flat_button(ui, &RichText::new(icon::QUESTION).size(15.0), tr("使用帮助", "Help"))` → `crate::app::open_help(HelpEntry::Toolbar)`.
- Modify: `src/app/layout.rs` (`welcome`). Below the 新建连接 button, add a plain button `format!("{}  {}", QUESTION, tr("使用帮助", "Help"))` → `open_help(HelpEntry::Welcome)`.
- Modify: `src/ui/connect/form_view.rs`. In the form (not the list), add a small link `tr("不会填？查看帮助", "Not sure what to enter? Open help")` near the top → `crate::app::open_help(HelpEntry::ConnectForm)`.
- Modify: `src/app/widgets.rs`. Right above the 关于 iShell button (line ~305), add a menu button `format!("{}  {}", QUESTION, tr("使用帮助", "Help"))` → `open_help(HelpEntry::Menu)` and `ui.close()`.

**Interfaces:** Consumes `open_help` and `HelpEntry` (Task 3).

- [ ] **Step 1:** Add the four entries.
  - Ruling for the ledger: entry wiring has no automated test. The entry → chapter mapping is tested in Task 3, and each entry is a one-line call. Reaching each entry is covered by manual acceptance (Task 8). If this is wrong, an entry could silently miss its call, which acceptance would show.
- [ ] **Step 2: Run** `cargo build --bin ishell 2>&1 | grep -E "^(warning|error)" | sort | uniq -c` (expected: no new warnings), then the full suite (all pass).
- [ ] **Step 3: Commit** `feat(help): help entries in the tab bar, welcome page, connection form and menu`, then reorder.

### Task 5: Content, chapters 01–04

**Files:**
- Modify: `docs/help/01-before-you-start.md` … `04-claude-code.md`
- Modify: `src/help.rs` (test)

**Before writing, read the UI so names match the app exactly:**
- `src/ui/connect/form_view.rs`, `form.rs` and `list_view.rs`: field labels, buttons, auth choices.
- `src/app/dialogs.rs`: host-key and keyboard-interactive modal texts.
- `src/terminal/input.rs`: copy and paste per platform; the terminal right-click menu.
- The sidebar's Claude monitor labels.

**Writing rules (spec §5.1):**
- One opening line saying what the chapter gets you done.
- Numbered steps that say where to click and what you will see.
- Explain each term in plain words the first time it appears.
- Mac and Windows differences on separate lines.
- Close with a section titled `## 如果不对劲`.
- Link to other chapters by file name, e.g. `[第一次连接服务器](02-first-connection.md)`.

- [ ] **Step 1: Write the failing test** `chapters_use_only_example_data` in `src/help.rs`:
  - Every IPv4-looking token (`\d+\.\d+\.\d+\.\d+`, matched by hand without regex) in any chapter starts with `203.0.113.` or equals `127.0.0.1`.
  - No chapter contains any of `huangnan`, `wjz`, `jingzheng-mac`, `139.84.`, `id_ed25519_`.
  - Every chapter is longer than 400 bytes once 01–04 are written. Assert this only for indices 0..4 in this task; Task 6 extends it to all eight.
- [ ] **Step 2: Run** `cargo test --bin ishell help::tests`. Expected: FAIL on length (the stubs are short).
- [ ] **Step 3: Write** chapters 01–04 per spec §5.1. Chapter 04 includes the short subsection `### 服务器上还没有 Claude Code？`: contact the person who set up the server.
- [ ] **Step 4: Run** the same command. Expected: PASS. Render check: run the chapter-render frame test from Task 3.
- [ ] **Step 5: Commit** `docs(help): chapters 1–4`, then reorder.

### Task 6: Content, chapters 05–08

**Files:**
- Modify: `docs/help/05-keep-your-session.md` … `08-faq.md`
- Modify: `src/help.rs` (extend the length assertion to all eight chapters)

**Before writing, read:**
- the tmux connection option and its hover text, the close-tab tmux question (`src/app/tmux_kill.rs`), and the sidebar tmux list;
- the file panel's upload and download actions, and the transfers window;
- the auto reverse tunnel option (`src/ui/connect/form.rs` `tunnel_hover`) and the forward window (`src/app/windows/forward.rs`);
- `~/Documents/iShell-help/iShell使用帮助QA.md` for chapter 07, which is rewritten as steps around the auto-tunnel checkbox;
- `.github/release-notes-fork.md` for the install and update FAQ entries.

FAQ (08) is organised by what the user sees. It covers at least:
- cannot connect;
- typing shows nothing;
- disconnected;
- Mac says it cannot open iShell;
- the keychain prompt;
- how to update;
- where `connect.log` is and when to send it.

- [ ] **Step 1:** Extend the length assertion to all eight chapters.
- [ ] **Step 2: Run.** Expected: FAIL for 05–08.
- [ ] **Step 3:** Write chapters 05–08.
- [ ] **Step 4: Run** `cargo test --bin ishell help` (expected: PASS), then the full suite.
- [ ] **Step 5: Commit** `docs(help): chapters 5–8`, then reorder.

### Task 7: Screenshots for the online version

**Stop and ask the user first.** Running iShell's demo mode (`ISHELL_DEMO_*` plus `ISHELL_SHOT`) on their Mac opens windows on their screen.

- If they agree: capture, in the Chinese UI with fictional data:
  - `connect-form.png`
  - `host-key.png`
  - `claude-running.png`
  - `session-options.png`
  - `file-panel.png`

  Save them to `docs/help/img/`, shrinking each to at most 1600 px wide as `docs/optimize_screenshots.sh` does.
- If they decline, or capture fails: give them this list to capture by hand.
- Then add image references with descriptive alt text to the matching chapters, re-run `cargo test --bin ishell help`, and commit `docs(help): screenshots for the online version`.

### Task 8: Verification and hand-off

- [ ] Run `scripts/precheck.sh --quick` and `cargo test 2>&1 | grep "test result"`. Expected: all pass.
- [ ] Final review of the whole branch range for this plan, against the spec and the Review Focus list.
- [ ] Give the user the Mac deploy commands and this acceptance list:
  1. All four entries open the help window, each at the expected chapter.
  2. With the host-key prompt showing, the help window still scrolls and switches chapters.
  3. Clicking a help entry again focuses the same window.
  4. Close it with the OS close button, then reopen it.
  5. In the English UI, the note shows.
  6. 在线查看 opens GitHub at the current chapter.
  7. A non-technical friend walks from install to a first question to Claude Code using only the help, and their sticking points are noted.
