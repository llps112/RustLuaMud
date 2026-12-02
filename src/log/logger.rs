use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{Local, NaiveDate};

/// 日志分类
#[derive(Clone, Copy)]
pub enum LogCategory {
    /// 服务器输出
    Output,
    /// 脚本发送的指令
    Command,
    /// /lua 指令
    Lua,
    /// 调试信息
    Debug,
    /// Rust panic 信息
    Panic,
    /// 运行期错误（连接错误、重连失败、解码异常等）
    Error,
    /// 断线事件
    Disconnect,
    /// 重连事件
    Reconnect,
}

impl LogCategory {
    fn tag(&self) -> &'static str {
        match self {
            LogCategory::Output => "OUT",
            LogCategory::Command => "CMD",
            LogCategory::Lua => "LUA",
            LogCategory::Debug => "DBG",
            LogCategory::Panic => "PNC",
            LogCategory::Error => "ERR",
            LogCategory::Disconnect => "DCN",
            LogCategory::Reconnect => "RCN",
        }
    }
}

/// 日志记录器，按小时分割，最多保留 max_files 个历史文件。
pub struct Logger {
    log_dir: PathBuf,
    max_files: usize,
    /// 按 session 覆盖的保留数量（session_name -> count）
    per_session_max_files: Mutex<HashMap<String, usize>>,
    /// 按 session 登记的敏感凭据值（session_name -> secrets），写入命令日志前脱敏
    per_session_secrets: Mutex<HashMap<String, Vec<String>>>,
    /// 上次执行目录清理时的时间后缀（session_name -> `YYMMDD_HH`）
    ///
    /// 旧文件只会在跨小时产生新文件时出现，故清理只需在新小时的首条日志执行一次。
    /// 没有这张表，每条日志都要重新编译正则、扫描并排序整个日志目录（实测占单条
    /// 写入开销的 98%）。
    last_cleanup_suffix: Mutex<HashMap<String, String>>,
    /// 按 (session, 小时后缀) 缓存的文件句柄，避免每行日志 open/close
    /// （实测平均 300+ 行/秒、峰值 1000+ 行/秒，每行一次 open+write+close 纯属浪费）
    handles: Mutex<HashMap<String, (String, std::fs::File)>>,
    /// 全局保留策略 (retention_days, max_total_bytes)，0 表示禁用对应维度。
    /// 按 session 的 cleanup_old_logs 只清理当前配置内的会话，已下线会话的日志
    /// 会永久残留（实测 167 个旧文件 1.29GB），需要全局年龄/总量兜底。
    global_retention: Mutex<(u64, u64)>,
    /// 上次执行全局清理的日期（YYMMDD），每天至多一次
    last_global_cleanup_day: Mutex<String>,
}

impl Logger {
    pub fn new(log_dir: &str, max_files: usize) -> Self {
        let log_dir = PathBuf::from(log_dir);
        // 确保日志目录存在
        let _ = fs::create_dir_all(&log_dir);
        Self {
            log_dir,
            max_files,
            per_session_max_files: Mutex::new(HashMap::new()),
            per_session_secrets: Mutex::new(HashMap::new()),
            last_cleanup_suffix: Mutex::new(HashMap::new()),
            handles: Mutex::new(HashMap::new()),
            global_retention: Mutex::new((0, 0)),
            last_global_cleanup_day: Mutex::new(String::new()),
        }
    }

    /// 设置全局日志保留策略：超过 retention_days 天的日志文件删除；
    /// 目录内日志总大小超过 max_total_bytes 时从最旧开始删除。
    /// 0 表示禁用对应维度。只匹配 `<session>_YYMMDD_HH.log` 命名，
    /// 不会触碰脚本自写日志（*.txt）、压缩包与子目录。
    pub fn set_global_retention(&self, retention_days: u64, max_total_bytes: u64) {
        let mut g = self
            .global_retention
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = (retention_days, max_total_bytes);
    }

    /// 获取当前日志目录（测试断言用）
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// 设置指定 session 的日志保留数量，覆盖全局 max_files
    pub fn set_session_max_files(&self, session_name: &str, count: usize) {
        if let Ok(mut map) = self.per_session_max_files.lock() {
            map.insert(session_name.to_string(), count);
        }
    }

    /// 广播伪 session 名：`/all <cmd>` 写入命令日志时使用（见 `app::commands`）。
    /// 它不对应任何真实连接，故无法按名登记密钥，脱敏时回退到所有已登记凭据的并集。
    pub const BROADCAST_SESSION: &'static str = "all";
    /// 脱敏占位符；任何为该占位符子串的凭据值不予登记，避免多轮替换把标记本身改碎。
    const REDACT_MARKER: &'static str = "***REDACTED***";

    /// 登记指定 session 的敏感凭据值（如登录密码、代理密码）。
    ///
    /// 写入命令日志（`log_command`）前，这些值会被替换为 `***REDACTED***`，
    /// 避免脚本 `Send(char_password)` 把明文密码落盘。空串与**字符数** < 4 的短值、
    /// 以及为占位符子串的值被忽略——前者会误伤整篇日志（如把 "1" 到处替换），
    /// 后者会与占位符相互破坏。阈值按 `chars()`（非字节），避免 CJK 与 ASCII 语义不一致。
    ///
    /// 同名 session 多次登记采用追加去重（而非覆盖），避免启动期两个同名连接的后
    /// 注册者顶掉先前凭据（`ConnectionManager::add_connection` 允许同名并存）。
    pub fn set_session_secrets(&self, session_name: &str, secrets: &[String]) {
        let filtered: Vec<String> = secrets
            .iter()
            .filter(|s| s.chars().count() >= 4)
            .filter(|s| !Self::REDACT_MARKER.contains(s.as_str()))
            .cloned()
            .collect();
        if filtered.is_empty() {
            return;
        }
        let mut map = self
            .per_session_secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(session_name.to_string()).or_default();
        for s in filtered {
            if !entry.contains(&s) {
                entry.push(s);
            }
        }
    }

    /// 清除指定 session 的全部按名登记（凭据、保留数量、清理游标），供连接关闭时调用，
    /// 防止 7×24 长跑 + 频繁 `/profile load` + `/close` 下按 session 名的映射只增不减。
    pub fn forget_session(&self, session_name: &str) {
        self.per_session_secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_name);
        self.per_session_max_files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_name);
        self.last_cleanup_suffix
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_name);
        // 关闭缓存句柄，下次写入重新打开（与凭据清除同步，防止句柄表只增不减）
        self.handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_name);
    }

    /// 对文本按该 session 登记的凭据做子串脱敏。由 `log_cat`/`log_panic` 统一调用，
    /// 覆盖命令、/lua、调试、panic、服务器输出、断线/重连全部落盘通道。
    ///
    /// 广播伪 session（[`Self::BROADCAST_SESSION`]）落到独立日志文件、无法按名登记，
    /// 故回退为「所有已登记凭据的并集」，防止 `/all login u <pwd>` 明文落盘。
    /// 多凭据按长度降序替换，避免短凭据是长凭据子串时先替换短的会残留长的后缀。
    /// 整进程无任何登记凭据时零拷贝借用返回，服务器高频输出不受影响。
    fn redact<'a>(&self, session_name: &str, text: &'a str) -> Cow<'a, str> {
        let map = self
            .per_session_secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 全局快路径：整进程无任何登记凭据 → 直接借用返回（高频 Output 零开销）
        if map.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut secrets: Vec<String> = if session_name == Self::BROADCAST_SESSION {
            map.values().flatten().cloned().collect()
        } else {
            match map.get(session_name) {
                Some(s) if !s.is_empty() => s.clone(),
                _ => return Cow::Borrowed(text),
            }
        };
        drop(map);
        if secrets.is_empty() {
            return Cow::Borrowed(text);
        }
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut out = text.to_string();
        for secret in &secrets {
            out = out.replace(secret, Self::REDACT_MARKER);
        }
        Cow::Owned(out)
    }

    /// 获取当前时间后缀，格式: YYMMDD_HH，例如 250626_14
    fn timestamp_suffix() -> String {
        Local::now().format("%y%m%d_%H").to_string()
    }

    /// 获取当前时间对应的日志文件路径
    /// 格式: `<session>_<YYMMDD_HH>.log`，例如 `mud_250626_14.log`，每小时滚动
    fn log_path(&self, session_name: &str, suffix: &str) -> PathBuf {
        self.log_dir
            .join(format!("{}_{}.log", session_name, suffix))
    }

    /// 判断文件名是否为该 session 的日志文件
    ///
    /// 命名固定为 `<session>_<YYMMDD_HH>.log`，前缀必须紧跟 `_`，且 `_` 之后、
    /// `.log` 之前必须严格是时间戳段（6 位数字 + `_` + 2 位数字）。仅校验「前缀 +
    /// `_` + 后缀」会让 `mud` 误配到 `mud_alt_260918_10.log`（另一会话 `mud_alt`
    /// 的日志），进而在清理时把它当自己的旧文件删掉，故这里对时间戳段做精确校验。
    fn is_session_log(file_name: &str, session_name: &str) -> bool {
        let Some(rest) = file_name
            .strip_prefix(session_name)
            .and_then(|r| r.strip_prefix('_'))
            .and_then(|r| r.strip_suffix(".log"))
        else {
            return false;
        };
        // rest 必须是 `YYMMDD_HH`：恰好 9 字节，第 7 字节为 `_`，其余为 ASCII 数字
        let bytes = rest.as_bytes();
        bytes.len() == 9
            && bytes[..6].iter().all(u8::is_ascii_digit)
            && bytes[6] == b'_'
            && bytes[7..].iter().all(u8::is_ascii_digit)
    }

    /// 清理同 session 的旧日志文件，只保留最新的 max_files 个
    fn cleanup_old_logs(&self, session_name: &str) {
        let max_files = self
            .per_session_max_files
            .lock()
            .ok()
            .and_then(|map| map.get(session_name).copied())
            .unwrap_or(self.max_files);

        let mut entries: Vec<(String, PathBuf)> = match fs::read_dir(&self.log_dir) {
            Ok(rd) => rd
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .filter_map(|e| {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    Self::is_session_log(&name, session_name).then(|| (name.into_owned(), e.path()))
                })
                .collect(),
            Err(_) => return,
        };

        // 按文件名（即时间）降序，最新的排前面
        entries.sort_by(|a, b| b.0.cmp(&a.0));

        // 删除超出 max_files 的旧文件
        for (_, path) in entries.iter().skip(max_files) {
            let _ = fs::remove_file(path);
        }
    }

    /// 仅当该 session 跨入新的小时（时间后缀变化）时清理一次旧日志
    ///
    /// 代价从「每条日志一次目录扫描」降为「每 session 每小时一次」。副作用：
    /// 已有 session 的 `max_files` 若在整点之间被下调，新上限要到下个整点才生效。
    fn cleanup_if_rolled_over(&self, session_name: &str, suffix: &str) {
        let rolled_over = match self.last_cleanup_suffix.lock() {
            Ok(mut map) => match map.get(session_name) {
                Some(last) if last == suffix => false,
                _ => {
                    map.insert(session_name.to_string(), suffix.to_string());
                    true
                }
            },
            // 锁中毒（持锁线程 panic）时跳过清理，不能影响正常写入
            Err(_) => false,
        };
        if rolled_over {
            self.cleanup_old_logs(session_name);
            self.maybe_global_cleanup(suffix);
        }
    }

    /// 跨入新的一天时执行一次全局清理（启动后首条日志也会触发，last 为空串）
    fn maybe_global_cleanup(&self, suffix: &str) {
        let (days, cap) = *self
            .global_retention
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if days == 0 && cap == 0 {
            return;
        }
        let day = &suffix[..6];
        {
            let last = self
                .last_global_cleanup_day
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last.as_str() == day {
                return;
            }
        }
        // 成功后才标记日期：read_dir 瞬时失败时下一条日志可重试，而非拖到次日
        if self.cleanup_global_logs(days, cap) {
            let mut last = self
                .last_global_cleanup_day
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *last = day.to_string();
        }
    }

    /// 全局清理：按文件名日期删除超龄日志，再按总大小上限从最旧开始删除。
    /// 多实例共享日志目录时的安全判据：年龄分支只删超龄文件（活跃文件日期必为今天）；
    /// 总量分支永不删当前小时文件（本实例与其它实例的活跃写入目标），
    /// 否则句柄缓存下被 unlink 的文件会静默丢日志直到下个整点。
    /// 返回 false 仅当目录扫描失败（供调用方决定是否重试）。
    fn cleanup_global_logs(&self, retention_days: u64, max_total_bytes: u64) -> bool {
        let now = Local::now();
        let today = now.date_naive();
        let current_suffix = now.format("%y%m%d_%H").to_string();
        // 钳制防回绕：u64 极大值 as i64 会变负，使年龄判据对所有文件恒真而删光
        let retention = retention_days.min(i64::MAX as u64) as i64;
        let mut kept: Vec<(String, PathBuf, u64)> = Vec::new();
        let Ok(rd) = fs::read_dir(&self.log_dir) else {
            return false;
        };
        for entry in rd.filter_map(|e| e.ok()) {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(suffix) = Self::log_file_suffix(&name) else {
                continue;
            };
            // 日期非法的文件保守跳过（不删），避免误伤非本程序产物
            let Some(date) = NaiveDate::parse_from_str(&suffix[..6], "%y%m%d").ok() else {
                continue;
            };
            let path = entry.path();
            if retention_days > 0 && (today - date).num_days() > retention {
                let _ = fs::remove_file(&path);
                continue;
            }
            if max_total_bytes > 0 {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                kept.push((suffix.to_string(), path, size));
            }
        }
        if max_total_bytes > 0 {
            let mut total: u64 = kept.iter().map(|(_, _, s)| s).sum();
            if total > max_total_bytes {
                // 按时间后缀升序（最旧在前）逐个删除，直到总量达标；
                // 当前小时文件永不删（活跃写入目标，删了会静默丢日志）
                kept.sort_by(|a, b| a.0.cmp(&b.0));
                for (suffix, path, size) in kept {
                    if total <= max_total_bytes {
                        break;
                    }
                    if suffix == current_suffix {
                        continue;
                    }
                    if fs::remove_file(&path).is_ok() {
                        total = total.saturating_sub(size);
                    }
                }
            }
        }
        true
    }

    /// 从任意会话日志文件名提取 `YYMMDD_HH` 时间后缀；前缀（会话名）必须非空。
    /// 与 is_session_log 的区别：不限定具体会话名，供全局清理使用。
    fn log_file_suffix(file_name: &str) -> Option<&str> {
        let rest = file_name.strip_suffix(".log")?;
        let (prefix, hour) = rest.rsplit_once('_')?;
        let (session, date) = prefix.rsplit_once('_')?;
        if session.is_empty() {
            return None;
        }
        let hb = hour.as_bytes();
        let db = date.as_bytes();
        if hb.len() == 2
            && hb.iter().all(u8::is_ascii_digit)
            && db.len() == 6
            && db.iter().all(u8::is_ascii_digit)
        {
            Some(&rest[rest.len() - 9..])
        } else {
            None
        }
    }

    /// 写入一行日志（带分类标签）
    pub fn log(&self, session_name: &str, line: &str) {
        self.log_cat(session_name, LogCategory::Output, line);
    }

    /// 写入分类日志
    ///
    /// 所有文本分类（命令 /lua 调试 panic 服务器输出 断线/重连）统一在此过
    /// 凭据脱敏（`redact`），避免脚本打印/服务器回显/报错消息从非命令通道明文落盘。
    /// 未登记任何凭据时 `redact` 零拷贝直接返回，高频输出不受影响。
    pub fn log_cat(&self, session_name: &str, category: LogCategory, line: &str) {
        let redacted = self.redact(session_name, line);
        // 只取一次当前时间：suffix 与行内时间戳共用（旧实现每行两次 Local::now）
        let now = Local::now();
        let suffix = now.format("%y%m%d_%H").to_string();
        let timestamp = now.format("%H:%M:%S%.3f");
        let formatted = format!(
            "[{}] [{}] {}",
            timestamp,
            category.tag(),
            redacted.trim_end()
        );
        self.write_cached(session_name, &suffix, &formatted);
        // 跨入新小时时才清理旧文件（而非每条日志都扫描目录）
        self.cleanup_if_rolled_over(session_name, &suffix);
    }

    /// 经缓存句柄写入一行：小时滚动时切换新文件，写入失败丢弃句柄待下行重开。
    /// 不做 BufWriter：7×24 场景下 panic/断电不能丢缓冲行，直写 File 与原实现一致。
    /// 已知取舍：当前小时文件被外部删除/改名时，写入仍落到旧 inode 直至整点滚动
    /// （旧实现每行重开可立即重建）；内置清理不会删除当前小时文件，此场景仅人为操作。
    fn write_cached(&self, session_name: &str, suffix: &str, formatted: &str) {
        let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        let stale = match handles.get(session_name) {
            Some((s, _)) => s != suffix,
            None => true,
        };
        if stale {
            let path = self.log_path(session_name, suffix);
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => {
                    handles.insert(session_name.to_string(), (suffix.to_string(), file));
                }
                Err(_) => {
                    handles.remove(session_name);
                    return;
                }
            }
        }
        if let Some((_, file)) = handles.get_mut(session_name) {
            if writeln!(file, "{}", formatted).is_err() {
                handles.remove(session_name);
            }
        }
    }

    /// 记录脚本发送的指令。脱敏由 `log_cat` 统一施加。
    pub fn log_command(&self, session_name: &str, cmd: &str) {
        self.log_cat(session_name, LogCategory::Command, cmd);
    }

    /// 记录 /lua 指令
    pub fn log_lua(&self, session_name: &str, code: &str) {
        self.log_cat(session_name, LogCategory::Lua, code);
    }

    /// 记录调试信息
    pub fn log_debug(&self, session_name: &str, msg: &str) {
        self.log_cat(session_name, LogCategory::Debug, msg);
    }

    /// 记录运行期错误（[ERR]）：连接错误、重连失败、解码异常等。
    /// headless 场景终端输出会被丢弃，错误必须落盘才可追溯。
    pub fn log_error(&self, session_name: &str, msg: &str) {
        self.log_cat(session_name, LogCategory::Error, msg);
    }

    /// Lua 输出落盘的统一分类：[GPS-MATCH]/[GPS]/[DEBUG 前缀归 Debug，其余归 Output。
    /// 两条 drain 路径（定时器/轮询上下文与触发器上下文）必须都走此方法，
    /// 否则同一条 Note 会因调用上下文不同而落不同标签（触发器路径曾全部落 OUT）。
    pub fn log_lua_output(&self, session_name: &str, clean: &str) {
        if clean.starts_with("[GPS-MATCH]")
            || clean.starts_with("[GPS]")
            || clean.starts_with("[DEBUG")
        {
            self.log_debug(session_name, clean);
        } else {
            self.log(session_name, clean);
        }
    }

    /// 记录断线事件
    pub fn log_disconnect(&self, session_name: &str, reason: &str, retry_secs: u64) {
        self.log_cat(
            session_name,
            LogCategory::Disconnect,
            &format!("reason={}, retry_in={}s", reason, retry_secs),
        );
    }

    /// 记录重连成功事件
    pub fn log_reconnect(&self, session_name: &str, downtime_secs: u64) {
        self.log_cat(
            session_name,
            LogCategory::Reconnect,
            &format!("reconnected, downtime={}s", downtime_secs),
        );
    }

    /// 记录严重错误信息（附带详情行，通常是 backtrace）
    ///
    /// 第三参数是「详情」槽位而非严格意义的 backtrace：真实 panic 传栈回溯，
    /// 看门狗超时等非 panic 事件传说明文字（那种场景栈不可采样）。
    /// 不执行 cleanup_old_logs，避免在 panic hook 中触发新的 panic
    pub fn log_panic(&self, session_name: &str, panic_msg: &str, detail: &str) {
        let panic_msg = self.redact(session_name, panic_msg);
        let detail = self.redact(session_name, detail);
        let path = self.log_path(session_name, &Self::timestamp_suffix());
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let timestamp = Local::now().format("%H:%M:%S%.3f");
            let tag = LogCategory::Panic.tag();
            let _ = writeln!(
                file,
                "[{}] [{}] Rust panic: {}",
                timestamp,
                tag,
                panic_msg.trim_end()
            );
            for line in detail.lines() {
                let _ = writeln!(file, "[{}] [{}] {}", timestamp, tag, line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn ts() -> String {
        Local::now().format("%y%m%d_%H").to_string()
    }

    #[test]
    fn test_logger_creates_directory() {
        let dir = TempDir::new().unwrap();
        let log_subdir = dir.path().join("test_logs");
        let _logger = Logger::new(log_subdir.to_str().unwrap(), 5);
        assert!(log_subdir.exists());
    }

    #[test]
    fn test_logger_writes_line() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("session1", "hello world");

        let log_file = dir.path().join(format!("session1_{}.log", ts()));
        assert!(log_file.exists());

        let content = fs::read_to_string(&log_file).unwrap();
        assert!(content.contains("hello world"));
    }

    #[test]
    fn test_logger_appends() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("sess", "line1");
        logger.log("sess", "line2");

        let log_file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&log_file).unwrap();
        assert!(content.contains("line1"));
        assert!(content.contains("line2"));
    }

    #[test]
    fn test_logger_trims_trailing_whitespace() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("sess", "hello   ");

        let log_file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&log_file).unwrap();
        // 行尾空白被trim，但换行符由writeln添加
        assert!(content.contains("hello\n"));
        assert!(!content.contains("hello   "));
    }

    #[test]
    fn test_logger_timestamp_format() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("sess", "test");

        let log_file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&log_file).unwrap();
        // 时间戳格式 [HH:MM:SS.mmm]
        let re = regex::Regex::new(r"\[\d{2}:\d{2}:\d{2}\.\d{3}\]").unwrap();
        assert!(re.is_match(&content));
    }

    #[test]
    fn test_logger_different_sessions() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("session_a", "msg_a");
        logger.log("session_b", "msg_b");

        let file_a = dir.path().join(format!("session_a_{}.log", ts()));
        let file_b = dir.path().join(format!("session_b_{}.log", ts()));

        assert!(file_a.exists());
        assert!(file_b.exists());
        assert!(fs::read_to_string(&file_a).unwrap().contains("msg_a"));
        assert!(fs::read_to_string(&file_b).unwrap().contains("msg_b"));
    }

    #[test]
    fn test_logger_empty_message() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("session", "");
        let file = dir.path().join(format!("session_{}.log", ts()));
        assert!(file.exists());
    }

    #[test]
    fn test_logger_unicode_message() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("session", "你好世界 🌍");
        let file = dir.path().join(format!("session_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(content.contains("你好世界 🌍"));
    }

    #[test]
    fn test_logger_long_session_name() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        let long_name = "a".repeat(200);
        logger.log(&long_name, "msg");
        let file = dir
            .path()
            .join(format!("a{}_{}.log", "a".repeat(199), ts()));
        assert!(file.exists());
    }

    #[test]
    fn test_logger_cleanup_old_files() {
        let dir = TempDir::new().unwrap();
        // max_files = 3，保留最近 3 个
        let logger = Logger::new(dir.path().to_str().unwrap(), 3);

        // 创建 5 个旧文件模拟不同时间（过去日期 + 不同小时，确保按文件名排序正确）
        let names = [
            "sess_250625_10.log",
            "sess_250625_11.log",
            "sess_250625_12.log",
            "sess_250626_13.log",
            "sess_250626_14.log",
        ];
        for name in &names {
            let path = dir.path().join(name);
            fs::write(&path, "dummy").unwrap();
        }

        // 写入当前小时，触发 cleanup
        logger.log("sess", "current");

        // 只应保留 3 个文件，最早的两个（250625_10, 250625_11）应被删除
        let remaining: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("sess_"))
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();

        assert_eq!(remaining.len(), 3);
        // 直接验证最早的两个文件已被删除（不依赖当前时间，避免 flaky）
        assert!(!dir.path().join("sess_250625_10.log").exists());
        assert!(!dir.path().join("sess_250625_11.log").exists());
    }

    #[test]
    fn test_logger_cleanup_different_sessions_isolated() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 1);

        // session_a 有 3 个旧文件（不同时间）
        let a_names = [
            "session_a_250624_10.log",
            "session_a_250625_11.log",
            "session_a_250626_12.log",
        ];
        for name in &a_names {
            let path = dir.path().join(name);
            fs::write(&path, "dummy").unwrap();
        }
        // session_b 有 2 个旧文件
        let b_names = ["session_b_250625_10.log", "session_b_250626_11.log"];
        for name in &b_names {
            let path = dir.path().join(name);
            fs::write(&path, "dummy").unwrap();
        }

        // 写 session_a 触发其 cleanup
        logger.log("session_a", "current");

        // session_a 只保留 1 个（当前时间）
        let a_count = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("session_a_"))
            .count();
        assert_eq!(a_count, 1);

        // session_b 不受影响，仍有 2 个
        let b_count = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("session_b_"))
            .count();
        assert_eq!(b_count, 2);
    }

    #[test]
    fn test_logger_cleanup_when_zero_files() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        // 首次写入，没有旧文件，不应报错
        logger.log("sess", "first line");
        let log_file = dir.path().join(format!("sess_{}.log", ts()));
        assert!(log_file.exists());
    }

    #[test]
    fn test_log_disconnect_writes_dcn_tag() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log_disconnect("mud", "heartbeat_timeout", 60);

        let log_file = dir.path().join(format!("mud_{}.log", ts()));
        let content = fs::read_to_string(&log_file).unwrap();
        assert!(content.contains("[DCN]"));
        assert!(content.contains("reason=heartbeat_timeout"));
        assert!(content.contains("retry_in=60s"));
    }

    #[test]
    fn test_log_reconnect_writes_rcn_tag() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log_reconnect("mud", 120);

        let log_file = dir.path().join(format!("mud_{}.log", ts()));
        let content = fs::read_to_string(&log_file).unwrap();
        assert!(content.contains("[RCN]"));
        assert!(content.contains("reconnected"));
        assert!(content.contains("downtime=120s"));
    }

    #[test]
    fn test_is_session_log_matches_exact_prefix_only() {
        assert!(Logger::is_session_log("mud_250626_14.log", "mud"));
        // 相似前缀不得误配（前缀后必须紧跟 `_`）
        assert!(!Logger::is_session_log("mud10_250626_14.log", "mud"));
        assert!(!Logger::is_session_log("mud250626_14.log", "mud"));
        // 名字出现在中段不算本 session 的日志
        assert!(!Logger::is_session_log("xmud_250626_14.log", "mud"));
        // 非 .log 后缀不算
        assert!(!Logger::is_session_log("mud_250626_14.log.txt", "mud"));
        assert!(!Logger::is_session_log("mud_", "mud"));
        // 会话名本身含分隔符（另一会话 `mud_alt`）不得被 `mud` 误配
        assert!(!Logger::is_session_log("mud_alt_250626_14.log", "mud"));
        // 时间戳段格式非法（非 6 位数字 + '_' + 2 位数字）不得匹配
        assert!(!Logger::is_session_log("mud_x250626_14.log", "mud"));
        assert!(!Logger::is_session_log("mud_250626_1.log", "mud"));
        assert!(!Logger::is_session_log("mud_25062614.log", "mud"));
    }

    #[test]
    fn test_cleanup_runs_once_per_hour_not_per_line() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 1);

        // 首条日志建立该 session 的清理记录
        logger.log("sess", "first");
        // 之后人为塞入一个更旧的文件，模拟目录里出现的过期日志
        let stale = dir.path().join("sess_250101_00.log");
        fs::write(&stale, "dummy").unwrap();

        // 同一小时内的后续写入不应再扫描目录，过期文件保持不变
        logger.log("sess", "second");
        assert!(stale.exists(), "同一小时内的写入不应重复触发目录扫描与清理");

        // 新实例（等价于进程重启后的首次写入）应执行一次清理
        let fresh = Logger::new(dir.path().to_str().unwrap(), 1);
        fresh.log("sess", "third");
        assert!(!stale.exists(), "新实例的首条日志应触发一次清理");
    }

    #[test]
    fn test_cleanup_scope_limited_to_exact_session_prefix() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 1);

        let other_session = dir.path().join("sess10_250101_00.log");
        let not_log = dir.path().join("sess_250101_00.txt");
        fs::write(&other_session, "dummy").unwrap();
        fs::write(&not_log, "dummy").unwrap();

        logger.log("sess", "line");

        assert!(other_session.exists(), "`sess` 不应波及 `sess10_...`");
        assert!(not_log.exists(), "非 .log 文件不应被清理");
    }

    #[test]
    fn test_cleanup_does_not_touch_prefixed_session() {
        // 回归护栏：会话 `mud_alt` 的名字以 `mud_` 开头，`mud` 的清理不得误删其日志
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 1);

        let other_session = dir.path().join("mud_alt_250101_00.log");
        fs::write(&other_session, "dummy").unwrap();

        // 写 `mud` 触发其清理（max_files=1）
        logger.log("mud", "line");

        assert!(
            other_session.exists(),
            "`mud` 的清理不应波及前缀型会话 `mud_alt` 的日志"
        );
    }

    #[test]
    fn test_log_command_redacts_registered_secret() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["secret123".to_string()]);

        logger.log_command("sess", "login myuser secret123");

        let log_file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&log_file).unwrap();
        assert!(
            content.contains("***REDACTED***"),
            "密码应被脱敏: {}",
            content
        );
        assert!(
            !content.contains("secret123"),
            "明文密码不得落盘: {}",
            content
        );
        // 非密码部分保留
        assert!(content.contains("login myuser"));
    }

    #[test]
    fn test_log_command_redaction_isolated_per_session() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("a", &["password_a".to_string()]);

        // session b 未登记任何密钥，其命令不受 a 的密钥影响
        logger.log_command("b", "say password_a");

        let file_b = dir.path().join(format!("b_{}.log", ts()));
        let content_b = fs::read_to_string(&file_b).unwrap();
        assert!(
            content_b.contains("password_a"),
            "未登记密钥的 session 应原样写入: {}",
            content_b
        );
    }

    #[test]
    fn test_set_session_secrets_ignores_short_values() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        // 空串与长度 < 4 的短值不作为密钥（避免把 "1" 到处替换）
        logger.set_session_secrets(
            "sess",
            &["".to_string(), "1".to_string(), "abc".to_string()],
        );

        logger.log_command("sess", "count 1 for abc");

        let log_file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&log_file).unwrap();
        assert!(
            content.contains("count 1 for abc"),
            "短值不应触发脱敏: {}",
            content
        );
        assert!(!content.contains("***REDACTED***"));
    }

    #[test]
    fn test_broadcast_session_redacts_all_registered_secrets() {
        // M1 回归：/all 广播用伪 session "all" 写日志，需对所有已登记凭据脱敏
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("mud", &["secret123".to_string()]);

        logger.log_command(Logger::BROADCAST_SESSION, "login myuser secret123");

        let file = dir
            .path()
            .join(format!("{}_{}.log", Logger::BROADCAST_SESSION, ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            content.contains("***REDACTED***"),
            "广播日志应脱敏: {}",
            content
        );
        assert!(
            !content.contains("secret123"),
            "广播日志不得泄露已登记密码: {}",
            content
        );
    }

    #[test]
    fn test_redact_longer_secret_first_avoids_suffix_leak() {
        // M2 回归：一密钥是另一密钥的前缀时，长密钥须先替换，否则残留后缀泄密
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["p123".to_string(), "p1234567".to_string()]);

        logger.log_command("sess", "socks5 p1234567");

        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            !content.contains("p1234567") && !content.contains("4567"),
            "长密钥必须被完整脱敏，不得残留后缀: {}",
            content
        );
        assert!(content.contains("***REDACTED***"));
    }

    #[test]
    fn test_set_session_secrets_appends_on_same_name() {
        // M3 回归：同名 session 多次登记应追加去重，而非覆盖丢弃先前凭据
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("dup", &["aaaa1111".to_string()]);
        logger.set_session_secrets("dup", &["bbbb2222".to_string()]);

        logger.log_command("dup", "x aaaa1111 y bbbb2222");

        let file = dir.path().join(format!("dup_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            !content.contains("aaaa1111") && !content.contains("bbbb2222"),
            "两次登记的凭据都应被脱敏: {}",
            content
        );
    }

    #[test]
    fn test_set_session_secrets_threshold_is_chars_not_bytes() {
        // L2 回归：阈值按字符数而非字节数。3 个 CJK 字符 = 9 字节，旧字节规则会误登记
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["口令词".to_string()]);

        logger.log_command("sess", "use 口令词 now");

        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            content.contains("口令词") && !content.contains("***REDACTED***"),
            "3 个字符（未达 4 字符阈值）不应作为密钥: {}",
            content
        );
    }

    #[test]
    fn test_redact_4_char_secret_is_registered() {
        // 阈值边界：恰好 4 个字符应被登记并脱敏
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["abcd".to_string()]);

        logger.log_command("sess", "send abcd now");

        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            !content.contains("abcd") && content.contains("***REDACTED***"),
            "4 字符密钥应被登记脱敏: {}",
            content
        );
    }

    #[test]
    fn test_set_session_secrets_skips_marker_substring() {
        // L3 回归：密钥为占位符子串（如 "REDACT"）时不登记，避免二次替换把标记改碎
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["password1".to_string(), "REDACT".to_string()]);

        logger.log_command("sess", "login password1 REDACT");

        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            !content.contains("password1"),
            "真实密钥应被脱敏: {}",
            content
        );
        assert!(
            content.contains("***REDACTED*** REDACT"),
            "占位符不得被 REDACT 子串二次改写: {}",
            content
        );
    }

    #[test]
    fn test_output_channel_redacts_registered_secret() {
        // L7 收口回归：服务器输出（OUT）通道现经 log_cat 统一脱敏
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["secret123".to_string()]);

        logger.log("sess", "server echoed: secret123");

        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            !content.contains("secret123") && content.contains("***REDACTED***"),
            "OUT 通道应脱敏: {}",
            content
        );
    }

    #[test]
    fn test_lua_channel_redacts_registered_secret() {
        // L7 收口回归：/lua（LUA）通道脱敏
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["secret123".to_string()]);

        logger.log_lua("sess", "Send(\"login u secret123\")");

        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            !content.contains("secret123") && content.contains("***REDACTED***"),
            "LUA 通道应脱敏: {}",
            content
        );
    }

    #[test]
    fn test_panic_channel_redacts_registered_secret() {
        // L7 收口回归：panic（PNC）通道的消息与详情行均脱敏
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["secret123".to_string()]);

        logger.log_panic("sess", "boom secret123 leaked", "frame secret123 here");

        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            !content.contains("secret123"),
            "PNC 通道消息与详情都应脱敏: {}",
            content
        );
        assert!(
            content.contains("Rust panic"),
            "panic 头行应保留: {}",
            content
        );
    }

    #[test]
    fn test_no_secrets_writes_through_unchanged() {
        // 快路径：整进程无任何登记密钥时文本原样落盘（高频输出零拷贝）
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("sess", "plain output with word password");
        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            content.contains("plain output with word password"),
            "无密钥 session 应原样写入: {}",
            content
        );
    }

    #[test]
    fn test_forget_session_clears_secrets() {
        // L8 回归：forget_session 清除该 session 的凭据登记，后续命令不再脱敏
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["secret123".to_string()]);
        logger.log_command("sess", "first secret123");

        logger.forget_session("sess");
        logger.log_command("sess", "second secret123");

        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            content.contains("first ***REDACTED***"),
            "forget 前首行应脱敏: {}",
            content
        );
        assert!(
            content.contains("second secret123"),
            "forget 后应原样写入: {}",
            content
        );
    }

    // ============================================================
    // [ERR] 级别与 Lua 输出统一分类
    // ============================================================

    #[test]
    fn test_log_error_writes_err_tag() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log_error("sess", "连接失败: timeout");
        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(content.contains("[ERR] 连接失败: timeout"), "{}", content);
    }

    #[test]
    fn test_log_error_redacts_registered_secret() {
        // 错误通道同样经 log_cat 统一脱敏，不得明文落盘
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.set_session_secrets("sess", &["secret123".to_string()]);
        logger.log_error("sess", "login failed secret123");
        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(content.contains("***REDACTED***"), "{}", content);
        assert!(!content.contains("secret123"), "{}", content);
    }

    #[test]
    fn test_log_lua_output_classification() {
        // ⑨ 回归：两条 drain 路径共用的分类入口，前缀判据与旧 drain_lua_logs 一致
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log_lua_output("sess", "[DEBUG mod_fn] detail");
        logger.log_lua_output("sess", "[GPS] room=1");
        logger.log_lua_output("sess", "[GPS-MATCH] hit");
        logger.log_lua_output("sess", "普通输出");
        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(
            content.contains("[DBG] [DEBUG mod_fn] detail"),
            "{}",
            content
        );
        assert!(content.contains("[DBG] [GPS] room=1"), "{}", content);
        assert!(content.contains("[DBG] [GPS-MATCH] hit"), "{}", content);
        assert!(content.contains("[OUT] 普通输出"), "{}", content);
    }

    // ============================================================
    // 缓存句柄
    // ============================================================

    #[test]
    fn test_cached_handle_reopens_after_forget() {
        // forget_session 关闭句柄后，后续写入应重新打开同一文件追加，不丢行
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        logger.log("sess", "before");
        logger.forget_session("sess");
        logger.log("sess", "after");
        let file = dir.path().join(format!("sess_{}.log", ts()));
        let content = fs::read_to_string(&file).unwrap();
        assert!(content.contains("before"), "{}", content);
        assert!(content.contains("after"), "{}", content);
    }

    #[test]
    fn test_cached_handle_multi_sessions_interleaved() {
        // 多会话交错写入各自落各自文件，句柄表不串文件
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);
        for i in 0..5 {
            logger.log("a", &format!("a{}", i));
            logger.log("b", &format!("b{}", i));
        }
        let ca = fs::read_to_string(dir.path().join(format!("a_{}.log", ts()))).unwrap();
        let cb = fs::read_to_string(dir.path().join(format!("b_{}.log", ts()))).unwrap();
        assert_eq!(ca.lines().count(), 5);
        assert_eq!(cb.lines().count(), 5);
        assert!(!ca.contains("b0"));
        assert!(!cb.contains("a0"));
    }

    // ============================================================
    // 全局保留策略
    // ============================================================

    fn days_ago_suffix(days: i64, hour: &str) -> String {
        let d = Local::now().date_naive() - chrono::Duration::days(days);
        format!("{}_{}", d.format("%y%m%d"), hour)
    }

    #[test]
    fn test_log_file_suffix_parsing() {
        assert_eq!(
            Logger::log_file_suffix("mud_alt_260918_10.log"),
            Some("260918_10")
        );
        assert_eq!(
            Logger::log_file_suffix("all_261202_00.log"),
            Some("261202_00")
        );
        // 非日志文件 / 空会话名 / 时间戳段位数不对 → None
        assert_eq!(Logger::log_file_suffix("account_x_log.txt"), None);
        assert_eq!(Logger::log_file_suffix("_260918_10.log"), None);
        assert_eq!(Logger::log_file_suffix("mud_260918_1.log"), None);
        assert_eq!(Logger::log_file_suffix("mud_26091_10.log"), None);
    }

    #[test]
    fn test_global_cleanup_by_age() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 24);
        // 超龄文件（10 天前）、龄内文件（3 天前）、非日志文件
        let stale = dir
            .path()
            .join(format!("offlinesess_{}.log", days_ago_suffix(10, "00")));
        let recent = dir
            .path()
            .join(format!("offlinesess_{}.log", days_ago_suffix(3, "00")));
        let not_log = dir.path().join("account_x_log.txt");
        fs::write(&stale, "old").unwrap();
        fs::write(&recent, "recent").unwrap();
        fs::write(&not_log, "script log").unwrap();

        logger.set_global_retention(7, 0);
        // 首条日志触发 rolled_over → 全局清理
        logger.log("trigger", "line");

        assert!(!stale.exists(), "超龄日志应被删除");
        assert!(recent.exists(), "龄内日志应保留");
        assert!(not_log.exists(), "非日志文件不得触碰");
    }

    #[test]
    fn test_global_cleanup_by_total_size() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 24);
        // 两个龄内旧文件各 3000 字节，上限 4000 → 最旧的一个被删
        let older = dir
            .path()
            .join(format!("s_{}.log", days_ago_suffix(2, "00")));
        let newer = dir
            .path()
            .join(format!("s_{}.log", days_ago_suffix(1, "00")));
        fs::write(&older, vec![b'x'; 3000]).unwrap();
        fs::write(&newer, vec![b'x'; 3000]).unwrap();

        logger.set_global_retention(0, 4000);
        logger.log("trigger", "line");

        assert!(!older.exists(), "超总量时应从最旧开始删除");
        assert!(newer.exists(), "较新文件应保留");
    }

    #[test]
    fn test_global_cleanup_size_cap_spares_current_hour() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 24);
        // 当前小时文件 5000 字节已超上限 4000，但它是活跃写入目标，永不删
        let current = Local::now().format("%y%m%d_%H").to_string();
        let active = dir.path().join(format!("othersess_{current}.log"));
        let older = dir
            .path()
            .join(format!("s_{}.log", days_ago_suffix(1, "00")));
        fs::write(&active, vec![b'x'; 5000]).unwrap();
        fs::write(&older, vec![b'x'; 3000]).unwrap();

        logger.set_global_retention(0, 4000);
        logger.log("trigger", "line");

        assert!(!older.exists(), "超总量时旧文件应被删");
        assert!(active.exists(), "当前小时活跃文件即使超总量也不得删除");
    }

    #[test]
    fn test_global_cleanup_extreme_retention_no_underflow() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 24);
        let stale = dir
            .path()
            .join(format!("s_{}.log", days_ago_suffix(30, "00")));
        fs::write(&stale, "old").unwrap();
        // u64 极大值不得回绕为负导致年龄判据恒真而删光
        logger.set_global_retention(u64::MAX, 0);
        logger.log("trigger", "line");
        assert!(stale.exists(), "极大保留天数应钳制而非回绕删光");
    }

    #[test]
    fn test_global_cleanup_disabled_by_default() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 24);
        let stale = dir
            .path()
            .join(format!("offlinesess_{}.log", days_ago_suffix(30, "00")));
        fs::write(&stale, "old").unwrap();
        // 未设置保留策略（默认 0,0）：不删任何文件，存量配置零影响
        logger.log("trigger", "line");
        assert!(stale.exists(), "默认禁用时不得删除");
    }

    #[test]
    fn test_global_cleanup_runs_once_per_day() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 24);
        logger.set_global_retention(7, 0);
        logger.log("trigger", "first");
        // 首次清理后塞入超龄文件，同日内后续写入不应再扫目录删除它
        let stale = dir
            .path()
            .join(format!("s_{}.log", days_ago_suffix(10, "00")));
        fs::write(&stale, "old").unwrap();
        logger.log("trigger", "second");
        logger.log("other", "third");
        assert!(stale.exists(), "同日不应重复全局清理");
    }
}
