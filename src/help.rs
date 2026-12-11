//! 应用内「使用帮助」的章节表：章节文件编译时嵌入，标题、在线地址、章节内链接的分类都是纯函数。
//! 帮助窗口见 `app::help_window`；内容在 `docs/help/`，同一份文件也在 GitHub 网页上显示（带截图）。

/// 一章帮助：`docs/help/` 下的文件名，以及编译时嵌入的内容。
pub(crate) struct Chapter {
    pub file: &'static str,
    pub source: &'static str,
}

macro_rules! chapter {
    ($file:literal) => {
        Chapter {
            file: $file,
            source: include_str!(concat!("../docs/help/", $file)),
        }
    };
}

/// 章节按顺序排列；帮助窗口左侧的列表就是这个顺序。
pub(crate) static CHAPTERS: [Chapter; 8] = [
    chapter!("01-before-you-start.md"),
    chapter!("02-first-connection.md"),
    chapter!("03-terminal-basics.md"),
    chapter!("04-claude-code.md"),
    chapter!("05-keep-your-session.md"),
    chapter!("06-files.md"),
    chapter!("07-claude-and-your-computer.md"),
    chapter!("08-faq.md"),
];

/// 帮助在 GitHub 上的目录（fork 专属，和「关于」里的链接一样指向 wangjingzheng/vps）。
pub(crate) const ONLINE_BASE: &str =
    "https://github.com/wangjingzheng/vps/blob/feature/improvements/docs/help";

/// 章节标题：第一行 `# ` 标题的文字；没有就是空串。
pub(crate) fn title(source: &str) -> &str {
    source
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .map(str::trim)
        .unwrap_or("")
}

/// 某章在 GitHub 上的地址（网页版带截图）。
pub(crate) fn online_url(file: &str) -> String {
    format!("{ONLINE_BASE}/{file}")
}

/// 章节里一个链接被点击后该做什么。
#[derive(Debug, PartialEq)]
pub(crate) enum LinkTarget {
    /// 指向另一章：在帮助窗口里切换过去
    Chapter(usize),
    /// 网页：交给浏览器
    External(String),
    /// 其他（图片、本地文件、不存在的章节）：什么都不做
    Ignore,
}

/// 只有 http(s) 和 `www.` 开头的才算网页；相对路径绝不能落到浏览器上去。
pub(crate) fn classify_link(url: &str) -> LinkTarget {
    let lower = url.to_ascii_lowercase();
    if ["http://", "https://", "www."]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return LinkTarget::External(url.to_string());
    }
    let path = url.strip_prefix("./").unwrap_or(url);
    let path = path.split('#').next().unwrap_or(path);
    match CHAPTERS.iter().position(|c| c.file == path) {
        Some(i) => LinkTarget::Chapter(i),
        None => LinkTarget::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chapters_are_the_eight_files_in_order() {
        let files: Vec<_> = CHAPTERS.iter().map(|c| c.file).collect();
        assert_eq!(
            files,
            [
                "01-before-you-start.md",
                "02-first-connection.md",
                "03-terminal-basics.md",
                "04-claude-code.md",
                "05-keep-your-session.md",
                "06-files.md",
                "07-claude-and-your-computer.md",
                "08-faq.md"
            ]
        );
        let titles: Vec<_> = CHAPTERS.iter().map(|c| title(c.source)).collect();
        assert_eq!(
            titles,
            [
                "开始之前",
                "第一次连接服务器",
                "在终端里操作",
                "使用 Claude Code",
                "断线不丢工作",
                "上传和下载文件",
                "让 Claude 操作我电脑上的文件",
                "常见问题"
            ]
        );
    }

    #[test]
    fn every_chapter_renders_to_something() {
        for c in &CHAPTERS {
            assert!(!crate::ui::markdown::parse(c.source).is_empty(), "{}", c.file);
        }
    }

    #[test]
    fn online_url_points_to_the_fork() {
        assert_eq!(
            online_url("02-first-connection.md"),
            "https://github.com/wangjingzheng/vps/blob/feature/improvements/docs/help/02-first-connection.md"
        );
    }

    #[test]
    fn links_switch_chapters_open_the_web_or_do_nothing() {
        assert_eq!(classify_link("02-first-connection.md"), LinkTarget::Chapter(1));
        assert_eq!(classify_link("./08-faq.md#钥匙串"), LinkTarget::Chapter(7));
        assert_eq!(
            classify_link("https://example.com/a"),
            LinkTarget::External("https://example.com/a".into())
        );
        assert_eq!(
            classify_link("www.example.com"),
            LinkTarget::External("www.example.com".into())
        );
        assert_eq!(classify_link("img/connect-form.png"), LinkTarget::Ignore);
        assert_eq!(classify_link("09-missing.md"), LinkTarget::Ignore);
        assert_eq!(classify_link("file:///etc/passwd"), LinkTarget::Ignore);
    }

    /// 文中出现的 IPv4 地址（按「四段数字」手工切出来，不引入正则）。
    fn ipv4_tokens(text: &str) -> Vec<&str> {
        text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .map(|t| t.trim_matches('.'))
            .filter(|t| {
                let parts: Vec<_> = t.split('.').collect();
                parts.len() == 4
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
            })
            .collect()
    }

    /// 帮助是公开的（软件里 + GitHub 上）：示例只能用虚构的地址和用户名，
    /// 不能混进维护者服务器的真实地址、账号、密钥文件名。
    #[test]
    fn chapters_use_only_example_data() {
        const FORBIDDEN: [&str; 5] = ["huangnan", "wjz", "jingzheng-mac", "139.84.", "id_ed25519_"];
        for c in &CHAPTERS {
            for ip in ipv4_tokens(c.source) {
                assert!(
                    ip.starts_with("203.0.113.") || ip == "127.0.0.1",
                    "{} 里出现了非示例地址 {ip}",
                    c.file
                );
            }
            for bad in FORBIDDEN {
                assert!(!c.source.contains(bad), "{} 里出现了 {bad}", c.file);
            }
        }
        assert_eq!(ipv4_tokens("连 203.0.113.10:22 或 1.2.3"), ["203.0.113.10"]);
    }

    /// 网页版的截图引用都要有对应的文件，否则 GitHub 上显示一张裂图。
    #[test]
    fn image_references_point_to_files() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/help");
        for c in &CHAPTERS {
            for (i, _) in c.source.match_indices("](img/") {
                let rest = &c.source[i + 2..];
                let path = &rest[..rest.find(')').expect("图片引用缺右括号")];
                assert!(dir.join(path).is_file(), "{}: {path} 不存在", c.file);
            }
        }
    }

    #[test]
    fn written_chapters_are_not_stubs() {
        for c in &CHAPTERS {
            assert!(c.source.len() > 400, "{} 还没写", c.file);
        }
    }

    #[test]
    fn title_without_heading_is_empty() {
        assert_eq!(title("正文\n"), "");
    }
}
