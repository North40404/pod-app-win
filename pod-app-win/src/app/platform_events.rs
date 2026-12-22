//! 平台事件接线（P2-F）：托盘/单实例/窗口状态/原生通知/深链与 pending route。
//!
//! 平台能力全部在 [`crate::platform`]（不依赖 `pod-core`）；本模块在 UI 线程排空
//! [`crate::platform::PlatformEvent`] 并落到窗口命令/路由/有序退出。

use super::state::*;
use super::*;

impl PodApp {
    // ==================================================================
    // 平台接线（P2-F：托盘/单实例/窗口状态/通知/深链）
    // ==================================================================

    /// 每帧公共逻辑：`App::ui`（窗口可见/隐藏到托盘）与 `App::logic`（最小化/被遮挡）都会调用。
    ///
    /// 顺序按 `desktop/01` §2.7 帧调度：可见性/窗口状态 → 平台事件（可能触发退出）→ worker 事件。
    pub(super) fn tick_platform(&mut self, ctx: &egui::Context) {
        self.frame_time = ctx.input(|input| input.time);
        self.update_window_visibility(ctx);
        self.pump_platform_events(ctx);
        if self.quitting {
            return;
        }
        // 静默启动（`--minimized`）：首帧最小化、次帧隐藏到托盘（§3.5；eframe 首帧后无条件
        // SW_SHOW，因此不能只靠 ViewportBuilder::with_visible(false)）。
        self.step_minimized_startup(ctx);
        // 心跳只作保险：托盘 handler / 单实例 watcher / toast 线程都会主动 request_repaint；
        // 这里只在隐藏/最小化时按 1s 兜底（§2.6）。
        if self.window_hidden || !self.window_visible {
            ctx.request_repaint_after(Duration::from_millis(PLATFORM_HEARTBEAT_MILLIS));
        }
        // 关窗按钮：有托盘 → 默认隐藏到托盘；无托盘 → 关窗即退出（§2.4/§2.8）。
        if ctx.input(|input| input.viewport().close_requested()) {
            self.handle_close_request(ctx);
        }
        if self.attention_request {
            // 通知不可用时的降级：任务栏闪烁（Windows=FlashWindowEx；不抢前台）。
            self.attention_request = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Critical,
            ));
        }
        self.pump_worker_events();
        self.prune_unavailable_attachment_uploads();
        // 异步文件选择器：后台线程完成后在此收路径 → worker 预检/入队；等待期间 100ms 兜底重绘。
        self.poll_attachment_picker();
        self.poll_attachment_clipboard_probe();
        if self.attachment_picker.is_some() || self.attachment_clipboard_probe.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.periodic_sync(self.frame_time);
        // 诊断冒烟：到点走与托盘「退出 Pod」完全相同的有序退出路径（§2.8）。
        if let Some(exit_after) = self.auto_exit_after
            && self.frame_time >= exit_after
        {
            info!("app", "自动退出到点（{exit_after:.1}s）：走有序退出");
            self.quit_now(ctx);
        }
    }

    /// 排空平台事件（§7.6：平台回调统一投回 UI 线程）。
    ///
    /// 托盘点击/菜单由 `tray-icon` handler 直接投递（无需轮询，`06-平台集成参考` §2.2）；
    /// 第二实例由 watcher 线程投递（§3.3）；这里只做兜底：watcher 启动失败时退回每帧 `poll`。
    pub(super) fn pump_platform_events(&mut self, ctx: &egui::Context) {
        let watcher_running = self.wake_watch.as_ref().is_some_and(WakeWatch::is_running);
        if !watcher_running && let Some(primary) = &self.primary {
            // 兜底路径（仅 watcher 线程创建失败时）：每帧排空唤醒文件。
            primary.poll(&self.platform_sink);
        }
        for event in self.platform_events.drain() {
            if self.quitting {
                break;
            }
            self.apply_platform_event(ctx, event);
        }
    }

    /// 单条平台事件 → 窗口控制 / 路由 / 有序退出。
    pub(super) fn apply_platform_event(&mut self, ctx: &egui::Context, event: PlatformEvent) {
        match event {
            PlatformEvent::ShowWindow => self.show_window(ctx),
            PlatformEvent::HideWindow => self.hide_window(ctx),
            PlatformEvent::ToggleWindow => {
                if self.window_visible {
                    self.hide_window(ctx);
                } else {
                    self.show_window(ctx);
                }
            }
            PlatformEvent::Quit => self.quit_now(ctx),
            PlatformEvent::SecondInstance { argv } => {
                // 首实例统一解析第二实例 argv（含深链，§2.5）：先还原/置前，再交路由。
                self.show_window(ctx);
                match platform::deep_link::from_argv(&argv) {
                    Some(platform::deep_link::DeepLink::Chat { conversation_id }) => {
                        self.open_conversation_route(&conversation_id);
                    }
                    None => {
                        warn!("platform", "第二实例无合法深链参数（只还原/置前窗口）");
                    }
                }
            }
            PlatformEvent::ToastActivated { conversation_id } => {
                // 通知点击（§6.5）：置前窗口；指定了会话则打开（未登录挂 pending route）。
                self.show_window(ctx);
                match conversation_id {
                    // M4：新设备请求托盘通知 → 打开本地「Pod系统」只读会话（不是协议会话）。
                    Some(route) if route == crate::pod_system::POD_SYSTEM_ROUTE_ID => {
                        self.open_pod_system();
                    }
                    Some(conversation_id) => self.open_conversation_route(&conversation_id),
                    None => warn!("platform", "通知点击未携带会话 id（只置前窗口）"),
                }
            }
            PlatformEvent::DeepLink { uri } => {
                // 外部深链（启动 argv 已由 main 直接进 pending route；本事件留给安装器/平台侧入口）。
                self.show_window(ctx);
                match platform::deep_link::parse(&uri) {
                    Ok(platform::deep_link::DeepLink::Chat { conversation_id }) => {
                        self.open_conversation_route(&conversation_id);
                    }
                    Err(error) => {
                        // 非法参数忽略并记日志，不 panic、不阻断其它事件（§6.4）。
                        warn!("platform", "忽略非法深链 {uri:?}：{error}");
                    }
                }
            }
            PlatformEvent::WindowVisibility(visible) => {
                // §7.6 冻结事件（预留）：顶层窗口可见性由 UI 通过 ViewportInfo 自跟踪；
                // 平台侧补报时仅同步状态，不触发显示/隐藏动作。
                self.window_visible = visible && !self.window_hidden;
            }
            PlatformEvent::DpiChanged { pixels_per_point } => {
                // §7.6 冻结事件（预留）：egui 每帧已把 pixels_per_point 放进 ViewportInfo，
                // 这里只记录（布局档位重算由 UI 读取 ctx.pixels_per_point() 完成）。
                info!("platform", "DPI 变化：pixels_per_point={pixels_per_point}");
            }
        }
    }

    /// 每帧更新窗口可见性与托盘状态（`logic`/`ui` 都可调用；不依赖 `Frame`）。
    ///
    /// `ViewportInfo::visible()` 只在最小化/被完全遮挡时为 `false`；`Visible(false)` 隐藏到托盘
    /// 由 app 自己记录在 `window_hidden`（egui 不反映该状态，`06-平台集成参考` §2.2）。
    pub(super) fn update_window_visibility(&mut self, ctx: &egui::Context) {
        let viewport = ctx.input(|input| input.viewport().clone());
        self.window_visible = viewport.visible().unwrap_or(true) && !self.window_hidden;
        // 托盘菜单「显示/隐藏主窗口」文案与 tooltip 未读数（§2.4/§5.5）。
        #[cfg(windows)]
        if let Some(tray) = &self.tray {
            tray.set_window_visible(self.window_visible);
        }
        let unread: u32 = self.conversations.iter().map(|c| c.unread).sum();
        if unread != self.last_tooltip_unread {
            self.last_tooltip_unread = unread;
            #[cfg(windows)]
            if let Some(tray) = &self.tray {
                if unread == 0 {
                    tray.set_tooltip("Pod");
                } else {
                    tray.set_tooltip(&format!("Pod · {unread} 条未读"));
                }
            }
        }
    }

    /// 每帧跟踪窗口几何（`06-平台集成参考` §4.1/§4.2）。
    ///
    /// 只在 `ui`（有 `Frame`）调用：最大化/全屏时只更新标志、保留最后一次普通几何；
    /// 普通状态记录**物理像素外框位置 + 保存时 scale + 内容点尺寸**（跨 DPI 恢复不歧义）。
    pub(super) fn track_geometry(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some(window) = frame.winit_window() else {
            return;
        };
        let maximized = window.is_maximized();
        let fullscreen = window.fullscreen().is_some();
        if maximized || fullscreen {
            self.window_state = self.window_state.clone().with_flags(maximized, fullscreen);
            return;
        }
        let Ok(position) = window.outer_position() else {
            return;
        };
        let size = window.inner_size();
        let pixels_per_point = ctx.pixels_per_point().max(f32::EPSILON);
        self.window_state = WindowState::from_physical(
            position.x as f32,
            position.y as f32,
            window.scale_factor() as f32,
            size.width as f32 / pixels_per_point,
            size.height as f32 / pixels_per_point,
        );
    }

    /// 设置页窗口尺寸预设 / 恢复默认布局：本帧按当前窗口所在显示器把内容区设为预设尺寸并
    /// 居中，取消最大化/全屏，并立即写 window.json。发送顺序：先退出全屏/取消最大化，再改
    /// 尺寸/位置（最大化会重置位置）。无 winit 窗口（无头测试）时只更新 window_state。
    pub(super) fn apply_pending_window_size_preset(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
        preset: crate::layout::WindowSizePreset,
    ) {
        let (width, height) = preset.size();
        let mut state = WindowState::for_size_preset(preset);
        if let Some(window) = frame.winit_window() {
            let pixels_per_point = ctx.pixels_per_point().max(f32::EPSILON);
            let monitor = window
                .current_monitor()
                .or_else(|| window.primary_monitor());
            if let Some(monitor) = monitor {
                let position = monitor.position();
                let size = monitor.size();
                let rect = crate::platform::MonitorRect {
                    x: position.x,
                    y: position.y,
                    width: size.width,
                    height: size.height,
                };
                let (x, y) = crate::platform::centered_position_on_monitor(
                    rect,
                    (width, height),
                    pixels_per_point,
                );
                state = state.with_position_px(x, y, window.scale_factor() as f32);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(width, height)));
            if let Some((x, y)) = state.outer_position_px() {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                    x / pixels_per_point,
                    y / pixels_per_point,
                )));
            }
            ctx.request_repaint();
        }
        self.window_state = state;
        self.save_window_state();
        info!(
            "platform",
            "窗口尺寸预设：{}（{width}×{height}；居中）",
            preset.name()
        );
    }

    /// 窗口状态落盘（退出/关窗/隐藏到托盘时；§2.3「退出前强制写」）。
    ///
    /// 每次写盘留一行日志（P2-G）：排查「点 X 无响应」时需要确认关窗路径是否走到这里。
    pub(super) fn save_window_state(&mut self) {
        match self.window_state.save_default() {
            Ok(()) => info!(
                "platform",
                "窗口状态已保存 → {}",
                platform::window_state_path().display()
            ),
            Err(error) => error!("platform", "窗口状态保存失败（不影响退出）：{error}"),
        }
    }

    /// 显示并置前主窗口（托盘单击/菜单、第二实例唤醒、通知点击）。
    ///
    /// 顺序固定 `Visible(true)` → `Minimized(false)` → `Focus`：winit 在窗口最小化/不可见时
    /// `focus_window` 直接跳过（`06-平台集成参考` §2.5）。
    pub(super) fn show_window(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.window_hidden = false;
        self.window_visible = true;
        #[cfg(windows)]
        if let Some(tray) = &self.tray {
            tray.set_window_visible(true);
        }
        // 隐藏/最小化状态下没有逐帧渲染：主动请求一次，让窗口命令立即生效。
        ctx.request_repaint();
    }

    /// 隐藏主窗口到托盘（关窗默认行为；保留 SSE，§2.8）。
    pub(super) fn hide_window(&mut self, ctx: &egui::Context) {
        if self.window_hidden {
            return; // 已隐藏（重复关窗事件）：不再重复落盘/记日志。
        }
        self.save_window_state();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        self.window_hidden = true;
        self.window_visible = false;
        #[cfg(windows)]
        if let Some(tray) = &self.tray {
            tray.set_window_visible(false);
        }
        // P2-G：显式留一行，排查「点 X 后窗口消失/托盘没图标」时确认隐藏路径已执行。
        info!(
            "app",
            "已隐藏到托盘（window_hidden=true，SSE/worker 保留；托盘单击可恢复）"
        );
        ctx.request_repaint();
    }

    /// 有序退出（`desktop/01` §2.8 / `06-平台集成参考` §7.2 第 8 步）：
    /// 停 worker（flush）→ 存窗口状态 → `ViewportCommand::Close`；
    /// 托盘/实例锁在 [`eframe::App::on_exit`] 里释放（不要 `process::exit`，否则 eframe/glow 不清理）。
    pub(super) fn quit_now(&mut self, ctx: &egui::Context) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        info!(
            "app",
            "有序退出开始：停止后台 worker → 保存窗口状态 → 关闭窗口"
        );
        if let Some(mut worker) = self.worker.take() {
            let joined = worker.shutdown();
            info!("app", "后台 worker 已停止（join 成功={joined}）");
        } else {
            info!("app", "后台 worker 不存在（无需停止）");
        }
        self.save_window_state();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        info!(
            "app",
            "已发送 ViewportCommand::Close（等待下一帧 close_requested 放行）"
        );
        // `ViewportCommand::Close` 只是给下一帧投递 `ViewportEvent::Close`；隐藏/最小化时
        // eframe 不逐帧渲染，这里主动再唤醒一次，下一轮 `logic` 观测 close_requested 后退出。
        ctx.request_repaint();
    }

    /// 关窗按钮：按设置项 [`CloseBehavior`] 执行（默认隐藏到托盘；可改「关窗即退出」）。
    ///
    /// 平台无托盘能力时无视设置降级「关窗即退出」（`desktop/01` §2.4：无托盘时隐藏后无法恢复）。
    pub(super) fn handle_close_request(&mut self, ctx: &egui::Context) {
        // P2-G：关窗入口统一留痕（含托盘/退出/隐藏状态），排查「点 X 无响应」。
        info!(
            "app",
            "收到关窗请求：quitting={} tray={} close_behavior={} window_hidden={} window_visible={}",
            self.quitting,
            self.tray_available(),
            self.ui_settings.close_behavior.key(),
            self.window_hidden,
            self.window_visible
        );
        if self.quitting {
            // 有序退出自己发的 `Close`：直接放行（eframe 不再 CancelClose）。
            return;
        }
        match close_action(self.tray_available(), self.ui_settings.close_behavior) {
            CloseAction::Quit => {
                info!(
                    "app",
                    "关窗行为=退出（设置项 close_behavior=quit 或无托盘）：走有序退出"
                );
                self.quit_now(ctx);
            }
            CloseAction::HideToTray => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                info!(
                    "app",
                    "已 CancelClose：关窗改为隐藏到托盘（托盘「退出 Pod」才真正退出）"
                );
                self.hide_window(ctx);
            }
        }
    }

    /// 托盘是否可用（`cfg(windows)`；决定关窗行为；非 Windows 恒 `false` → 关窗即退出）。
    pub(super) fn tray_available(&self) -> bool {
        #[cfg(windows)]
        {
            self.tray.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 首帧恢复窗口几何（`06-平台集成参考` §4.1/§4.3）：
    ///
    /// 1. 内容尺寸按「最大显示器（点）」clamp（防止上次在大屏、现在换小屏时窗口超大）；
    /// 2. 普通几何位置用**物理像素**精确定位（`ViewportBuilder::with_position` 只作初值，
    ///    Windows 上按「创建时显示器」的 scale 折算，跨 DPI 可能偏）；
    /// 3. 位置 clamp 到最近的显示器（拔掉副屏后不把窗口丢到屏幕外）；
    /// 4. 最后才应用最大化/全屏（最大化会重置位置）。
    pub(super) fn restore_window_geometry(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some(window) = frame.winit_window() else {
            return; // headless/测试环境：拿不到窗口时跳过。
        };
        let pixels_per_point = ctx.pixels_per_point().max(f32::EPSILON);
        let monitors: Vec<MonitorRect> = window
            .available_monitors()
            .map(|monitor| {
                let position = monitor.position();
                let size = monitor.size();
                MonitorRect {
                    x: position.x,
                    y: position.y,
                    width: size.width,
                    height: size.height,
                }
            })
            .collect();
        let primary: Option<MonitorRect> = window.primary_monitor().map(|monitor| {
            let position = monitor.position();
            let size = monitor.size();
            MonitorRect {
                x: position.x,
                y: position.y,
                width: size.width,
                height: size.height,
            }
        });

        // 1. 尺寸 clamp 到最大显示器（点）并保持产品最小值。
        if let Some(largest) = monitors
            .iter()
            .max_by_key(|monitor| u64::from(monitor.width) * u64::from(monitor.height))
        {
            let (width, height) = self.window_state.inner_size_points();
            let clamped_w = (largest.width as f32 / pixels_per_point)
                .max(platform::MIN_WIDTH)
                .min(width);
            let clamped_h = (largest.height as f32 / pixels_per_point)
                .max(platform::MIN_HEIGHT)
                .min(height);
            if (clamped_w, clamped_h) != (width, height) {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                    clamped_w, clamped_h,
                )));
            }
        }

        // 2/3. 物理像素定位 + 多显示器 clamp；ViewportCommand::OuterPosition 走逻辑点，
        //      egui-winit 会再乘 pixels_per_point 还原成物理像素。
        if let Some((x_px, y_px)) = self.window_state.outer_position_px() {
            let (clamped_x, clamped_y) = platform::clamp_position_to_monitors(
                (x_px, y_px),
                self.window_state.inner_size_points(),
                pixels_per_point,
                &monitors,
                primary,
            );
            let logical = egui::pos2(clamped_x / pixels_per_point, clamped_y / pixels_per_point);
            if (clamped_x, clamped_y) != (x_px, y_px) {
                info!(
                    "platform",
                    "窗口位置跨显示器 clamp：({x_px:.0},{y_px:.0}) → ({clamped_x:.0},{clamped_y:.0})"
                );
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(logical));
        }

        // 4. 定位之后再最大化/全屏。
        if self.window_state.fullscreen {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        } else if self.window_state.maximized {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
        }
    }

    /// 静默启动（`--minimized`，`06-平台集成参考` §3.5）：
    /// eframe 首帧绘制后会无条件 `SW_SHOW`，故首帧先请求最小化、次帧再彻底隐藏到托盘。
    pub(super) fn step_minimized_startup(&mut self, ctx: &egui::Context) {
        if self.minimized_steps >= 2 || self.quitting {
            return;
        }
        match self.minimized_steps {
            0 => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                self.minimized_steps = 1;
            }
            _ => {
                if self.tray_available() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    self.window_hidden = true;
                    self.window_visible = false;
                    info!("app", "--minimized：已隐藏到托盘（保留 SSE 收消息）");
                } else {
                    warn!("app", "--minimized：托盘不可用，降级为最小化窗口");
                }
                self.minimized_steps = 2;
            }
        }
    }

    /// 深链/通知点击 → 打开协议会话 `c{n}`；未登录或会话尚未同步时挂 `pending_route`
    /// （`desktop/01` §3.4/§6.5：外部入口合并成 pending route 先进先出队列）。
    pub(super) fn open_conversation_route(&mut self, protocol_id: &str) {
        if !platform::deep_link::is_chat_conversation_id(protocol_id) {
            // 平台事件理论上已校验；防御性忽略并记日志（§6.4「非法参数忽略」）。
            warn!("platform", "忽略非法会话路由：{protocol_id:?}");
            return;
        }
        self.pending_route = Some(protocol_id.to_owned());
        self.pending_route_sync = false;
        if !self.authenticated() && !self.demo_mode {
            info!(
                "app",
                "未登录：挂起深链/通知路由 {protocol_id}（登录后打开）"
            );
            return;
        }
        self.consume_pending_route();
    }

    /// 消费 `pending_route`：会话已在快照里 → 切会话页并打开；否则请求一次结构同步。
    pub(super) fn consume_pending_route(&mut self) {
        let Some(protocol_id) = self.pending_route.clone() else {
            return;
        };
        // 真实模式要等登录后的会话快照；演示模式会话恒在内存（`--demo` 不登录）。
        if !self.authenticated() && !self.demo_mode {
            return;
        }
        let view_id = view::view_id(&protocol_id);
        if self
            .conversations
            .iter()
            .any(|conversation| conversation.id == view_id)
        {
            self.screen = Screen::Shell;
            self.nav = NavSection::Conversations;
            self.moment_edit = None;
            self.moment_delete_pending = None;
            self.select_conversation(view_id);
            self.pending_route = None;
            self.pending_route_sync = false;
            let now = self.frame_time;
            self.set_notice(format!("已打开会话 {protocol_id}（深链/通知）"), now);
            info!("app", "已消费 pending route：{protocol_id}");
            return;
        }
        if self.pending_route_sync {
            return;
        }
        self.pending_route_sync = true;
        info!(
            "app",
            "会话 {protocol_id} 尚未同步：已挂起路由并请求结构同步"
        );
        self.sync_from_server(self.frame_time, false);
    }

    /// H2：core NotificationHost 快照（host flags 如实传入；A2 activeId 仅 Shell+会话 Tab）。
    pub(super) fn notification_host_for_current_session(&self) -> NotificationHost {
        notification_host(
            self.authenticated(),
            self.ui_settings.notifications,
            self.notifications_ready,
            self.window_visible,
            notification_active_conversation_id(
                self.screen,
                self.nav,
                self.selected,
                &self.core_meta,
            ),
        )
    }

    /// H2：host 单调毫秒（egui `frame_time` 秒 → ms；gate 的节流/去重时钟）。
    pub(super) fn notification_time_ms(&self) -> u64 {
        notification_now_ms(self.frame_time)
    }

    fn notification_conversation_for_message(
        &self,
        message: &MessageRow,
    ) -> NotificationConversation {
        let view_id = view::view_id(&message.conversation_id);
        let unread = self
            .conversations
            .iter()
            .find(|conversation| conversation.id == view_id)
            .map_or(0, |conversation| conversation.unread);
        notification_conversation_for(self.core_meta.get(&view_id), unread)
    }

    /// H2：所有 CoreEvent::ReadUpdated 都过 gate；Windows 原生 toast 暂无按会话取消 API，
    /// Cancel 按设计 §8 允许忽略（gate 内 ReadUpdated 不清 dedupe，只按 read_seq 决定）。
    pub(super) fn dispatch_read_updated_notification(
        &mut self,
        conversation_id: String,
        read_seq: i64,
        peer: bool,
    ) {
        let host = self.notification_host_for_current_session();
        let action = self.notification_gate.dispatch(
            NotificationInput::ReadUpdated {
                conversation_id,
                read_seq,
                peer,
            },
            &host,
            self.notification_time_ms(),
        );
        if let NotificationAction::Cancel { conversation_id } = action {
            // 无 cancel API：仅文档化返回值；点开/已读本身由 host 现有路由处理。
            let _ = conversation_id;
        }
    }

    /// H2：按 core NotificationContent 弹原生 toast；title/body 完全来自 gate（不再 host 拼接）。
    pub(super) fn show_notification_content(
        &mut self,
        content: &NotificationContent,
        notice_prefix: &str,
    ) {
        let route = notification_toast_route(&content.conversation_id);
        match self
            .toast
            .show_for(Some(route), &content.title, &content.body)
        {
            Ok(()) => {}
            Err(error) => {
                // 失败降级（§5.5）：页内提示 + 任务栏闪烁；窗口隐藏时闪烁不可见，只留托盘
                // 未读 tooltip（`update_window_visibility` 维护），不为通知抢前台。
                let now = self.frame_time;
                let detail = match error {
                    ToastError::Busy => "通知过密，已降级为页内提示".to_owned(),
                    other => other.to_string(),
                };
                self.set_notice(format!("{notice_prefix}（{detail}）"), now);
                self.attention_request = true;
                warn!(
                    "app",
                    "原生通知降级（{notice_prefix}，内容仍在会话/页内）：{detail}"
                );
            }
        }
    }

    /// H2 新消息通知：host flags + 当前会话 + raw_title/muted/is_group → core NotificationGate
    /// `MessageAppended` → 只按 `Show` 的 NotificationContent 展示。seq>0 / sender SYSTEM /
    /// muted / 去重 / 1s·3每秒节流 / 文案与截断全部在 core；demo/quitting 仍为 host 前置。
    pub(super) fn maybe_notify(&mut self, message: &MessageRow) {
        if self.demo_mode || self.quitting {
            return;
        }
        let host = self.notification_host_for_current_session();
        let conversation = self.notification_conversation_for_message(message);
        let input = NotificationInput::MessageAppended {
            message: NotificationMessage::from(message),
            replay: false,
            conversation,
        };
        let action = self
            .notification_gate
            .dispatch(input, &host, self.notification_time_ms());
        if let NotificationAction::Show(content) = action {
            self.show_notification_content(&content, "新消息");
        }
    }
}

/// 建托盘（`cfg(windows)`）：失败按 `desktop/01` §2.4 降级为「关窗即退出」并记日志。
#[cfg(windows)]
pub(super) fn create_tray(sink: &PlatformEventSink) -> Option<Tray> {
    match Tray::new(Arc::clone(sink)) {
        Ok(tray) => {
            info!(
                "platform",
                "托盘图标已创建（显示/隐藏主窗口、退出 Pod；explorer 未就绪时可能延迟可见）"
            );
            Some(tray)
        }
        Err(error) => {
            warn!("platform", "托盘不可用（降级为关窗即退出）：{error}");
            None
        }
    }
}
