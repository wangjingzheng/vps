//! 侧栏「Claude」区域的数据：远端 `===CLAUDE===` 探测段的脚本与解析。
//!
//! 数据来源只有两处（见 docs/superpowers/specs/2026-11-28-connection-resilience-and-claude-monitor-design.md）：
//! - `~/.claude/sessions/<pid>.json`：Claude Code 为每个运行中的进程写的会话文件（名称、状态）；
//! - `~/.ishell/claude/<session_id>.json`：iShell 安装的 statusline 脚本落下的 statusline JSON
//!   （模型、effort、5 小时 / 本周额度）。只有它带额度——Claude 不在别处输出这些数字。
//!
//! 段脚本写在 `sysinfo::PROBE_CMD` 里（`===CLAUDE===`）：没有 `~/.claude/sessions` 就整段不输出；会话文件只取
//! 进程还活着的；statusline 落盘只取 24 小时内刷新过的；整段截到 64KB。
//!
//! 段内每行一条记录：`S <会话 JSON>`、`L <mtime 纪元秒> <statusline JSON>`、`I 1`（脚本已安装）。

use serde_json::Value;

use crate::proto::{ClaudeInfo, ClaudeLimits, ClaudeSession, ClaudeWindow};


/// 解析 `===CLAUDE===` 段正文。调用方只在段存在时调用（段存在 = 远端装了 Claude）。
/// 单行解析失败直接跳过，不影响其余记录。
pub(super) fn parse_claude_section(body: &str) -> ClaudeInfo {
    let mut info = ClaudeInfo::default();
    // (session_id, mtime, statusline JSON)
    let mut lines: Vec<(String, u64, Value)> = Vec::new();
    let mut sessions: Vec<(String, ClaudeSession)> = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if line == "I 1" {
            info.installed = true;
        } else if let Some(rest) = line.strip_prefix("S ") {
            let Ok(v) = serde_json::from_str::<Value>(rest) else { continue };
            let sid = str_at(&v, &["sessionId"]).unwrap_or_default();
            sessions.push((
                sid,
                ClaudeSession {
                    name: str_at(&v, &["name"]).unwrap_or_default(),
                    status: str_at(&v, &["status"]).unwrap_or_default(),
                    model: None,
                    effort: None,
                },
            ));
        } else if let Some(rest) = line.strip_prefix("L ") {
            let Some((m, json)) = rest.split_once(' ') else { continue };
            let Ok(mtime) = m.parse::<u64>() else { continue };
            let Ok(v) = serde_json::from_str::<Value>(json) else { continue };
            let sid = str_at(&v, &["session_id"]).unwrap_or_default();
            lines.push((sid, mtime, v));
        }
    }
    for (sid, s) in &mut sessions {
        if let Some((_, _, v)) = lines.iter().find(|(id, _, _)| id == sid && !sid.is_empty()) {
            s.model = str_at(v, &["model", "display_name"]).or_else(|| str_at(v, &["model", "id"]));
            s.effort = str_at(v, &["effort", "level"]);
        }
    }
    info.sessions = sessions.into_iter().map(|(_, s)| s).collect();
    info.limits = lines
        .iter()
        .filter(|(_, _, v)| v.get("rate_limits").is_some())
        .max_by_key(|(_, m, _)| *m)
        .map(|(_, _, v)| ClaudeLimits {
            five_hour: window(&v["rate_limits"]["five_hour"]),
            seven_day: window(&v["rate_limits"]["seven_day"]),
        })
        .filter(|l| l.five_hour.is_some() || l.seven_day.is_some());
    info
}

fn str_at(v: &Value, path: &[&str]) -> Option<String> {
    let mut cur = v;
    for k in path {
        cur = cur.get(k)?;
    }
    cur.as_str().map(str::to_string).filter(|s| !s.is_empty())
}

fn window(v: &Value) -> Option<ClaudeWindow> {
    let used = v.get("used_percentage")?.as_f64()?;
    Some(ClaudeWindow {
        used_percent: used as f32,
        resets_at: v.get("resets_at").and_then(epoch_secs),
    })
}

/// `resets_at` 可能是纪元秒、纪元毫秒或 ISO 8601（`2026-11-28T08:00:00Z` / `+00:00`，可带小数秒）。
fn epoch_secs(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_f64() {
        if n <= 0.0 {
            return None;
        }
        let n = if n > 1e12 { n / 1000.0 } else { n };
        return Some(n as u64);
    }
    parse_iso8601(v.as_str()?)
}

/// 只认 UTC（`Z` 或 `+00:00`）——statusline 给的都是 UTC；带其它偏移的照偏移换算。
fn parse_iso8601(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // 跳过小数秒，找时区
    let mut rest = &s[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        r if (r.starts_with('+') || r.starts_with('-')) && r.len() == 6 => {
            let sign = if r.starts_with('-') { -1 } else { 1 };
            let oh = r.get(1..3)?.parse::<i64>().ok()?;
            let om = r.get(4..6)?.parse::<i64>().ok()?;
            sign * (oh * 3600 + om * 60)
        }
        _ => return None,
    };
    // days-from-civil（与 connlog::timestamp 的逆运算同一套算法）
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let t = days * 86_400 + h * 3600 + mi * 60 + se - offset;
    u64::try_from(t).ok()
}

#[cfg(test)]
mod tests {
    use super::parse_claude_section;

    const S_A: &str = r#"S {"pid":1,"sessionId":"a","name":"x","status":"busy"}"#;
    const L_A: &str = r#"L 1795830000 {"session_id":"a","model":{"id":"claude-opus-5-5","display_name":"Opus 5.5"},"effort":{"level":"high"},"rate_limits":{"five_hour":{"used_percentage":42,"resets_at":1795840000},"seven_day":{"used_percentage":18.5,"resets_at":1796000000}}}"#;

    #[test]
    fn empty_section_is_default() {
        let c = parse_claude_section("");
        assert!(!c.installed && c.limits.is_none() && c.sessions.is_empty());
    }

    #[test]
    fn sessions_joined_with_statusline() {
        let c = parse_claude_section(&format!("{S_A}\n{L_A}\nI 1\n"));
        assert!(c.installed);
        assert_eq!(c.sessions.len(), 1);
        let s = &c.sessions[0];
        assert_eq!(s.name, "x");
        assert_eq!(s.status, "busy");
        assert_eq!(s.model.as_deref(), Some("Opus 5.5"));
        assert_eq!(s.effort.as_deref(), Some("high"));
        let l = c.limits.expect("额度");
        let five = l.five_hour.expect("5h");
        assert_eq!(five.used_percent, 42.0);
        assert_eq!(five.resets_at, Some(1795840000));
        assert_eq!(l.seven_day.expect("7d").used_percent, 18.5);
    }

    #[test]
    fn latest_limits_win() {
        let old = r#"L 100 {"session_id":"b","rate_limits":{"five_hour":{"used_percentage":5}}}"#;
        let new = r#"L 200 {"session_id":"c","rate_limits":{"five_hour":{"used_percentage":77}}}"#;
        let c = parse_claude_section(&format!("{new}\n{old}\n"));
        assert_eq!(c.limits.unwrap().five_hour.unwrap().used_percent, 77.0);
    }

    #[test]
    fn missing_optional_fields() {
        let l = r#"L 1 {"session_id":"a","model":{"display_name":"Haiku 5.5"}}"#;
        let c = parse_claude_section(&format!("{S_A}\n{l}\n"));
        assert!(c.limits.is_none());
        assert_eq!(c.sessions[0].effort, None);
        assert_eq!(c.sessions[0].model.as_deref(), Some("Haiku 5.5"));
    }

    #[test]
    fn session_without_statusline_has_no_model() {
        let c = parse_claude_section(S_A);
        assert_eq!(c.sessions.len(), 1);
        assert_eq!(c.sessions[0].model, None);
    }

    #[test]
    fn bad_line_skipped() {
        let c = parse_claude_section(&format!("S {{not json\n{S_A}\nL x y\ngarbage\n"));
        assert_eq!(c.sessions.len(), 1);
    }

    #[test]
    fn resets_at_iso_string_accepted() {
        let l = r#"L 1 {"session_id":"a","rate_limits":{"five_hour":{"used_percentage":1,"resets_at":"2026-11-28T08:00:00Z"}}}"#;
        let c = parse_claude_section(l);
        assert_eq!(c.limits.unwrap().five_hour.unwrap().resets_at, Some(1795852800));
    }

    #[test]
    fn resets_at_millis_normalized() {
        let l = r#"L 1 {"session_id":"a","rate_limits":{"seven_day":{"used_percentage":1,"resets_at":1795852800000}}}"#;
        let c = parse_claude_section(l);
        assert_eq!(c.limits.unwrap().seven_day.unwrap().resets_at, Some(1795852800));
    }
}
