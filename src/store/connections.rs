use serde::{Deserialize, Serialize};

use super::crypto::{encrypt_secret, restrict_perms, try_decrypt_secret, ENC_PREFIX};
use super::paths::{config_path, expand_tilde, home_dir, write_atomic};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SavedConnection {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    /// "password" / "key" / "agent" / "interactive"
    #[serde(default = "default_auth")]
    pub auth_kind: String,
    /// 转发本机 ssh-agent（-A）
    #[serde(default)]
    pub forward_agent: bool,
    /// 转发本机 X11（-Y 信任 cookie）
    #[serde(default)]
    pub forward_x11: bool,
    /// 持久会话（tmux）：断线后远端进程保留，重连自动接回
    #[serde(default)]
    pub persistent_session: bool,
    /// 连上后自动建立反向隧道（服务器 127.0.0.1:remote_port → 本机 127.0.0.1:local_port），
    /// 让服务器上的 AI 经隧道访问本机
    #[serde(default)]
    pub reverse_tunnel: bool,
    /// 隧道在服务器上监听的端口；0 = 未填
    #[serde(default)]
    pub reverse_tunnel_remote_port: u16,
    /// 隧道连回的本机端口（本机 SSH 服务）
    #[serde(default = "default_tunnel_local_port")]
    pub reverse_tunnel_local_port: u16,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub key_path: String,
    #[serde(default)]
    pub passphrase: String,
    // —— 可选跳板机 ——
    #[serde(default)]
    pub use_jump: bool,
    #[serde(default)]
    pub jump_host: String,
    #[serde(default = "default_port")]
    pub jump_port: u16,
    #[serde(default)]
    pub jump_username: String,
    #[serde(default = "default_auth")]
    pub jump_auth_kind: String,
    #[serde(default)]
    pub jump_password: String,
    #[serde(default)]
    pub jump_key_path: String,
    #[serde(default)]
    pub jump_passphrase: String,
    // —— 组织 ——
    /// 分组（文件夹）名；空表示「未分组」
    #[serde(default)]
    pub group: String,
    /// 标签（逗号分隔，自由文本），参与搜索
    #[serde(default)]
    pub tags: String,
    /// 磁盘上对应字段是 `enc:v1:`，但当前主密钥解不开。内存里已清空；
    /// 保存时空字段只在对应 flag 为真时才把磁盘旧密文填回去，以免用户故意清空口令后又被写回。
    #[serde(skip)]
    pub password_decrypt_failed: bool,
    #[serde(skip)]
    pub passphrase_decrypt_failed: bool,
    #[serde(skip)]
    pub jump_password_decrypt_failed: bool,
    #[serde(skip)]
    pub jump_passphrase_decrypt_failed: bool,
    /// 读盘时的名称/主机/用户名。保存时即使用户改了这三项，也能对上磁盘上那条旧密文。
    #[serde(skip)]
    pub prev_name: String,
    #[serde(skip)]
    pub prev_host: String,
    #[serde(skip)]
    pub prev_username: String,
}

fn decrypt_field(s: &str, failed: &mut bool) -> String {
    match try_decrypt_secret(s) {
        Ok(p) => p,
        Err(reason) => {
            log::warn!("已保存的密码/密钥口令解密失败（{reason}），已清空内存以免把密文再存一遍");
            *failed = true;
            String::new()
        }
    }
}

/// 这次连接真正会用到、但磁盘密文解不开的字段。
/// 空密码本身合法（有的主机就是空密码）；没启用的跳板、当前认证方式用不到的口令不算。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlockedSecret {
    Password,
    Passphrase,
    JumpPassword,
    JumpPassphrase,
}

fn kind_uses_password(kind: &str) -> bool {
    // 与连接表单、MCP 的 `_ => Password` 一致：不是 key/agent/interactive 就按密码认证。
    !matches!(kind, "key" | "agent" | "interactive")
}

impl SavedConnection {
    pub fn blocked_secrets(&self) -> Vec<BlockedSecret> {
        let mut out = Vec::new();
        if kind_uses_password(&self.auth_kind) && self.password_decrypt_failed {
            out.push(BlockedSecret::Password);
        }
        if self.auth_kind == "key" && self.passphrase_decrypt_failed {
            out.push(BlockedSecret::Passphrase);
        }
        if self.use_jump {
            if kind_uses_password(&self.jump_auth_kind) && self.jump_password_decrypt_failed {
                out.push(BlockedSecret::JumpPassword);
            }
            if self.jump_auth_kind == "key" && self.jump_passphrase_decrypt_failed {
                out.push(BlockedSecret::JumpPassphrase);
            }
        }
        out
    }
}

fn default_auth() -> String {
    "password".into()
}
fn default_port() -> u16 {
    22
}

fn default_tunnel_local_port() -> u16 {
    22
}

// ---------- 读写 ----------

/// 解析失败时把原文件内容备份为 `connections.json.bak`。
/// 损坏文件里可能仍有旧明文密码：必须与主文件一样走限制权限的原子写。
fn persist_corrupt_config_backup(config_path: &std::path::Path, text: &str) {
    let bak = config_path.with_extension("json.bak");
    if let Err(e) = write_atomic(&bak, text) {
        log::warn!("备份损坏的 connections.json 失败：{e}");
    } else {
        restrict_perms(&bak);
    }
}

/// 读取已保存连接列表（内存中为明文密码）。
///
/// - 文件不存在 → 空列表
/// - 解析失败 → 先把原文件备份为 `connections.json.bak`，再返回空（避免被覆盖丢失）
/// - 读到旧明文密码 → 自动改写为密文（迁移），无需用户操作
pub fn load() -> Vec<SavedConnection> {
    let Some(path) = config_path() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut list: Vec<SavedConnection> = match serde_json::from_str(&text) {
        Ok(l) => l,
        Err(e) => {
            log::warn!("connections.json 解析失败：{e}，已备份为 .bak");
            persist_corrupt_config_backup(&path, &text);
            return Vec::new();
        }
    };
    // 检测是否存在旧明文（需要迁移）
    let is_plain = |s: &str| !s.is_empty() && !s.starts_with(ENC_PREFIX);
    let needs_migrate = list.iter().any(|c| {
        is_plain(&c.password)
            || is_plain(&c.passphrase)
            || is_plain(&c.jump_password)
            || is_plain(&c.jump_passphrase)
    });
    // 解密到内存明文。解不开就留空并打标——绝不能把 `enc:v1:` 原串留在内存里，
    // 否则用户一点保存就会把密文当明文再加密一层，连手工抢救的机会都没了。
    for c in &mut list {
        c.password = decrypt_field(&c.password, &mut c.password_decrypt_failed);
        c.passphrase = decrypt_field(&c.passphrase, &mut c.passphrase_decrypt_failed);
        c.jump_password = decrypt_field(&c.jump_password, &mut c.jump_password_decrypt_failed);
        c.jump_passphrase =
            decrypt_field(&c.jump_passphrase, &mut c.jump_passphrase_decrypt_failed);
        c.prev_name = c.name.clone();
        c.prev_host = c.host.clone();
        c.prev_username = c.username.clone();
    }
    if needs_migrate {
        if let Err(e) = save(&list) {
            log::warn!("明文密码迁移加密失败，保留原文件不覆盖：{e}");
        }
    }
    list
}

/// 读盘但不解密。保存时若内存里某秘密字段是空的，用这里的旧密文补回去，
/// 避免「解不开 → 内存留空 → 点连接/保存」把磁盘上唯一的密文写成空串。
fn load_encrypted_file() -> Vec<SavedConnection> {
    let Some(path) = config_path() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn keep_if_empty(new: &mut String, old: &str, restore: bool) {
    if restore && new.is_empty() && !old.is_empty() {
        *new = old.to_string();
    }
}

fn find_previous<'a>(
    previous: &'a [SavedConnection],
    e: &SavedConnection,
) -> Option<&'a SavedConnection> {
    previous
        .iter()
        .find(|p| p.name == e.name && p.host == e.host && p.username == e.username)
        .or_else(|| {
            if e.prev_name.is_empty() && e.prev_host.is_empty() {
                None
            } else {
                previous.iter().find(|p| {
                    p.name == e.prev_name && p.host == e.prev_host && p.username == e.prev_username
                })
            }
        })
}

/// 写回连接列表（密码/口令加密后落盘）。
/// 任一秘密字段加密失败则整次保存中止，避免静默写入明文密码。
pub fn save(list: &[SavedConnection]) -> Result<(), String> {
    let Some(path) = config_path() else {
        return Err(match crate::i18n::current() {
            crate::i18n::Lang::Zh => "无法定位配置目录".into(),
            crate::i18n::Lang::En => "Config directory unavailable".into(),
        });
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let previous = load_encrypted_file();
    let mut encrypted = Vec::with_capacity(list.len());
    for c in list {
        let mut e = c.clone();
        e.password = encrypt_secret(&c.password)?;
        e.passphrase = encrypt_secret(&c.passphrase)?;
        e.jump_password = encrypt_secret(&c.jump_password)?;
        e.jump_passphrase = encrypt_secret(&c.jump_passphrase)?;
        if let Some(old) = find_previous(&previous, c) {
            // 只在「解不开所以内存是空的」时保留磁盘密文。用户故意清空口令/密码必须能写空。
            keep_if_empty(&mut e.password, &old.password, c.password_decrypt_failed);
            keep_if_empty(
                &mut e.passphrase,
                &old.passphrase,
                c.passphrase_decrypt_failed,
            );
            keep_if_empty(
                &mut e.jump_password,
                &old.jump_password,
                c.jump_password_decrypt_failed,
            );
            keep_if_empty(
                &mut e.jump_passphrase,
                &old.jump_passphrase,
                c.jump_passphrase_decrypt_failed,
            );
        }
        encrypted.push(e);
    }
    let json = serde_json::to_string_pretty(&encrypted).map_err(|e| e.to_string())?;
    write_atomic(&path, &json).map_err(|e| e.to_string())?;
    restrict_perms(&path);
    Ok(())
}

// ———————————————————————— 导入 ~/.ssh/config ————————————————————————

/// 一个 Host 块的原始字段。
#[derive(Default, Clone)]
struct SshHostBlock {
    patterns: Vec<String>,
    hostname: String,
    user: String,
    port: String,
    identity: String,
    proxyjump: String,
}

/// 拆分一行为 (关键字, 值)，兼容 `Key Value` 与 `Key=Value`（含周围空格）。
fn split_kv(line: &str) -> (&str, &str) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
        i += 1;
    }
    let key = &line[..i];
    let rest = line[i..].trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
    (key, rest.trim_matches('"'))
}

/// 解析 ProxyJump 值：可能是配置内别名，或 `user@host:port`。返回 (use_jump, host, port, user)。
fn parse_proxyjump(
    val: &str,
    blocks: &[SshHostBlock],
    default_user: &str,
) -> (bool, String, u16, String) {
    let v = val.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("none") {
        return (false, String::new(), 22, String::new());
    }
    let first = v.split(',').next().unwrap_or(v).trim(); // 多跳取第一跳
    // 先拆出显式 user@ 与 :port，再拿主机段查配置别名（支持 `ProxyJump ops@bastion`）。
    let (explicit_user, rest) = match first.split_once('@') {
        Some((u, r)) => (Some(u), r),
        None => (None, first),
    };
    let (host_part, explicit_port) = if rest.starts_with('[') {
        let (h, p) = split_host_port(rest);
        let has_port = rest.contains("]:");
        (h, has_port.then_some(p))
    } else if rest.matches(':').count() == 1 {
        let (h, p) = split_host_port(rest);
        (h, Some(p))
    } else {
        (rest.to_string(), None)
    };
    if let Some(b) = blocks
        .iter()
        .find(|b| b.patterns.iter().any(|p| p == &host_part))
    {
        let host = if b.hostname.is_empty() {
            host_part
        } else {
            b.hostname.clone()
        };
        let user = explicit_user
            .map(str::to_string)
            .or_else(|| (!b.user.is_empty()).then(|| b.user.clone()))
            .unwrap_or_else(|| default_user.to_string());
        let port = explicit_port.unwrap_or_else(|| b.port.parse().unwrap_or(22));
        return (true, host, port, user);
    }
    let user = explicit_user.unwrap_or(default_user).to_string();
    let (host, port) = split_host_port(rest);
    (true, host, port, user)
}

/// 从 `host` / `host:port` / `[v6]` / `[v6]:port` / 裸 `v6` 中拆出 (host, port)，端口缺省 22。
///
/// 直接 `split_once(':')` 会在 IPv6 地址内部的第一个冒号处误拆（`[2001:db8::1]:2222` →
/// host=`[2001`、端口解析失败静默回退 22），生成不可连接的跳板机配置。这里显式处理方括号
/// 形式与裸 IPv6 字面量（冒号多于一个即判为无端口的 v6）。
fn split_host_port(rest: &str) -> (String, u16) {
    // `[v6]` 或 `[v6]:port`
    if let Some(after) = rest.strip_prefix('[') {
        if let Some((h, tail)) = after.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(22);
            return (h.to_string(), port);
        }
        return (rest.to_string(), 22); // 畸形（有 [ 无 ]）：整体当主机
    }
    // 无方括号且冒号多于一个 → 裸 IPv6 字面量，无端口，整体当主机
    if rest.matches(':').count() > 1 {
        return (rest.to_string(), 22);
    }
    match rest.split_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().unwrap_or(22)),
        None => (rest.to_string(), 22),
    }
}

/// 解析 `~/.ssh/config`，产出可导入的连接列表（跳过通配 Host；无 IdentityFile 默认用 agent）。
pub fn import_ssh_config() -> Vec<SavedConnection> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(home.join(".ssh").join("config")) else {
        return Vec::new();
    };
    let default_user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "root".into());
    parse_ssh_config_text(&text, &default_user)
}

/// 纯解析（便于测试）：从 ssh_config 文本生成连接列表。
fn parse_ssh_config_text(text: &str, default_user: &str) -> Vec<SavedConnection> {
    let mut blocks: Vec<SshHostBlock> = Vec::new();
    let mut cur: Option<SshHostBlock> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (kw, val) = split_kv(line);
        match kw.to_ascii_lowercase().as_str() {
            "host" => {
                if let Some(b) = cur.take() {
                    blocks.push(b);
                }
                cur = Some(SshHostBlock {
                    patterns: val.split_whitespace().map(|s| s.to_string()).collect(),
                    ..Default::default()
                });
            }
            "match" => {
                // OpenSSH Match 块结束上一个 Host 块，防止其内部指令串改前一个 Host 的参数
                if let Some(b) = cur.take() {
                    blocks.push(b);
                }
            }
            other => {
                // OpenSSH 语义为 first-match-wins：仅在字段尚空时采用首个值
                if let Some(b) = cur.as_mut() {
                    match other {
                        "hostname" if b.hostname.is_empty() => b.hostname = val.to_string(),
                        "user" if b.user.is_empty() => b.user = val.to_string(),
                        "port" if b.port.is_empty() => b.port = val.to_string(),
                        "identityfile" if b.identity.is_empty() => b.identity = val.to_string(),
                        "proxyjump" if b.proxyjump.is_empty() => b.proxyjump = val.to_string(),
                        _ => {}
                    }
                }
            }
        }
    }
    if let Some(b) = cur.take() {
        blocks.push(b);
    }

    let mut out = Vec::new();
    for b in &blocks {
        // 排除通配符与 `!` 否定模式；多别名行（如 `Host web1 web2`）逐一导入。
        let names: Vec<&String> = b
            .patterns
            .iter()
            .filter(|p| !p.starts_with('!') && !p.contains('*') && !p.contains('?'))
            .collect();
        if names.is_empty() {
            continue;
        }
        let (auth_kind, key_path) = if b.identity.is_empty() {
            ("agent".to_string(), String::new())
        } else {
            ("key".to_string(), expand_tilde(&b.identity))
        };
        let (use_jump, jh, jp, ju) = parse_proxyjump(&b.proxyjump, &blocks, default_user);
        for name in names {
            out.push(SavedConnection {
                name: name.clone(),
                host: if b.hostname.is_empty() {
                    name.clone()
                } else {
                    b.hostname.clone()
                },
                port: b.port.parse().unwrap_or(22),
                username: if b.user.is_empty() {
                    default_user.to_string()
                } else {
                    b.user.clone()
                },
                auth_kind: auth_kind.clone(),
                forward_agent: false,
                forward_x11: false,
                password: String::new(),
                key_path: key_path.clone(),
                passphrase: String::new(),
                use_jump,
                jump_host: jh.clone(),
                jump_port: jp,
                jump_username: ju.clone(),
                jump_auth_kind: "agent".into(),
                jump_password: String::new(),
                jump_key_path: String::new(),
                jump_passphrase: String::new(),
                group: crate::i18n::tr("导入", "Imported").to_string(),
                tags: String::new(),
                ..Default::default()
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_connection_default_off() {
        let c: SavedConnection = serde_json::from_str(r#"{"name":"x","host":"h"}"#).unwrap();
        assert!(!c.persistent_session);
    }

    #[test]
    fn saved_connection_tunnel_defaults() {
        let c: SavedConnection = serde_json::from_str(r#"{"name":"x","host":"h"}"#).unwrap();
        assert!(!c.reverse_tunnel);
        assert_eq!(c.reverse_tunnel_remote_port, 0);
        assert_eq!(c.reverse_tunnel_local_port, 22);
    }

    #[test]
    fn saved_connection_tunnel_roundtrip() {
        let c = SavedConnection {
            reverse_tunnel: true,
            reverse_tunnel_remote_port: 2231,
            reverse_tunnel_local_port: 2200,
            ..Default::default()
        };
        let back: SavedConnection = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(back.reverse_tunnel);
        assert_eq!((back.reverse_tunnel_remote_port, back.reverse_tunnel_local_port), (2231, 2200));
    }

    #[test]
    fn saved_connection_persistent_roundtrip() {
        let c = SavedConnection { persistent_session: true, ..Default::default() };
        let back: SavedConnection = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(back.persistent_session);
    }

    #[test]
    fn parse_ssh_config_basic() {
        let cfg = "\
# comment
Host *
    ServerAliveInterval 30

Host web
    HostName 10.0.0.5
    User deploy
    Port 2222
    IdentityFile /home/me/.ssh/id_ed25519

Host db
    HostName db.internal
    ProxyJump web

Host pat-*
    User skip
";
        let list = parse_ssh_config_text(cfg, "fallback");
        // 通配块（Host *、Host pat-*）被跳过，剩 web / db
        assert_eq!(list.len(), 2);

        let web = &list[0];
        assert_eq!(web.name, "web");
        assert_eq!(web.host, "10.0.0.5");
        assert_eq!(web.username, "deploy");
        assert_eq!(web.port, 2222);
        assert_eq!(web.auth_kind, "key");
        assert_eq!(web.key_path, "/home/me/.ssh/id_ed25519");
        assert!(!web.use_jump);

        let db = &list[1];
        assert_eq!(db.name, "db");
        assert_eq!(db.host, "db.internal");
        assert_eq!(db.username, "fallback"); // 无 User → 默认用户
        assert_eq!(db.auth_kind, "agent"); // 无 IdentityFile → agent
        assert!(db.use_jump);
        // ProxyJump web → 解析为 web 的 HostName/User/Port
        assert_eq!(db.jump_host, "10.0.0.5");
        assert_eq!(db.jump_username, "deploy");
        assert_eq!(db.jump_port, 2222);
    }

    #[test]
    fn parse_proxyjump_userhostport() {
        let (uj, h, p, u) = parse_proxyjump("bastion@gw.example.com:2200", &[], "me");
        assert!(uj);
        assert_eq!(h, "gw.example.com");
        assert_eq!(p, 2200);
        assert_eq!(u, "bastion");
    }

    #[test]
    fn parse_proxyjump_ipv6() {
        // 带端口的方括号 IPv6：host 应是纯地址、端口正确解析（旧实现会拆成 host=`[2001`、端口回退 22）
        let (_, h, p, _) = parse_proxyjump("u@[2001:db8::1]:2222", &[], "me");
        assert_eq!(h, "2001:db8::1");
        assert_eq!(p, 2222);
        // 方括号无端口 → 缺省 22
        let (_, h, p, _) = parse_proxyjump("[2001:db8::1]", &[], "me");
        assert_eq!(h, "2001:db8::1");
        assert_eq!(p, 22);
        // 裸 IPv6 字面量（无端口）：整体当主机，不被内部冒号误拆
        let (_, h, p, _) = parse_proxyjump("fe80::1", &[], "me");
        assert_eq!(h, "fe80::1");
        assert_eq!(p, 22);
        // 常规 host:port 不受影响
        let (_, h, p, _) = parse_proxyjump("gw:2200", &[], "me");
        assert_eq!(h, "gw");
        assert_eq!(p, 2200);
    }

    #[test]
    fn empty_in_memory_secret_does_not_clobber_existing_ciphertext() {
        let mut new = String::new();
        keep_if_empty(&mut new, "enc:v1:abc", true);
        assert_eq!(new, "enc:v1:abc");
        let mut typed = "hunter2".to_string();
        keep_if_empty(&mut typed, "enc:v1:abc", true);
        assert_eq!(typed, "hunter2");
        let mut cleared = String::new();
        keep_if_empty(&mut cleared, "enc:v1:abc", false);
        assert!(cleared.is_empty(), "用户故意清空时不得把旧密文填回去");
    }

    #[test]
    fn empty_password_does_not_block_direct_connect() {
        let c = SavedConnection {
            auth_kind: "password".into(),
            ..SavedConnection::default()
        };
        assert!(
            c.blocked_secrets().is_empty(),
            "合法空密码必须能直接连，不能当成没填"
        );
    }

    #[test]
    fn only_secrets_this_login_will_use_block_direct_connect() {
        let mut c = SavedConnection {
            auth_kind: "key".into(),
            password_decrypt_failed: true,
            passphrase_decrypt_failed: true,
            use_jump: false,
            jump_password_decrypt_failed: true,
            jump_passphrase_decrypt_failed: true,
            ..SavedConnection::default()
        };
        assert_eq!(c.blocked_secrets(), vec![BlockedSecret::Passphrase]);
        c.passphrase_decrypt_failed = false;
        c.use_jump = true;
        c.jump_auth_kind = "password".into();
        assert_eq!(c.blocked_secrets(), vec![BlockedSecret::JumpPassword]);
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_config_backup_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ishell-conn-bak-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("connections.json");
        // 故意用宽松 umask 风格先写一份，确认备份路径不会继承成 0644。
        let plain = r#"[{"password":"legacy-plaintext-secret"}] NOT_JSON"#;
        persist_corrupt_config_backup(&path, plain);
        let bak = path.with_extension("json.bak");
        let meta = std::fs::metadata(&bak).expect("bak exists");
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "损坏配置备份须为 0600，实际 {mode:#o}");
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), plain);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
