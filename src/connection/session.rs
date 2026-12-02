use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_socks::tcp::Socks5Stream;

use crate::config::ConnectionConfig;

/// 稳定会话 ID，在 session 生命周期内不变，不受 Vec 索引移位影响
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub u64);

impl SessionId {
    // 用于显示给用户的 1-based 编号（从 Vec 位置转换）
    // 当前直接在各处使用 index + 1，保留此方法供未来统一使用
    #[allow(dead_code)]
    pub fn display_number(index: usize) -> usize {
        index + 1
    }
}

/// 连接状态
#[derive(Debug, Clone, PartialEq)]
pub enum SessionState {
    Disconnected,
    Connecting,
    Connected,
    #[allow(dead_code)]
    Reconnecting,
}

/// 连接信息摘要（供 UI 层使用）
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: SessionId,
    pub name: String,
    pub state: SessionState,
    pub status_text: String,
}

/// 从连接接收到的数据事件
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Data(String),
    /// 状态变更（附连接代际号：app 层与当前代际比对，丢弃旧连接残留任务的过期事件）
    StateChange(SessionState, u64),
    Error(String),
    /// 解码坏字节行累计计数（首次及每 1000 行上报一次，app 层落 [ERR] 日志）
    DecodeErrors(u64),
}

/// 编码类型
#[derive(Debug, Clone, PartialEq)]
pub enum Encoding {
    Gbk,
    Utf8,
}

/// 单个 MUD 连接会话
pub struct Session {
    pub session_id: SessionId,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub encoding: Encoding,
    pub auto_reconnect: bool,
    pub reconnect_delay_secs: u64,
    /// 重连退避最大间隔（秒），指数退避上限
    pub reconnect_max_secs: u64,
    /// 当前连续重连尝试次数（成功连接后重置为 0）
    pub reconnect_attempt: u32,
    /// 累计重连成功次数
    pub reconnect_count: u64,
    /// 上次断线原因
    pub last_disconnect_reason: Option<String>,
    /// 断线时间（用于计算重连停机时长）
    pub disconnect_time: Option<std::time::Instant>,
    pub state: SessionState,

    /// 该连接的输出缓冲区（前台切换时恢复用）
    pub output_lines: Vec<String>,

    /// 该连接的输入状态（前台切换时保存/恢复）
    pub input_state: crate::ui::terminal::InputState,

    /// Lua 脚本引擎
    pub lua_engine: Option<crate::lua::LuaEngine>,

    /// Lua 脚本路径
    pub script_path: Option<String>,
    /// 登录凭证（注入 Lua 变量 char_name / char_password）
    pub username: Option<String>,
    pub password: Option<String>,
    /// 是否自动连接
    pub auto_connect: bool,

    /// SOCKS5 代理开关
    pub socks5_enable: bool,
    /// SOCKS5 代理地址
    pub socks5_host: Option<String>,
    /// SOCKS5 代理端口
    pub socks5_port: u16,
    /// SOCKS5 代理用户名（可选）
    pub socks5_username: Option<String>,
    /// SOCKS5 代理密码（可选）
    pub socks5_password: Option<String>,

    /// 渲染间隔（毫秒），最小值 50ms
    pub render_interval: u64,
    /// 实时渲染开关，true 时忽略 render_interval 直接实时渲染
    pub realtime: bool,
    /// 待渲染的缓冲数据（realtime = false 时使用）
    pub pending_data: Vec<String>,
    /// 是否有待渲染的数据
    pub render_dirty: bool,
    /// 该连接的浮动面板状态（前台切换时保存/恢复）
    pub panels: Vec<crate::ui::terminal::Panel>,
    /// 连接建立后延迟执行 OnConnect 的毫秒数
    pub connect_delay_ms: u64,
    /// 命令发送最小间隔（毫秒），范围 20~200ms
    pub cmd_interval_ms: u64,
    /// 令牌桶容量（突发上限），默认 10
    pub burst_size: u64,
    /// 每秒令牌补充速率，默认 20
    pub cmds_per_sec: u64,
    /// 滑动窗口内允许的最大命令数，默认 60（服务端雷劈阈值）
    pub window_limit: u64,
    /// 滑动窗口时长（毫秒），默认 2000（服务端 drain 周期）
    pub window_duration_ms: u64,
    /// 空闲超时（秒），超过此时间无服务器数据则发送心跳
    pub idle_timeout_secs: u64,
    /// 心跳命令内容，空字符串表示不启用
    pub heartbeat_cmd: String,
    /// 心跳响应超时（秒），超时则断连
    pub heartbeat_timeout_secs: u64,
    /// 最后收到服务器数据的时间
    pub last_recv_time: std::time::Instant,
    /// OnPrompt 空闲落定阈值（毫秒），0 = 禁用（直接取自 config.prompt_idle_ms）
    pub prompt_idle_ms: u64,
    /// 本次静默期是否已触发过 OnPrompt，防同一轮重复回调；收到新 Data 即复位
    pub prompt_settled: bool,
    /// 心跳发送时间（Some = 已发送等待响应）
    pub heartbeat_sent: Option<std::time::Instant>,
    /// 连接代际号：每次 connect() 递增。读任务发出的 StateChange 携带
    /// 发起连接时的代际号，app 层与当前值比对即可过滤旧连接残留任务
    /// 发出的过期事件（重连竞态：旧连接 EOF 的 Disconnected 可能晚于
    /// 新连接建立才到达，会把健康的新连接误判为断线并触发重复重连）
    pub connect_generation: u64,

    // 发送命令的通道
    pub(crate) send_tx: Option<mpsc::Sender<String>>,
    /// 发送原始数据包的通道
    pub(crate) send_raw_tx: Option<mpsc::Sender<Vec<u8>>>,
    /// 取消信号发送端：shutdown() 时发送信号让读任务静默退出
    cancel_tx: Option<oneshot::Sender<()>>,
    /// 定时器轮询任务的取消信号发送端
    pub timer_cancel_tx: Option<oneshot::Sender<()>>,
}

/// 将 GBK 字节解码为 UTF-8 字符串，返回 (文本, 是否出现坏字节)。
/// had_errors 不再丢弃：服务端字节损坏/编码不匹配需要可观测（实测 U+FFFD 广播行
/// 全部来自服务端名字段损坏，旧实现对此毫无感知）。
fn decode_gbk_checked(bytes: &[u8]) -> (String, bool) {
    let (cow, _encoding_used, had_errors) = encoding_rs::GBK.decode(bytes);
    (cow.into_owned(), had_errors)
}

/// 解码一行服务器数据，返回 (文本, 是否出现坏字节)。
/// UTF-8 侧以 from_utf8_lossy 返回 Owned 为坏字节判据，零额外分配。
fn decode_line(bytes: &[u8], encoding: &Encoding) -> (String, bool) {
    match encoding {
        Encoding::Gbk => decode_gbk_checked(bytes),
        Encoding::Utf8 => {
            let cow = String::from_utf8_lossy(bytes);
            let had_errors = matches!(cow, std::borrow::Cow::Owned(_));
            (cow.into_owned(), had_errors)
        }
    }
}

/// 将 UTF-8 字符串编码为 GBK 字节
fn encode_gbk(text: &str) -> Vec<u8> {
    let (cow, _encoding_used, _had_errors) = encoding_rs::GBK.encode(text);
    cow.into_owned()
}

/// 过滤 telnet IAC 协议字节，避免二进制协商数据被当作文本解码
fn strip_telnet_iac(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0xFF {
            if i + 1 < bytes.len() {
                match bytes[i + 1] {
                    // IAC IAC = 转义的 0xFF 字面量
                    0xFF => {
                        result.push(0xFF);
                        i += 2;
                    }
                    // IAC WILL/WONT/DO/DONT: 3字节命令
                    0xFB..=0xFE => {
                        i += 3;
                    }
                    // IAC SB: 子协商，跳到 IAC SE
                    0xFA => {
                        i += 2;
                        while i + 1 < bytes.len() {
                            if bytes[i] == 0xFF && bytes[i + 1] == 0xF0 {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                    }
                    // 其他 IAC 命令: 跳过2字节
                    _ => {
                        i += 2;
                    }
                }
            } else {
                // 行尾单独的 IAC，跳过
                i += 1;
            }
        } else {
            result.push(bytes[i]);
            i += 1;
        }
    }
    result
}

impl Session {
    pub fn new(session_id: SessionId, config: &ConnectionConfig) -> Self {
        let encoding = if config.encoding.as_deref() == Some("gbk")
            || config.encoding.as_deref() == Some("GBK")
        {
            Encoding::Gbk
        } else {
            Encoding::Utf8
        };
        Self {
            session_id,
            name: config.name.clone(),
            host: config.host.clone(),
            port: config.port,
            encoding,
            auto_reconnect: config.auto_reconnect,
            reconnect_delay_secs: config.reconnect_delay_secs,
            reconnect_max_secs: config.reconnect_max_secs,
            reconnect_attempt: 0,
            reconnect_count: 0,
            last_disconnect_reason: None,
            disconnect_time: None,
            state: SessionState::Disconnected,
            output_lines: Vec::new(),
            input_state: crate::ui::terminal::InputState::default(),
            lua_engine: None,
            script_path: config.script.clone(),
            username: config.username.clone(),
            password: config.password.clone(),
            auto_connect: config.auto_connect,
            socks5_enable: config.socks5_enable,
            socks5_host: config.socks5_host.clone(),
            socks5_port: config.socks5_port,
            socks5_username: config.socks5_username.clone(),
            socks5_password: config.socks5_password.clone(),
            render_interval: config.render_interval,
            realtime: config.realtime,
            pending_data: Vec::new(),
            render_dirty: false,
            panels: Vec::new(),
            connect_delay_ms: config.connect_delay_ms,
            cmd_interval_ms: config.cmd_interval_ms.clamp(20, 200),
            burst_size: config.burst_size.max(1),
            cmds_per_sec: config.cmds_per_sec.max(1),
            window_limit: config.window_limit.clamp(1, 1000),
            // 下限 2000ms：短于服务端 drain 周期时「任意 2 秒 ≤ window_limit」不再成立，
            //   兜底会静默失效（fail-open），因此不允许配得更短
            // 上限 10s：窗口饱和时单次限速等待可达 window_duration_ms，过长会让
            //   命令队列积压；断连本身仍由独立的读取任务感知，不受此影响
            window_duration_ms: config.window_duration_ms.clamp(2000, 10_000),
            idle_timeout_secs: config.idle_timeout_secs,
            heartbeat_cmd: config.heartbeat_cmd.clone(),
            heartbeat_timeout_secs: config.heartbeat_timeout_secs,
            last_recv_time: std::time::Instant::now(),
            prompt_idle_ms: config.prompt_idle_ms,
            prompt_settled: false,
            heartbeat_sent: None,
            connect_generation: 0,
            send_tx: None,
            send_raw_tx: None,
            cancel_tx: None,
            timer_cancel_tx: None,
        }
    }

    /// OnPrompt idle-settled 判据（抽成纯函数便于单测，避免逻辑内联在 tick 里无法覆盖）。
    /// 四个条件全部满足才应派发：阈值启用（>0，0 为禁用）、处于连接态、本轮静默期
    /// 尚未派发过（闩未消耗）、距上次收包已静默达阈值。`now` 由调用方传入以便测试注入。
    pub fn prompt_should_fire(&self, now: std::time::Instant) -> bool {
        self.prompt_idle_ms > 0
            && self.state == SessionState::Connected
            && !self.prompt_settled
            && now.saturating_duration_since(self.last_recv_time)
                >= std::time::Duration::from_millis(self.prompt_idle_ms)
    }

    /// 连接到服务器，返回接收事件通道
    pub async fn connect(&mut self) -> Result<mpsc::Receiver<SessionEvent>, String> {
        // 重连防护：先取消旧读任务再拨号。否则拨号期间（SOCKS5 最长 10 秒）
        // 旧读任务仍可能因旧连接 EOF 发出 Disconnected 事件，污染新连接状态
        // 并触发重复重连（第二次 connect 会静默杀掉第一条新连接）
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
        // 代际号递增：本次连接发出的 StateChange 均携带该值，
        // app 层丢弃代际落后的过期事件（对上一条取消信号的补充兜底）
        self.connect_generation = self.connect_generation.wrapping_add(1);
        let generation = self.connect_generation;

        let addr = format!("{}:{}", self.host, self.port);
        self.state = SessionState::Connecting;

        // 判断是否使用 SOCKS5 代理
        let use_socks5 =
            self.socks5_enable && self.socks5_host.as_ref().is_some_and(|h| !h.is_empty());

        let connect_timeout = std::time::Duration::from_secs(10);
        let tokio_stream: TcpStream = if use_socks5 {
            // 通过 SOCKS5 代理连接
            let proxy_addr = format!(
                "{}:{}",
                self.socks5_host.as_ref().unwrap(),
                self.socks5_port
            );
            let target_addr = format!("{}:{}", self.host, self.port);

            let proxy_stream = if let Some(ref username) = self.socks5_username {
                if !username.is_empty() {
                    // 带认证的连接
                    let password = self.socks5_password.as_deref().unwrap_or("");
                    tokio::time::timeout(
                        connect_timeout,
                        Socks5Stream::connect_with_password(
                            proxy_addr.as_str(),
                            target_addr.as_str(),
                            username,
                            password,
                        ),
                    )
                    .await
                    .map_err(|_| format!("SOCKS5 代理连接 {} 超时（10秒）", proxy_addr))?
                    .map_err(|e| format!("SOCKS5 代理连接 {} 失败: {}", proxy_addr, e))?
                } else {
                    // 无认证的连接
                    tokio::time::timeout(
                        connect_timeout,
                        Socks5Stream::connect(proxy_addr.as_str(), target_addr.as_str()),
                    )
                    .await
                    .map_err(|_| format!("SOCKS5 代理连接 {} 超时（10秒）", proxy_addr))?
                    .map_err(|e| format!("SOCKS5 代理连接 {} 失败: {}", proxy_addr, e))?
                }
            } else {
                // 无认证的连接
                tokio::time::timeout(
                    connect_timeout,
                    Socks5Stream::connect(proxy_addr.as_str(), target_addr.as_str()),
                )
                .await
                .map_err(|_| format!("SOCKS5 代理连接 {} 超时（10秒）", proxy_addr))?
                .map_err(|e| format!("SOCKS5 代理连接 {} 失败: {}", proxy_addr, e))?
            };

            // 从 Socks5Stream 提取底层 TcpStream
            proxy_stream.into_inner()
        } else {
            // 直连
            tokio::time::timeout(connect_timeout, TcpStream::connect(&addr))
                .await
                .map_err(|_| format!("连接 {} 超时（10秒）", addr))?
                .map_err(|e| format!("连接 {} 失败: {}", addr, e))?
        };

        // 转换到 std 流来配置 keepalive
        let std_stream = tokio_stream
            .into_std()
            .map_err(|e| format!("转换 TCP 流失败: {}", e))?;

        // 启用 TCP keepalive，防止断包导致连接静默断开（读任务无 EOF 可感知）。
        // socket2 跨平台配置（Linux/macOS/Windows）：Windows 走 SIO_KEEPALIVE_VALS /
        // TCP_KEEP* 选项，填补此前仅 Linux 配置时其他平台空闲断链无法检测的缺口。
        // 空闲 15 秒后开始探测，间隔 5 秒，3 次失败后断开（最多 15+3*5=30 秒）
        {
            let keepalive = socket2::TcpKeepalive::new()
                .with_time(std::time::Duration::from_secs(15))
                .with_interval(std::time::Duration::from_secs(5))
                .with_retries(3);
            if let Err(e) = socket2::SockRef::from(&std_stream).set_tcp_keepalive(&keepalive) {
                eprintln!("[警告] 设置 TCP keepalive 失败: {}", e);
            }
        }

        // tokio 要求非阻塞模式
        std_stream
            .set_nonblocking(true)
            .map_err(|e| format!("设置非阻塞失败: {}", e))?;

        let stream = tokio::net::TcpStream::from_std(std_stream)
            .map_err(|e| format!("转为 tokio 流失败: {}", e))?;

        self.state = SessionState::Connected;

        let (event_tx, event_rx) = mpsc::channel(256);
        let (send_tx, mut send_rx) = mpsc::channel::<String>(256);
        self.send_tx = Some(send_tx);
        let (send_raw_tx, mut send_raw_rx) = mpsc::channel::<Vec<u8>>(256);
        self.send_raw_tx = Some(send_raw_tx);

        // 创建取消通道：shutdown() 时发送信号让读任务静默退出
        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.cancel_tx = Some(cancel_tx);

        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let _auto_reconnect = self.auto_reconnect;
        let encoding = self.encoding.clone();
        let _session_id = self.session_id;

        // 读取任务：从服务器接收数据，按行读取并转码
        let event_tx_read = event_tx.clone();
        tokio::spawn(async move {
            // pin cancel_rx 以便在 select! 中使用 &mut 引用
            tokio::pin!(cancel_rx);

            // 按字节读取行，避免 UTF-8 解码问题
            let mut byte_buf: Vec<u8> = Vec::with_capacity(4096);
            // 解码坏字节行累计：首次及每 1000 行上报一次（节流，防刷屏）
            let mut decode_err_lines: u64 = 0;

            loop {
                byte_buf.clear();
                // 逐字节读取直到遇到 \n（或 \r 作为部分行交付）
                loop {
                    let mut one_byte = [0u8; 1];
                    tokio::select! {
                        // cancel 信号优先：shutdown() 时静默退出，不发送 StateChange
                        _ = &mut cancel_rx => {
                            return;
                        }
                        result = reader.read(&mut one_byte) => {
                            match result {
                                Ok(0) => {
                                    // 连接关闭
                                    let _ = event_tx_read
                                        .send(SessionEvent::StateChange(
                                            SessionState::Disconnected,
                                            generation,
                                        ))
                                        .await;
                                    return;
                                }
                                Ok(_) => {
                                    byte_buf.push(one_byte[0]);
                                    if one_byte[0] == b'\n' {
                                        break;
                                    }
                                    if one_byte[0] == b'\r' && !byte_buf.is_empty() {
                                        // \r 作为部分行交付（MUD 常用 \r 覆盖当前行，无 \n）
                                        // 去掉 \r 本身，交付当前缓冲区内容
                                        byte_buf.pop(); // 移除 \r
                                        if !byte_buf.is_empty() {
                                            // 先过滤 telnet IAC 协议字节
                                            let cleaned = strip_telnet_iac(&byte_buf);
                                            if !cleaned.is_empty() {
                                                let (line_str, had_errors) =
                                                    decode_line(&cleaned, &encoding);
                                                if had_errors {
                                                    decode_err_lines += 1;
                                                    if decode_err_lines == 1
                                                        || decode_err_lines.is_multiple_of(1000)
                                                    {
                                                        let _ = event_tx_read
                                                            .send(SessionEvent::DecodeErrors(
                                                                decode_err_lines,
                                                            ))
                                                            .await;
                                                    }
                                                }
                                                let _ =
                                                    event_tx_read.send(SessionEvent::Data(line_str)).await;
                                            }
                                        }
                                        byte_buf.clear();
                                    }
                                }
                                Err(e) => {
                                    let _ = event_tx_read
                                        .send(SessionEvent::Error(format!("读取错误: {}", e)))
                                        .await;
                                    let _ = event_tx_read
                                        .send(SessionEvent::StateChange(
                                            SessionState::Disconnected,
                                            generation,
                                        ))
                                        .await;
                                    return;
                                }
                            }
                        }
                    }
                }

                // 跳过仅含 \n 的空行（紧随 \r 交付后产生，如 CRLF 序列的第二个字节）
                if byte_buf.len() == 1 && byte_buf[0] == b'\n' {
                    continue;
                }

                // 过滤 telnet IAC 协议字节
                let cleaned = strip_telnet_iac(&byte_buf);

                // 跳过过滤后为空的行
                if cleaned.is_empty() {
                    continue;
                }

                // 解码行数据
                let (line_str, had_errors) = decode_line(&cleaned, &encoding);
                if had_errors {
                    decode_err_lines += 1;
                    if decode_err_lines == 1 || decode_err_lines.is_multiple_of(1000) {
                        let _ = event_tx_read
                            .send(SessionEvent::DecodeErrors(decode_err_lines))
                            .await;
                    }
                }

                let _ = event_tx_read.send(SessionEvent::Data(line_str)).await;
            }
        });

        // 写入任务：发送用户命令到服务器
        let event_tx_write = event_tx.clone();
        let write_encoding = self.encoding.clone();
        let burst_size = self.burst_size;
        let cmds_per_sec = self.cmds_per_sec;
        let cmd_interval_ms = self.cmd_interval_ms;
        let window_limit = self.window_limit;
        let window_duration_ms = self.window_duration_ms;
        // 组合限速：令牌桶（burst_size 允许突发，cmds_per_sec 控制长期平均速率，
        // cmd_interval_ms 作为最小间隔下限）+ 滑动窗口（window_limit/window_duration_ms
        // 兜底累积上限，防止多次突发跨服务端 drain 周期叠加触发雷劈）
        tokio::spawn(async move {
            use tokio::select;
            use tokio::time::{sleep_until, Instant as TokioInstant};
            let mut limiter = crate::connection::rate_limiter::SafeLimiter::new(
                burst_size,
                cmds_per_sec,
                cmd_interval_ms,
                window_limit,
                window_duration_ms,
            );
            // 已取出但尚未到发送时刻的命令。限速等待做成与 send_raw 竞争的
            // sleep_until 分支，而不是在分支体内 await sleep：滑动窗口饱和时
            // 单次等待可达 window_duration_ms（默认 2 秒），若阻塞在分支内，
            // 期间 Lua SendPkt 的保活等原始包无法写出，256 深度的队列会积压甚至溢出
            let mut pending: Option<String> = None;
            let mut send_at = TokioInstant::now();
            loop {
                select! {
                    // 限速到期，写出已排队的命令
                    _ = sleep_until(send_at), if pending.is_some() => {
                        let cmd = pending.take().expect("分支守卫已保证 pending 为 Some");
                        // 根据编码将命令转为字节
                        let bytes = match write_encoding {
                            Encoding::Gbk => encode_gbk(&cmd),
                            Encoding::Utf8 => cmd.into_bytes(),
                        };
                        // MUD 协议要求命令以 \r\n 结尾
                        let mut packet = bytes;
                        packet.extend_from_slice(b"\r\n");
                        if let Err(e) = write_half.write_all(&packet).await {
                            let _ = event_tx_write
                                .send(SessionEvent::Error(format!("发送失败: {}", e)))
                                .await;
                            break;
                        }
                    }
                    maybe_raw = send_raw_rx.recv() => {
                        match maybe_raw {
                            Some(bytes) => {
                                // 原始数据包不受限速影响随时写出，不编码、不加 \r\n
                                if let Err(e) = write_half.write_all(&bytes).await {
                                    let _ = event_tx_write
                                        .send(SessionEvent::Error(format!("发送原始数据失败: {}", e)))
                                        .await;
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    // 仅在无排队命令时取下一条，保证 FIFO 且一次只占一个限速配额
                    maybe_cmd = send_rx.recv(), if pending.is_none() => {
                        match maybe_cmd {
                            Some(cmd) => {
                                // 限速：获取发送配额，算出预计发送时刻后交由上面的
                                // sleep_until 分支等待，等待期间不阻塞 send_raw
                                let wait = limiter.acquire();
                                send_at = TokioInstant::now() + wait;
                                pending = Some(cmd);
                            }
                            None => break,
                        }
                    }
                }
            }
        });

        // 通知连接成功
        let _ = event_tx
            .send(SessionEvent::StateChange(
                SessionState::Connected,
                generation,
            ))
            .await;

        Ok(event_rx)
    }

    /// 发送命令到服务器
    pub fn send(&self, cmd: &str) -> Result<(), String> {
        if let Some(tx) = &self.send_tx {
            // 错误经返回值传递给上层显示（带去重），不再 eprintln 避免 stderr 重复刷屏
            tx.try_send(cmd.to_string())
                .map_err(|e| format!("发送队列满或已关闭: {}", e))
        } else {
            Err("未连接".to_string())
        }
    }

    /// 发送原始数据包到服务器
    pub fn send_raw(&self, data: Vec<u8>) -> Result<(), String> {
        if let Some(tx) = &self.send_raw_tx {
            // 错误经返回值传递给上层显示（带去重），不再 eprintln 避免 stderr 重复刷屏
            tx.try_send(data)
                .map_err(|e| format!("原始数据发送队列满或已关闭: {}", e))
        } else {
            Err("未连接".to_string())
        }
    }

    /// 断开连接（用于 /disconnect 命令）
    /// 丢弃发送通道，读任务将在检测到 EOF 后自然退出并发送 StateChange(Disconnected)，
    /// 从而触发自动重连逻辑。
    pub fn disconnect(&mut self) {
        self.send_tx = None;
        self.send_raw_tx = None;
        self.state = SessionState::Disconnected;
    }

    /// 彻底关闭连接（用于 /close 命令）
    /// 发送取消信号让读任务和定时器轮询任务静默退出，
    /// 防止 remove_session 后旧异步任务用过期 id 发事件。
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.timer_cancel_tx.take() {
            let _ = tx.send(());
        }
        self.send_tx = None;
        self.send_raw_tx = None;
        self.state = SessionState::Disconnected;
    }

    /// 计算当前重连退避延迟（秒）
    /// 公式: min(base * 2^attempt, max_secs)
    pub fn current_backoff_secs(&self) -> u64 {
        let base = self.reconnect_delay_secs.max(1);
        let exp = 1u64.checked_shl(self.reconnect_attempt).unwrap_or(u64::MAX);
        let delay = base.saturating_mul(exp);
        delay.min(self.reconnect_max_secs)
    }

    /// 连接成功后重置重连统计，并清除断线原因与时间。
    /// 不清除的话：after_disconnect 的 is_none 守卫会跳过后续断线的原因/时间更新，
    /// downtime 从首次断线起累计（实测 28 天），陈旧 reason 还会污染 Lua OnDisconnect。
    /// 调用方先 log_reconnect(downtime) 再调本方法，清除不影响本次停机时长记录。
    pub fn on_connect_success(&mut self) {
        self.reconnect_attempt = 0;
        self.reconnect_count += 1;
        self.last_disconnect_reason = None;
        self.disconnect_time = None;
    }

    /// 重连失败后递增尝试次数
    pub fn on_reconnect_failure(&mut self) {
        self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
    }

    /// 设置断线原因并记录断线时间
    pub fn set_disconnect_reason(&mut self, reason: String) {
        self.last_disconnect_reason = Some(reason);
        self.disconnect_time = Some(std::time::Instant::now());
    }

    /// 获取自断线以来的停机时长（秒），若无记录则返回 0
    pub fn downtime_secs(&self) -> u64 {
        self.disconnect_time
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_gbk_ascii() {
        let bytes = b"hello";
        assert_eq!(decode_gbk_checked(bytes).0, "hello");
    }

    #[test]
    fn test_decode_gbk_chinese() {
        // GBK 编码的 "你好" = 0xC4 0xE3 0xBA 0xC3
        let bytes: &[u8] = &[0xC4, 0xE3, 0xBA, 0xC3];
        let result = decode_gbk_checked(bytes);
        assert_eq!(result.0, "你好");
        assert!(!result.1, "合法 GBK 不应报坏字节");
    }

    #[test]
    fn test_decode_gbk_mixed() {
        // "hi你好" = "hi" + GBK "你好"
        let mut bytes: Vec<u8> = b"hi".to_vec();
        bytes.extend_from_slice(&[0xC4, 0xE3, 0xBA, 0xC3]);
        let result = decode_gbk_checked(&bytes);
        assert_eq!(result.0, "hi你好");
    }

    #[test]
    fn test_encode_gbk_ascii() {
        let result = encode_gbk("hello");
        assert_eq!(result, b"hello");
    }

    #[test]
    fn test_encode_gbk_chinese() {
        let result = encode_gbk("你好");
        assert_eq!(result, vec![0xC4, 0xE3, 0xBA, 0xC3]);
    }

    #[test]
    fn test_encode_gbk_mixed() {
        let result = encode_gbk("hi你好");
        let mut expected: Vec<u8> = b"hi".to_vec();
        expected.extend_from_slice(&[0xC4, 0xE3, 0xBA, 0xC3]);
        assert_eq!(result, expected);
    }

    #[test]
    fn test_strip_telnet_iac_no_iac() {
        let input = b"hello world";
        assert_eq!(strip_telnet_iac(input), b"hello world");
    }

    #[test]
    fn test_strip_telnet_iac_escaped_ff() {
        // IAC IAC (0xFF 0xFF) = 转义的 0xFF 字面量
        let input: &[u8] = &[0x41, 0xFF, 0xFF, 0x42];
        assert_eq!(strip_telnet_iac(input), &[0x41, 0xFF, 0x42]);
    }

    #[test]
    fn test_strip_telnet_iac_will() {
        // IAC WILL (0xFF 0xFB 0x01) = 3字节命令
        let input: &[u8] = &[0x41, 0xFF, 0xFB, 0x01, 0x42];
        assert_eq!(strip_telnet_iac(input), b"AB");
    }

    #[test]
    fn test_strip_telnet_iac_do() {
        // IAC DO (0xFF 0xFD 0x01)
        let input: &[u8] = &[0x48, 0xFF, 0xFD, 0x03, 0x69];
        assert_eq!(strip_telnet_iac(input), b"Hi");
    }

    #[test]
    fn test_strip_telnet_iac_dont() {
        // IAC DONT (0xFF 0xFE 0x01)
        let input: &[u8] = &[0xFF, 0xFE, 0x01];
        assert_eq!(strip_telnet_iac(input), b"");
    }

    #[test]
    fn test_strip_telnet_iac_subnegotiation() {
        // IAC SB ... IAC SE
        let input: &[u8] = &[0x41, 0xFF, 0xFA, 0x01, 0x02, 0x03, 0xFF, 0xF0, 0x42];
        assert_eq!(strip_telnet_iac(input), b"AB");
    }

    #[test]
    fn test_strip_telnet_iac_truncated_iac() {
        // 行尾单独的 IAC
        let input: &[u8] = &[0x41, 0xFF];
        assert_eq!(strip_telnet_iac(input), b"A");
    }

    #[test]
    fn test_strip_telnet_iac_truncated_will() {
        // IAC WILL 但缺少选项字节
        let input: &[u8] = &[0x41, 0xFF, 0xFB];
        assert_eq!(strip_telnet_iac(input), b"A");
    }

    #[test]
    fn test_strip_telnet_iac_multiple_commands() {
        // IAC WILL + IAC DO + 文本
        let input: &[u8] = &[0xFF, 0xFB, 0x01, 0xFF, 0xFD, 0x03, 0x41, 0x42];
        assert_eq!(strip_telnet_iac(input), b"AB");
    }

    #[test]
    fn test_session_default_state() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert_eq!(session.name, "test");
        assert_eq!(session.host, "localhost");
        assert_eq!(session.port, 4000);
        assert!(matches!(session.state, SessionState::Disconnected));
        assert!(session.send_tx.is_none());
    }

    /// 构造只关心限速字段的测试配置
    fn rate_limit_config(window_limit: u64, window_duration_ms: u64) -> ConnectionConfig {
        ConnectionConfig {
            name: "rate".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit,
            window_duration_ms,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        }
    }

    #[test]
    fn test_session_sliding_window_fields() {
        // 区间内的配置值原样传递到 session，供写入任务构造 SafeLimiter
        let session = Session::new(SessionId(1), &rate_limit_config(40, 3000));
        assert_eq!(session.window_limit, 40);
        assert_eq!(session.window_duration_ms, 3000);
    }

    #[test]
    fn test_session_sliding_window_out_of_range_clamped() {
        // 0 会让窗口死锁或 fail-open，过大值会 panic / 挂起过久，均钳制到安全区间
        let session = Session::new(SessionId(1), &rate_limit_config(0, 0));
        assert_eq!(session.window_limit, 1);
        // 下限对齐服务端 drain 周期，否则「任意 2 秒 ≤ 60 条」的兜底会失效
        assert_eq!(session.window_duration_ms, 2000);

        let session = Session::new(SessionId(1), &rate_limit_config(u64::MAX, u64::MAX));
        assert_eq!(session.window_limit, 1000);
        assert_eq!(session.window_duration_ms, 10_000);
    }

    #[test]
    fn test_session_render_fields_default() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 2000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert_eq!(session.render_interval, 2000);
        assert!(!session.render_dirty);
        assert!(session.pending_data.is_empty());
    }

    #[test]
    fn test_session_send_not_connected() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert!(session.send("hello").is_err());
    }

    #[test]
    fn test_session_disconnect() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let mut session = Session::new(SessionId(1), &config);
        session.disconnect();
        assert!(matches!(session.state, SessionState::Disconnected));
    }

    #[test]
    fn test_session_gbk_encoding() {
        let config = ConnectionConfig {
            name: "gbk_test".to_string(),
            host: "mud.example.com".to_string(),
            port: 3000,
            encoding: Some("gbk".to_string()),
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(2), &config);
        assert!(matches!(session.encoding, Encoding::Gbk));
    }

    #[test]
    fn test_session_default_encoding() {
        let config = ConnectionConfig {
            name: "default_enc".to_string(),
            host: "mud.example.com".to_string(),
            port: 3000,
            encoding: None,
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(3), &config);
        assert!(matches!(session.encoding, Encoding::Utf8));
    }

    #[test]
    fn test_session_with_script_path() {
        let config = ConnectionConfig {
            name: "scripted".to_string(),
            host: "mud.example.com".to_string(),
            port: 3000,
            encoding: None,
            script: Some("/path/to/script.lua".to_string()),
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(5), &config);
        assert_eq!(session.script_path, Some("/path/to/script.lua".to_string()));
    }

    #[test]
    fn test_session_with_credentials() {
        let config = ConnectionConfig {
            name: "auth".to_string(),
            host: "mud.example.com".to_string(),
            port: 3000,
            encoding: None,
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: Some("player".to_string()),
            password: Some("secret".to_string()),
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(6), &config);
        assert_eq!(session.username, Some("player".to_string()));
        assert_eq!(session.password, Some("secret".to_string()));
    }

    #[test]
    fn test_session_auto_connect_flag() {
        let config = ConnectionConfig {
            name: "auto".to_string(),
            host: "mud.example.com".to_string(),
            port: 3000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: false,
            reconnect_delay_secs: 3,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(7), &config);
        assert!(session.auto_connect);
        assert!(!session.auto_reconnect);
        assert_eq!(session.reconnect_delay_secs, 3);
    }

    #[test]
    fn test_session_gbk_encoding_uppercase() {
        let config = ConnectionConfig {
            name: "gbk_upper".to_string(),
            host: "mud.example.com".to_string(),
            port: 3000,
            encoding: Some("GBK".to_string()),
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(8), &config);
        assert!(matches!(session.encoding, Encoding::Gbk));
    }

    #[test]
    fn test_session_unknown_encoding_defaults_utf8() {
        let config = ConnectionConfig {
            name: "unknown_enc".to_string(),
            host: "mud.example.com".to_string(),
            port: 3000,
            encoding: Some("shift_jis".to_string()),
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(9), &config);
        assert!(matches!(session.encoding, Encoding::Utf8));
    }

    #[test]
    fn test_decode_gbk_empty() {
        assert_eq!(decode_gbk_checked(&[]).0, "");
    }

    #[test]
    fn test_encode_gbk_empty() {
        assert_eq!(encode_gbk(""), b"");
    }

    #[test]
    fn test_decode_gbk_invalid_bytes() {
        // Invalid GBK bytes should not panic
        let bytes: &[u8] = &[0x80, 0x81];
        let result = decode_gbk_checked(bytes);
        assert!(!result.0.is_empty()); // encoding_rs replaces invalid with ?
    }

    #[test]
    fn test_decode_gbk_checked_reports_errors() {
        // ⑧ 回归：坏字节必须被报告，不再静默丢弃 had_errors
        // 0xFF 不是合法 GBK 首字节
        let (text, had_errors) = decode_gbk_checked(&[0xFF]);
        assert!(had_errors, "非法 GBK 字节应报 had_errors");
        assert!(text.contains('\u{FFFD}'), "坏字节应替换为 U+FFFD");
        // 合法 ASCII 不报错
        assert!(!decode_gbk_checked(b"ok").1);
    }

    #[test]
    fn test_decode_line_utf8_errors() {
        // UTF-8 侧同样报告坏字节（from_utf8_lossy Owned 判据）
        let (text, had_errors) = decode_line(&[0xFF, 0xFE], &Encoding::Utf8);
        assert!(had_errors);
        assert!(text.contains('\u{FFFD}'));
        let (ok_text, ok_flag) = decode_line("你好".as_bytes(), &Encoding::Utf8);
        assert!(!ok_flag);
        assert_eq!(ok_text, "你好");
        // GBK 路径经 decode_line 与 decode_gbk_checked 一致
        let (gbk_text, gbk_flag) = decode_line(&[0xC4, 0xE3, 0xBA, 0xC3], &Encoding::Gbk);
        assert_eq!(gbk_text, "你好");
        assert!(!gbk_flag);
    }

    #[test]
    fn test_on_connect_success_clears_disconnect_state() {
        // ① 回归：重连成功后必须清除断线原因/时间，否则 after_disconnect 的
        // is_none 守卫使后续断线复用陈旧 reason，downtime 从首次断线起累计
        let config = make_test_config("test", 4000);
        let mut session = Session::new(SessionId(1), &config);
        session.set_disconnect_reason("heartbeat_timeout".to_string());
        session.on_connect_success();
        assert!(session.last_disconnect_reason.is_none());
        assert!(session.disconnect_time.is_none());
        assert_eq!(session.downtime_secs(), 0);
        // 重连后的新断线应能重新记录原因与时间（而非被守卫跳过）
        session.set_disconnect_reason("disconnected".to_string());
        assert_eq!(
            session.last_disconnect_reason.as_deref(),
            Some("disconnected")
        );
        assert!(session.disconnect_time.is_some());
        assert!(session.downtime_secs() < 2);
    }

    #[test]
    fn test_strip_telnet_iac_empty() {
        assert_eq!(strip_telnet_iac(&[]), b"");
    }

    #[test]
    fn test_strip_telnet_iac_wont() {
        // IAC WONT (0xFF 0xFC 0x01)
        let input: &[u8] = &[0xFF, 0xFC, 0x01];
        assert_eq!(strip_telnet_iac(input), b"");
    }

    #[test]
    fn test_strip_telnet_iac_subnegotiation_unterminated() {
        // IAC SB without IAC SE - scans for IAC SE but doesn't find it
        // Bytes consumed by the while loop are skipped, remaining bytes after loop are kept
        let input: &[u8] = &[0x41, 0xFF, 0xFA, 0x01, 0x02];
        let result = strip_telnet_iac(input);
        // After IAC SB, while loop scans bytes[3]=0x01 (not IAC SE), i=4
        // Loop exits, then bytes[4]=0x02 is pushed as normal data
        assert_eq!(result, &[0x41, 0x02]);
    }

    #[test]
    fn test_strip_telnet_iac_other_command() {
        // IAC + other command byte (0xF1 = NOP, 2-byte command)
        let input: &[u8] = &[0x41, 0xFF, 0xF1, 0x42];
        assert_eq!(strip_telnet_iac(input), b"AB");
    }

    #[test]
    fn test_session_output_lines_initially_empty() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert!(session.output_lines.is_empty());
    }

    #[test]
    fn test_session_lua_engine_initially_none() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert!(session.lua_engine.is_none());
    }

    #[test]
    fn test_session_disconnect_clears_send_tx() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: false,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let mut session = Session::new(SessionId(1), &config);
        session.disconnect();
        assert!(session.send_tx.is_none());
        // Send should fail after disconnect
        assert!(session.send("test").is_err());
    }

    #[test]
    fn test_session_state_equality() {
        assert_eq!(SessionState::Connected, SessionState::Connected);
        assert_ne!(SessionState::Connected, SessionState::Disconnected);
    }

    #[test]
    fn test_session_socks5_disabled_by_default() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert!(!session.socks5_enable);
        assert!(session.socks5_host.is_none());
        assert_eq!(session.socks5_port, 1080);
    }

    #[test]
    fn test_session_socks5_enabled_with_host() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: true,
            socks5_host: Some("127.0.0.1".to_string()),
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert!(session.socks5_enable);
        assert_eq!(session.socks5_host, Some("127.0.0.1".to_string()));
        assert_eq!(session.socks5_port, 1080);
    }

    #[test]
    fn test_session_socks5_with_authentication() {
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: true,
            socks5_host: Some("proxy.example.com".to_string()),
            socks5_port: 1081,
            socks5_username: Some("user".to_string()),
            socks5_password: Some("pass".to_string()),
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert!(session.socks5_enable);
        assert_eq!(session.socks5_host, Some("proxy.example.com".to_string()));
        assert_eq!(session.socks5_port, 1081);
        assert_eq!(session.socks5_username, Some("user".to_string()));
        assert_eq!(session.socks5_password, Some("pass".to_string()));
    }

    #[test]
    fn test_session_socks5_enabled_but_no_host() {
        // 如果启用了 SOCKS5 但没有配置 host，应该回退到直连
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: true,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert!(session.socks5_enable);
        assert!(session.socks5_host.is_none());
    }

    #[test]
    fn test_session_socks5_enabled_but_empty_host() {
        // 如果启用了 SOCKS5 但 host 为空字符串，应该回退到直连
        let config = ConnectionConfig {
            name: "test".to_string(),
            host: "localhost".to_string(),
            port: 4000,
            encoding: None,
            script: None,
            auto_connect: true,
            auto_reconnect: true,
            reconnect_delay_secs: 5,
            username: None,
            password: None,
            socks5_enable: true,
            socks5_host: Some("".to_string()),
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        };
        let session = Session::new(SessionId(1), &config);
        assert!(session.socks5_enable);
        assert_eq!(session.socks5_host, Some("".to_string()));
    }

    // === 指数退避重连单元测试 ===

    #[test]
    fn test_backoff_sequence() {
        let mut config = make_test_config("test", 4000);
        config.reconnect_delay_secs = 1;
        config.reconnect_max_secs = 1800;
        let mut session = Session::new(SessionId(1), &config);
        assert_eq!(session.current_backoff_secs(), 1);
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 2);
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 4);
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 8);
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 16);
    }

    #[test]
    fn test_backoff_max_cap() {
        let mut config = make_test_config("test", 4000);
        config.reconnect_delay_secs = 10;
        config.reconnect_max_secs = 60;
        let mut session = Session::new(SessionId(1), &config);
        assert_eq!(session.current_backoff_secs(), 10);
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 20);
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 40);
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 60); // capped at max
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 60); // still capped
    }

    #[test]
    fn test_backoff_reset_on_success() {
        let mut config = make_test_config("test", 4000);
        config.reconnect_delay_secs = 5;
        config.reconnect_max_secs = 1800;
        let mut session = Session::new(SessionId(1), &config);
        session.on_reconnect_failure();
        session.on_reconnect_failure();
        session.on_reconnect_failure();
        assert_eq!(session.current_backoff_secs(), 40); // 5 * 2^3
        assert_eq!(session.reconnect_count, 0);
        session.on_connect_success();
        assert_eq!(session.reconnect_attempt, 0);
        assert_eq!(session.reconnect_count, 1);
        assert_eq!(session.current_backoff_secs(), 5); // back to base
    }

    #[test]
    fn test_backoff_saturating_overflow() {
        let mut config = make_test_config("test", 4000);
        config.reconnect_delay_secs = 1;
        config.reconnect_max_secs = 1800;
        let mut session = Session::new(SessionId(1), &config);
        session.reconnect_attempt = 64; // 2^64 would overflow
        assert_eq!(session.current_backoff_secs(), 1800); // capped at max
    }

    #[test]
    fn test_backoff_zero_base_defaults_to_one() {
        let mut config = make_test_config("test", 4000);
        config.reconnect_delay_secs = 0;
        config.reconnect_max_secs = 1800;
        let session = Session::new(SessionId(1), &config);
        assert_eq!(session.current_backoff_secs(), 1); // base clamped to 1
    }

    #[test]
    fn test_disconnect_reason() {
        let config = make_test_config("test", 4000);
        let mut session = Session::new(SessionId(1), &config);
        assert!(session.last_disconnect_reason.is_none());
        session.set_disconnect_reason("timeout".to_string());
        assert_eq!(session.last_disconnect_reason.as_deref(), Some("timeout"));
        session.set_disconnect_reason("server_close".to_string());
        assert_eq!(
            session.last_disconnect_reason.as_deref(),
            Some("server_close")
        );
    }

    #[test]
    fn test_disconnect_time_and_downtime() {
        let config = make_test_config("test", 4000);
        let mut session = Session::new(SessionId(1), &config);
        // 初始无断线时间
        assert!(session.disconnect_time.is_none());
        assert_eq!(session.downtime_secs(), 0);
        // 设置断线原因后记录时间
        session.set_disconnect_reason("test".to_string());
        assert!(session.disconnect_time.is_some());
        // 停机时长应很小（刚设置）
        assert!(session.downtime_secs() < 2);
    }

    #[test]
    fn test_reconnect_attempt_saturating_add() {
        let mut config = make_test_config("test", 4000);
        config.reconnect_max_secs = 1800;
        let mut session = Session::new(SessionId(1), &config);
        session.reconnect_attempt = u32::MAX;
        session.on_reconnect_failure();
        assert_eq!(session.reconnect_attempt, u32::MAX); // no overflow
    }

    // === 异步集成测试（本地 TCP 回环对） ===

    fn make_test_config(name: &str, port: u16) -> ConnectionConfig {
        ConnectionConfig {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            port,
            encoding: None,
            script: None,
            auto_connect: false,
            auto_reconnect: false,
            reconnect_delay_secs: 1,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        }
    }

    fn make_gbk_test_config(name: &str, port: u16) -> ConnectionConfig {
        ConnectionConfig {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            port,
            encoding: Some("gbk".to_string()),
            script: None,
            auto_connect: false,
            auto_reconnect: false,
            reconnect_delay_secs: 1,
            username: None,
            password: None,
            socks5_enable: false,
            socks5_host: None,
            socks5_port: 1080,
            socks5_username: None,
            socks5_password: None,
            log_rotation_count: None,
            render_interval: 1000,
            realtime: false,
            connect_delay_ms: 1000,
            cmd_interval_ms: 50,
            burst_size: 10,
            cmds_per_sec: 20,
            window_limit: 60,
            window_duration_ms: 2000,
            reconnect_max_secs: 1800,
            idle_timeout_secs: 300,
            heartbeat_cmd: String::new(),
            heartbeat_timeout_secs: 60,
            prompt_idle_ms: 0,
        }
    }

    /// 启动一个本地 TCP 回显服务器，返回监听端口
    async fn start_echo_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let (mut read_half, mut write_half) = stream.split();
                        let _ = tokio::io::copy(&mut read_half, &mut write_half).await;
                    });
                }
            }
        });
        port
    }

    /// 启动一个本地 TCP 服务器，发送预设数据后关闭
    async fn start_send_and_close_server(data: &[u8]) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let data = data.to_vec();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(&data).await;
                // 短暂等待后关闭
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn test_session_connect_and_receive_data() {
        let data = b"hello world\n";
        let port = start_send_and_close_server(data).await;
        let mut session = Session::new(SessionId(0), &make_test_config("test", port));

        let mut event_rx = session.connect().await.unwrap();
        assert!(matches!(session.state, SessionState::Connected));

        // 接收数据事件
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(event) = event_rx.recv().await {
                if let SessionEvent::Data(text) = event {
                    assert!(text.contains("hello world"));
                    return;
                }
            }
        })
        .await
        .expect("timed out waiting for data");
    }

    #[tokio::test]
    async fn test_session_connect_state_changes() {
        let port = start_echo_server().await;
        let mut session = Session::new(SessionId(0), &make_test_config("test", port));

        let mut event_rx = session.connect().await.unwrap();

        // 应该收到 Connected 状态变更
        let mut got_connected = false;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some(event) = event_rx.recv().await {
                if let SessionEvent::StateChange(state, _) = event {
                    if matches!(state, SessionState::Connected) {
                        got_connected = true;
                        return;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for state change");
        assert!(got_connected);
    }

    #[tokio::test]
    async fn test_session_send_command() {
        let port = start_echo_server().await;
        let mut session = Session::new(SessionId(0), &make_test_config("test", port));

        let mut event_rx = session.connect().await.unwrap();

        // 发送命令
        session.send("look").unwrap();

        // 等待回显数据
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(event) = event_rx.recv().await {
                if let SessionEvent::Data(text) = event {
                    if text.contains("look") {
                        return;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for echo");
    }

    #[tokio::test]
    async fn test_session_connect_failure() {
        // 连接到一个不存在的端口
        let mut session = Session::new(SessionId(0), &make_test_config("test", 1));

        let result = session.connect().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("连接"));
    }

    #[tokio::test]
    async fn test_session_disconnect_after_connect() {
        let port = start_echo_server().await;
        let mut session = Session::new(SessionId(0), &make_test_config("test", port));

        let _event_rx = session.connect().await.unwrap();
        assert!(matches!(session.state, SessionState::Connected));

        session.disconnect();
        assert!(matches!(session.state, SessionState::Disconnected));
        assert!(session.send("test").is_err());
    }

    #[tokio::test]
    async fn test_session_gbk_receive_data() {
        // GBK 编码的 "你好\n"
        let gbk_bytes = encode_gbk("你好\n");
        let port = start_send_and_close_server(&gbk_bytes).await;
        let mut session = Session::new(SessionId(0), &make_gbk_test_config("gbk_test", port));

        let mut event_rx = session.connect().await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(event) = event_rx.recv().await {
                if let SessionEvent::Data(text) = event {
                    assert!(text.contains("你好"));
                    return;
                }
            }
        })
        .await
        .expect("timed out waiting for GBK data");
    }

    #[tokio::test]
    async fn test_session_receive_multiple_lines() {
        let data = b"line1\nline2\nline3\n";
        let port = start_send_and_close_server(data).await;
        let mut session = Session::new(SessionId(0), &make_test_config("test", port));

        let mut event_rx = session.connect().await.unwrap();

        let mut received_lines = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(event) = event_rx.recv().await {
                match event {
                    SessionEvent::Data(text) => {
                        received_lines.push(text);
                        if received_lines.len() >= 3 {
                            return;
                        }
                    }
                    SessionEvent::StateChange(SessionState::Disconnected, _) => {
                        return;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for multiple lines");

        assert!(received_lines.len() >= 3);
    }

    #[tokio::test]
    async fn test_connect_generation_and_old_read_task_cancelled() {
        // 回归护栏：重连竞态——connect() 必须先取消旧读任务并递增代际号，
        // 否则旧连接 EOF 的 Disconnected 事件会晚于新连接建立到达，
        // 把健康的新连接误判为断线并触发重复重连
        let port = start_echo_server().await;
        let mut session = Session::new(SessionId(0), &make_test_config("test", port));

        let mut old_event_rx = session.connect().await.unwrap();
        assert_eq!(session.connect_generation, 1);

        // 第二次 connect()（重连场景）：代际号递增，旧读任务被取消
        let _new_event_rx = session.connect().await.unwrap();
        assert_eq!(session.connect_generation, 2);

        // 旧事件通道应随旧读/写任务退出而关闭（recv 返回 None），
        // 期间最多残留首次连接的 Connected 事件
        let closed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while old_event_rx.recv().await.is_some() {}
        })
        .await;
        assert!(
            closed.is_ok(),
            "旧事件通道未在 2 秒内关闭，旧读任务可能未被取消"
        );
    }

    #[tokio::test]
    async fn test_session_server_disconnect_detected() {
        // 服务器立即关闭连接
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                // 发送一行数据后立即关闭
                let _ = stream.write_all(b"bye\n").await;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let _ = stream.shutdown().await;
            }
        });

        let mut session = Session::new(SessionId(0), &make_test_config("test", port));
        let mut event_rx = session.connect().await.unwrap();

        let mut got_disconnect = false;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(event) = event_rx.recv().await {
                if let SessionEvent::StateChange(SessionState::Disconnected, _) = event {
                    got_disconnect = true;
                    return;
                }
            }
        })
        .await
        .expect("timed out waiting for disconnect");
        assert!(got_disconnect);
    }

    #[tokio::test]
    async fn test_send_raw_not_blocked_by_rate_limit_wait() {
        // 回归护栏：滑动窗口饱和时，限速等待不得阻塞 send_raw 通道。
        // window_limit=1 让第 2 条命令排队等待约 2 秒（窗口时长下限即 2000ms），
        // 若等待写在 select! 分支体内，期间送进的原始包会被一起挂起，
        // Lua SendPkt 的保活包（10 秒定时器）就可能被拖到超时、队列也会积压
        const MARKER: &[u8] = b"\xff\xfc\x46"; // IAC WILL TELOPT_MSSP，与保活包同形
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let got_marker = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify = got_marker.clone();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 256];
                let mut acc: Vec<u8> = Vec::new();
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            acc.extend_from_slice(&buf[..n]);
                            if acc.windows(MARKER.len()).any(|w| w == MARKER) {
                                notify.notify_one();
                                break;
                            }
                        }
                    }
                }
            }
        });

        // 复用限速配置助手，只把目标指向本地 mock 服务器并关掉重连噪声
        let mut config = rate_limit_config(1, 2000);
        config.host = "127.0.0.1".to_string();
        config.port = port;
        config.auto_reconnect = false;
        let mut session = Session::new(SessionId(0), &config);
        let _event_rx = session.connect().await.unwrap();

        // 先塞两条命令：第 1 条立即写出，第 2 条被滑动窗口挂起约 2 秒
        session.send("look").unwrap();
        session.send("look").unwrap();
        // 必须等写入任务真正取走第 2 条并进入限速等待后再送原始包：
        // 否则两个通道同时就绪，select! 会随机选分支，旧实现也能偶发通过
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        // 再送原始包：必须在远小于窗口时长的时间内抵达服务器
        session.send_raw(MARKER.to_vec()).unwrap();

        tokio::time::timeout(std::time::Duration::from_millis(500), got_marker.notified())
            .await
            .expect("send_raw 被限速等待阻塞：500ms 内未写出原始包");
    }

    /// prompt_should_fire 四态：禁用/未连接/静默未达阈值不触发，达阈值触发，闩已消耗不重复
    #[test]
    fn test_prompt_should_fire() {
        use std::time::{Duration, Instant};
        let base = ConnectionConfig {
            prompt_idle_ms: 500,
            ..Default::default()
        };
        let t0 = Instant::now();
        let mk = |idle_ms: u64, connected: bool, settled: bool, silence: Duration| {
            let mut s = Session::new(SessionId(1), &base);
            s.prompt_idle_ms = idle_ms;
            s.state = if connected {
                SessionState::Connected
            } else {
                SessionState::Disconnected
            };
            s.prompt_settled = settled;
            s.last_recv_time = t0.checked_sub(silence).unwrap_or(t0);
            s
        };
        // 静默超阈值 + 连接 + 未消耗 + 启用 → 触发
        assert!(mk(500, true, false, Duration::from_millis(600)).prompt_should_fire(t0));
        // 阈值正好等于静默（>=）→ 触发
        assert!(mk(500, true, false, Duration::from_millis(500)).prompt_should_fire(t0));
        // 静默未达阈值 → 不触发
        assert!(!mk(500, true, false, Duration::from_millis(100)).prompt_should_fire(t0));
        // 阈值 0 禁用 → 永不触发
        assert!(!mk(0, true, false, Duration::from_secs(9)).prompt_should_fire(t0));
        // 未连接 → 不触发
        assert!(!mk(500, false, false, Duration::from_millis(600)).prompt_should_fire(t0));
        // 闩已消耗 → 不触发
        assert!(!mk(500, true, true, Duration::from_millis(600)).prompt_should_fire(t0));
    }
}
