use crate::proto::{AuthMethod, ConnectConfig, JumpHost};
use crate::store::{self, SavedConnection};

use super::{AuthKind, ConnectForm};

fn decrypt_reenter_notice(c: &SavedConnection) -> Option<String> {
    let parts: Vec<&str> = c
        .blocked_secrets()
        .into_iter()
        .map(|s| match s {
            store::BlockedSecret::Password => crate::i18n::tr("登录密码", "login password"),
            store::BlockedSecret::Passphrase => crate::i18n::tr("私钥口令", "key passphrase"),
            store::BlockedSecret::JumpPassword => crate::i18n::tr("跳板密码", "jump password"),
            store::BlockedSecret::JumpPassphrase => {
                crate::i18n::tr("跳板私钥口令", "jump key passphrase")
            }
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    let joined_zh_en = parts.join(if crate::i18n::current() == crate::i18n::Lang::Zh {
        "、"
    } else {
        ", "
    });
    Some(if store::key_storage() == store::KeyStorage::None {
        match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!(
                "{joined_zh_en}解不开，而且主密钥暂时不可用（钥匙串超时或被锁定）。填上之后这次可以连接，但保存不了；请等钥匙串恢复后再保存。不要删除 connections.json。"
            ),
            crate::i18n::Lang::En => format!(
                "{joined_zh_en} could not be decrypted, and the master key is temporarily unavailable (keychain timed out or is locked). You can connect with what you type, but it will not be saved. Wait for the keychain, then save. Do not delete connections.json."
            ),
        }
    } else {
        match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!(
                "{joined_zh_en}解不开（主密钥已更换）。请重新填写后再点「连接」——会按现在的密钥重新保存。"
            ),
            crate::i18n::Lang::En => format!(
                "{joined_zh_en} could not be decrypted (master key changed). Re-enter, then Connect — it will be re-saved with the current key."
            ),
        }
    })
}

impl ConnectForm {
    pub(super) fn open_import_dialog(&mut self) {
        let imported = store::import_ssh_config();
        if imported.is_empty() {
            self.notice = Some(
                crate::i18n::tr(
                    "未找到 ~/.ssh/config 或无可导入主机",
                    "No ~/.ssh/config hosts found",
                )
                .into(),
            );
        } else {
            self.import_candidates = Some(imported.into_iter().map(|c| (c, true)).collect());
        }
    }

    pub(super) fn apply_import(&mut self) {
        let Some(cands) = self.import_candidates.take() else {
            return;
        };
        // 与 save_current 一致：先在候选副本上合并，仅当 store::save 成功才提交到 self.saved
        // 并同步刷新 prev_*（防止保存失败污染内存态，或重导入改 username 后再改名丢失未解密密文）。
        let mut candidate = self.saved.clone();
        let mut touched: Vec<usize> = Vec::new();
        let mut added = 0;
        let mut updated = 0;
        for (c, sel) in cands {
            if !sel {
                continue;
            }
            if let Some(i) = candidate
                .iter()
                .position(|s| s.name == c.name && s.host == c.host)
            {
                let slot = &mut candidate[i];
                // 仅合并 SSH 配置字段：保留用户已保存的密码、私钥口令、分组/标签、转发选项及
                // 未解密密文的保留标记（*_decrypt_failed / prev_*），防止重导入清空凭据。
                slot.port = c.port;
                slot.username = c.username;
                if c.auth_kind == "key" && !c.key_path.is_empty() {
                    slot.auth_kind = c.auth_kind;
                    slot.key_path = c.key_path;
                }
                if c.use_jump {
                    slot.use_jump = true;
                    slot.jump_host = c.jump_host;
                    slot.jump_port = c.jump_port;
                    slot.jump_username = c.jump_username;
                    if c.jump_auth_kind == "key" && !c.jump_key_path.is_empty() {
                        slot.jump_auth_kind = c.jump_auth_kind;
                        slot.jump_key_path = c.jump_key_path;
                    }
                }
                touched.push(i);
                updated += 1;
            } else {
                candidate.push(c);
                touched.push(candidate.len() - 1);
                added += 1;
            }
        }
        match store::save(&candidate) {
            Ok(()) => {
                for i in touched {
                    candidate[i].prev_name = candidate[i].name.clone();
                    candidate[i].prev_host = candidate[i].host.clone();
                    candidate[i].prev_username = candidate[i].username.clone();
                }
                self.saved = candidate;
                self.error = None;
                self.notice = Some(match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("已导入：新增 {added}，更新 {updated}"),
                    crate::i18n::Lang::En => format!("Imported: {added} new, {updated} updated"),
                });
            }
            Err(e) => {
                self.notice = None;
                self.error = Some(e);
            }
        }
    }

    pub(super) fn reset_form(&mut self) {
        self.name.clear();
        self.host.clear();
        self.port = "22".into();
        self.username = "root".into();
        self.password.clear();
        self.key_path.clear();
        self.passphrase.clear();
        self.auth = AuthKind::Password;
        self.forward_agent = false;
        self.forward_x11 = false;
        self.persistent_session = false;
        self.group.clear();
        self.tags.clear();
        self.use_jump = false;
        self.j_host.clear();
        self.j_port = "22".into();
        self.j_username = "root".into();
        self.j_password.clear();
        self.j_key_path.clear();
        self.j_passphrase.clear();
        self.j_auth = AuthKind::Password;
        self.error = None;
        self.notice = None;
        self.editing = None;
    }

    pub(super) fn load_saved(&mut self, i: usize) {
        let c = self.saved[i].clone();
        self.notice = decrypt_reenter_notice(&c);
        self.editing = Some((c.name.clone(), c.host.clone()));
        self.name = c.name;
        self.host = c.host;
        self.port = c.port.to_string();
        self.username = c.username;
        self.password = c.password;
        self.key_path = c.key_path;
        self.passphrase = c.passphrase;
        self.auth = match c.auth_kind.as_str() {
            "key" => AuthKind::Key,
            "agent" => AuthKind::Agent,
            "interactive" => AuthKind::Interactive,
            _ => AuthKind::Password,
        };
        self.forward_agent = c.forward_agent;
        self.forward_x11 = c.forward_x11;
        self.persistent_session = c.persistent_session;
        self.group = c.group;
        self.tags = c.tags;
        self.use_jump = c.use_jump;
        self.j_host = c.jump_host;
        self.j_port = c.jump_port.to_string();
        self.j_username = c.jump_username;
        self.j_password = c.jump_password;
        self.j_key_path = c.jump_key_path;
        self.j_passphrase = c.jump_passphrase;
        self.j_auth = match c.jump_auth_kind.as_str() {
            "key" => AuthKind::Key,
            "agent" => AuthKind::Agent,
            _ => AuthKind::Password,
        };
        self.error = None;
    }

    pub(super) fn save_current(&mut self) {
        let name = if self.name.trim().is_empty() {
            format!("{}@{}", self.username.trim(), self.host.trim())
        } else {
            self.name.trim().to_string()
        };
        let prev = match &self.editing {
            Some((on, oh)) => self
                .saved
                .iter()
                .find(|c| &c.name == on && &c.host == oh)
                .cloned(),
            None => None,
        };
        let still_failed = |typed: &str, was_failed: bool| typed.is_empty() && was_failed;
        let entry = SavedConnection {
            name: name.clone(),
            host: self.host.trim().to_string(),
            port: self.port.trim().parse().unwrap_or(22),
            username: self.username.trim().to_string(),
            auth_kind: match self.auth {
                AuthKind::Key => "key".into(),
                AuthKind::Agent => "agent".into(),
                AuthKind::Interactive => "interactive".into(),
                AuthKind::Password => "password".into(),
            },
            forward_agent: self.forward_agent,
            forward_x11: self.forward_x11,
            persistent_session: self.persistent_session,
            reverse_tunnel: prev.as_ref().is_some_and(|p| p.reverse_tunnel),
            reverse_tunnel_remote_port: prev.as_ref().map_or(0, |p| p.reverse_tunnel_remote_port),
            reverse_tunnel_local_port: prev.as_ref().map_or(22, |p| p.reverse_tunnel_local_port),
            password: self.password.clone(),
            key_path: self.key_path.trim().to_string(),
            passphrase: self.passphrase.clone(),
            use_jump: self.use_jump,
            jump_host: self.j_host.trim().to_string(),
            jump_port: self.j_port.trim().parse().unwrap_or(22),
            jump_username: self.j_username.trim().to_string(),
            jump_auth_kind: match self.j_auth {
                AuthKind::Key => "key".into(),
                AuthKind::Agent => "agent".into(),
                AuthKind::Interactive => "interactive".into(),
                AuthKind::Password => "password".into(),
            },
            jump_password: self.j_password.clone(),
            jump_key_path: self.j_key_path.trim().to_string(),
            jump_passphrase: self.j_passphrase.clone(),
            group: self.group.trim().to_string(),
            tags: self.tags.trim().to_string(),
            password_decrypt_failed: still_failed(
                &self.password,
                prev.as_ref().is_some_and(|p| p.password_decrypt_failed),
            ),
            passphrase_decrypt_failed: still_failed(
                &self.passphrase,
                prev.as_ref().is_some_and(|p| p.passphrase_decrypt_failed),
            ),
            jump_password_decrypt_failed: still_failed(
                &self.j_password,
                prev.as_ref()
                    .is_some_and(|p| p.jump_password_decrypt_failed),
            ),
            jump_passphrase_decrypt_failed: still_failed(
                &self.j_passphrase,
                prev.as_ref()
                    .is_some_and(|p| p.jump_passphrase_decrypt_failed),
            ),
            prev_name: prev
                .as_ref()
                .map(|p| p.prev_name.clone())
                .unwrap_or_default(),
            prev_host: prev
                .as_ref()
                .map(|p| p.prev_host.clone())
                .unwrap_or_default(),
            prev_username: prev
                .as_ref()
                .map(|p| p.prev_username.clone())
                .unwrap_or_default(),
        };
        // 先在候选副本上应用修改并写盘，保存成功后再提交内存态并刷新 prev_*：
        // 1) 写盘失败时不会把未保存的修改留在 self.saved；
        // 2) 连续两次改名保存时，prev_* 指向最新落盘的 (name, host, username)，不会丢失未解密密文。
        let mut candidate = self.saved.clone();
        let target_idx = match &self.editing {
            Some((on, oh)) => candidate.iter().position(|c| &c.name == on && &c.host == oh),
            None => candidate
                .iter()
                .position(|c| c.name == name && c.host == entry.host),
        };
        let slot_idx = if let Some(i) = target_idx {
            candidate[i] = entry.clone();
            i
        } else {
            candidate.push(entry.clone());
            candidate.len() - 1
        };
        match store::save(&candidate) {
            Ok(()) => {
                candidate[slot_idx].prev_name = entry.name.clone();
                candidate[slot_idx].prev_host = entry.host.clone();
                candidate[slot_idx].prev_username = entry.username.clone();
                self.saved = candidate;
                self.editing = Some((entry.name, entry.host));
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn editing_saved(&self) -> Option<&SavedConnection> {
        let (on, oh) = self.editing.as_ref()?;
        self.saved.iter().find(|c| &c.name == on && &c.host == oh)
    }

    pub(super) fn build(&self) -> Result<ConnectConfig, String> {
        if self.host.trim().is_empty() {
            return Err(crate::i18n::tr("请填写主机地址", "Enter host").into());
        }
        let port: u16 = self
            .port
            .trim()
            .parse()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| crate::i18n::tr("端口非法", "Invalid port").to_string())?;
        if self.username.trim().is_empty() {
            return Err(crate::i18n::tr("请填写用户名", "Enter user").into());
        }
        let auth = match self.auth {
            AuthKind::Password => {
                if self.password.is_empty()
                    && self
                        .editing_saved()
                        .is_some_and(|c| c.password_decrypt_failed)
                {
                    return Err(crate::i18n::tr("请重新填写密码", "Re-enter password").into());
                }
                AuthMethod::Password(self.password.clone())
            }
            AuthKind::Agent => AuthMethod::Agent,
            AuthKind::Interactive => AuthMethod::Interactive,
            AuthKind::Key => {
                if self.key_path.trim().is_empty() {
                    return Err(crate::i18n::tr("请填写私钥路径", "Enter key file").into());
                }
                if self.passphrase.is_empty()
                    && self
                        .editing_saved()
                        .is_some_and(|c| c.passphrase_decrypt_failed)
                {
                    return Err(
                        crate::i18n::tr("请重新填写私钥口令", "Re-enter key passphrase").into(),
                    );
                }
                AuthMethod::KeyFile {
                    path: self.key_path.trim().to_string(),
                    passphrase: if self.passphrase.is_empty() {
                        None
                    } else {
                        Some(self.passphrase.clone())
                    },
                }
            }
        };
        let jump = if self.use_jump {
            if self.j_host.trim().is_empty() {
                return Err(crate::i18n::tr("请填写跳板主机地址", "Enter jump host").into());
            }
            let jport: u16 = self
                .j_port
                .trim()
                .parse()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| crate::i18n::tr("跳板端口非法", "Invalid jump port").to_string())?;
            if self.j_username.trim().is_empty() {
                return Err(crate::i18n::tr("请填写跳板用户名", "Enter jump user").into());
            }
            let jauth = match self.j_auth {
                AuthKind::Password => {
                    if self.j_password.is_empty()
                        && self
                            .editing_saved()
                            .is_some_and(|c| c.jump_password_decrypt_failed)
                    {
                        return Err(crate::i18n::tr(
                            "请重新填写跳板密码",
                            "Re-enter jump password",
                        )
                        .into());
                    }
                    AuthMethod::Password(self.j_password.clone())
                }
                AuthKind::Agent => AuthMethod::Agent,
                AuthKind::Interactive => AuthMethod::Interactive,
                AuthKind::Key => {
                    if self.j_key_path.trim().is_empty() {
                        return Err(
                            crate::i18n::tr("请填写跳板私钥路径", "Enter jump key file").into()
                        );
                    }
                    if self.j_passphrase.is_empty()
                        && self
                            .editing_saved()
                            .is_some_and(|c| c.jump_passphrase_decrypt_failed)
                    {
                        return Err(crate::i18n::tr(
                            "请重新填写跳板私钥口令",
                            "Re-enter jump key passphrase",
                        )
                        .into());
                    }
                    AuthMethod::KeyFile {
                        path: self.j_key_path.trim().to_string(),
                        passphrase: if self.j_passphrase.is_empty() {
                            None
                        } else {
                            Some(self.j_passphrase.clone())
                        },
                    }
                }
            };
            Some(JumpHost {
                host: self.j_host.trim().to_string(),
                port: jport,
                username: self.j_username.trim().to_string(),
                auth: jauth,
            })
        } else {
            None
        };
        Ok(ConnectConfig {
            host: self.host.trim().to_string(),
            port,
            username: self.username.trim().to_string(),
            auth,
            label: self.name.trim().to_string(),
            jump,
            forward_agent: self.forward_agent,
            forward_x11: self.forward_x11,
            transport: crate::proto::Transport::Ssh,
            persistent_session: self.persistent_session,
            tmux_session: None,
            reverse_tunnel: None,
        })
    }
}
