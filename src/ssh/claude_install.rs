//! 「启用 Claude 监控」：把 statusline 脚本装到服务器上，并在 `~/.claude/settings.json` 里登记它。
//!
//! Claude Code 只通过 statusline 接口输出模型、effort 与 5 小时 / 本周额度（见 `claude_probe`）。
//! 脚本把 Claude 每次喂给它的 statusline JSON 落到 `~/.ishell/claude/<session_id>.json`，侧栏的
//! 2 秒探测再读回去。用户原有的 statusline 命令保存在 `~/.ishell/claude-statusline.orig`，由脚本
//! 原样调用，显示不受影响。settings.json 的解析/改写在本地做（远端不保证有 jq/python3），改之前
//! 备份为 `settings.json.ishell-bak`。只在用户点按钮时运行，绝不自动改。

use russh::client::Handle;
use serde_json::{Map, Value};

use super::auth::{exec_capture, exec_with_stdin, ClientHandler};

/// 写进 settings.json 的 statusline 命令。Claude 经 shell 执行它，`~` 会被展开。
pub(super) const OUR_COMMAND: &str = "~/.ishell/claude-statusline.sh";

/// 装到服务器上的 statusline 脚本（POSIX sh，不依赖 jq/python3）。
pub(super) const STATUSLINE_SCRIPT: &str = r#"#!/bin/sh
# iShell: save Claude Code's statusline JSON so the iShell sidebar can show
# model, effort and usage limits. Installed by iShell ("Enable Claude monitor").
# A statusline command you had before is kept in ~/.ishell/claude-statusline.orig
# and still runs below, so your status line looks the same.
in=$(cat)
d="$HOME/.ishell/claude"
id=$(printf '%s' "$in" | grep -o '"session_id"[[:space:]]*:[[:space:]]*"[A-Za-z0-9-]*"' | head -n 1 | sed 's/.*"\([A-Za-z0-9-]*\)"$/\1/')
if [ -n "$id" ]; then
  mkdir -p "$d" 2>/dev/null && chmod 700 "$d" 2>/dev/null
  t="$d/.$id.tmp.$$"
  if printf '%s' "$in" > "$t" 2>/dev/null; then
    mv -f "$t" "$d/$id.json" 2>/dev/null || rm -f "$t"
  fi
  find "$d" -name '*.json' -mtime +7 -exec rm -f {} + 2>/dev/null
fi
o="$HOME/.ishell/claude-statusline.orig"
if [ -s "$o" ]; then
  printf '%s' "$in" | sh -c "$(cat "$o")"
fi
"#;

/// settings.json 改写的结果。
#[derive(Debug)]
pub(super) enum Rewrite {
    /// statusLine 已经是我们的脚本：settings.json 不动。
    AlreadyInstalled,
    /// 要写回的新内容，以及要保存为 `.orig` 的用户原有 statusline 命令。
    Changed {
        new_json: String,
        orig_command: Option<String>,
    },
}

/// 在本地改写 settings.json：`statusLine` 指向我们的脚本，其它字段（含顺序）原样保留，
/// statusLine 自身的其它字段（如 `padding`）也保留。`current` 为 None（文件不存在）或空白
/// 视为 `{}`。不是合法 JSON 对象（含注释、数组、statusLine 不是对象）一律报错——宁可不装，
/// 也不能把用户的配置写坏。
pub(super) fn rewrite_settings(current: Option<&str>) -> anyhow::Result<Rewrite> {
    let mut root: Map<String, Value> = match current.map(str::trim) {
        None | Some("") => Map::new(),
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(m)) => m,
            Ok(_) => anyhow::bail!("settings.json 不是 JSON 对象"),
            Err(e) => anyhow::bail!("settings.json 不是合法 JSON：{e}"),
        },
    };
    let mut orig_command = None;
    let mut line = match root.get("statusLine") {
        None => Map::new(),
        Some(Value::Object(m)) => {
            let cmd = m.get("command").and_then(Value::as_str).unwrap_or("").trim();
            if cmd == OUR_COMMAND {
                return Ok(Rewrite::AlreadyInstalled);
            }
            if !cmd.is_empty() {
                orig_command = Some(cmd.to_string());
            }
            m.clone()
        }
        Some(_) => anyhow::bail!("settings.json 里的 statusLine 不是对象"),
    };
    line.insert("type".into(), Value::String("command".into()));
    line.insert("command".into(), Value::String(OUR_COMMAND.into()));
    root.insert("statusLine".into(), Value::Object(line));
    let mut new_json = serde_json::to_string_pretty(&Value::Object(root))?;
    new_json.push('\n');
    Ok(Rewrite::Changed {
        new_json,
        orig_command,
    })
}

/// 执行安装，返回 (是否成功, 给用户看的说明)。
pub(super) async fn install(handle: &Handle<ClientHandler>) -> (bool, String) {
    match install_inner(handle).await {
        Ok(msg) => (true, msg),
        Err(e) => (
            false,
            format!("{}{e:#}", crate::i18n::tr("启用 Claude 监控失败：", "Enabling Claude monitor failed: ")),
        ),
    }
}

async fn install_inner(handle: &Handle<ClientHandler>) -> anyhow::Result<String> {
    // 第一行 F/N 区分「文件不存在」与「空文件」；读到一半断线会是截断的 JSON，解析失败即中止。
    let read = exec_capture(
        handle,
        r#"f="$HOME/.claude/settings.json"; if [ -f "$f" ]; then echo F; cat "$f"; else echo N; fi"#,
    )
    .await?;
    let current = match read.split_once('\n') {
        Some(("F", rest)) => Some(rest),
        Some(("N", _)) | None if read.trim() == "N" => None,
        _ => anyhow::bail!("读取 settings.json 失败"),
    };
    let plan = rewrite_settings(current)?;

    write_remote(
        handle,
        r#"umask 077; mkdir -p "$HOME/.ishell" && cat > "$HOME/.ishell/claude-statusline.sh.tmp" && chmod 700 "$HOME/.ishell/claude-statusline.sh.tmp" && mv -f "$HOME/.ishell/claude-statusline.sh.tmp" "$HOME/.ishell/claude-statusline.sh""#,
        STATUSLINE_SCRIPT.as_bytes(),
    )
    .await?;

    let Rewrite::Changed {
        new_json,
        orig_command,
    } = plan
    else {
        return Ok(crate::i18n::tr(
            "Claude 监控已启用（脚本已更新）。",
            "Claude monitor already enabled (script updated).",
        )
        .into());
    };
    if let Some(cmd) = orig_command {
        write_remote(
            handle,
            r#"umask 077; cat > "$HOME/.ishell/claude-statusline.orig""#,
            cmd.as_bytes(),
        )
        .await?;
    }
    write_remote(
        handle,
        r#"d="$HOME/.claude"; mkdir -p "$d" && { [ ! -f "$d/settings.json" ] || cp -p "$d/settings.json" "$d/settings.json.ishell-bak"; } && cat > "$d/settings.json.ishell-tmp" && mv -f "$d/settings.json.ishell-tmp" "$d/settings.json""#,
        new_json.as_bytes(),
    )
    .await?;
    Ok(crate::i18n::tr(
        "已启用 Claude 监控（原 settings.json 已备份为 settings.json.ishell-bak）。新启动的 claude 立即生效；正在运行的 claude 重启后生效。",
        "Claude monitor enabled (old settings.json backed up as settings.json.ishell-bak). New claude sessions pick it up now; restart running ones.",
    )
    .into())
}

async fn write_remote(handle: &Handle<ClientHandler>, cmd: &str, data: &[u8]) -> anyhow::Result<()> {
    let (code, _out, err) = exec_with_stdin(handle, cmd, data).await?;
    if code != 0 {
        anyhow::bail!("{} (exit {code})", err.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{rewrite_settings, Rewrite, OUR_COMMAND, STATUSLINE_SCRIPT};
    use serde_json::Value;

    fn changed(r: Rewrite) -> (Value, Option<String>) {
        match r {
            Rewrite::Changed { new_json, orig_command } => {
                (serde_json::from_str(&new_json).expect("合法 JSON"), orig_command)
            }
            Rewrite::AlreadyInstalled => panic!("应为 Changed"),
        }
    }

    #[test]
    fn no_file_creates_statusline() {
        let (v, orig) = changed(rewrite_settings(None).unwrap());
        assert_eq!(v["statusLine"]["type"], "command");
        assert_eq!(v["statusLine"]["command"], OUR_COMMAND);
        assert_eq!(orig, None);
    }

    #[test]
    fn keeps_other_fields_and_order() {
        let r = rewrite_settings(Some(r#"{"model":"opus","modelSettings":{"x":{"effortLevel":"high"}},"theme":"auto"}"#)).unwrap();
        let Rewrite::Changed { new_json, .. } = r else { panic!() };
        let (m, t, s) = (
            new_json.find("\"model\"").unwrap(),
            new_json.find("\"theme\"").unwrap(),
            new_json.find("\"statusLine\"").unwrap(),
        );
        assert!(m < t && t < s, "{new_json}");
        let v: Value = serde_json::from_str(&new_json).unwrap();
        assert_eq!(v["modelSettings"]["x"]["effortLevel"], "high");
    }

    #[test]
    fn existing_statusline_saved_as_orig() {
        let (v, orig) = changed(
            rewrite_settings(Some(r#"{"statusLine":{"type":"command","command":"~/my.sh","padding":0}}"#)).unwrap(),
        );
        assert_eq!(orig.as_deref(), Some("~/my.sh"));
        assert_eq!(v["statusLine"]["command"], OUR_COMMAND);
        assert_eq!(v["statusLine"]["padding"], 0, "statusLine 的其它字段保留");
    }

    #[test]
    fn already_installed_is_idempotent() {
        let cur = format!(r#"{{"statusLine":{{"type":"command","command":"{OUR_COMMAND}"}}}}"#);
        assert!(matches!(rewrite_settings(Some(&cur)).unwrap(), Rewrite::AlreadyInstalled));
    }

    #[test]
    fn empty_file_treated_as_empty_object() {
        let (v, _) = changed(rewrite_settings(Some("  \n")).unwrap());
        assert_eq!(v["statusLine"]["command"], OUR_COMMAND);
    }

    #[test]
    fn invalid_json_errors() {
        assert!(rewrite_settings(Some("{ // comment\n}")).is_err());
        assert!(rewrite_settings(Some("[]")).is_err());
        assert!(rewrite_settings(Some(r#"{"statusLine":"oops"}"#)).is_err());
    }

    #[test]
    fn script_is_posix() {
        assert!(STATUSLINE_SCRIPT.starts_with("#!/bin/sh\n"));
        for bad in ["jq", "python", "[[ ", "local "] {
            assert!(!STATUSLINE_SCRIPT.contains(bad), "{bad}");
        }
    }
}
