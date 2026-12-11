//! 右下文件操作区：状态、树与入口。列表见 `list`，对话框见 `dialogs`，IME 见 `ime`。
//! 支持：进入/刷新目录、拖拽上传、右键下载/删除/重命名/改权限、复制路径、新建文件/目录。

use egui::RichText;

use crate::proto::FileEntry;
use crate::theme::Palette;

mod dialogs;
mod ime;
mod list;
mod pathbar;
mod tree;
mod types;

use dialogs::dialogs;
pub(crate) use ime::ime_line;
use list::file_list;
pub(crate) use pathbar::{show as path_crumbs, Crumbs};
pub use types::{Dialog, FileAction, FilePanelState, ViewCache};
use types::{MoveRecord, OpenIntent, Renaming, SortKey};

impl FilePanelState {
    /// 记录一次移动以供撤销；限制栈深度避免无限增长。
    fn record_move(&mut self, original: Vec<String>, dest_dir: String) {
        if original.is_empty() {
            return;
        }
        self.move_undo.push(MoveRecord { original, dest_dir });
        if self.move_undo.len() > 50 {
            self.move_undo.remove(0);
        }
    }
}

/// 列目录请求多久无响应即判定超时并重发（秒）。弱网下每次重发给 SFTP 会话重连留出恢复时间。
const LIST_TIMEOUT: f64 = 6.0;
/// 单个目录最多请求次数（含首次）；超过仍无响应则放弃并让用户手动刷新。弱网需较大预算，
/// 让后台 SFTP 重连有足够时间恢复（≈ LIST_TIMEOUT × LIST_MAX_TRIES 秒）。
const LIST_MAX_TRIES: u32 = 10;

/// 文件列表默认列宽（名称/大小/修改时间/权限/所有者）
pub(super) const DEFAULT_COLS: [f32; 5] = [220.0, 80.0, 140.0, 96.0, 120.0];

/// 拖拽悬停多久后自动进入目标目录（秒）
pub(super) const UP_DWELL: f64 = 0.8;
/// 跳转动画时长（秒，期间播放两次脉冲）
pub(super) const UP_FLASH: f64 = 0.5;

/// 是否为可用看图工具打开的常见图片扩展名（排除无后缀文件如 `png` 与 dotfile 如 `.png`）。
pub fn is_image_path(name: &str) -> bool {
    let fname = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let Some((base, ext)) = fname.rsplit_once('.') else {
        return false;
    };
    if base.is_empty() {
        return false;
    }
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "bmp"
    )
}

/// 校验文件面板新建/重命名输入的单个文件名（禁止路径分隔符、NUL 及 `.`/`..`）。
pub(super) fn is_valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
        && (!cfg!(windows) || !name.contains('\\'))
}

/// 按后缀粗判是否「可直接以文本打开」。采用「黑名单」策略：除了**已知的二进制后缀**，其余一律
/// 当文本打开（无扩展名、各类科学计算/配置/日志等纯文本格式都直接开，不再误弹确认框）。
/// 真正的二进制若漏网，后台读取时的 NUL 检查会兜底拒绝并报错。
pub fn is_text_path(name: &str) -> bool {
    let fname = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let ext = match fname.rsplit_once('.') {
        Some((base, e)) if !base.is_empty() => e.to_ascii_lowercase(),
        _ => return true, // 无扩展名 / dotfile → 文本
    };
    // 已知二进制后缀 → 需要确认（图片在调用处单独处理，这里不含）
    let binary = matches!(
        ext.as_str(),
        // 压缩 / 打包
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "tbz" | "xz" | "txz" | "zst" | "7z" | "rar" | "lz" | "lz4" | "jar" | "war" | "whl" | "deb" | "rpm" | "apk" | "dmg" | "iso" | "cab"
        // 可执行 / 目标 / 库
        | "exe" | "dll" | "so" | "dylib" | "a" | "o" | "obj" | "lib" | "bin" | "elf" | "class" | "pyc" | "pyo" | "wasm" | "msi" | "ko"
        // 媒体（音视频）
        | "mp3" | "mp4" | "m4a" | "m4v" | "aac" | "flac" | "wav" | "ogg" | "opus" | "avi" | "mkv" | "mov" | "wmv" | "webm" | "flv" | "mpg" | "mpeg" | "3gp"
        // 图片（其它入口防呆）/ 字体
        | "ico" | "icns" | "tif" | "tiff" | "webp" | "heic" | "psd" | "ttf" | "otf" | "ttc" | "woff" | "woff2" | "eot"
        // 文档（私有二进制容器）
        | "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
        // 数据库 / 序列化 / 数值
        | "db" | "sqlite" | "sqlite3" | "mdb" | "pkl" | "pickle" | "npy" | "npz" | "mat" | "h5" | "hdf5" | "parquet" | "feather" | "arrow" | "onnx" | "bson"
        // 科学计算二进制轨迹/态（GROMACS/AMBER/NAMD 等；其文本格式 gro/top/itp/mdp/ndx/xvg/pdb 仍走文本）
        | "trr" | "xtc" | "tpr" | "edr" | "cpt" | "dcd" | "binpos" | "ncdf" | "nc" | "gbw" | "wfn"
    );
    !binary
}

/// 据条目类型决定双击/回车的行为。软链已由 worker 跟随解析（link_dir / link_target）：
/// - 指向目录 → 进入其规范目标；
/// - 指向文件 → 按链接名后缀走图片/文本/大文件分支（worker 读取时自动跟随到目标）；
/// - 断链 → Broken。
pub(in crate::ui::file_panel) fn open_intent(e: &FileEntry, full: &str) -> OpenIntent {
    // 目录，或指向目录的软链 → 进入。软链优先用解析出的规范目标路径，
    // 否则（理论上 link_dir=true 必有 target）回退到链接自身路径。
    if e.is_dir || e.link_dir {
        let dest = if e.is_link {
            e.link_target.clone().unwrap_or_else(|| full.to_string())
        } else {
            full.to_string()
        };
        return OpenIntent::Navigate(dest);
    }
    // 断链：是链接却没解析出目标
    if e.is_link && e.link_target.is_none() {
        return OpenIntent::Broken;
    }
    // 文件（含指向文件的软链）：按名称后缀分流
    let lower = e.name.to_lowercase();
    if is_image_path(&e.name) {
        OpenIntent::Image(full.to_string())
    } else if lower.ends_with(".pdf") {
        OpenIntent::Pdf(full.to_string())
    } else if lower.ends_with(".docx") {
        OpenIntent::Docx(full.to_string())
    } else if !is_text_path(&e.name) {
        OpenIntent::ConfirmText(full.to_string(), e.size)
    } else if e.size > crate::limits::FILE_SOFT_LIMIT {
        OpenIntent::ConfirmLarge(full.to_string(), e.size)
    } else {
        OpenIntent::Text(full.to_string())
    }
}

impl FilePanelState {
    /// 声明「`listings` 变了」，让 `view_cache` 在下一帧重建（见 `view_epoch` 字段说明）。
    ///
    /// **改动 `listings` 的每一处都必须调它**，否则那次改动在界面上根本不显示——缓存命中
    /// 时渲染走的是旧的 `Rc<Vec<FileEntry>>`，压根不看 `listings`。
    pub fn touch_listings(&mut self) {
        self.view_epoch = self.view_epoch.wrapping_add(1);
    }

    /// 帮助第 6 章的截图（`ISHELL_DEMO_HELP=files`）：停在虚构用户 zhangsan 的家目录，
    /// 目录树和文件列表都是编出来的，不向服务器要任何列表。
    pub fn help_demo(&mut self) {
        let ent = |name: &str, is_dir: bool, size: u64, mtime: u64| FileEntry {
            name: name.into(),
            is_dir,
            is_link: false,
            size,
            mtime,
            perm: if is_dir { 0o755 } else { 0o644 },
            owner: if is_dir && mtime == 0 { "root".into() } else { "zhangsan".into() },
            link_target: None,
            link_dir: false,
        };
        let home = "/home/zhangsan".to_string();
        self.root = "/".into();
        self.home = home.clone();
        self.cwd = home.clone();
        let root = ["etc", "home", "opt", "tmp", "usr", "var"];
        self.on_listing_req(None, "/".into(), root.iter().map(|n| ent(n, true, 0, 0)).collect(), 0);
        self.on_listing_req(None, "/home".into(), vec![ent("zhangsan", true, 0, 1_796_600_000)], 0);
        self.on_listing_req(
            None,
            home.clone(),
            vec![
                ent("我的项目", true, 0, 1_796_870_000),
                ent("照片", true, 0, 1_796_700_000),
                ent("会议记录.docx", false, 18_432, 1_796_880_000),
                ent("季度报告.pdf", false, 245_760, 1_796_790_000),
                ent("读书笔记.md", false, 2_350, 1_796_890_000),
            ],
            0,
        );
        self.expanded.extend(["/".to_string(), "/home".to_string(), home]);
    }

    /// 收到目录列表后由 App 调用：写入缓存并清除 loading；首次自动设为 cwd。
    ///
    /// `gen` 是发起该请求时的全局单调序号（见 `proto::next_list_gen`）。同一目录可能有多个
    /// List 请求在飞（删除后自动刷新 + 手动刷新 + 弱网超时重发），且各自独立 `tokio::spawn`
    /// 乱序返回——只接受序号 >= 已应用者的结果，丢弃「后到的旧结果」，避免陈旧列表覆盖较新
    /// 列表（曾致刷新后外部新建的同名目录不显示、只有过滤框才搜得到）。
    #[cfg(test)]
    pub fn on_listing(&mut self, path: String, entries: Vec<FileEntry>, gen: u64) {
        self.on_listing_req(None, path, entries, gen);
    }

    /// 携带原始请求路径的 `on_listing`：严格按 `req_path` 匹配软链/非规范导航目标，
    /// 避免并发祖先软链列举（如 `/tmp` -> `/private/tmp`）或后台刷新劫持 `cwd`。
    pub fn on_listing_req(
        &mut self,
        req_path: Option<String>,
        path: String,
        entries: Vec<FileEntry>,
        gen: u64,
    ) {
        if self
            .applied_list_gen
            .get(&path)
            .is_some_and(|&applied| gen < applied)
        {
            // 陈旧结果：更新的结果已抢先应用（并已清 loading）。直接丢弃，且**不动 loading**
            // ——此刻的 loading 若还在，多半属于又一次更新的在飞请求，不能被这条旧结果误清。
            return;
        }
        self.applied_list_gen.insert(path.clone(), gen);
        let matched_loading = self.loading.remove(&path);
        match req_path.as_deref() {
            Some(req) if req != path => {
                // worker 把非规范/软链请求路径 `req` 规范化为了 `path`：始终清理 `req` 的 loading
                // 状态（含 sync_tree 发起的祖先软链），且仅当当前导航目标正是 `req` 时同步 cwd。
                self.loading.remove(req);
                self.load_at.remove(req);
                self.nav_error.remove(req);
                if self.cwd == req {
                    if self.nav_prev == req {
                        self.nav_prev = path.clone();
                    }
                    self.cwd = path.clone();
                }
                if self.pending_nav_target.as_deref() == Some(req) {
                    self.pending_nav_target = None;
                }
            }
            Some(_) => {
                if self.pending_nav_target.as_deref() == Some(path.as_str()) {
                    self.pending_nav_target = None;
                }
            }
            None => {
                // 兼容未携带 req_path 的单测调用
                if !matched_loading {
                    if let Some(req) = self.pending_nav_target.take() {
                        if self.cwd == req && self.loading.remove(&req) {
                            self.load_at.remove(&req);
                            self.nav_error.remove(&req);
                            if self.nav_prev == req {
                                self.nav_prev = path.clone();
                            }
                            self.cwd = path.clone();
                        }
                    }
                } else if self.pending_nav_target.as_deref() == Some(path.as_str()) {
                    self.pending_nav_target = None;
                }
            }
        }
        self.nav_error.remove(&path); // 列出成功 → 清除该路径的「无效」标记
                                      // 选择防错位：行选择存的是「排序后行索引」，刷新后条目集或排序键字段一旦变化，
                                      // 旧索引可能指向另一个文件——随后的删除/复制会作用于错误目标。
                                      // 条目完全一致才保留选择，否则一律清空（保守正确）。
        if path == self.cwd {
            let same = self.listings.get(&path).is_some_and(|old| {
                old.len() == entries.len()
                    && old.iter().zip(entries.iter()).all(|(a, b)| {
                        a.name == b.name
                            && a.size == b.size
                            && a.mtime == b.mtime
                            && a.is_dir == b.is_dir
                    })
            });
            if !same {
                self.selected.clear();
                self.anchor = None;
                // 重命名目标在新列表中已不存在（被外部删除/改名）→ 撤销编辑态；
                // 仍存在则按路径继续匹配，行号变化不影响
                if let Some(r) = &self.renaming {
                    if !entries.iter().any(|e| join_path(&path, &e.name) == r.full) {
                        self.renaming = None;
                    }
                }
                if let Some((p, _)) = &self.pending_rename {
                    if !entries.iter().any(|e| join_path(&path, &e.name) == *p) {
                        self.pending_rename = None;
                    }
                }
            }
        }
        self.listings.insert(path.clone(), entries);
        self.touch_listings();
        if self.cwd.is_empty() {
            self.cwd = path.clone();
            if is_win_drive(&path) && (self.root.is_empty() || self.root == "/") {
                let sep = if path.contains('\\') { '\\' } else { '/' };
                self.root = format!("{}{sep}", &path[..2]);
            }
        }
        // 首个列举路径即会话家目录（init_files 只请求 "."，由服务端/本机解析到 HOME）
        if self.home.is_empty() {
            self.home = path;
        }
    }

    /// 展开路径开头的 `~` 为会话家目录（`~` 或 `~/...`；`~user/...` 不支持，原样返回）。
    /// home 尚未解析到时原样返回（随后 List 会报「无效」并正确落占位，不会误拼路径）。
    pub fn expand_tilde(&self, p: &str) -> String {
        expand_tilde(&self.home, p)
    }

    /// 列目录失败（无效/无权限路径）由 App 调用：标记该路径无效，并写入空列表占位
    /// 以避免每帧重复发起 List 请求（与空目录区分仅靠 nav_error）。
    pub fn on_list_failed(&mut self, path: String, retryable: bool) {
        // 首次列举（cwd 尚空）即失败时也要落 cwd，否则文件区一片空白且无法显示状态
        if self.cwd.is_empty() {
            self.cwd = path.clone();
        }
        if retryable {
            // 会话级错误（弱网/SFTP 通道重连中）：保留 loading，交给重试循环稍后自动重发；
            // 不落「无效」、不动已有列表——待重连恢复后某次重试即可成功，界面持续转圈+重试提示。
            self.loading.insert(path);
            return;
        }
        // 路径级错误（不存在/无权限）：清 loading、落「无效」占位（不覆盖已有非空列表）
        self.loading.remove(&path);
        if self.pending_nav_target.as_deref() == Some(path.as_str()) {
            self.pending_nav_target = None;
        }
        if self.listings.get(&path).is_none_or(|v| v.is_empty()) {
            self.nav_error.insert(path.clone());
            self.listings.insert(path, Vec::new());
            self.touch_listings();
        }
    }

    /// 失效 `path` 及其整个后代子树（子/孙/任意深度）的目录列表缓存与负缓存。
    /// `collapse_tree=true` 时同步清理已删除/移动/改名子树在目录树中的展开态。
    pub(super) fn evict_cache_subtree(&mut self, path: &str, collapse_tree: bool) {
        if path.is_empty() {
            return;
        }
        self.listings.retain(|k, _| !path_is_prefix(path, k));
        self.nav_error.retain(|k| !path_is_prefix(path, k));
        if collapse_tree {
            self.expanded.retain(|k| !path_is_prefix(path, k));
        }
        self.touch_listings();
    }

    /// 手动刷新指定目录：清该目录及其整个子树缓存/无效标记/重试计时并重新发起 List。
    /// 返回是否已发起（空路径不发）。调用方负责把返回的 List 动作推入队列。
    fn refresh_dir(&mut self, path: &str) -> bool {
        if path.is_empty() {
            return false;
        }
        // 移除该目录及所有后代子目录（含孙级）的缓存与无效标记，保留目录树展开态
        self.evict_cache_subtree(path, false);
        self.load_at.remove(path); // 重置超时计时，让手动刷新获得完整重试预算
        self.loading.insert(path.to_string());
        true
    }

    /// 新建目录/文件后，乐观地把新条目插入当前目录列表并标记选中——避免整目录刷新造成闪动。
    /// owner/精确权限/mtime 等元数据留待随后的静默刷新回填；若远端创建失败，刷新会把它移除。
    fn insert_new(&mut self, dir: &str, name: &str, is_dir: bool) {
        if is_dir {
            // 若曾删除过同名目录又重建，清掉其旧子树缓存，防止进入新目录时看到旧内容
            self.evict_cache_subtree(&join_path(dir, name), false);
        }
        let list = self.listings.entry(dir.to_string()).or_default();
        if list.iter().any(|e| e.name == name) {
            return; // 同名已存在：不重复插入，交由远端报错
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        list.push(FileEntry {
            name: name.to_string(),
            is_dir,
            is_link: false,
            size: 0,
            mtime: now,
            perm: if is_dir { 0o755 } else { 0o644 },
            owner: String::new(),
            link_target: None,
            link_dir: false,
        });
        self.touch_listings();
        // 刷新渲染时按名选中新条目（与上传后高亮一致）
        self.pending_select = Some((dir.to_string(), std::iter::once(name.to_string()).collect()));
    }
}

/// 路径栏「复制」：写系统剪贴板（供外部应用粘贴）+ 存入 egui 进程内暂存
///（egui 的 copy_text 走 winit 剪贴板，同进程内 arboard 常读不到，故另存一份供内部粘贴回退）。
pub(super) fn write_clip_path(ui: &egui::Ui, path: String) {
    ui.ctx().copy_text(path.clone()); // egui 剪贴板：供跨应用粘贴
                                      // 同时用 arboard 写系统剪贴板：否则 Linux 上 egui/winit 的同进程 copy_text 读不回来，
                                      // read_clip_path(arboard 优先) 会拿到旧的外部剪贴板、把刚复制的路径「盖掉」→ 粘贴错值。
    if let Ok(mut c) = arboard::Clipboard::new() {
        let _ = c.set_text(path.clone());
    }
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::new("file_panel_copied_path"), path));
}

/// 路径栏「粘贴」：优先系统剪贴板（能拿到外部复制的路径），读不到再退回进程内暂存。
/// 返回已 trim 且非空的路径。
pub(super) fn read_clip_path(ui: &egui::Ui) -> Option<String> {
    if let Some(t) = arboard::Clipboard::new()
        .ok()
        .and_then(|mut c| c.get_text().ok())
    {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    ui.ctx()
        .data(|d| d.get_temp::<String>(egui::Id::new("file_panel_copied_path")))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[allow(deprecated)] // egui::popup_below_widget/toggle_popup 在 0.34 仍稳定可用（收藏夹弹窗）
pub fn show(ui: &mut egui::Ui, state: &mut FilePanelState, has_clip: bool) -> Vec<FileAction> {
    let mut actions = Vec::new();
    let panel_rect = ui.max_rect();

    // 导航历史 + 面包屑幽灵子路径：检测上一帧的目录切换。
    if state.cwd != state.nav_prev {
        // 幽灵路径：沿原路径上/下钻时保留；切到旁支或回到幽灵末端则清除。
        update_path_trail(state);
        if state.nav_pending_back {
            state.nav_pending_back = false;
        } else if !state.nav_prev.is_empty() {
            state.nav_history.push(state.nav_prev.clone());
            if state.nav_history.len() > 100 {
                state.nav_history.remove(0);
            }
        }
        state.nav_prev = state.cwd.clone();
        // 目录切换统一清掉重命名状态：虽然 Renaming 已按路径标识（新目录不会误匹配），
        // 但留着它切回原目录时编辑框会莫名复活——重命名是「即期」操作，离开即放弃。
        state.renaming = None;
        state.pending_rename = None;
        state.selected.clear();
        state.anchor = None;
    }

    // 拖入文件 -> 上传到当前目录
    let dropped: Vec<String> = ui.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .filter_map(|f| f.path.as_ref().map(|p| p.to_string_lossy().into_owned()))
            .collect()
    });
    if !dropped.is_empty() && !state.cwd.is_empty() {
        for local in dropped {
            actions.push(FileAction::Upload {
                local,
                remote_dir: state.cwd.clone(),
            });
        }
    }

    // 仅在右栏目录“变化”时同步树（展开到 cwd）；其余时间允许用户自由折叠
    if state.cwd != state.synced_cwd {
        tree::sync_tree(state, &mut actions);
        state.synced_cwd = state.cwd.clone();
        state.filter.clear(); // 切目录后清空过滤
    }

    // 弱网超时重试：List 请求可能长时间无响应（既不成功也不报错），loading 会一直卡住、
    // 转圈不出列表。此处对仍在 loading 的目录做超时判定：超时且未达上限则重发请求；
    // 达上限仍无响应则放弃——可见目录标记「无效」让用户手动刷新，隐藏目录静默丢弃待重访再拉。
    {
        let now = ui.input(|i| i.time);
        // 清理已完成（不在 loading）的登记；随后为新进入 loading 的目录打首帧时间戳。
        state.load_at.retain(|k, _| state.loading.contains(k));
        let loading_now: Vec<String> = state.loading.iter().cloned().collect();
        if !loading_now.is_empty() {
            // 持续请求重绘，保证即便无输入事件也能推进超时判定。
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(1));
        }
        let mut retry: Vec<String> = Vec::new();
        let mut give_up: Vec<String> = Vec::new();
        let mut clear_stuck: Vec<String> = Vec::new();
        for p in &loading_now {
            let (t0, att) = *state.load_at.entry(p.clone()).or_insert((now, 1));
            if state.listings.contains_key(p) {
                // 已有数据：用户不被阻塞，通常不必超时重发。但若这条 loading 登记迟迟不被结果
                // 清除——最新请求的结果丢失、或被 gen 乱序防护判为陈旧而未清 loading——会永久
                // 卡在 loading，从而压制该路径后续的预取/弹簧自动重列。超时后直接清掉这条卡住
                // 的登记（已有数据，不必再发请求，manual 刷新仍随时可用）。
                if now - t0 >= LIST_TIMEOUT {
                    clear_stuck.push(p.clone());
                }
                continue;
            }
            if now - t0 >= LIST_TIMEOUT {
                if att < LIST_MAX_TRIES {
                    retry.push(p.clone());
                } else {
                    give_up.push(p.clone());
                }
            }
        }
        for p in clear_stuck {
            state.loading.remove(&p);
            state.load_at.remove(&p);
        }
        for p in retry {
            let att = state.load_at.get(&p).map(|v| v.1).unwrap_or(1);
            state.load_at.insert(p.clone(), (now, att + 1)); // 重置计时、累加次数
            actions.push(FileAction::List(p));
        }
        for p in give_up {
            state.loading.remove(&p);
            state.load_at.remove(&p);
            if state.pending_nav_target.as_deref() == Some(p.as_str()) {
                state.pending_nav_target = None;
            }
            // 当前可见目录或已展开目录树节点彻底加载失败时，记入 `nav_error`：
            // 防止目录树 `draw_node` 在下一帧立刻把失败节点重新塞进 `need_list` 形成每 6 秒永不停止的重试死循环。
            if p == state.cwd && !state.listings.contains_key(&p) {
                state.nav_error.insert(p.clone());
                state.listings.insert(p, Vec::new());
                state.touch_listings();
            } else if state.expanded.contains(&p) && !state.listings.contains_key(&p) {
                state.nav_error.insert(p);
            }
        }
    }

    // 左侧目录树（自带浅色卡片，与右侧留出空隙）
    egui::Panel::left("file_tree")
        .resizable(true)
        .default_size(232.0)
        .size_range(150.0..=460.0)
        .frame(
            egui::Frame::new()
                .fill(Palette::PANEL_2)
                .inner_margin(egui::Margin {
                    left: 8,
                    right: 6,
                    top: 6,
                    bottom: 6,
                })
                .outer_margin(egui::Margin {
                    left: 0,
                    right: 8,
                    top: 0,
                    bottom: 0,
                }),
        )
        .show_inside(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "{}  {}",
                    egui_phosphor::regular::TREE_VIEW,
                    crate::i18n::tr("目录树", "Files")
                ))
                .strong()
                .color(Palette::ACCENT),
            );
            ui.separator();
            egui::ScrollArea::both()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    tree::tree(ui, state, &mut actions);
                });
        });

    // 右侧：工具栏 + 文件列表（左侧留白，避免文件名贴到目录树）
    file_list(ui, state, has_clip, panel_rect, &mut actions);

    // 对话框
    dialogs(ui, state, &mut actions);

    actions
}

/// 是否是 Windows 盘符路径（如 `C:\...`、`C:/...` 或 `C:`；排除 Unix 相对路径 `a:b`）。
pub(super) fn is_win_drive(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\')
}

/// 右侧：工具栏 + 文件表格。
/// 取路径最后一段（文件/目录名）；仅对 Windows 盘符/UNC 路径按 `\` 切分，保留 Unix 文件名中的 `\`。
pub(super) fn basename(p: &str) -> &str {
    if is_win_drive(p) || p.starts_with("\\\\") {
        p.trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(p)
    } else {
        p.trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(p)
    }
}

pub(super) fn parent_of(path: &str) -> String {
    if path.is_empty() || path == "/" {
        return "/".into();
    }
    if is_win_drive(path) {
        let sep = if path.contains('/') && !path.contains('\\') {
            '/'
        } else {
            '\\'
        };
        let trimmed = path.trim_end_matches(['/', '\\']);
        if trimmed.len() <= 2 {
            return format!("{trimmed}{sep}");
        }
        return match trimmed.rfind(['/', '\\']) {
            Some(i) if i <= 2 => format!("{}{sep}", &trimmed[..2]),
            Some(i) => trimmed[..i].to_string(),
            None => format!("{}{sep}", &trimmed[..2]),
        };
    }
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => trimmed[..i].to_string(),
    }
}

/// 展开路径开头的 `~` 为会话家目录（`~` 或 `~/...` / `~\...`；`~user/...` 不支持，原样返回）。
pub(crate) fn expand_tilde(home: &str, p: &str) -> String {
    let t = p.trim();
    if t == "~" {
        return if home.is_empty() {
            p.to_string()
        } else {
            home.to_string()
        };
    }
    if let Some(rest) = t.strip_prefix("~/").or_else(|| t.strip_prefix("~\\")) {
        if !home.is_empty() {
            let sep = if is_win_drive(home) && home.contains('\\') {
                '\\'
            } else {
                '/'
            };
            return format!("{}{sep}{rest}", home.trim_end_matches(['/', '\\']));
        }
    }
    p.to_string()
}

/// `prefix` 是否为 `path` 的目录前缀（`/` 或 `prefix/`…；兼容 Windows 盘符路径，盘符忽略大小写且 `/` 与 `\` 等价）。
pub(crate) fn path_is_prefix(prefix: &str, path: &str) -> bool {
    if prefix == "/" {
        return path.starts_with('/');
    }
    if is_win_drive(prefix) {
        if !is_win_drive(path)
            || !prefix.as_bytes()[0].eq_ignore_ascii_case(&path.as_bytes()[0])
        {
            return false;
        }
        let p_segs: Vec<&str> = prefix[2..]
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .collect();
        let t_segs: Vec<&str> = path[2..]
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .collect();
        return t_segs.len() >= p_segs.len() && t_segs[..p_segs.len()] == p_segs[..];
    }
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// 目录切换后维护面包屑幽灵子路径：
/// - 从更深路径点到其祖先 → 保留原完整路径为 trail（淡色显示后续段）
/// - 沿 trail 下钻 / 上移但仍是前缀 → 保留 trail
/// - 切到旁支、或 cwd 已等于 trail 末端 → 清除
pub(super) fn update_path_trail(state: &mut FilePanelState) {
    update_trail(&state.cwd, &state.nav_prev, &mut state.path_trail);
}

/// 目录切换后维护面包屑幽灵子路径。`prev` 是切换前的目录。
pub(crate) fn update_trail(cwd: &str, prev: &str, trail: &mut Option<String>) {
    let cwd = normalize_path(cwd);
    let prev = normalize_path(prev);
    if let Some(existing) = trail.clone() {
        let existing = normalize_path(&existing);
        if cwd == existing || !path_is_prefix(&cwd, &existing) {
            *trail = None;
        } else {
            *trail = Some(existing);
        }
        return;
    }
    if !prev.is_empty() && path_is_prefix(&cwd, &prev) && cwd != prev {
        *trail = Some(prev);
    }
}

pub(super) fn join_path(base: &str, name: &str) -> String {
    if is_win_drive(base) && base.contains('\\') {
        if base.ends_with('\\') || base.ends_with('/') {
            format!("{base}{name}")
        } else {
            format!("{base}\\{name}")
        }
    } else if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// 规范化目录路径：折叠连续分隔符与 `.`/`..` 并去掉末尾多余分隔符；空或全为 "/" 视为根；兼容 Windows 盘符路径。
pub(crate) fn normalize_path(p: &str) -> String {
    let t = p.trim();
    if t == "/" || t.is_empty() {
        return "/".into();
    }
    if is_win_drive(t) {
        let sep = if t.contains('/') && !t.contains('\\') {
            '/'
        } else {
            '\\'
        };
        let mut stack: Vec<&str> = Vec::new();
        for seg in t[2..].split(['/', '\\']) {
            match seg {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                _ => stack.push(seg),
            }
        }
        let mut out = String::with_capacity(t.len() + 1);
        out.push_str(&t[..2]);
        for seg in stack {
            out.push(sep);
            out.push_str(seg);
        }
        if out.len() == 2 {
            out.push(sep);
        }
        return out;
    }
    let leading_slash = t.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in t.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if leading_slash || stack.last().is_some_and(|&s| s != "..") {
                    stack.pop();
                } else {
                    stack.push("..");
                }
            }
            _ => stack.push(seg),
        }
    }
    if leading_slash {
        if stack.is_empty() {
            "/".into()
        } else {
            format!("/{}", stack.join("/"))
        }
    } else if stack.is_empty() {
        ".".into()
    } else {
        stack.join("/")
    }
}

/// 把权限位转为 `drwxr-xr-x` 形式。
pub(super) fn perm_string(perm: u32, is_dir: bool, is_link: bool) -> String {
    let t = if is_link {
        'l'
    } else if is_dir {
        'd'
    } else {
        '-'
    };
    let bit = |shift: u32, c: char| if perm & (1 << shift) != 0 { c } else { '-' };
    format!(
        "{t}{}{}{}{}{}{}{}{}{}",
        bit(8, 'r'),
        bit(7, 'w'),
        bit(6, 'x'),
        bit(5, 'r'),
        bit(4, 'w'),
        bit(3, 'x'),
        bit(2, 'r'),
        bit(1, 'w'),
        bit(0, 'x'),
    )
}

/// 时间格式化：把 SFTP 的 UTC 纪元秒 `secs` 按**该时刻实际生效**的本地时区/夏令时换算后展示。
/// 逐时间戳换算（而非「取当前偏移套到所有文件」），故跨夏令时边界的历史文件也不会差 1 小时。
pub(crate) fn fmt_mtime(secs: u64) -> String {
    if secs == 0 {
        return "-".into();
    }
    match local_datetime(secs) {
        Some((y, mo, d, h, m)) => format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}"),
        None => "-".into(),
    }
}

/// 把 UTC 纪元秒换算成**本地**墙钟的 `(年, 月, 日, 时, 分)`，按该时刻真实的时区/夏令时。
#[cfg(unix)]
fn local_datetime(secs: u64) -> Option<(i64, u32, u32, u32, u32)> {
    // localtime_r 按 `secs` 这一刻的时区规则（含当时的夏令时状态）填充本地分解时间。
    unsafe {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return None;
        }
        Some((
            tm.tm_year as i64 + 1900,
            tm.tm_mon as u32 + 1,
            tm.tm_mday as u32,
            tm.tm_hour as u32,
            tm.tm_min as u32,
        ))
    }
}

#[cfg(windows)]
fn local_datetime(secs: u64) -> Option<(i64, u32, u32, u32, u32)> {
    // 直接声明 Win32 FFI，免引入额外 crate。SystemTimeToTzSpecificLocalTime 会按给定的 UTC
    // 时刻应用**当时正确**的时区/夏令时规则（而非「当前状态套所有时间」）。
    #[repr(C)]
    struct WinSystemTime {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }
    extern "system" {
        fn SystemTimeToTzSpecificLocalTime(
            tz: *const core::ffi::c_void,
            utc: *const WinSystemTime,
            local: *mut WinSystemTime,
        ) -> i32;
    }
    // secs -> UTC 的分解时间（复用 civil_from_days 求年月日）
    let (y, mo, d) = civil_from_days((secs / 86400) as i64);
    let rem = secs % 86400;
    let utc = WinSystemTime {
        w_year: y as u16,
        w_month: mo as u16,
        w_day_of_week: 0,
        w_day: d as u16,
        w_hour: (rem / 3600) as u16,
        w_minute: ((rem % 3600) / 60) as u16,
        w_second: (rem % 60) as u16,
        w_milliseconds: 0,
    };
    unsafe {
        let mut local: WinSystemTime = std::mem::zeroed();
        // NULL 时区 → 用系统当前时区（含其 DST 规则），按 utc 这一刻正确判定夏令时
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return None;
        }
        Some((
            local.w_year as i64,
            local.w_month as u32,
            local.w_day as u32,
            local.w_hour as u32,
            local.w_minute as u32,
        ))
    }
}

#[cfg(not(any(unix, windows)))]
fn local_datetime(secs: u64) -> Option<(i64, u32, u32, u32, u32)> {
    // 无本地时区接口的平台：按 UTC 展示（不加偏移），至少年月日时分正确。
    let (y, mo, d) = civil_from_days((secs / 86400) as i64);
    let rem = secs % 86400;
    Some((y, mo, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32))
}

/// 自 1970-01-01 起的天数 -> (年,月,日)。算法源自 Howard Hinnant。
/// unix 走 `localtime_r` 直接拿分解时间、用不到本函数，故仅在其余平台编译（避免 dead_code）。
#[cfg(not(unix))]
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
#[path = "file_panel_tests.rs"]
mod tests;
