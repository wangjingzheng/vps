//! 连接对话框：左侧已保存连接列表，右侧录入主机/端口/用户名 + 密码或私钥。

use crate::store::{self, SavedConnection};

mod dialogs;
mod form;
mod form_view;
mod form_widgets;
mod list_view;
mod ui;

#[derive(Clone, PartialEq)]
enum AuthKind {
    Password,
    Key,
    // 本机 ssh-agent
    Agent,
    // 键盘交互（支持 OTP / 二次验证）
    Interactive,
}

#[derive(PartialEq)]
enum Mode {
    // 快速连接列表（默认）
    List,
    // 新建 / 编辑表单
    Form,
}

/// 对话框表单状态（在 App 中长期持有）。
pub struct ConnectForm {
    pub open: bool,
    mode: Mode,
    name: String,
    host: String,
    port: String,
    username: String,
    password: String,
    key_path: String,
    passphrase: String,
    auth: AuthKind,
    forward_agent: bool,
    forward_x11: bool,
    persistent_session: bool,
    /// 反向隧道：是否开启、服务器端口、本机端口（输入框原文）
    reverse_tunnel: bool,
    rt_remote_port: String,
    rt_local_port: String,
    group: String,
    tags: String,
    search: String,
    use_jump: bool,
    j_host: String,
    j_port: String,
    j_username: String,
    j_password: String,
    j_key_path: String,
    j_passphrase: String,
    j_auth: AuthKind,
    error: Option<String>,
    saved: Vec<SavedConnection>,
    sel: Option<usize>,
    confirm_delete: Option<usize>,
    notice: Option<String>,
    import_candidates: Option<Vec<(SavedConnection, bool)>>,
    editing: Option<(String, String)>,
    focus_host: bool,
    /// 帮助截图（`help_demo`）时直接显示这种主密钥存放方式，不去读钥匙串：
    /// 新编译的程序读钥匙串会弹授权框，超时还会显示成红色的「主密钥不可用」。
    demo_key_storage: Option<store::KeyStorage>,
    /// 帮助截图：把表单一直滚在最底下（持久会话、反向隧道和「连接」按钮在那儿）。
    demo_scroll_to_end: bool,
}

impl Default for ConnectForm {
    fn default() -> Self {
        Self {
            open: false,
            mode: Mode::List,
            name: String::new(),
            host: String::new(),
            port: "22".into(),
            username: "root".into(),
            password: String::new(),
            key_path: String::new(),
            passphrase: String::new(),
            auth: AuthKind::Password,
            forward_agent: false,
            forward_x11: false,
            persistent_session: false,
            reverse_tunnel: false,
            rt_remote_port: String::new(),
            rt_local_port: "22".into(),
            group: String::new(),
            tags: String::new(),
            search: String::new(),
            use_jump: false,
            j_host: String::new(),
            j_port: "22".into(),
            j_username: "root".into(),
            j_password: String::new(),
            j_key_path: String::new(),
            j_passphrase: String::new(),
            j_auth: AuthKind::Password,
            error: None,
            saved: store::load(),
            sel: None,
            confirm_delete: None,
            notice: None,
            import_candidates: None,
            editing: None,
            focus_host: false,
            demo_key_storage: None,
            demo_scroll_to_end: false,
        }
    }
}

impl ConnectForm {
    /// 打开对话框：始终回到「快速连接」列表并从磁盘重新加载，确保已保存的连接可见。
    pub fn open_dialog(&mut self) {
        self.open = true;
        self.mode = Mode::List;
        self.saved = store::load();
        self.error = None;
        self.notice = None;
        self.sel = None;
        self.editing = None;
        self.confirm_delete = None;
        self.import_candidates = None;
    }

    /// 自检：直接打开到新建表单（仅供截图）。
    pub fn open_form_for_demo(&mut self) {
        self.open = true;
        self.mode = Mode::Form;
        self.reset_form();
        self.focus_host = true;
    }

    /// 帮助文档的截图（`ISHELL_DEMO_HELP=form|options|tunnel|list`）：只用文档保留地址
    /// 203.0.113.10 和虚构用户名 zhangsan。form = 填好的连接窗口（上半截），
    /// options = 滚到底、勾了持久会话，tunnel = 再勾上反向隧道，list = 「快速连接」里存着这一台。
    pub fn help_demo(&mut self, which: &str) {
        self.open = true;
        if which == "list" {
            self.mode = Mode::List;
            self.sel = None;
            self.saved = vec![SavedConnection {
                name: "我的服务器".into(),
                host: "203.0.113.10".into(),
                port: 22,
                username: "zhangsan".into(),
                persistent_session: true,
                ..Default::default()
            }];
            return;
        }
        self.mode = Mode::Form;
        self.reset_form();
        self.name = "我的服务器".into();
        self.host = "203.0.113.10".into();
        self.port = "22".into();
        self.username = "zhangsan".into();
        self.auth = AuthKind::Password;
        self.password = "example-password".into();
        self.persistent_session = true;
        self.reverse_tunnel = which == "tunnel";
        self.rt_remote_port = if self.reverse_tunnel { "2231".into() } else { String::new() };
        self.demo_key_storage = Some(store::KeyStorage::Keychain);
        self.demo_scroll_to_end = which != "form";
    }

    /// 自检：打开导入选择对话框（仅供截图）。
    pub fn open_import_demo(&mut self) {
        self.open = true;
        self.mode = Mode::List;
        let mk = |n: &str, h: &str, u: &str, a: &str| {
            (
                SavedConnection {
                    name: n.into(),
                    host: h.into(),
                    port: 22,
                    username: u.into(),
                    auth_kind: a.into(),
                    ..Default::default()
                },
                true,
            )
        };
        self.import_candidates = Some(vec![
            mk("web", "10.0.0.5", "deploy", "key"),
            mk("db", "db.internal", "root", "agent"),
            mk("gw", "gw.example.com", "admin", "password"),
        ]);
    }

    /// 自检：打开分组列表（仅供截图）。
    pub fn open_list_demo(&mut self) {
        self.open = true;
        self.mode = Mode::List;
        let mk = |n: &str, h: &str, u: &str, g: &str, t: &str| SavedConnection {
            name: n.into(),
            host: h.into(),
            port: 22,
            username: u.into(),
            group: g.into(),
            tags: t.into(),
            ..Default::default()
        };
        self.saved = vec![
            mk("生产 Web", "10.0.0.5", "deploy", "生产环境", "web,nginx"),
            mk("生产 DB", "10.0.0.9", "root", "生产环境", "db,mysql"),
            mk("测试机", "192.168.1.20", "test", "测试环境", "qa"),
            mk("跳板机", "gw.example.com", "admin", "测试环境", "bastion"),
            mk("家里 NAS", "192.168.50.2", "nas", "", "home"),
        ];
    }

    /// 自检：打开删除确认对话框（仅供截图）。
    pub fn open_delete_demo(&mut self) {
        self.open = true;
        self.mode = Mode::List;
        self.saved = vec![SavedConnection {
            name: "生产数据库".into(),
            host: "10.0.0.9".into(),
            port: 22,
            username: "root".into(),
            ..Default::default()
        }];
        self.confirm_delete = Some(0);
    }
}

#[cfg(test)]
mod help_demo_tests {
    use super::*;
    use crate::proto::ReverseTunnel;

    /// 帮助截图用的示例连接：能通过表单校验（截出来的就是一个真能填成的样子），
    /// 只用文档保留地址和虚构用户名，不碰钥匙串。
    #[test]
    fn help_demo_shows_a_valid_example_connection() {
        let mut f = ConnectForm::default();
        f.help_demo("form");
        assert!(f.open && f.mode == Mode::Form);
        let cfg = f.build().expect("示例连接应能通过校验");
        assert_eq!(cfg.host, "203.0.113.10");
        assert_eq!(cfg.username, "zhangsan");
        assert!(cfg.persistent_session);
        assert!(cfg.reverse_tunnel.is_none());
        assert_eq!(f.demo_key_storage, Some(store::KeyStorage::Keychain));

        assert!(!f.demo_scroll_to_end);
        // 第 2、5 章：只勾持久会话（第 2 章说反向隧道先不勾），滚到底露出勾选项和「保存」
        f.help_demo("options");
        assert!(f.demo_scroll_to_end);
        assert!(f.build().unwrap().persistent_session);
        assert!(f.build().unwrap().reverse_tunnel.is_none());
        f.help_demo("tunnel");
        // 持久会话、反向隧道和「连接」按钮都在表单下半截，这张图要滚到底才看得见
        assert!(f.demo_scroll_to_end);
        assert_eq!(
            f.build().unwrap().reverse_tunnel,
            Some(ReverseTunnel {
                remote_port: 2231,
                local_port: 22
            })
        );

        f.help_demo("list");
        assert!(f.mode == Mode::List);
        assert_eq!(f.saved.len(), 1);
        assert_eq!(f.saved[0].host, "203.0.113.10");
        assert_eq!(f.saved[0].username, "zhangsan");
    }
}
