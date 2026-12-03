//! 解析远程 Linux 主机 `/proc`、`df`、`ps` 等命令输出，生成 [`SysInfo`]。
//!
//! CPU 使用率与网络速率均为「差分量」，需要保留上一次采样状态，因此提供一个
//! [`SysSampler`]，由 worker 持有并跨周期复用。

use std::collections::HashMap;

use crate::proto::{DiskInfo, GpuInfo, ProcInfo, SysInfo};

/// 采集命令：一次 SSH exec 取回所有原始数据，用 `===MARK===` 分段，便于解析。
///
/// `===PROC===` 段刻意发**两份**候选：按累计 CPU tick 排的前 120 个，加上按 RSS 排的前 120 个
/// （客户端按 pid 去重）。只按累计 tick 截断会漏掉两类真正该看见的进程，用户报的
/// 「CentOS 上 gmx 明明吃满 CPU 和内存，进程列表里却不显示，过一阵又显示」就是它：
///   1. **刚起来的 CPU 大户**：排序键是**累计**时间，一个刚跑几分钟的 gmx 累计量远小于
///      机器上一堆长命进程，直接被 `head` 切掉；等它慢慢攒够累计量才挤进来——「有时又显示」。
///   2. **吃内存但不吃 CPU 的进程**：侧栏支持按「内存%」排序，可数据源却是按 CPU 截断的，
///      内存大户根本没进过这份列表。
/// 按 RSS 的那一路让这两类进程第一次采样就在列表里，进而被 `prev_proc` 记住，
/// 下一次采样就能算出正确的瞬时 CPU%，也不会再进进出出地闪。
pub const PROBE_CMD: &str = r#"
echo '===HOST==='; hostname 2>/dev/null
echo '===IP==='; hostname -I 2>/dev/null
echo '===OS==='; (. /etc/os-release 2>/dev/null; echo "$PRETTY_NAME")
echo '===UP==='; cat /proc/uptime 2>/dev/null
echo '===LOAD==='; cat /proc/loadavg 2>/dev/null
echo '===CPU==='; grep '^cpu' /proc/stat 2>/dev/null
echo '===MEM==='; grep -E 'MemTotal|MemAvailable|SwapTotal|SwapFree' /proc/meminfo 2>/dev/null
echo '===NET==='; cat /proc/net/dev 2>/dev/null
echo '===DISK==='; df -kP 2>/dev/null
echo '===SYSCONF==='; echo "$(getconf CLK_TCK 2>/dev/null) $(getconf PAGESIZE 2>/dev/null)"
echo '===PROC==='; _ps=$(awk '{ pid=$1; s=$0; o=index(s,"("); c=0; for(i=length(s);i>0;i--){ if(substr(s,i,1)==")"){c=i;break} } comm=substr(s,o+1,c-o-1); rest=substr(s,c+2); n=split(rest,f," "); print pid, (f[12]+f[13]), f[22], comm }' /proc/[0-9]*/stat 2>/dev/null); { printf '%s\n' "$_ps" | sort -k2 -rn | head -n 120; printf '%s\n' "$_ps" | sort -k3 -rn | head -n 120; }
echo '===GPU==='
nvidia-smi --query-gpu=index,name,utilization.gpu,memory.used,memory.total --format=csv,noheader,nounits 2>/dev/null
for d in /sys/class/drm/card[0-9]*/device; do [ -r "$d/gpu_busy_percent" ] || continue; v=$(cat "$d/vendor" 2>/dev/null); case "$v" in 0x1002) vn="AMD GPU";; 0x8086) vn="Intel GPU";; *) vn="GPU";; esac; busy=$(cat "$d/gpu_busy_percent" 2>/dev/null || echo 0); used=$(cat "$d/mem_info_vram_used" 2>/dev/null || echo 0); total=$(cat "$d/mem_info_vram_total" 2>/dev/null || echo 0); idx=$(basename "$(dirname "$d")" | tr -dc 0-9); echo "$idx, $vn, ${busy:-0}, $((${used:-0}/1048576)), $((${total:-0}/1048576))"; done 2>/dev/null
if [ -d "$HOME/.claude/sessions" ]; then
echo '===CLAUDE==='
{
now=$(date +%s)
for f in "$HOME"/.claude/sessions/*.json; do
  [ -f "$f" ] || continue
  p=${f##*/}; p=${p%.json}
  case $p in ''|*[!0-9]*) continue;; esac
  [ -d "/proc/$p" ] && printf 'S %s\n' "$(tr -d '\n' < "$f")"
done
for f in "$HOME"/.ishell/claude/*.json; do
  [ -f "$f" ] || continue
  m=$(stat -c %Y "$f" 2>/dev/null) || continue
  [ $((now - m)) -lt 86400 ] && printf 'L %s %s\n' "$m" "$(tr -d '\n' < "$f")"
done
[ -x "$HOME/.ishell/claude-statusline.sh" ] && echo 'I 1'
} 2>/dev/null | head -c 65536
echo
fi
echo '===TMUX==='
command -v tmux >/dev/null 2>&1 && tmux -L ishell list-sessions -F '#{session_name}	#{session_attached}	#{session_activity}	#{pane_current_command}' 2>/dev/null
echo '===END==='
"#;

/// CPU 单次采样的累计 tick：(busy, total)。
type CpuTicks = (u64, u64);

/// 每个排序方向各保留多少个进程送进 UI（CPU 前 N ∪ 内存前 N，最多 2N 条）。
/// 侧栏只显示前 5，留这么多是为了让排序切换、以及后续可能的「全部进程」视图有料可用；
/// 这份数据只在进程内传递（watch 通道），不过网络，多留几十条没有成本。
const PROC_KEEP: usize = 40;

/// 只保留「CPU 前 `n`」与「内存前 `n`」的并集，结果按 CPU 降序。
///
/// 为什么不能只按 CPU 截断：侧栏的表头「内存%」是可点击的排序键，数据源却按 CPU 截断，
/// 于是一个吃 100G 内存但几乎不用 CPU 的进程永远排不进来——按内存排序也看不见它。
fn keep_top_by_cpu_and_mem(procs: &mut Vec<ProcInfo>, n: usize) {
    if procs.len() <= n {
        procs.sort_by(|a, b| {
            b.cpu
                .partial_cmp(&a.cpu)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        return;
    }
    // 先按内存挑出前 n 的 pid，再按 CPU 排序并保留「CPU 前 n」或「内存前 n」的行。
    procs.sort_by(|a, b| {
        b.mem
            .partial_cmp(&a.mem)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mem_top: std::collections::HashSet<u32> = procs.iter().take(n).map(|p| p.pid).collect();
    procs.sort_by(|a, b| {
        b.cpu
            .partial_cmp(&a.cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // `retain` 按原顺序访问，此时顺序即 CPU 排名，`rank` 就是这一行的 CPU 名次。
    let mut rank = 0usize;
    procs.retain(|p| {
        let keep = rank < n || mem_top.contains(&p.pid);
        rank += 1;
        keep
    });
}

/// 跨周期保留的采样状态，用于计算差分速率。
#[derive(Default)]
pub struct SysSampler {
    prev_cpu: HashMap<String, CpuTicks>,
    /// 每网卡上次累计字节 (rx, tx)
    prev_net: HashMap<String, (u64, u64)>,
    /// 每进程上次累计 CPU tick (utime+stime)，用于按采样间隔算瞬时 CPU%（与 htop 一致）
    prev_proc: HashMap<u32, u64>,
    prev_instant: Option<std::time::Instant>,
}

impl SysSampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// 解析一次完整的探测输出，更新内部状态并返回快照。
    pub fn parse(&mut self, raw: &str) -> SysInfo {
        let sections = split_sections(raw);
        let mut info = SysInfo::default();
        // 采样间隔（秒）：用于进程瞬时 CPU% 的 tick 差分；首次或过短则为 0（该帧进程 CPU 显示 0）
        let now = std::time::Instant::now();
        let dt = self
            .prev_instant
            .map(|p| (now - p).as_secs_f64())
            .filter(|&d| d > 0.05)
            .unwrap_or(0.0);

        if let Some(s) = sections.get("HOST") {
            info.hostname = s.trim().to_string();
        }
        if let Some(s) = sections.get("IP") {
            info.ip = s.split_whitespace().next().unwrap_or("").to_string();
        }
        if let Some(s) = sections.get("OS") {
            info.os = s.trim().to_string();
        }
        if let Some(s) = sections.get("UP") {
            // /proc/uptime: "12345.67 9876.54"
            if let Some(secs) = s
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
            {
                info.uptime = fmt_uptime(secs as u64);
            }
        }
        if let Some(s) = sections.get("LOAD") {
            let parts: Vec<f32> = s
                .split_whitespace()
                .take(3)
                .filter_map(|v| v.parse().ok())
                .collect();
            for (i, v) in parts.into_iter().enumerate().take(3) {
                info.load[i] = v;
            }
        }
        if let Some(s) = sections.get("CPU") {
            self.parse_cpu(s, &mut info);
        }
        if let Some(s) = sections.get("MEM") {
            parse_mem(s, &mut info);
        }
        if let Some(s) = sections.get("NET") {
            self.parse_net(s, &mut info);
        }
        if let Some(s) = sections.get("DISK") {
            info.disks = parse_disk(s);
        }
        if let Some(s) = sections.get("PROC") {
            // CLK_TCK 与页大小（默认 100 ticks/s、4KiB 页）
            let (clk_tck, page_kb) = parse_sysconf(sections.get("SYSCONF").map(|s| s.as_str()));
            info.procs = self.parse_proc_delta(s, dt, info.mem_total_kb, clk_tck, page_kb);
        }
        if let Some(s) = sections.get("GPU") {
            info.gpus = parse_gpu(s);
        }
        info.claude = sections
            .get("CLAUDE")
            .map(|s| super::claude_probe::parse_claude_section(s));
        info.tmux = sections
            .get("TMUX")
            .map(|s| super::tmux_probe::parse_tmux_section(s))
            .unwrap_or_default();

        self.prev_instant = Some(now);
        info
    }

    /// 解析进程段（每行 `pid (utime+stime)ticks rss_pages comm…`），按 tick 差分算**瞬时** CPU%
    /// （与 htop 一致，多核可超 100%）；内存% 由 rss 页数 × 页大小 / 总内存换算。
    ///
    /// 远端发来的是「按累计 tick 排的前 N」+「按 RSS 排的前 N」两份拼接，会有重复 pid，
    /// 这里按 pid 去重（见 `PROBE_CMD` 的注释）。截断同样取**两个方向各取前 N 的并集**，
    /// 而不是只留 CPU 前 N：侧栏可以按内存% 排序，只按 CPU 截断的话内存大户压根到不了 UI。
    fn parse_proc_delta(
        &mut self,
        raw: &str,
        dt: f64,
        mem_total_kb: u64,
        clk_tck: f64,
        page_kb: u64,
    ) -> Vec<ProcInfo> {
        let mut cur: HashMap<u32, u64> = HashMap::new();
        let mut out = Vec::new();
        for line in raw.lines() {
            let mut it = line.split_whitespace();
            let (Some(pid_s), Some(tick_s), Some(rss_s)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let Ok(pid) = pid_s.parse::<u32>() else {
                continue;
            };
            // 两份候选拼接必然有重复 pid：先到先得，重复行直接跳过。
            if cur.contains_key(&pid) {
                continue;
            }
            let ticks: u64 = tick_s.parse().unwrap_or(0);
            let rss_pages: u64 = rss_s.parse().unwrap_or(0);
            let name = it.collect::<Vec<_>>().join(" ");
            // 瞬时 CPU%：Δtick / CLK_TCK = CPU 秒；/ dt 秒 × 100 = 百分比（32 核满载 → 3200%）
            // 首次见到的进程没有上一次的 tick，本帧只能记 0；下一帧就有真值了——它已经因为
            // RSS 那一路进了列表，不会像以前那样「本帧 0% → 被按 CPU 截断切掉 → 下帧又当新进程」
            // 地反复进出。
            let cpu = if dt > 0.0 {
                self.prev_proc.get(&pid).map_or(0.0, |&prev| {
                    (ticks.saturating_sub(prev) as f64 / clk_tck.max(1.0) / dt * 100.0) as f32
                })
            } else {
                0.0
            };
            let mem = if mem_total_kb > 0 {
                (rss_pages.saturating_mul(page_kb) as f32) / mem_total_kb as f32 * 100.0
            } else {
                0.0
            };
            cur.insert(pid, ticks);
            out.push(ProcInfo {
                pid,
                name,
                cpu,
                mem,
            });
        }
        self.prev_proc = cur; // 仅保留本次见到的进程，自动淘汰已退出的 pid
        keep_top_by_cpu_and_mem(&mut out, PROC_KEEP);
        out
    }

    fn parse_cpu(&mut self, raw: &str, info: &mut SysInfo) {
        let mut cores: Vec<(usize, f32)> = Vec::new();
        for line in raw.lines() {
            let mut it = line.split_whitespace();
            let Some(name) = it.next() else { continue };
            if !name.starts_with("cpu") {
                continue;
            }
            let vals: Vec<u64> = it.filter_map(|v| v.parse().ok()).collect();
            if vals.len() < 4 {
                continue;
            }
            // user+nice+system+idle+iowait+irq+softirq+steal...
            let idle = vals.get(3).copied().unwrap_or(0) + vals.get(4).copied().unwrap_or(0);
            let total: u64 = vals.iter().sum();
            let busy = total.saturating_sub(idle);

            let pct = if let Some((pbusy, ptotal)) = self.prev_cpu.get(name) {
                let dt = total.saturating_sub(*ptotal);
                let db = busy.saturating_sub(*pbusy);
                if dt > 0 {
                    (db as f32 / dt as f32) * 100.0
                } else {
                    0.0
                }
            } else {
                0.0
            };
            self.prev_cpu.insert(name.to_string(), (busy, total));

            if name == "cpu" {
                info.cpu_percent = pct.clamp(0.0, 100.0);
            } else if let Ok(idx) = name[3..].parse::<usize>() {
                cores.push((idx, pct.clamp(0.0, 100.0)));
            }
        }
        cores.sort_by_key(|(i, _)| *i);
        info.cpu_cores = cores.into_iter().map(|(_, p)| p).collect();
    }

    fn parse_net(&mut self, raw: &str, info: &mut SysInfo) {
        let dt = self
            .prev_instant
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0)
            .max(0.001);
        let have_prev = !self.prev_net.is_empty();
        let mut cur: HashMap<String, (u64, u64)> = HashMap::new();
        let mut rx_total = 0u64;
        let mut tx_total = 0u64;
        let (mut sum_rx_bps, mut sum_tx_bps) = (0.0f64, 0.0f64);

        for line in raw.lines() {
            let Some((iface, rest)) = line.split_once(':') else {
                continue;
            };
            let iface = iface.trim();
            if iface == "lo" || iface.is_empty() {
                continue;
            }
            let cols: Vec<u64> = rest
                .split_whitespace()
                .filter_map(|v| v.parse().ok())
                .collect();
            if cols.len() < 9 {
                continue;
            }
            let (rx, tx) = (cols[0], cols[8]);
            cur.insert(iface.to_string(), (rx, tx));
            rx_total += rx;
            tx_total += tx;

            if let Some((prx, ptx)) = self.prev_net.get(iface) {
                let rx_bps = rx.saturating_sub(*prx) as f64 / dt;
                let tx_bps = tx.saturating_sub(*ptx) as f64 / dt;
                sum_rx_bps += rx_bps;
                sum_tx_bps += tx_bps;
                info.nets.push(crate::proto::NetIface {
                    name: iface.to_string(),
                    rx_bps,
                    tx_bps,
                });
            } else if have_prev {
                // 新出现的网卡，本次无差分
                info.nets.push(crate::proto::NetIface {
                    name: iface.to_string(),
                    rx_bps: 0.0,
                    tx_bps: 0.0,
                });
            }
        }
        info.nets.sort_by(|a, b| a.name.cmp(&b.name));
        info.net_rx_bps = sum_rx_bps;
        info.net_tx_bps = sum_tx_bps;
        let _ = (rx_total, tx_total);
        self.prev_net = cur;
    }
}

/// 把带 `===NAME===` 标记的原始输出切成 段名 -> 内容。
fn split_sections(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut cur: Option<String> = None;
    let mut buf = String::new();
    for line in raw.lines() {
        let t = line.trim();
        if let Some(name) = t.strip_prefix("===").and_then(|s| s.strip_suffix("===")) {
            if let Some(k) = cur.take() {
                map.insert(k, std::mem::take(&mut buf));
            }
            if name != "END" {
                cur = Some(name.to_string());
            }
        } else if cur.is_some() {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    if let Some(k) = cur.take() {
        map.insert(k, buf);
    }
    map
}

fn parse_mem(raw: &str, info: &mut SysInfo) {
    let mut mem_total = 0u64;
    let mut mem_avail = 0u64;
    let mut swap_total = 0u64;
    let mut swap_free = 0u64;
    for line in raw.lines() {
        let mut it = line.split_whitespace();
        let key = it.next().unwrap_or("");
        let val: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        match key {
            "MemTotal:" => mem_total = val,
            "MemAvailable:" => mem_avail = val,
            "SwapTotal:" => swap_total = val,
            "SwapFree:" => swap_free = val,
            _ => {}
        }
    }
    info.mem_total_kb = mem_total;
    info.mem_used_kb = mem_total.saturating_sub(mem_avail);
    info.swap_total_kb = swap_total;
    info.swap_used_kb = swap_total.saturating_sub(swap_free);
}

fn parse_disk(raw: &str) -> Vec<DiskInfo> {
    let mut out = Vec::new();
    for line in raw.lines().skip(1) {
        // Filesystem 1024-blocks Used Available Capacity Mounted-on
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 6 {
            continue;
        }
        let fs = cols[0];
        let total: u64 = cols[1].parse().unwrap_or(0);
        let used: u64 = cols[2].parse().unwrap_or(0);
        // df 的 Available 列：已扣除 ext4 等为 root 预留的块，是用户态真正可写入的空间
        let avail: u64 = cols[3].parse().unwrap_or(0);
        let mount = cols[5..].join(" ");
        // 跳过伪文件系统与系统挂载点
        let pseudo_fs = [
            "tmpfs", "devtmpfs", "overlay", "squashfs", "efivarfs", "ramfs",
        ];
        let pseudo_mount = ["/sys", "/proc", "/dev", "/run", "/snap", "/boot/efi"];
        if pseudo_fs.iter().any(|p| fs.starts_with(p))
            || pseudo_mount.iter().any(|p| mount.starts_with(p))
            || total == 0
        {
            continue;
        }
        // 占用率与 df 的 Capacity 一致：used/(used+avail)，把 root 预留块排除在分母外
        let denom = used + avail;
        let percent = if denom > 0 {
            used as f32 / denom as f32 * 100.0
        } else {
            0.0
        };
        out.push(DiskInfo {
            mount,
            total_kb: total,
            avail_kb: avail,
            percent,
        });
    }
    out
}

/// 解析 `===SYSCONF===` 段："CLK_TCK PAGESIZE"（如 "100 4096"）。
/// 返回 (每秒 tick 数, 页大小 KiB)；缺失/异常回退到 (100, 4)。
fn parse_sysconf(raw: Option<&str>) -> (f64, u64) {
    let mut it = raw.unwrap_or("").split_whitespace();
    let clk = it
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|&v| v > 0.0)
        .unwrap_or(100.0);
    let page_bytes = it
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(4096);
    (clk, (page_bytes / 1024).max(1))
}

/// 解析 nvidia-smi CSV：index, name, util.gpu, mem.used, mem.total（均无单位）。
fn parse_gpu(raw: &str) -> Vec<GpuInfo> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
        if cols.len() < 5 {
            continue;
        }
        let Ok(index) = cols[0].parse::<u32>() else {
            continue;
        };
        out.push(GpuInfo {
            index,
            name: cols[1].to_string(),
            util: cols[2].parse().unwrap_or(0.0),
            mem_used_mb: cols[3].parse().unwrap_or(0),
            mem_total_mb: cols[4].parse().unwrap_or(0),
        });
    }
    out
}

fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    match crate::i18n::current() {
        crate::i18n::Lang::Zh => {
            if d > 0 {
                format!("{d}天 {h}时 {m}分")
            } else if h > 0 {
                format!("{h}时 {m}分")
            } else {
                format!("{m}分")
            }
        }
        crate::i18n::Lang::En => {
            if d > 0 {
                format!("{d}d {h}h {m}m")
            } else if h > 0 {
                format!("{h}h {m}m")
            } else {
                format!("{m}m")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_absent_without_section() {
        let info = SysSampler::new().parse("===HOST===\nh\n===END===\n");
        assert!(info.claude.is_none());
    }

    #[test]
    fn claude_present_with_empty_section() {
        // 装了 Claude 但没有在跑的会话：仍要显示区域（好放「启用 Claude 监控」按钮）
        let info = SysSampler::new().parse("===HOST===\nh\n===CLAUDE===\n===END===\n");
        let c = info.claude.expect("段存在即 Some");
        assert!(c.sessions.is_empty() && !c.installed);
    }

    #[test]
    fn probe_cmd_has_tmux_section_before_end() {
        let t = PROBE_CMD.find("===TMUX===").expect("tmux 段");
        assert!(t < PROBE_CMD.find("===END===").unwrap());
        assert!(PROBE_CMD.contains("tmux -L ishell list-sessions"));
    }

    #[test]
    fn tmux_empty_without_section() {
        let info = SysSampler::new().parse("===HOST===\nh\n===END===\n");
        assert!(info.tmux.is_empty());
    }

    #[test]
    fn tmux_parsed_from_section() {
        let info = SysSampler::new()
            .parse("===HOST===\nh\n===TMUX===\nishell-a-1\t0\t5\tbash\n===END===\n");
        assert_eq!(info.tmux.len(), 1);
        assert_eq!(info.tmux[0].name, "ishell-a-1");
    }

    #[test]
    fn probe_cmd_has_claude_section_before_end() {
        let c = PROBE_CMD.find("===CLAUDE===").expect("claude 段");
        assert!(c < PROBE_CMD.find("===END===").unwrap());
    }

    #[test]
    fn parse_gpu_csv() {
        let raw = "0, NVIDIA GeForce RTX 4090, 73, 18000, 24564\n1, NVIDIA GeForce RTX 4090, 12, 2000, 24564\n";
        let g = parse_gpu(raw);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].index, 0);
        assert_eq!(g[0].util as i32, 73);
        assert_eq!(g[0].mem_used_mb, 18000);
        assert_eq!(g[1].index, 1);
        assert_eq!(g[1].mem_total_mb, 24564);
    }

    /// 用户报「gmx 明明吃满 CPU 和内存，进程列表里却看不到」的回归门禁：
    /// 一个内存大户即使 CPU 排名靠后，也必须留在送给 UI 的列表里——侧栏能按内存% 排序。
    #[test]
    fn memory_hog_survives_truncation_even_with_low_cpu() {
        let mut procs: Vec<ProcInfo> = (0..50)
            .map(|i| ProcInfo {
                pid: i as u32 + 1,
                name: format!("busy{i}"),
                cpu: 100.0 - i as f32, // CPU 从高到低
                mem: 0.1,
            })
            .collect();
        // 内存大户：CPU 排名垫底（0），内存第一
        procs.push(ProcInfo {
            pid: 9999,
            name: "gmx".into(),
            cpu: 0.0,
            mem: 88.0,
        });
        keep_top_by_cpu_and_mem(&mut procs, 10);
        assert!(
            procs.iter().any(|p| p.pid == 9999),
            "内存第一但 CPU 垫底的进程被截断掉了——按内存% 排序的侧栏就永远看不到它"
        );
        // CPU 前 10 也必须一个不少
        for pid in 1..=10u32 {
            assert!(
                procs.iter().any(|p| p.pid == pid),
                "CPU 前 10 里少了 pid {pid}"
            );
        }
    }

    /// 少于上限时不做任何取舍，只保证按 CPU 降序。
    #[test]
    fn small_list_is_only_sorted_by_cpu() {
        let mut procs = vec![
            ProcInfo {
                pid: 1,
                name: "a".into(),
                cpu: 1.0,
                mem: 9.0,
            },
            ProcInfo {
                pid: 2,
                name: "b".into(),
                cpu: 5.0,
                mem: 1.0,
            },
        ];
        keep_top_by_cpu_and_mem(&mut procs, 10);
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0].pid, 2);
    }

    /// 远端把「CPU 前 N」和「RSS 前 N」两份拼起来发，重复 pid 必须只出现一次，
    /// 否则同一个进程会在侧栏里列两行。
    #[test]
    fn duplicate_pids_from_two_candidate_lists_are_merged() {
        let mut s = SysSampler::new();
        // 第一次采样建立基线（dt=0，CPU 全 0）
        let raw = "100 500 1000 gmx\n200 300 2000 other\n100 500 1000 gmx\n";
        let out = s.parse_proc_delta(raw, 1.0, 1024 * 1024, 100.0, 4);
        assert_eq!(out.len(), 2, "重复 pid 没有被去重：{out:?}");
        assert!(out.iter().any(|p| p.pid == 100 && p.name == "gmx"));
    }

    #[test]
    fn parse_gpu_empty() {
        assert!(parse_gpu("").is_empty());
        assert!(parse_gpu("\n\n").is_empty());
    }
}
