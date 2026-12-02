use std::sync::{Mutex, OnceLock};

use crate::log::logger::Logger;

/// 全局日志上下文（panic hook 可访问）
pub struct PanicContext {
    pub logger: Logger,
    pub session_name: Mutex<String>,
}

static PANIC_CONTEXT: OnceLock<PanicContext> = OnceLock::new();

/// 获取全局 PANIC_CONTEXT（供看门狗线程写入日志使用）
pub fn get_context() -> Option<&'static PanicContext> {
    PANIC_CONTEXT.get()
}

/// 初始化全局 panic 上下文（在 main 开头调用一次）
pub fn init_panic_hook(log_dir: &str, max_files: usize) {
    let ctx = PanicContext {
        logger: Logger::new(log_dir, max_files),
        session_name: Mutex::new(String::new()),
    };
    let _ = PANIC_CONTEXT.set(ctx);

    std::panic::set_hook(Box::new(|info| {
        let panic_msg = format!("{}", info);
        let backtrace = std::backtrace::Backtrace::capture();
        let backtrace_str = format!("{}", backtrace);

        // 输出到 stderr（保持默认行为）
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        let location = info.location().map(|l| l.to_string()).unwrap_or_default();
        eprintln!(
            "thread '{}' panicked at {}\n{}",
            thread_name, location, backtrace_str
        );

        // 写入日志文件
        if let Some(ctx) = PANIC_CONTEXT.get() {
            // 使用 try_lock 避免 deadlock（panic hook 中不能阻塞）
            if let Ok(guard) = ctx.session_name.try_lock() {
                let session = if guard.is_empty() {
                    "panic"
                } else {
                    guard.as_str()
                };
                ctx.logger.log_panic(session, &panic_msg, &backtrace_str);
            }
        }
    }));
}

/// 更新当前前台 session name（切换前台时调用）
pub fn set_current_session(name: &str) {
    if let Some(ctx) = PANIC_CONTEXT.get() {
        if let Ok(mut guard) = ctx.session_name.lock() {
            *guard = name.to_string();
        }
    }
}

/// 登记 session 凭据到 panic 通道的 Logger（与 App logger 的 set_session_secrets 同步调用）。
/// PANIC_CONTEXT 内的 Logger 独立于 App 的 Logger，不登记的话 log_panic 的 redact
/// 在空 map 上空转，panic 上下文中的凭据会明文落盘。
pub fn register_session_secrets(name: &str, secrets: &[String]) {
    if let Some(ctx) = PANIC_CONTEXT.get() {
        ctx.logger.set_session_secrets(name, secrets);
    }
}

/// 清除 panic 通道的按名登记（与 App logger 的 forget_session 同步调用）
pub fn forget_session(name: &str) {
    if let Some(ctx) = PANIC_CONTEXT.get() {
        ctx.logger.forget_session(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;
    use std::sync::Mutex;
    use tempfile::TempDir;

    /// 序列化涉及 panic hook 的测试，避免并行运行时 set_hook/take_hook 竞争
    static PANIC_HOOK_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 跨平台的 panic 测试日志目录：基于系统临时目录，
    /// 避免硬编码 /tmp（Windows 无此路径，导致日志写入静默失败）。
    fn panic_test_log_dir() -> &'static str {
        static DIR: OnceLock<String> = OnceLock::new();
        DIR.get_or_init(|| {
            std::env::temp_dir()
                .join("rustluamud_panic_hook_test")
                .to_string_lossy()
                .into_owned()
        })
    }

    /// 初始化全局 PANIC_CONTEXT（使用 TempDir，所有测试共用一个实例）
    /// OnceLock 只能设置一次，所以使用 OnceLock 内的共享 Logger
    fn ensure_context_initialized() -> &'static PanicContext {
        PANIC_CONTEXT.get_or_init(|| PanicContext {
            logger: Logger::new(panic_test_log_dir(), 5),
            session_name: Mutex::new(String::new()),
        })
    }

    #[test]
    fn test_set_current_session_updates_context() {
        let _guard = PANIC_HOOK_TEST_LOCK.lock().unwrap();
        ensure_context_initialized();

        set_current_session("test_session");
        if let Some(ctx) = PANIC_CONTEXT.get() {
            let guard = ctx.session_name.lock().unwrap();
            assert_eq!(*guard, "test_session");
        }
    }

    #[test]
    fn test_set_current_session_empty_name() {
        let _guard = PANIC_HOOK_TEST_LOCK.lock().unwrap();
        ensure_context_initialized();

        set_current_session("");
        if let Some(ctx) = PANIC_CONTEXT.get() {
            let guard = ctx.session_name.lock().unwrap();
            assert_eq!(*guard, "");
        }
    }

    #[test]
    fn test_register_session_secrets_redacts_panic_log() {
        // ⑦ 回归：panic 通道登记凭据后，log_panic 必须脱敏（旧实现独立 Logger
        // 从未登记，redact 空 map 空转，凭据明文落盘）
        let _guard = PANIC_HOOK_TEST_LOCK.lock().unwrap();
        let ctx = ensure_context_initialized();
        // 共享静态日志目录跨运行残留：session 名必须每次运行唯一，
        // 否则读到上次运行 forget 后追加的明文行导致误报
        let sess = format!(
            "redact_sess_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        register_session_secrets(&sess, &["secret123".to_string()]);
        ctx.logger.log_panic(&sess, "pwd secret123 leaked", "");
        let ts = Local::now().format("%y%m%d_%H").to_string();
        let file = ctx.logger.log_dir().join(format!("{}_{}.log", sess, ts));
        let content = std::fs::read_to_string(&file).unwrap();
        assert!(content.contains("***REDACTED***"), "{}", content);
        assert!(!content.contains("secret123"), "{}", content);
        // 同步清除：forget 后不再脱敏（与 App logger 行为一致）
        forget_session(&sess);
        ctx.logger.log_panic(&sess, "after forget secret123", "");
        let content2 = std::fs::read_to_string(&file).unwrap();
        assert!(content2.contains("after forget secret123"), "{}", content2);
    }

    #[test]
    fn test_log_panic_writes_panic_msg_and_backtrace() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);

        let panic_msg = "test panic message";
        let backtrace = "frame 0\nframe 1\nframe 2";
        logger.log_panic("panic_test_session", panic_msg, backtrace);

        let ts = Local::now().format("%y%m%d_%H").to_string();
        let log_file = dir.path().join(format!("panic_test_session_{}.log", ts));
        assert!(log_file.exists(), "日志文件应存在");

        let content = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            content.contains("[PNC] Rust panic: test panic message"),
            "应包含 panic 消息"
        );
        assert!(content.contains("frame 0"), "应包含 backtrace 第 0 行");
        assert!(content.contains("frame 1"), "应包含 backtrace 第 1 行");
        assert!(content.contains("frame 2"), "应包含 backtrace 第 2 行");
    }

    #[test]
    fn test_log_panic_empty_backtrace() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);

        logger.log_panic("empty_bt_session", "panic with no bt", "");

        let ts = Local::now().format("%y%m%d_%H").to_string();
        let log_file = dir.path().join(format!("empty_bt_session_{}.log", ts));
        assert!(log_file.exists());

        let content = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            content.contains("[PNC] Rust panic: panic with no bt"),
            "应包含 panic 消息"
        );
    }

    #[test]
    fn test_log_panic_multiline_backtrace() {
        let dir = TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);

        let backtrace = "  0: fn_a\n  1: fn_b\n  2: fn_c\n  3: main";
        logger.log_panic("multi_bt_session", "multi-line bt test", backtrace);

        let ts = Local::now().format("%y%m%d_%H").to_string();
        let log_file = dir.path().join(format!("multi_bt_session_{}.log", ts));
        let content = std::fs::read_to_string(&log_file).unwrap();
        // 每行 backtrace 都应带 [PNC] 前缀
        assert_eq!(
            content.matches("[PNC]").count(),
            1 + backtrace.lines().count(),
            "panic 消息 1 行 + backtrace 每行都应带 [PNC] 前缀"
        );
    }

    /// 验证 init_panic_hook 能安全调用，不会 panic
    /// 注意：PANIC_CONTEXT 可能已被其他测试设置，set 会静默失败，但 panic hook 仍会被设置
    #[test]
    fn test_init_panic_hook_safe_to_call() {
        let _guard = PANIC_HOOK_TEST_LOCK.lock().unwrap();

        // 保存当前的 panic hook，测试后恢复
        let old_hook = std::panic::take_hook();

        // init_panic_hook 应该能安全调用
        // 使用与 test_panic_hook_writes_log_on_panic 相同的路径
        // 避免 OnceLock 被不同路径的 logger 锁定后，后续测试无法使用正确路径
        init_panic_hook(panic_test_log_dir(), 5);

        // 恢复原来的 panic hook，避免影响其他测试
        std::panic::set_hook(old_hook);

        // 如果执行到这里，说明 init_panic_hook 没有 panic
    }

    /// 验证 panic hook 触发时日志文件被正确写入
    /// 使用 ensure_context_initialized 确保 PANIC_CONTEXT 已初始化
    #[test]
    fn test_panic_hook_writes_log_on_panic() {
        let _guard = PANIC_HOOK_TEST_LOCK.lock().unwrap();
        ensure_context_initialized();
        set_current_session("hook_test");

        // 用 Arc<AtomicBool> 确认 hook 被调用（避免并行测试 set_hook 竞争导致 hook 被覆盖）
        let hook_called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_called_clone = hook_called.clone();

        // 保存当前的 panic hook，测试后恢复
        let old_hook = std::panic::take_hook();

        // 设置自定义 panic hook：标记被调用 + 委托给 init_panic_hook 的逻辑
        init_panic_hook(panic_test_log_dir(), 5);
        let composed_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            hook_called_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            composed_hook(info);
        }));

        // 触发 panic（用 catch_unwind 捕获，防止测试进程崩溃）
        let result = std::panic::catch_unwind(|| {
            panic!("test panic for hook validation");
        });
        assert!(result.is_err(), "catch_unwind 应捕获到 panic");
        assert!(
            hook_called.load(std::sync::atomic::Ordering::SeqCst),
            "panic hook 应被调用"
        );

        // 恢复原来的 panic hook
        std::panic::set_hook(old_hook);

        // 验证日志文件（取 PANIC_CONTEXT 中 Logger 的实际目录，
        // 避免 OnceLock 被先运行的测试以其他路径初始化后产生不一致）
        let log_dir = get_context().map(|c| c.logger.log_dir().to_path_buf());
        let ts = Local::now().format("%y%m%d_%H").to_string();
        let log_file = log_dir
            .expect("PANIC_CONTEXT 应已初始化")
            .join(format!("hook_test_{}.log", ts));
        // 文件写入可能有短暂延迟，重试等待
        let mut found = false;
        for _ in 0..10 {
            if log_file.exists() {
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(found, "panic 日志文件应存在: {:?}", log_file);

        let content = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            content.contains("test panic for hook validation"),
            "日志应包含 panic 消息"
        );
        assert!(content.contains("[PNC]"), "日志应包含 [PNC] 前缀");
    }
}
