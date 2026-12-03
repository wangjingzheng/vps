//! 侧栏「tmux 会话」区域的数据：远端 `===TMUX===` 探测段的解析。
//!
//! 段脚本写在 `sysinfo::PROBE_CMD` 里：只列 iShell 自己的 `tmux -L ishell` 服务器，每行
//! `名字<Tab>连着的客户端数<Tab>最后活动(纪元秒)<Tab>当前窗格程序`。没装 tmux / 没有该服务器时段为空。
//! 见 docs/superpowers/specs/2026-12-03-tmux-session-cleanup-design.md。

use crate::proto::TmuxSessionInfo;

/// 解析 `===TMUX===` 段正文。名字不是 iShell 生成的格式、数字解析失败的行一律丢弃——
/// 名字之后可能被拼进 kill 命令，宁缺毋滥。
pub(super) fn parse_tmux_section(body: &str) -> Vec<TmuxSessionInfo> {
    body.lines()
        .filter_map(|line| {
            let mut it = line.split('\t');
            let name = it.next()?.trim();
            if !crate::proto::is_ishell_tmux_name(name) {
                return None;
            }
            let attached = it.next()?.trim().parse().ok()?;
            let activity = it.next()?.trim().parse().ok()?;
            let command = it.next().unwrap_or("").trim().to_string();
            Some(TmuxSessionInfo {
                name: name.to_string(),
                attached,
                activity,
                command,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_tmux_section;
    use crate::proto::TmuxSessionInfo;

    #[test]
    fn parses_tab_separated_rows() {
        let v = parse_tmux_section(
            "ishell-a-1\t1\t1764700000\tclaude\nishell-b-2\t0\t1764500000\tbash\n",
        );
        assert_eq!(
            v,
            vec![
                TmuxSessionInfo {
                    name: "ishell-a-1".into(),
                    attached: 1,
                    activity: 1764700000,
                    command: "claude".into()
                },
                TmuxSessionInfo {
                    name: "ishell-b-2".into(),
                    attached: 0,
                    activity: 1764500000,
                    command: "bash".into()
                },
            ]
        );
    }

    #[test]
    fn drops_foreign_and_malformed() {
        let v = parse_tmux_section(
            "mywork\t0\t1\tbash\nishell-x;rm\t0\t1\tbash\nishell-ok-1\tx\t1\tbash\nishell-c-3\t0\t5\n",
        );
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].name, "ishell-c-3");
        assert_eq!(v[0].command, "");
    }
}
