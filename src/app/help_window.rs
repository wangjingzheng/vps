//! 应用内「使用帮助」窗口：独立的系统窗口（deferred viewport），和编辑器窗口一样。
//!
//! 为什么不放在主窗口里：第一次连接时弹出的服务器指纹确认框是主窗口里的 `Modal`，
//! 会把主窗口整个挡住，而那正是新手最需要看帮助的时候。独立窗口不受它影响，
//! 还能摆在 iShell 旁边边看边操作。
//!
//! 状态放在全局 `HELP` 里：标签栏、欢迎页、连接窗口（`ui::connect`）、右键菜单都要能
//! 打开帮助，它们手里没有同一个 `App`。章节内容与链接规则见 `crate::help`。

use std::sync::{LazyLock, Mutex};

use egui::RichText;

use crate::help::{classify_link, online_url, title, LinkTarget, CHAPTERS};
use crate::i18n::{tr, Lang};
use crate::theme::Palette;
use crate::ui::markdown::{self, Preview};

use super::util::lock_mutex;

/// 帮助从哪里被打开：决定打开哪一章。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum HelpEntry {
    /// 顶部标签栏最右侧的「帮助」按钮
    Toolbar,
    /// 还没打开任何连接时的欢迎页
    Welcome,
    /// 连接窗口里的「不会填？查看帮助」
    ConnectForm,
    /// 右键菜单「使用帮助」
    Menu,
}

#[derive(Default)]
pub(super) struct HelpState {
    open: bool,
    /// 当前章节（`CHAPTERS` 下标）；关掉窗口也保留，下次从标签栏打开回到这里
    current: usize,
    /// 下一帧把窗口置前
    focus: bool,
    preview: Preview,
}

static HELP: LazyLock<Mutex<HelpState>> = LazyLock::new(|| Mutex::new(HelpState::default()));

const VIEWPORT_ID: &str = "ishell_help";

/// 英文界面下的提示：帮助内容暂时只有中文。
const EN_NOTE: &str = "This help is currently available in Chinese only.";

/// 打开帮助（已开着就置前并切到该入口对应的章节）。任何 UI 代码都可以调用。
pub(crate) fn open_help(entry: HelpEntry) {
    lock_mutex(&HELP).open(entry);
}

impl HelpState {
    fn open(&mut self, entry: HelpEntry) {
        self.open = true;
        self.focus = true;
        match entry {
            HelpEntry::Welcome => self.current = 0,
            HelpEntry::ConnectForm => self.current = 1,
            HelpEntry::Toolbar | HelpEntry::Menu => {}
        }
    }

    fn select(&mut self, i: usize) {
        if i < CHAPTERS.len() {
            self.current = i;
        }
    }

    /// 处理正文里被点的链接：指向别的章节就在窗口里切过去；网页返回给调用方交浏览器打开。
    fn follow(&mut self, url: &str) -> Option<String> {
        match classify_link(url) {
            LinkTarget::Chapter(i) => {
                self.select(i);
                None
            }
            LinkTarget::External(u) => Some(u),
            LinkTarget::Ignore => None,
        }
    }
}

/// 每帧由主窗口调用：帮助开着就注册（或保持）那个独立窗口。
pub(super) fn help_window(ctx: &egui::Context) {
    let vid = egui::ViewportId::from_hash_of(VIEWPORT_ID);
    {
        let st = lock_mutex(&HELP);
        if !st.open {
            return; // 不再注册 viewport → eframe 关掉该窗口
        }
        if st.focus {
            // 入口在主窗口里被点：让帮助窗口这一帧就重画（置前、切章节）
            ctx.request_repaint_of(vid);
        }
    } // 先放锁：平台不支持多窗口时回调会在下面这次调用里直接执行
    let builder = egui::ViewportBuilder::default()
        .with_title(tr("iShell 使用帮助", "iShell Help"))
        .with_inner_size([860.0, 620.0])
        .with_min_inner_size([480.0, 320.0]);
    ctx.show_viewport_deferred(vid, builder, |vctx, _class| {
        let mut st = lock_mutex(&HELP);
        help_window_frame(vctx, &mut st, crate::i18n::current());
    });
}

/// 帮助窗口的一帧。`lang` 由调用方传入（测试里不能去改进程级的当前语言）。
#[allow(deprecated)] // Panel::show(ctx)：和编辑器窗口一样按整个窗口布局
fn help_window_frame(vctx: &egui::Context, st: &mut HelpState, lang: Lang) {
    if vctx.input(|i| i.viewport().close_requested()) {
        st.open = false;
        // 主窗口下一帧不再注册这个窗口，系统窗口随之关闭
        vctx.request_repaint_of(egui::ViewportId::ROOT);
        return;
    }
    if st.focus {
        vctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        st.focus = false;
    }
    let current = st.current.min(CHAPTERS.len() - 1);
    let chapter = &CHAPTERS[current];
    let mut pick: Option<usize> = None;
    let mut clicked: Option<String> = None;
    let mut web: Option<String> = None;

    egui::Panel::left("help_toc")
        .resizable(false)
        .default_size(200.0)
        .show(vctx, |ui| {
            ui.add_space(10.0);
            ui.label(
                RichText::new(tr("目录", "Contents"))
                    .size(12.0)
                    .color(Palette::TEXT_DIM),
            );
            ui.add_space(4.0);
            for (i, c) in CHAPTERS.iter().enumerate() {
                let text = format!("{}. {}", i + 1, title(c.source));
                if ui.selectable_label(i == current, text).clicked() {
                    pick = Some(i);
                }
            }
        });
    egui::Panel::top("help_head").show(vctx, |ui| {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(title(chapter.source)).strong().size(16.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .link(tr("在线查看（含截图）", "View online (with screenshots)"))
                    .clicked()
                {
                    web = Some(online_url(chapter.file));
                }
            });
        });
        if lang == Lang::En {
            ui.label(RichText::new(EN_NOTE).size(12.0).color(Palette::TEXT_DIM));
        }
        ui.add_space(4.0);
    });
    egui::CentralPanel::default().show(vctx, |ui| {
        st.preview.sync(chapter.source, current as u64);
        // 每章一个滚动位置：切回来时停在原来看到的地方
        clicked = markdown::show(ui, &mut st.preview, egui::Id::new("help_body").with(current));
    });

    if let Some(i) = pick {
        st.select(i);
    }
    if let Some(url) = clicked {
        web = web.or(st.follow(&url));
    }
    if let Some(url) = web {
        crate::terminal::open_url(&url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;

    #[test]
    fn each_entry_opens_its_chapter() {
        let mut st = HelpState::default();
        st.open(HelpEntry::Welcome);
        assert_eq!(st.current, 0);
        st.select(4);
        st.open(HelpEntry::Toolbar);
        assert_eq!(st.current, 4, "标签栏按钮回到上次看的章节");
        st.open(HelpEntry::ConnectForm);
        assert_eq!(st.current, 1, "连接窗口里的链接直接到「第一次连接服务器」");
        st.open(HelpEntry::Menu);
        assert_eq!(st.current, 1);
    }

    #[test]
    fn opening_again_refocuses_the_same_window() {
        let mut st = HelpState::default();
        st.open(HelpEntry::Menu);
        st.focus = false;
        st.open(HelpEntry::Menu);
        assert!(st.open && st.focus, "已开着时再点：同一个窗口置前，不另开");
    }

    #[test]
    fn chapter_links_switch_in_place_and_web_links_go_out() {
        let mut st = HelpState::default();
        assert_eq!(st.follow("06-files.md"), None);
        assert_eq!(st.current, 5);
        assert_eq!(
            st.follow("https://x.example/"),
            Some("https://x.example/".to_string())
        );
        assert_eq!(st.current, 5);
        assert_eq!(st.follow("img/a.png"), None);
        assert_eq!(st.current, 5);
        st.select(99);
        assert_eq!(st.current, 5, "越界的章节号不切换");
    }

    #[allow(deprecated)] // 与编辑器窗口的测试一致：用 Context::run 驱动一帧
    fn frame(ctx: &egui::Context, st: &mut HelpState, lang: Lang, close: bool) {
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                events: if close {
                    vec![egui::ViewportEvent::Close]
                } else {
                    vec![]
                },
                ..Default::default()
            },
        );
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(860.0, 620.0),
            )),
            viewports,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| help_window_frame(ctx, st, lang));
    }

    #[test]
    fn os_close_request_closes_the_window() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = HelpState::default();
        st.open(HelpEntry::Toolbar);
        frame(&ctx, &mut st, Lang::Zh, false);
        assert!(st.open);
        frame(&ctx, &mut st, Lang::Zh, true);
        assert!(!st.open, "点系统的关闭按钮后窗口要关掉，下次还能再打开");
    }

    /// 语言按参数传：`i18n::set` 是进程级的，测试里改它会和并行的中文断言互相踩。
    #[test]
    fn every_chapter_renders_in_both_languages() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut st = HelpState::default();
        st.open(HelpEntry::Welcome);
        for lang in [Lang::Zh, Lang::En] {
            for i in 0..crate::help::CHAPTERS.len() {
                st.select(i);
                frame(&ctx, &mut st, lang, false);
                assert!(st.open);
            }
        }
    }
}
