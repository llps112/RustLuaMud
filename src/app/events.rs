// 终端输入与连接事件处理
// 从 app.rs 拆分而来：键盘/鼠标事件、ManagerEvent、前台切换、状态栏

use std::io::{self, Write};

use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};

use crate::connection::{ConnectionManager, ManagerEvent, SessionId, SessionState};
use crate::log::Logger;
use crate::ui::AnsiParser;

use super::parse::split_commands;
use super::session::ReconnectRequest;
use super::App;

impl App {
    /// 处理鼠标事件
    pub(crate) fn handle_mouse_event(
        &mut self,
        mouse: crossterm::event::MouseEvent,
    ) -> io::Result<()> {
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            // 1. 先检查面板按钮（优先级高于状态栏）
            let fg_id = self.manager.foreground_id;
            if let Some((panel_name, action)) =
                self.terminal.panel_hit_test(mouse.column, mouse.row)
            {
                let commands = self
                    .manager
                    .get_by_id(fg_id)
                    .and_then(|s| s.lua_engine.as_ref())
                    .map(|engine| {
                        engine.handle_panel_click(&panel_name, &action);
                        engine.drain_commands()
                    })
                    .unwrap_or_default();
                if !commands.is_empty() {
                    self.send_lua_commands(fg_id, commands)?;
                }
                // 这是唯一一处 send_lua_commands 之后没有跟随 drain_lua_logs 的调用点
                // （其余 6 处：events.rs 的用户输入与 MUD 输出、commands.rs 的 /lua 与
                // /all /lua、session.rs 的两处定时器 tick 都紧跟 drain）。漏排空会让面板
                // 点击回调里的 print/Note 一直挂在引擎 pending_logs，直到下一次 MUD 输出
                // 或定时器 tick 才落盘，日志时间戳与点击动作错位，排障时对不上因果。
                // drain_lua_logs 末尾已调用 drain_lua_panels，此处不再重复。
                self.send_lua_raw(fg_id)?;
                self.drain_lua_logs(fg_id)?;
                return Ok(());
            }

            // 2. 再检查状态栏 tab（session 状态栏固定在屏幕顶行，行号由布局给出）
            if mouse.row == self.terminal.status_row() {
                let x = mouse.column;
                for region in self.terminal.click_regions() {
                    if x >= region.start_x && x < region.end_x {
                        if self.manager.get_by_id(region.session_id).is_some() {
                            self.switch_foreground(region.session_id)?;
                        }
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// 处理键盘事件
    pub(crate) fn handle_key_event(&mut self, key: crossterm::event::KeyEvent) -> io::Result<()> {
        // Windows 上 crossterm 对同一按键会产生 Press 和 Release 两个事件，
        // 不过滤会导致每个按键被处理两次（表现为输入重复）。
        // Linux 的 raw 模式下只产生 Press/Repeat 事件，此判断跨平台安全。
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }
        // Ctrl+C / Ctrl+D: 退出
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('d'))
        {
            self.running = false;
            return Ok(());
        }

        // Alt+1~9: 切换到第 1~9 个连接, Alt+0: 切换到第 10 个连接
        // 支持两种模式：
        // 1. 标准模式：带 ALT 修饰符的数字键
        // 2. xterm 8-bit 模式：Alt+数字 发送高位字符 (U+00B0~U+00B9)
        if key.modifiers.contains(KeyModifiers::ALT) {
            if let KeyCode::Char(c) = key.code {
                if let Some(digit) = c.to_digit(10) {
                    let display_num = if digit == 0 { 10 } else { digit as usize };
                    if let Some(session_id) = self.manager.session_id_by_display_number(display_num)
                    {
                        self.switch_foreground(session_id)?;
                    }
                    return Ok(());
                }
            }
        }

        // xterm 8-bit 模式：Alt+数字 发送高位字符 (0x30 | 0x80 = 0xB0)
        // U+00B0 (°) = Alt+0, U+00B1 (±) = Alt+1, ..., U+00B9 (¹) = Alt+9
        if let KeyCode::Char(c) = key.code {
            if let Some(digit) = Self::parse_xterm_alt_digit(c) {
                let display_num = if digit == 0 { 10 } else { digit as usize };
                if let Some(session_id) = self.manager.session_id_by_display_number(display_num) {
                    self.switch_foreground(session_id)?;
                }
                return Ok(());
            }
        }

        // Alt+Left: 切换到前一个连接 (循环), Alt+Right: 切换到后一个连接 (循环)
        if self.manager.session_count() > 0 {
            if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Left {
                if let Some(new_id) = self.manager.cycle_foreground(-1) {
                    self.switch_foreground(new_id)?;
                }
                return Ok(());
            }
            if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Right {
                if let Some(new_id) = self.manager.cycle_foreground(1) {
                    self.switch_foreground(new_id)?;
                }
                return Ok(());
            }
        }

        // 其他按键交给终端处理
        if let Some(cmd) = self.terminal.handle_key(key) {
            // 用户按了 Enter，提交命令
            if cmd.is_empty() {
                // 空输入按 Enter：发送空行到服务器（`more` 等分页器靠空行翻页，
                // 与 zMUD 等客户端行为一致）。不输出 "> " 回显，也不走别名/内置命令解析。
                if let Err(e) = send_input(&self.manager, &self.logger, "") {
                    self.terminal.append_output(&format!("[错误] {}", e))?;
                }
                return Ok(());
            }
            self.terminal
                .append_output(&format!("> \x1b[38;2;255;235;59m{}\x1b[0m", cmd))?;
            // 处理内置命令（以 / 开头）
            if cmd.starts_with('/') {
                self.handle_builtin_command(&cmd)?;
            } else {
                // 检查是否包含分号，如果有则拆分处理
                let commands = if cmd.contains(';') {
                    split_commands(&cmd)
                } else {
                    vec![cmd]
                };

                // 逐条处理命令
                for single_cmd in commands {
                    // 先尝试别名匹配
                    let fg_id = self.manager.foreground_id;
                    let alias_handled = if let Some(engine) = self
                        .manager
                        .get_by_id(fg_id)
                        .and_then(|s| s.lua_engine.as_ref())
                    {
                        let handled = engine.process_input(&single_cmd);
                        if handled {
                            let commands = engine.drain_commands();
                            self.send_lua_commands(fg_id, commands)?;
                            self.drain_lua_logs(fg_id)?;
                        } else {
                            self.drain_lua_logs(fg_id)?;
                        }
                        handled
                    } else {
                        false
                    };

                    if !alias_handled {
                        // 无别名匹配，发送到前台连接
                        if let Err(e) = send_input(&self.manager, &self.logger, &single_cmd) {
                            self.terminal.append_output(&format!("[错误] {}", e))?;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// 解析 xterm 8-bit 模式的 Alt+数字
    /// xterm 在 8-bit 模式下，Alt+数字 会发送 U+00B0~U+00B9 范围的字符
    /// 例如：Alt+1 → U+00B1 (±), Alt+2 → U+00B2 (²)
    pub(crate) fn parse_xterm_alt_digit(c: char) -> Option<u8> {
        let code = c as u32;
        if (0x00B0..=0x00B9).contains(&code) {
            Some((code - 0x00B0) as u8)
        } else {
            None
        }
    }
    /// 处理连接管理器事件
    pub(crate) fn handle_manager_event(&mut self, event: ManagerEvent) -> io::Result<()> {
        match event {
            ManagerEvent::Data(id, data) => {
                if self.manager.get_by_id(id).is_none() {
                    return Ok(());
                }
                // 更新心跳计时器
                if let Some(session) = self.manager.get_mut_by_id(id) {
                    session.last_recv_time = std::time::Instant::now();
                    session.heartbeat_sent = None;
                    // 又收到数据 = 服务器又忙起来，复位 OnPrompt 闩，重新等待下一次落定
                    session.prompt_settled = false;
                }
                let is_realtime = self
                    .manager
                    .get_by_id(id)
                    .map(|s| s.realtime)
                    .unwrap_or(false);
                let max_lines = self.config.general.scroll_buffer;

                // ===== 阶段 1：触发器处理（收集 omit 标志 + 命令 + Lua 日志）=====
                // 先运行触发器，得到每行是否被 omit_from_output 抑制，
                // 再据此决定阶段 2 的显示/入缓冲行为。
                let mut omit_flags: Vec<bool> = Vec::new();
                let mut all_cmds: Vec<String> = Vec::new();
                let mut pending_lua_logs: Vec<String> = Vec::new();
                if let Some(engine) = self
                    .manager
                    .get_by_id(id)
                    .and_then(|s| s.lua_engine.as_ref())
                {
                    // 对每行数据分别匹配触发器
                    for part in data.split_inclusive('\n') {
                        let trimmed = part.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            // 空行占位，保持与阶段 2 索引对齐
                            omit_flags.push(false);
                            continue;
                        }
                        let omitted = engine.process_output(trimmed);
                        omit_flags.push(omitted);
                        // 延迟期内 trigger 命令放入延迟队列，等到期后统一发送
                        if engine.has_pending_delayed_on_connect() {
                            engine.drain_commands_to_delayed();
                        } else {
                            all_cmds.extend(engine.drain_commands());
                        }
                    }
                    // 收集 Lua 日志（写入文件 + 暂存待终端输出）
                    pending_lua_logs = engine.drain_logs();
                    let name = self
                        .manager
                        .get_by_id(id)
                        .map(|s| s.name.clone())
                        .unwrap_or_default();
                    for msg in &pending_lua_logs {
                        let clean = crate::ui::AnsiParser::strip_ansi(msg);
                        // 统一分类入口：触发器回调里的 Note("[DEBUG ...") 与定时器路径
                        // 落同一标签（旧实现此处无条件落 OUT，调试输出全部落错标签）
                        self.logger.log_lua_output(&name, &clean);
                    }
                }

                // ===== 阶段 2：显示 + 回看缓冲（按 omit 标志逐行决定）=====
                // omit_from_output=true 的行：跳过 output_lines 入栈 + 跳过终端显示
                // 日志文件不受 omit_from_output 影响（MUSHclient 语义，omit_from_log 才影响日志）
                let is_fg = id == self.manager.foreground_id;
                if is_fg && is_realtime {
                    // 前台实时：事件内合帧——一次性收集本事件的可显示行，
                    // 入档后批量 append，一个 Data 事件最多一次重绘
                    //（再经 Terminal 帧门限频，抢线风暴下重绘封顶 ~20fps）。
                    let batch = collect_realtime_lines(&data, &omit_flags);
                    if let Some(session) = self.manager.get_mut_by_id(id) {
                        for line in &batch {
                            session.output_lines.push(line.clone());
                        }
                    }
                    if !batch.is_empty() {
                        self.terminal.append_output_batch(&batch)?;
                    }
                } else {
                    for (i, part) in data.split_inclusive('\n').enumerate() {
                        let trimmed = part.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            continue;
                        }

                        let omitted = omit_flags.get(i).copied().unwrap_or(false);
                        if omitted {
                            continue;
                        }
                        // 服务端可能下发 ESC[2J（conhost 执行为整屏上滚）等危险转义序列，
                        // 原样渲染会物理顶出状态栏造成布局永久错位；入回看缓冲/渲染前过滤（保留 SGR 颜色）
                        let safe = crate::ui::terminal::strip_unsafe_escapes(trimmed);
                        // 路由：
                        //  - 前台节流：走 buffer_throttle_line，与 [Lua] 节流共用同一入档实现，
                        //    从结构上保证不变量「凡进 pending_data 必已在 output_lines 有副本」——
                        //    这正是 switch_foreground 可安全丢弃 pending 的前提。单测锁定该 helper。
                        //  - 后台（任意模式）：仅入 output_lines，不渲染。
                        if is_fg {
                            if let Some(session) = self.manager.get_mut_by_id(id) {
                                buffer_throttle_line(session, safe, max_lines);
                            }
                        } else if let Some(session) = self.manager.get_mut_by_id(id) {
                            // 滚动回看缓冲
                            session.output_lines.push(safe);
                        }
                    }
                }
                // 限制回看缓冲区大小
                if let Some(session) = self.manager.get_mut_by_id(id) {
                    if session.output_lines.len() > max_lines {
                        let drain_count = session.output_lines.len() - max_lines;
                        session.output_lines.drain(..drain_count);
                    }
                }

                // 所有连接数据写入日志（omit_from_output 不抑制日志）
                self.log_session_data(id, &data);

                // 发送触发器产生的命令
                self.send_lua_commands(id, all_cmds)?;

                // 处理 Lua 日志（写入日志文件已在阶段 1 完成）
                // 节流模式下缓冲到 pending_data，实时模式直接输出
                if !pending_lua_logs.is_empty() && id == self.manager.foreground_id {
                    if !is_realtime {
                        // 节流：与服务器行一致，同时入 output_lines 存档 + pending_data 待刷，
                        // 保证「pending ⊆ output_lines」不变量，使切换前台时可安全丢弃 pending。
                        for msg in pending_lua_logs {
                            let formatted = format!("\x1b[36m[Lua] {}\x1b[0m", msg);
                            if let Some(session) = self.manager.get_mut_by_id(id) {
                                buffer_throttle_line(session, formatted, max_lines);
                            }
                        }
                    } else {
                        // 实时：事件内合帧，先入档再批量 append（一批日志最多一次重绘）
                        let batch: Vec<String> = pending_lua_logs
                            .into_iter()
                            .map(|msg| format!("\x1b[36m[Lua] {}\x1b[0m", msg))
                            .collect();
                        // 保存到 session 的 output_lines，切换 session 时不会丢失
                        if let Some(session) = self.manager.get_mut_by_id(id) {
                            for line in &batch {
                                session.output_lines.push(line.clone());
                            }
                        }
                        self.terminal.append_output_batch(&batch)?;
                        // 限制回看缓冲区大小
                        if let Some(session) = self.manager.get_mut_by_id(id) {
                            if session.output_lines.len() > max_lines {
                                let drain_count = session.output_lines.len() - max_lines;
                                session.output_lines.drain(..drain_count);
                            }
                        }
                    }
                } else if !pending_lua_logs.is_empty() {
                    // 非前台 session 的 Lua 日志也需写入 session.output_lines
                    if let Some(session) = self.manager.get_mut_by_id(id) {
                        for msg in &pending_lua_logs {
                            session
                                .output_lines
                                .push(format!("\x1b[36m[Lua] {}\x1b[0m", msg));
                        }
                        if session.output_lines.len() > max_lines {
                            let drain_count = session.output_lines.len() - max_lines;
                            session.output_lines.drain(..drain_count);
                        }
                    }
                }
                // 排空引擎中剩余的 Lua 日志（触发器处理后又产生的）
                self.drain_lua_logs(id)?;
                // 发送 SendPkt 压入的原始数据包
                self.send_lua_raw(id)?;
                // 触发器中可能调用了 SetStatus，刷新状态栏
                if id == self.manager.foreground_id {
                    self.update_status_bar()?;
                }
            }
            ManagerEvent::StateChange(id, state, generation) => {
                // 检查 session 是否仍然存在（可能已被 /close 移除）；
                // 代际校验：事件代际落后于当前值，说明它来自旧连接的残留读任务
                // （重连竞态窗口内旧连接 EOF），直接丢弃，防止把健康的新连接
                // 误判为断线并触发重复重连
                let Some(session) = self.manager.get_mut_by_id(id) else {
                    return Ok(());
                };
                if session.connect_generation != generation {
                    return Ok(());
                }
                session.state = state.clone();
                // 迁入连接态是唯一的汇聚漏斗：复位 OnPrompt 闩并刷新静默基准，
                // 确保新连接（首连 / 手动 /open 复用 / 自动重连）都从零静默期重新判定，
                // 不会因旧 prompt_settled=true 或停滞的 last_recv_time 在登录握手未完时抢先派发
                if state == SessionState::Connected {
                    session.prompt_settled = false;
                    session.last_recv_time = std::time::Instant::now();
                }
                // 同步 Lua 引擎的连接状态（同步到对应 session，不限于前台）
                if let Some(ref mut engine) = session.lua_engine {
                    if state == SessionState::Connected {
                        engine.set_connected(true);
                    } else if state == SessionState::Disconnected {
                        let reason = session
                            .last_disconnect_reason
                            .clone()
                            .unwrap_or_else(|| "disconnected".to_string());
                        engine.notify_disconnect(&reason);
                    }
                }
                // 断线时清理发送通道，避免 Lua 引擎通过已关闭通道发送数据触发“channel closed”错误刷屏
                if state == SessionState::Disconnected {
                    session.send_tx = None;
                    session.send_raw_tx = None;
                }
                if id == self.manager.foreground_id {
                    self.update_status_bar()?;
                }
                let state_str = match &state {
                    SessionState::Connected => "已连接",
                    SessionState::Disconnected => "已断开",
                    SessionState::Connecting => "连接中...",
                    SessionState::Reconnecting => "重连中...",
                };
                let name = self
                    .manager
                    .get_by_id(id)
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                let display_pos = self.manager.display_number_of(id);
                self.terminal.append_output(&format!(
                    "[系统] 连接 {} ({}) {}",
                    display_pos, name, state_str
                ))?;

                // 自动重连：断开时启动延迟重连任务
                if state == SessionState::Disconnected {
                    self.after_disconnect(id)?;
                }
            }
            ManagerEvent::Error(id, err) => {
                // 连接错误必须落盘：headless 模式终端输出被丢弃，只写终端事后无从追溯。
                // 沿用发送错误的会话隔离模式：肇事 session 自身缓冲 + [ERR] 日志，
                // 仅前台写终端，杜绝后台角色错误串到当前前台视图
                self.report_session_err(id, "错误", &err, crate::log::LogCategory::Error)?;
            }
            ManagerEvent::DecodeErrors(id, count) => {
                // 解码坏字节遥测：只落盘不写终端（服务端广播字节损坏属低频噪声，
                // 读任务已按首次+每 1000 行节流）
                let name = self
                    .manager
                    .get_by_id(id)
                    .map(|s| s.name.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "system".to_string());
                self.logger.log_error(
                    &name,
                    &format!("解码坏字节累计 {} 行（服务端字节损坏或编码不匹配）", count),
                );
            }
        }
        Ok(())
    }

    /// 统一断线后处理：补默认断线原因、记录 [DCN] 日志、按退避排期自动重连。
    ///
    /// 供两条断线路径复用：
    /// - 事件驱动：StateChange(Disconnected)（读任务检测到 EOF/读取错误）
    /// - 主动断开：心跳超时（app/session.rs 调用 shutdown 后读任务静默退出，
    ///   不会有 Disconnected 事件到达，必须在此显式排期重连）
    pub(crate) fn after_disconnect(&mut self, session_id: SessionId) -> io::Result<()> {
        // 仅在未预设原因时设置默认断线原因（心跳超时等场景已预设）
        if let Some(session) = self.manager.get_mut_by_id(session_id) {
            if session.last_disconnect_reason.is_none() {
                session.set_disconnect_reason("disconnected".to_string());
            }
        }
        let name = self
            .manager
            .get_by_id(session_id)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let (backoff, auto_reconnect) = self
            .manager
            .get_by_id(session_id)
            .map(|s| (s.current_backoff_secs(), s.auto_reconnect))
            .unwrap_or((5, false));
        // 记录断线日志 [DCN]
        if let Some(session) = self.manager.get_by_id(session_id) {
            let reason = session
                .last_disconnect_reason
                .as_deref()
                .unwrap_or("unknown");
            self.logger.log_disconnect(&name, reason, backoff);
        }
        if auto_reconnect {
            self.terminal
                .append_output(&format!("[系统] {} 秒后尝试重连 {}...", backoff, name))?;
            // 启动延迟重连任务
            let tx = self.reconnect_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(tokio::time::Duration::from_secs(backoff)).await;
                let _ = tx.send(ReconnectRequest { session_id }).await;
            });
        }
        Ok(())
    }

    /// 更新状态栏（包括 session 状态栏和 Lua 状态栏）
    pub(crate) fn update_status_bar(&mut self) -> io::Result<()> {
        let mut stdout = io::stdout();
        let infos = self.manager.session_infos();
        let fg = self.manager.foreground_id;
        self.terminal.draw_status_bar(&mut stdout, &infos, fg)?;
        self.terminal.draw_lua_status_bar(&mut stdout, &infos, fg)?;
        // 将光标定位到输入行（draw_lua_status_bar 不再内部 flush）
        self.terminal.draw_input_line(&mut stdout)?;
        stdout.flush()?;
        Ok(())
    }
    /// 记录连接数据到日志文件（剥离 ANSI 码）
    pub(crate) fn log_session_data(&self, session_id: SessionId, data: &str) {
        let name = match self.manager.get_by_id(session_id) {
            Some(s) => &s.name,
            None => return,
        };
        let clean = AnsiParser::strip_ansi(data);
        self.logger.log(name, &clean);
    }

    /// 切换前台连接，恢复目标连接的输出缓冲区
    pub(crate) fn switch_foreground(&mut self, session_id: SessionId) -> io::Result<()> {
        // 保存当前前台 session 的输入状态和面板
        let old_id = self.manager.foreground_id;
        if self.manager.get_by_id(old_id).is_some() {
            let saved = self.terminal.save_input_state();
            let saved_panels = self.terminal.save_panels();
            if let Some(session) = self.manager.get_mut_by_id(old_id) {
                session.input_state = saved;
                session.panels = saved_panels;
            }
        }

        self.manager.switch_foreground(session_id).ok();
        self.update_status_bar()?;

        // 恢复目标 session 的输入状态和面板
        if let Some(saved) = self
            .manager
            .get_by_id(session_id)
            .map(|s| s.input_state.clone())
        {
            self.terminal.restore_input_state(&saved);
        }
        let saved_panels = self
            .manager
            .get_by_id(session_id)
            .map(|s| s.panels.clone())
            .unwrap_or_default();
        self.terminal.restore_panels(&saved_panels);

        // 恢复目标连接的输出缓冲区到终端
        // 预提取 display_pos 和 foreground_name，避免后续与 terminal 借用冲突
        let display_pos = self.manager.display_number_of(session_id);
        let fg_name = self.manager.foreground_name().to_string();
        // 更新 panic hook 上下文中的 session name，使 panic 信息写入正确的日志文件
        crate::log::panic_hook::set_current_session(&fg_name);
        // 切换记录本身也要存档 + 落日志：只写终端的话，下一次 switch_foreground 的
        // replace_output 会把它抹掉，事后无法还原「玩家什么时候切过去的」。
        //
        // 必须**先入档、再整体 replace**，不能沿用 sys_output_to 的「replace 后 append」：
        // 那样该行会同时存在于存档末尾与终端，下次切回同一 session 时 replace 先把它
        // 显示一遍、紧接着 append 又写一遍，屏幕上出现两条相邻的重复记录，且每次
        // 来回切换都多一条。这里改为入档后由 replace_output 一次性呈现，天然只有一条。
        let switch_msg = format!("[系统] 切换到连接 {} ({})", display_pos, fg_name);
        let cap = self.config.general.scroll_buffer;
        if let Some(session) = self.manager.get_mut_by_id(session_id) {
            push_session_output_capped(&mut session.output_lines, &switch_msg, cap);
        }
        // 拆分借用：manager（不可变）和 terminal（可变）是 App 的不同字段
        let empty = Vec::new();
        let output: &[String] = self
            .manager
            .get_by_id(session_id)
            .map(|s| s.output_lines.as_slice())
            .unwrap_or(&empty);
        self.terminal.replace_output(output)?;
        // 日志名与 sys_output_to 保持一致的空名兜底
        let log_name = if fg_name.is_empty() {
            "system"
        } else {
            &fg_name
        };
        self.logger
            .log_debug(log_name, &AnsiParser::strip_ansi(&switch_msg));

        // 切换后直接丢弃新前台 session 的 pending_data，**不再 append_output**。
        // 依据不变量「凡进 pending_data 的行必已在 output_lines 有副本」（服务器行、[Lua] 行
        // 均满足，见 buffer_throttle_line）：上面的 replace_output(output_lines) 已把这些未刷新
        // 的最近行整表铺屏。若再 append_output 一遍，最近行会既被铺屏显示又被追加，重复插回
        // 渲染队尾（本次修复的 bug）。clear 同时防止后续周期性 handle_render_tick 二次刷入。
        if let Some(s) = self.manager.get_mut_by_id(session_id) {
            s.pending_data.clear();
            s.render_dirty = false;
        }

        Ok(())
    }

    /// 把系统消息写入指定 session：终端 + 该 session 回看缓冲 + 日志文件。
    ///
    /// 为什么必须三写：
    /// - 只写终端 → [`App::switch_foreground`] 用 `replace_output` 整体覆盖，消息被永久销毁。
    ///   `/profile load` 正是最坏组合：先打印凭据告警，建连成功后自动切前台。
    /// - 不写日志 → Linux daemon 模式下 pty 输出被 drain 线程读掉丢弃，事后无从追溯。
    ///
    /// 终端写入是无条件的（即使 `session_id` 不是前台）：连接失败、凭据展开失败
    /// 这类消息发生在旧前台视图上，玩家必须当场看见。
    ///
    /// 只用于低频诊断类消息：它每次都开/写/关文件句柄 + 一次 flush，
    /// 高频路径（每条服务端数据、每次按键）接入会在 J1800 上产生可感知的 IO 开销。
    /// （`Logger::log_cat` 的目录轮转清理已于 1.0.1 收敛为跨小时一次，不再是瓶颈。）
    pub(crate) fn sys_output_to(&mut self, session_id: SessionId, text: &str) -> io::Result<()> {
        // 预提取 name，避开下面与 terminal / logger 的借用冲突（同 switch_foreground 的手法）
        let name = self
            .manager
            .get_by_id(session_id)
            .map(|s| s.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "system".to_string());
        let cap = self.config.general.scroll_buffer;

        self.terminal.append_output(text)?;

        if let Some(session) = self.manager.get_mut_by_id(session_id) {
            push_session_output_capped(&mut session.output_lines, text, cap);
        }

        // 日志里剥掉 ANSI：系统消息本身无色，但调用方可能传入带色文本
        self.logger.log_debug(&name, &AnsiParser::strip_ansi(text));
        Ok(())
    }

    /// [`App::sys_output_to`] 的前台快捷版
    pub(crate) fn sys_output(&mut self, text: &str) -> io::Result<()> {
        let fg_id = self.manager.foreground_id;
        self.sys_output_to(fg_id, text)
    }
}

/// 向当前前台连接发送一条用户命令，并记录命令日志。
///
/// 空字符串同样走发送通道（会话写任务会补上 `\r\n`）：MUD 分页器（`more` 等）
/// 需要空行翻页。无前台连接/未连接时返回发送错误，由调用方决定是否展示。
fn send_input(manager: &ConnectionManager, logger: &Logger, cmd: &str) -> Result<(), String> {
    if let Some(fg) = manager.get_by_id(manager.foreground_id) {
        logger.log_command(&fg.name, cmd);
    }
    manager.send_to_foreground(cmd)
}

/// 把一行（或多行）系统消息压入 session 回看缓冲，并按 cap 从头裁剪。
///
/// 裁剪逻辑与上方处理服务端数据、Lua 日志的既有实现保持一致（`scroll_buffer`）。
/// 抽成自由函数是为了能脱离 `App` 单测 —— 构造 `App` 需要真实终端。
/// `pub(super)` 供 `app::commands` 的 `/profile load` 复用（向新 session 播种加载告警）。
pub(super) fn push_session_output_capped(lines: &mut Vec<String>, text: &str, cap: usize) {
    for part in text.split('\n') {
        let trimmed = part.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        lines.push(trimmed.to_string());
    }
    if lines.len() > cap {
        let drain_count = lines.len() - cap;
        lines.drain(..drain_count);
    }
}

/// 节流模式：把一行前台输出**同时**写入回看存档 `output_lines`（自带裁剪）
/// 与待渲染队列 `pending_data`，并置 `render_dirty`。
///
/// 建立并固化关键不变量：**凡进入 `pending_data` 的行，必然已在 `output_lines` 中有副本**。
/// `switch_foreground` 依赖该不变量——它用 `replace_output(output_lines)` 整体铺屏后即可
/// 直接丢弃 `pending_data`（`clear`），无需再 `append_output`；否则尚未刷新的最近行会既在
/// `output_lines` 里被铺屏显示一次、又被 `append_output` 追加一次，重复插回渲染队尾。
///
/// 服务器下行行（`handle_manager_event`）与 `[Lua]` 日志两条节流分支都统一改走本函数，
/// 三处 `pending_data` 写入共享同一入档实现，不变量由结构保证、并由本模块单测锁定。
pub(super) fn buffer_throttle_line(
    session: &mut crate::connection::session::Session,
    line: String,
    cap: usize,
) {
    push_session_output_capped(&mut session.output_lines, &line, cap);
    session.pending_data.push(line);
    session.render_dirty = true;
}

/// 前台实时合帧收集：把下行数据按行拆分、修剪，剔除空行与 omit 抑制行，
/// 过滤危险转义序列（保留 SGR 颜色），按原顺序返回待显示行列表。
/// 与阶段 2 节流/后台分支共用同一套行过滤规则，由单测锁定。
pub(super) fn collect_realtime_lines(data: &str, omit_flags: &[bool]) -> Vec<String> {
    data.split_inclusive('\n')
        .enumerate()
        .filter_map(|(i, part)| {
            let trimmed = part.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() || omit_flags.get(i).copied().unwrap_or(false) {
                return None;
            }
            Some(crate::ui::terminal::strip_unsafe_escapes(trimmed))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{collect_realtime_lines, push_session_output_capped, send_input};
    use crate::config::ConnectionConfig;
    use crate::connection::ConnectionManager;
    use crate::log::Logger;
    use tokio::sync::mpsc;

    /// 空输入按 Enter 也必须进入发送通道（供 more 等分页器翻页），不能被 "空命令不发送" 过滤。
    /// 同时验证空命令也会写入 [CMD] 日志，且同一通道下的普通命令不受影响。
    #[test]
    fn test_send_input_blank_line_reaches_session_and_logs() {
        let dir = tempfile::TempDir::new().unwrap();
        let logger = Logger::new(dir.path().to_str().unwrap(), 5);

        let mut mgr = ConnectionManager::new();
        let cfg = ConnectionConfig {
            name: "test".to_string(),
            host: "127.0.0.1".to_string(),
            port: 1,
            ..Default::default()
        };
        let id = mgr.add_connection(&cfg).unwrap();
        let (tx, mut rx) = mpsc::channel::<String>(4);
        mgr.get_mut_by_id(id).unwrap().send_tx = Some(tx);

        send_input(&mgr, &logger, "").unwrap();
        assert_eq!(rx.try_recv().unwrap(), "", "空 Enter 应产生一条空命令入队");

        send_input(&mgr, &logger, "look").unwrap();
        assert_eq!(rx.try_recv().unwrap(), "look", "普通命令行为不变");

        let content = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
            .find(|c| c.contains("[CMD]"))
            .expect("应生成包含 [CMD] 的日志文件");
        assert!(
            content.lines().any(|l| l.trim_end().ends_with("[CMD]")),
            "空命令应落一条 [CMD] 日志: {}",
            content
        );
        assert!(content
            .lines()
            .any(|l| l.trim_end().ends_with("[CMD] look")));
    }

    #[test]
    fn test_push_session_output_capped_appends() {
        let mut lines = vec!["旧消息".to_string()];
        push_session_output_capped(&mut lines, "[系统] 新消息", 5000);
        assert_eq!(lines, vec!["旧消息", "[系统] 新消息"]);
    }

    #[test]
    fn test_push_session_output_capped_drains_over_cap() {
        // 超出 cap 时从头部 drain，保留最新 —— 与服务端数据路径的裁剪方向一致
        let mut lines: Vec<String> = (0..5).map(|i| format!("l{}", i)).collect();
        push_session_output_capped(&mut lines, "l5", 4);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines, vec!["l2", "l3", "l4", "l5"]);
    }

    #[test]
    fn test_push_session_output_capped_splits_multiline_and_skips_empty() {
        // format_lua_error 等调用方会传入含 \n 的多行文本；空行不入缓冲
        let mut lines = Vec::new();
        push_session_output_capped(&mut lines, "a\nb\n\n", 5000);
        assert_eq!(lines, vec!["a", "b"]);

        // CRLF 也不能把 \r 留在缓冲里
        let mut crlf = Vec::new();
        push_session_output_capped(&mut crlf, "x\r\ny\r\n", 5000);
        assert_eq!(crlf, vec!["x", "y"]);
    }

    #[test]
    fn test_push_session_output_capped_ignores_blank_input() {
        let mut lines = vec!["保留".to_string()];
        push_session_output_capped(&mut lines, "", 5000);
        assert_eq!(lines, vec!["保留"], "空文本不得压入空行");
    }

    #[test]
    fn test_collect_realtime_lines_filters_omit_and_empty_keeps_order() {
        // 行索引与 omit_flags 对齐：l2 被 omit，空行无论标志如何都剔除
        let data = "l1\nl2\n\nl4\n";
        let omit = vec![false, true, false, false];
        let got = collect_realtime_lines(data, &omit);
        assert_eq!(got, vec!["l1", "l4"]);
    }

    #[test]
    fn test_collect_realtime_lines_strips_unsafe_keeps_sgr() {
        // 危险序列剔除、SGR 保留；omit_flags 短于行数时缺省不抑制；CRLF 修剪
        let data = "\x1b[32mok\x1b[2J\x1b[0m\n第二行\r\n";
        let got = collect_realtime_lines(data, &[]);
        assert_eq!(got, vec!["\x1b[32mok\x1b[0m", "第二行"]);
    }

    #[test]
    fn test_collect_realtime_lines_all_omitted_yields_empty() {
        let got = collect_realtime_lines("a\nb\n", &[true, true]);
        assert!(got.is_empty(), "全 omit 时不得产生空批量重绘");
    }
}
