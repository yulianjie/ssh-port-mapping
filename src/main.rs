#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod icon;
mod tray;

use iced::widget::{
    button, checkbox, column, container, keyed, pick_list, row, rule, scrollable, text, text_input,
};
use iced::{
    Alignment, Color, Element, Fill, Length, Size, Subscription, Task, Theme, event, time, window,
};
use portweave::config::{
    AppConfig, DEFAULT_RECONNECT_ATTEMPTS, DEFAULT_RECONNECT_INTERVAL_SECS, ForwardKind,
    TunnelConfig, config_path,
};
use portweave::notification::{self, NotificationEvent};
use portweave::reconnect::{ReconnectTracker, RetryDecision};
use portweave::remote_port::{self, Inspection};
use portweave::ssh::{ProcessEvent, TunnelManager};
use portweave::ssh_config::{
    SshConfigImport, SshConnection, SshImportProgress, import_default_ssh_config_with_progress,
    resolve_connection,
};
use portweave::startup;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use uuid::Uuid;

const APP_NAME: &str = "PortWeave";
const MAX_LOG_LINES: usize = 500;

fn main() -> iced::Result {
    let (tray_handle, tray_error) = match tray::create() {
        Ok(handle) => (Some(handle), None),
        Err(error) => (None, Some(error)),
    };
    let tray_available = tray_handle.is_some();
    let _tray = tray_handle;
    iced::application(
        move || PortWeave::boot(tray_available, tray_error.clone()),
        PortWeave::update,
        PortWeave::view,
    )
    .title(APP_NAME)
    .theme(PortWeave::theme)
    .subscription(PortWeave::subscription)
    .window(window::Settings {
        icon: Some(icon::window_icon()),
        ..Default::default()
    })
    .window_size(Size::new(1120.0, 720.0))
    .centered()
    .exit_on_close_request(false)
    .run()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Tunnels,
    Logs,
    Settings,
    Editor,
    Import,
}

#[derive(Debug, Clone)]
enum Message {
    Navigate(Page),
    Tick,
    WindowEvent(window::Id, window::Event),
    Start(Uuid),
    Stop(Uuid),
    StartAll,
    StopAll,
    Edit(Uuid),
    RequestDelete(Uuid),
    ConfirmDelete(Uuid),
    CancelDelete,
    InspectRemotePort(Uuid),
    RemotePortInspected(Uuid, Uuid, Result<Inspection, String>),
    ConfirmRemoteClose(Uuid, Uuid),
    RemotePortClosed(Uuid, Uuid, Result<(), String>),
    CancelRemotePort(Uuid),
    ResumeAfterInspection(Uuid, Uuid),
    NewTunnel,
    ImportSshConfig,
    SshImportProgress(SshImportProgress),
    SshConfigImported(Result<SshConfigImport, String>),
    SelectImportedConnection(usize),
    ImportedConnectionResolved(usize, Result<SshConnection, String>),
    CancelImport,
    SaveTunnel,
    CancelEdit,
    DismissBanner,
    NameChanged(String),
    HostChanged(String),
    UserChanged(String),
    SshPortChanged(String),
    KindChanged(ForwardKind),
    BindAddressChanged(String),
    BindPortChanged(String),
    TargetHostChanged(String),
    TargetPortChanged(String),
    IdentityFileChanged(String),
    ProxyJumpChanged(String),
    AutostartChanged(bool),
    AutoReconnectChanged(bool),
    ReconnectAttemptsChanged(String),
    ReconnectIntervalChanged(String),
    MinimizeToTrayChanged(bool),
    StartMinimizedChanged(bool),
    TestNotification,
    LaunchAtLoginChanged(bool),
    Quit,
}

struct PortWeave {
    config: AppConfig,
    config_path: PathBuf,
    page: Page,
    form: TunnelForm,
    manager: TunnelManager,
    event_tx: Sender<ProcessEvent>,
    event_rx: Receiver<ProcessEvent>,
    notification_tx: Sender<NotificationEvent>,
    notification_rx: Receiver<NotificationEvent>,
    reconnect: ReconnectTracker,
    logs: VecDeque<String>,
    errors: HashMap<Uuid, String>,
    banner: Option<String>,
    window_id: Option<window::Id>,
    initial_window_event_seen: bool,
    tray_available: bool,
    launch_at_login_supported: bool,
    launch_at_login: bool,
    pending_delete: Option<Uuid>,
    imported_connections: BTreeMap<usize, ImportedHost>,
    import_source: Option<PathBuf>,
    importing: bool,
    resolving_import: Option<usize>,
    remote_conflicts: HashSet<Uuid>,
    remote_ports: HashMap<Uuid, RemotePortState>,
    latest_ssh_pids: HashMap<Uuid, u32>,
}

enum ImportedHost {
    Ready(SshConnection),
    Deferred(String),
}

#[derive(Debug, Clone)]
struct RemotePortState {
    token: Uuid,
    config: TunnelConfig,
    phase: RemotePortPhase,
}

#[derive(Debug, Clone)]
enum RemotePortPhase {
    Inspecting,
    Review(Inspection),
    Closing,
    Failed(String),
}

impl PortWeave {
    fn boot(tray_available: bool, tray_error: Option<String>) -> (Self, Task<Message>) {
        let (event_tx, event_rx) = mpsc::channel();
        let (notification_tx, notification_rx) = mpsc::channel();
        let (config, config_path, config_error) = match AppConfig::load() {
            Ok((config, path)) => (config, path, None),
            Err(error) => (
                AppConfig::default(),
                config_path().unwrap_or_else(|_| PathBuf::from("portweave-config.json")),
                Some(format!("无法加载已保存的配置：{error}")),
            ),
        };
        let banner = config_error.or_else(|| {
            tray_error.map(|error| format!("系统托盘不可用，关闭窗口将退出程序：{error}"))
        });
        let launch_at_login_supported = startup::is_supported();
        let (launch_at_login, startup_error) = match startup::is_enabled() {
            Ok(enabled) => (enabled, None),
            Err(error) => (false, Some(format!("无法读取开机启动状态：{error}"))),
        };
        let banner = banner.or(startup_error);
        let mut app = Self {
            config,
            config_path,
            page: Page::Tunnels,
            form: TunnelForm::default(),
            manager: TunnelManager::default(),
            event_tx,
            event_rx,
            notification_tx,
            notification_rx,
            reconnect: ReconnectTracker::default(),
            logs: VecDeque::new(),
            errors: HashMap::new(),
            banner,
            window_id: None,
            initial_window_event_seen: false,
            tray_available,
            launch_at_login_supported,
            launch_at_login,
            pending_delete: None,
            imported_connections: BTreeMap::new(),
            import_source: None,
            importing: false,
            resolving_import: None,
            remote_conflicts: HashSet::new(),
            remote_ports: HashMap::new(),
            latest_ssh_pids: HashMap::new(),
        };

        let autostart_ids: Vec<_> = app
            .config
            .tunnels
            .iter()
            .filter(|tunnel| tunnel.autostart)
            .map(|tunnel| tunnel.id)
            .collect();
        for id in autostart_ids {
            app.start_tunnel(id);
        }
        (app, Task::none())
    }

    fn theme(&self) -> Theme {
        Theme::TokyoNight
    }

    fn subscription(&self) -> Subscription<Message> {
        let ticks = time::every(Duration::from_millis(250)).map(|_| Message::Tick);
        let window_events = event::listen_with(|event, _status, id| match event {
            iced::Event::Window(event) => Some(Message::WindowEvent(id, event)),
            _ => None,
        });
        Subscription::batch([ticks, window_events])
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Navigate(page) => self.page = page,
            Message::Tick => return self.on_tick(),
            Message::WindowEvent(id, event) => {
                self.window_id = Some(id);
                if !self.initial_window_event_seen {
                    self.initial_window_event_seen = true;
                    if self.config.start_minimized {
                        return window::set_mode(id, window::Mode::Hidden);
                    }
                }
                if matches!(event, window::Event::CloseRequested) {
                    if self.config.minimize_to_tray && self.tray_available {
                        self.push_log("窗口已隐藏，PortWeave 仍在系统托盘中运行。");
                        return window::set_mode(id, window::Mode::Hidden);
                    }
                    return self.quit();
                }
            }
            Message::Start(id) => self.start_tunnel(id),
            Message::Stop(id) => self.stop_tunnel(id),
            Message::StartAll => {
                let ids: Vec<_> = self.config.tunnels.iter().map(|tunnel| tunnel.id).collect();
                for id in ids {
                    self.start_tunnel(id);
                }
            }
            Message::StopAll => {
                let ids: Vec<_> = self.config.tunnels.iter().map(|tunnel| tunnel.id).collect();
                for id in ids {
                    self.stop_tunnel(id);
                }
            }
            Message::Edit(id) => {
                if self.remote_port_closing(id) {
                    return Task::none();
                }
                self.remote_ports.remove(&id);
                if let Some(tunnel) = self.config.tunnels.iter().find(|item| item.id == id) {
                    self.form = TunnelForm::from_tunnel(tunnel);
                    self.page = Page::Editor;
                }
            }
            Message::RequestDelete(id) => {
                if !self.remote_port_closing(id) {
                    self.pending_delete = Some(id);
                }
            }
            Message::ConfirmDelete(id) => {
                if self.remote_port_closing(id) {
                    return Task::none();
                }
                self.stop_tunnel(id);
                let name = self
                    .config
                    .tunnels
                    .iter()
                    .find(|tunnel| tunnel.id == id)
                    .map(|tunnel| tunnel.name.clone())
                    .unwrap_or_else(|| "隧道".into());
                self.config.tunnels.retain(|tunnel| tunnel.id != id);
                self.errors.remove(&id);
                self.save_config();
                self.push_log(format!("已删除“{name}”。"));
                self.pending_delete = None;
            }
            Message::CancelDelete => self.pending_delete = None,
            Message::InspectRemotePort(id) => return self.inspect_remote_port(id),
            Message::RemotePortInspected(id, token, result) => {
                if !self.current_remote_operation(id, token) {
                    return Task::none();
                }
                if !matches!(self.remote_ports[&id].phase, RemotePortPhase::Inspecting) {
                    return Task::none();
                }
                let name = self.tunnel_name(id);
                let phase = match result {
                    Ok(inspection) => {
                        self.push_log(format!("[{name}] 远端端口检查完成；尚未关闭任何进程。"));
                        RemotePortPhase::Review(inspection)
                    }
                    Err(error) => {
                        self.push_log(format!("[{name}] 远端端口检查失败：{error}"));
                        RemotePortPhase::Failed(error)
                    }
                };
                if let Some(state) = self.remote_ports.get_mut(&id) {
                    state.phase = phase;
                }
            }
            Message::ConfirmRemoteClose(id, token) => return self.confirm_remote_close(id, token),
            Message::RemotePortClosed(id, token, result) => {
                if !self.current_remote_operation(id, token)
                    || !matches!(self.remote_ports[&id].phase, RemotePortPhase::Closing)
                {
                    return Task::none();
                }
                let name = self.tunnel_name(id);
                match result {
                    Ok(()) => {
                        let port = self.remote_ports[&id].config.bind_port;
                        self.remote_ports.remove(&id);
                        self.push_log(format!(
                            "[{name}] 经手动确认关闭远端转发会话，端口 {port} 已释放；正在重连。"
                        ));
                        self.start_tunnel(id);
                    }
                    Err(error) => {
                        self.push_log(format!("[{name}] 远端关闭未能确认完成：{error}"));
                        if let Some(state) = self.remote_ports.get_mut(&id) {
                            state.phase = RemotePortPhase::Failed(error);
                        }
                    }
                }
            }
            Message::CancelRemotePort(id) => {
                if !self.remote_port_closing(id) {
                    self.remote_ports.remove(&id);
                    self.push_log(format!(
                        "[{}] 已取消远端端口处理，未请求关闭进程；隧道保持停止。",
                        self.tunnel_name(id)
                    ));
                }
            }
            Message::ResumeAfterInspection(id, token) => {
                if self.current_remote_operation(id, token)
                    && matches!(&self.remote_ports[&id].phase,
                        RemotePortPhase::Review(inspection) if inspection.listeners.is_empty())
                {
                    self.remote_ports.remove(&id);
                    self.start_tunnel(id);
                }
            }
            Message::NewTunnel => {
                self.form = TunnelForm::default();
                self.page = Page::Editor;
            }
            Message::ImportSshConfig if !self.importing && self.resolving_import.is_none() => {
                self.importing = true;
                self.import_source = None;
                self.imported_connections.clear();
                self.page = Page::Import;
                return ssh_import_task();
            }
            Message::ImportSshConfig => {}
            Message::SshImportProgress(progress) => match progress {
                SshImportProgress::HostsFound {
                    config_path,
                    deferred,
                } => {
                    self.import_source = Some(config_path);
                    self.imported_connections.extend(
                        deferred
                            .into_iter()
                            .map(|(index, alias)| (index, ImportedHost::Deferred(alias))),
                    );
                }
                SshImportProgress::HostResolved(index, connection) => {
                    self.imported_connections
                        .insert(index, ImportedHost::Ready(connection));
                }
            },
            Message::SshConfigImported(result) => {
                self.importing = false;
                match result {
                    Ok(import) => {
                        let count = self.imported_connections.len();
                        let deferred = self
                            .imported_connections
                            .values()
                            .filter(|host| matches!(host, ImportedHost::Deferred(_)))
                            .count();
                        let mut summary = format!("在 OpenSSH 配置中找到 {count} 个连接。");
                        if deferred > 0 {
                            summary.push_str(&format!("其中 {deferred} 个会在选择时解析。"));
                        }
                        self.push_log(summary);
                        if !import.warnings.is_empty() {
                            let skipped = import.warnings.len();
                            self.banner = Some(format!(
                                "找到 {count} 个连接；另有 {skipped} 个 Host 别名无法解析。"
                            ));
                            for warning in import.warnings {
                                self.push_log(format!("[SSH 导入] 已跳过 {warning}"));
                            }
                        }
                    }
                    Err(error) => {
                        if self.page == Page::Import && self.imported_connections.is_empty() {
                            self.page = Page::Tunnels;
                        }
                        self.banner = Some(format!("无法导入 SSH 配置：{error}"));
                    }
                }
            }
            Message::SelectImportedConnection(index) if self.page == Page::Import => {
                match self.imported_connections.get(&index) {
                    Some(ImportedHost::Ready(connection)) => {
                        self.form = TunnelForm::from_ssh_connection(connection);
                        self.page = Page::Editor;
                    }
                    Some(ImportedHost::Deferred(alias)) if self.resolving_import.is_none() => {
                        if let Some(path) = self.import_source.clone() {
                            let alias = alias.clone();
                            self.resolving_import = Some(index);
                            self.banner = None;
                            return background_task(
                                move || resolve_connection(&path, &alias),
                                move |result| Message::ImportedConnectionResolved(index, result),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Message::SelectImportedConnection(_) => {}
            Message::ImportedConnectionResolved(index, result)
                if self.resolving_import == Some(index) =>
            {
                self.resolving_import = None;
                match result {
                    Ok(connection) => {
                        if self.page == Page::Import {
                            self.form = TunnelForm::from_ssh_connection(&connection);
                            self.page = Page::Editor;
                        }
                        self.imported_connections
                            .insert(index, ImportedHost::Ready(connection));
                    }
                    Err(error) => {
                        self.banner = Some(format!("无法解析所选 SSH 连接：{error}"));
                    }
                }
            }
            Message::ImportedConnectionResolved(_, _) => {}
            Message::CancelImport => self.page = Page::Tunnels,
            Message::SaveTunnel => self.save_tunnel(),
            Message::CancelEdit => {
                self.form = TunnelForm::default();
                self.page = Page::Tunnels;
            }
            Message::DismissBanner => self.banner = None,
            Message::NameChanged(value) => self.form.name = value,
            Message::HostChanged(value) => self.form.host = value,
            Message::UserChanged(value) => self.form.user = value,
            Message::SshPortChanged(value) => self.form.ssh_port = digits_only(value),
            Message::KindChanged(value) => self.form.kind = value,
            Message::BindAddressChanged(value) => self.form.bind_address = value,
            Message::BindPortChanged(value) => self.form.bind_port = digits_only(value),
            Message::TargetHostChanged(value) => self.form.target_host = value,
            Message::TargetPortChanged(value) => self.form.target_port = digits_only(value),
            Message::IdentityFileChanged(value) => self.form.identity_file = value,
            Message::ProxyJumpChanged(value) => self.form.proxy_jump = value,
            Message::AutostartChanged(value) => self.form.autostart = value,
            Message::AutoReconnectChanged(value) => self.form.auto_reconnect = value,
            Message::ReconnectAttemptsChanged(value) => {
                self.form.reconnect_attempts = digits_only(value)
            }
            Message::ReconnectIntervalChanged(value) => {
                self.form.reconnect_interval_secs = digits_only(value)
            }
            Message::MinimizeToTrayChanged(value) => {
                self.config.minimize_to_tray = value;
                self.save_config();
            }
            Message::StartMinimizedChanged(value) => {
                self.config.start_minimized = value;
                self.save_config();
            }
            Message::TestNotification => {
                match notification::show_failure(
                    "PortWeave 测试通知".into(),
                    "自动重连全部失败时，PortWeave 将强制发送 Windows 系统通知。".into(),
                    self.notification_tx.clone(),
                ) {
                    Ok(()) => self.push_log("已请求发送测试通知。"),
                    Err(error) => {
                        self.push_log(format!("测试通知发送失败：{error}"));
                        self.banner = Some(format!("测试通知发送失败：{error}"));
                    }
                }
            }
            Message::LaunchAtLoginChanged(value) => match startup::set_enabled(value) {
                Ok(()) => {
                    self.launch_at_login = value;
                    self.push_log(if value {
                        "已启用 Windows 登录时自动启动 PortWeave。"
                    } else {
                        "已关闭 Windows 登录时自动启动 PortWeave。"
                    });
                }
                Err(error) => self.banner = Some(error),
            },
            Message::Quit => return self.quit(),
        }
        Task::none()
    }

    fn on_tick(&mut self) -> Task<Message> {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                ProcessEvent::Output { id, pid, line } => {
                    if self.latest_ssh_pids.get(&id) == Some(&pid)
                        && self.config.tunnels.iter().any(|config| {
                            config.id == id
                                && config.kind == ForwardKind::Remote
                                && remote_port::is_forward_conflict(&line, config.bind_port)
                        })
                    {
                        self.remote_conflicts.insert(id);
                        self.reconnect.cancel(id);
                        self.errors
                            .insert(id, format!("{line}；自动重试已暂停，请检查远端端口。"));
                    }
                    let name = self.tunnel_name(id);
                    self.push_log(format!("[{name}] {line}"));
                }
            }
        }

        for exited in self.manager.poll_exited() {
            let failure = match exited.result {
                Ok(code) => format!("SSH 已退出，代码为 {code}"),
                Err(error) => format!("无法检查 SSH 进程：{error}"),
            };
            self.handle_disconnect(exited.id, exited.runtime, failure);
        }

        let now = Instant::now();
        for (id, attempt) in self.reconnect.take_due(now) {
            let should_retry = self
                .config
                .tunnels
                .iter()
                .any(|tunnel| tunnel.id == id && tunnel.auto_reconnect);
            if should_retry {
                self.start_tunnel_attempt(id, Some(attempt));
            }
        }

        while let Ok(event) = self.notification_rx.try_recv() {
            match event {
                NotificationEvent::Shown => self.push_log("已发送 Windows 系统通知。"),
                NotificationEvent::Failed(error) => self.report_notification_error(error),
            }
        }

        match tray::poll() {
            Some(tray::TrayAction::Show) => self.show_window(),
            Some(tray::TrayAction::Quit) => self.quit(),
            None => Task::none(),
        }
    }

    fn remote_port_closing(&self, id: Uuid) -> bool {
        self.remote_ports
            .get(&id)
            .is_some_and(|state| matches!(state.phase, RemotePortPhase::Closing))
    }

    fn current_remote_operation(&self, id: Uuid, token: Uuid) -> bool {
        self.remote_ports.get(&id).is_some_and(|state| {
            state.token == token
                && !self.manager.is_running(id)
                && self
                    .config
                    .tunnels
                    .iter()
                    .any(|config| config == &state.config)
        })
    }

    fn inspect_remote_port(&mut self, id: Uuid) -> Task<Message> {
        if self.manager.is_running(id) || self.remote_port_closing(id) {
            return Task::none();
        }
        let Some(config) = self
            .config
            .tunnels
            .iter()
            .find(|config| config.id == id && config.kind == ForwardKind::Remote)
            .cloned()
        else {
            return Task::none();
        };
        self.reconnect.cancel(id);
        self.latest_ssh_pids.remove(&id);
        self.pending_delete = None;
        let token = Uuid::new_v4();
        self.remote_ports.insert(
            id,
            RemotePortState {
                token,
                config: config.clone(),
                phase: RemotePortPhase::Inspecting,
            },
        );
        self.push_log(format!(
            "[{}] 正在检查远端端口 {}；仅检查，自动重试已暂停。",
            config.name, config.bind_port
        ));
        background_task(
            move || remote_port::inspect(&config),
            move |result| Message::RemotePortInspected(id, token, result),
        )
    }

    fn confirm_remote_close(&mut self, id: Uuid, token: Uuid) -> Task<Message> {
        if !self.current_remote_operation(id, token) {
            return Task::none();
        }
        let state = &self.remote_ports[&id];
        let RemotePortPhase::Review(inspection) = &state.phase else {
            return Task::none();
        };
        if !inspection.can_confirm(state.config.bind_port) {
            return Task::none();
        }
        let inspection = inspection.clone();
        let config = state.config.clone();
        self.remote_ports
            .get_mut(&id)
            .expect("已验证操作存在")
            .phase = RemotePortPhase::Closing;
        self.push_log(format!(
            "[{}] 用户已手动确认关闭远端 PID {}；正在重新核对占用。",
            config.name, inspection.processes[0].pid
        ));
        background_task(
            move || remote_port::terminate(&config, &inspection),
            move |result| Message::RemotePortClosed(id, token, result),
        )
    }

    fn start_tunnel(&mut self, id: Uuid) {
        if self.remote_ports.contains_key(&id) {
            return;
        }
        self.reconnect.cancel(id);
        self.remote_conflicts.remove(&id);
        self.start_tunnel_attempt(id, None);
    }

    fn start_tunnel_attempt(&mut self, id: Uuid, retry_attempt: Option<u16>) {
        if self.remote_ports.contains_key(&id) || self.remote_conflicts.contains(&id) {
            return;
        }
        let Some(config) = self
            .config
            .tunnels
            .iter()
            .find(|tunnel| tunnel.id == id)
            .cloned()
        else {
            return;
        };
        let name = config.name.clone();
        match self.manager.start(&config, self.event_tx.clone()) {
            Ok(pid) => {
                self.latest_ssh_pids.insert(id, pid);
                self.reconnect.mark_started(id, retry_attempt);
                self.errors.remove(&id);
                if let Some(attempt) = retry_attempt {
                    self.push_log(format!(
                        "[{name}] 第 {attempt}/{} 次自动重连已启动 SSH 进程 {pid}。",
                        config.reconnect_attempts
                    ));
                } else {
                    self.push_log(format!("[{name}] 已启动 SSH 进程 {pid}。"));
                }
            }
            Err(error) => {
                let failed_attempt = retry_attempt.unwrap_or(0);
                self.push_log(if let Some(attempt) = retry_attempt {
                    format!(
                        "[{name}] 第 {attempt}/{} 次自动重连启动失败：{error}",
                        config.reconnect_attempts
                    )
                } else {
                    format!("[{name}] 启动失败：{error}")
                });
                if config.auto_reconnect {
                    let decision = self.reconnect.after_start_failure(
                        id,
                        failed_attempt,
                        config.reconnect_attempts,
                        Duration::from_secs(u64::from(config.reconnect_interval_secs)),
                        Instant::now(),
                    );
                    self.apply_retry_decision(&config, error, decision);
                } else {
                    self.errors.insert(id, error.clone());
                    self.banner = Some(format!("无法启动“{name}”：{error}"));
                }
            }
        }
    }

    fn stop_tunnel(&mut self, id: Uuid) {
        if self.remote_port_closing(id) {
            return;
        }
        self.remote_ports.remove(&id);
        self.remote_conflicts.remove(&id);
        self.latest_ssh_pids.remove(&id);
        let name = self.tunnel_name(id);
        let was_reconnecting = self.reconnect.contains(id);
        self.reconnect.cancel(id);
        self.errors.remove(&id);
        match self.manager.stop(id) {
            Ok(true) => self.push_log(format!("[{name}] 已停止。")),
            Ok(false) if was_reconnecting => {
                self.push_log(format!("[{name}] 已取消自动重连。"));
            }
            Ok(false) => {}
            Err(error) => {
                self.banner = Some(error.clone());
                self.push_log(format!("[{name}] 停止失败：{error}"));
            }
        }
    }

    fn handle_disconnect(&mut self, id: Uuid, runtime: Duration, failure: String) {
        if self.remote_conflicts.contains(&id) {
            self.reconnect.cancel(id);
            return;
        }
        let Some(config) = self
            .config
            .tunnels
            .iter()
            .find(|tunnel| tunnel.id == id)
            .cloned()
        else {
            self.reconnect.cancel(id);
            return;
        };

        if config.auto_reconnect {
            let decision = self.reconnect.after_exit(
                id,
                config.reconnect_attempts,
                Duration::from_secs(u64::from(config.reconnect_interval_secs)),
                runtime,
                Instant::now(),
            );
            self.apply_retry_decision(&config, failure, decision);
        } else {
            self.errors.insert(id, failure.clone());
            self.push_log(format!("[{}] {failure}。", config.name));
        }
    }

    fn apply_retry_decision(
        &mut self,
        config: &TunnelConfig,
        failure: String,
        decision: RetryDecision,
    ) {
        match decision {
            RetryDecision::Scheduled { attempt, delay } => {
                let message = format!(
                    "{failure}；{} 秒后自动重连（{attempt}/{}）",
                    delay.as_secs(),
                    config.reconnect_attempts
                );
                self.errors.insert(config.id, message.clone());
                self.push_log(format!("[{}] {message}。", config.name));
            }
            RetryDecision::Exhausted { attempts } => {
                let message = format!("自动重连 {attempts} 次均失败：{failure}");
                self.errors.insert(config.id, message.clone());
                self.banner = Some(format!("“{}”{message}", config.name));
                self.push_log(format!("[{}] {message}", config.name));
                self.notify_retry_failure(&config.name, attempts, &failure);
            }
        }
    }

    fn notify_retry_failure(&mut self, name: &str, attempts: u16, failure: &str) {
        let title = format!("PortWeave：{name} 重连失败");
        let message = format!("已尝试 {attempts} 次。{failure}");
        if let Err(error) = notification::show_failure(title, message, self.notification_tx.clone())
        {
            self.report_notification_error(error);
        }
    }

    fn report_notification_error(&mut self, error: String) {
        let notification_error = format!("系统通知发送失败：{error}");
        self.push_log(&notification_error);
        self.banner = Some(match self.banner.take() {
            Some(existing) => format!("{existing}；{notification_error}"),
            None => notification_error,
        });
    }

    fn save_tunnel(&mut self) {
        match self.form.to_tunnel() {
            Ok(tunnel) => {
                let id = tunnel.id;
                if self.remote_port_closing(id) {
                    self.form.error = Some("正在关闭远端会话，请等待完成后再编辑。".into());
                    return;
                }
                self.remote_ports.remove(&id);
                self.remote_conflicts.remove(&id);
                self.latest_ssh_pids.remove(&id);
                if self.manager.is_running(id) || self.reconnect.contains(id) {
                    self.stop_tunnel(id);
                    self.push_log(format!("[{}] 配置已更改，因此已停止。", tunnel.name));
                }
                if let Some(existing) = self
                    .config
                    .tunnels
                    .iter_mut()
                    .find(|item| item.id == tunnel.id)
                {
                    *existing = tunnel;
                } else {
                    self.config.tunnels.push(tunnel);
                }
                self.save_config();
                self.form = TunnelForm::default();
                self.errors.remove(&id);
                self.page = Page::Tunnels;
            }
            Err(error) => self.form.error = Some(error),
        }
    }

    fn save_config(&mut self) {
        if let Err(error) = self.config.save(&self.config_path) {
            self.banner = Some(format!("无法保存配置：{error}"));
        }
    }

    fn push_log(&mut self, line: impl Into<String>) {
        if self.logs.len() == MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line.into());
    }

    fn tunnel_name(&self, id: Uuid) -> String {
        self.config
            .tunnels
            .iter()
            .find(|tunnel| tunnel.id == id)
            .map(|tunnel| tunnel.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    fn show_window(&self) -> Task<Message> {
        self.window_id.map_or_else(Task::none, |id| {
            Task::batch([
                window::set_mode(id, window::Mode::Windowed),
                window::gain_focus(id),
            ])
        })
    }

    fn quit(&mut self) -> Task<Message> {
        self.manager.stop_all();
        iced::exit()
    }

    fn view(&self) -> Element<'_, Message> {
        let sidebar = self.sidebar();
        let body = match self.page {
            Page::Tunnels => self.tunnels_page(),
            Page::Logs => self.logs_page(),
            Page::Settings => self.settings_page(),
            Page::Editor => self.editor_page(),
            Page::Import => self.import_page(),
        };

        let mut content = column![body].width(Fill).height(Fill);
        if let Some(message) = self.banner.as_deref() {
            let banner = container(
                row![
                    text(message).size(13).width(Fill),
                    button("关闭")
                        .style(button::text)
                        .on_press(Message::DismissBanner)
                ]
                .align_y(Alignment::Center),
            )
            .style(container::dark)
            .padding([10, 16]);
            content = column![banner, content];
        }

        row![sidebar, content].width(Fill).height(Fill).into()
    }

    fn sidebar(&self) -> Element<'_, Message> {
        let brand = column![
            text("PORTWEAVE").size(20),
            text("SSH 隧道管理器")
                .size(12)
                .color(Color::from_rgb8(148, 163, 184))
        ]
        .spacing(3);

        let navigation = column![
            nav_button("隧道", Page::Tunnels, self.page),
            nav_button("活动日志", Page::Logs, self.page),
            nav_button("设置", Page::Settings, self.page),
        ]
        .spacing(8);

        let status = column![
            text(format!("{} 个正在运行", self.manager.running_count()))
                .size(13)
                .color(Color::from_rgb8(74, 222, 128)),
            text(format!("{} 个已配置", self.config.tunnels.len()))
                .size(12)
                .color(Color::from_rgb8(148, 163, 184)),
        ]
        .spacing(4);

        container(
            column![
                brand,
                rule::horizontal(1),
                navigation,
                container(status).height(Fill)
            ]
            .spacing(22)
            .height(Fill),
        )
        .width(Length::Fixed(224.0))
        .height(Fill)
        .padding(24)
        .style(container::dark)
        .into()
    }

    fn page_header<'a>(&self, title: &'a str, subtitle: &'a str) -> Element<'a, Message> {
        column![
            text(title).size(30),
            text(subtitle)
                .size(14)
                .color(Color::from_rgb8(148, 163, 184))
        ]
        .spacing(5)
        .into()
    }

    fn tunnels_page(&self) -> Element<'_, Message> {
        let controls = row![
            self.page_header("SSH 隧道", "使用系统 OpenSSH 管理安全的端口转发"),
            row![
                button("全部启动")
                    .style(button::secondary)
                    .on_press(Message::StartAll),
                button("全部停止")
                    .style(button::secondary)
                    .on_press(Message::StopAll),
                if self.resolving_import.is_some() {
                    button("正在解析所选 SSH 连接…").style(button::secondary)
                } else if self.importing {
                    button("正在导入 SSH 配置…").style(button::secondary)
                } else {
                    button("导入 SSH 配置")
                        .style(button::secondary)
                        .on_press(Message::ImportSshConfig)
                },
                button("+ 新建隧道")
                    .style(button::primary)
                    .on_press(Message::NewTunnel),
            ]
            .spacing(10)
            .align_y(Alignment::Center)
        ]
        .align_y(Alignment::Center)
        .spacing(20);

        let list: Element<'_, Message> = if self.config.tunnels.is_empty() {
            container(
                column![
                    text("还没有隧道").size(22),
                    text("填写少量字段即可创建远程或本地端口转发。")
                        .color(Color::from_rgb8(148, 163, 184)),
                    button("创建第一个隧道")
                        .style(button::primary)
                        .on_press(Message::NewTunnel)
                ]
                .spacing(12)
                .align_x(Alignment::Center),
            )
            .center_x(Fill)
            .center_y(Fill)
            .height(Fill)
            .style(container::rounded_box)
            .into()
        } else {
            let mut cards = column![].spacing(12);
            for tunnel in &self.config.tunnels {
                cards = cards.push(self.tunnel_card(tunnel));
            }
            scrollable(cards).height(Fill).into()
        };

        container(column![controls, list].spacing(24))
            .padding(30)
            .width(Fill)
            .height(Fill)
            .into()
    }

    fn tunnel_card<'a>(&'a self, tunnel: &'a TunnelConfig) -> Element<'a, Message> {
        let running = self.manager.is_running(tunnel.id);
        let pending_retry = self.reconnect.pending(tunnel.id);
        let (status, status_color) = if let Some(state) = self.remote_ports.get(&tunnel.id) {
            (
                match state.phase {
                    RemotePortPhase::Inspecting => "正在检查远端端口 · 自动重试已暂停",
                    RemotePortPhase::Closing => "正在核对并关闭远端会话",
                    _ => "远端端口待处理 · 自动重试已暂停",
                }
                .into(),
                Color::from_rgb8(250, 204, 21),
            )
        } else if let Some(retry) = pending_retry {
            let remaining = retry
                .due_at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .div_ceil(1_000)
                .max(1);
            (
                format!(
                    "等待自动重连 · {remaining} 秒 · {}/{}",
                    retry.attempt, tunnel.reconnect_attempts
                ),
                Color::from_rgb8(250, 204, 21),
            )
        } else if running {
            let recovery = self
                .reconnect
                .active_attempt(tunnel.id)
                .map(|attempt| format!(" · 第 {attempt} 次重连已启动"))
                .unwrap_or_default();
            (
                format!(
                    "运行中 · PID {}{recovery}",
                    self.manager.pid(tunnel.id).unwrap_or_default(),
                ),
                Color::from_rgb8(74, 222, 128),
            )
        } else if self.errors.contains_key(&tunnel.id) {
            ("需要处理".into(), Color::from_rgb8(248, 113, 113))
        } else {
            ("已停止".into(), Color::from_rgb8(148, 163, 184))
        };

        let action = if self.remote_ports.contains_key(&tunnel.id) {
            button("处理中").style(button::secondary)
        } else if running {
            button("停止")
                .style(button::danger)
                .on_press(Message::Stop(tunnel.id))
        } else if pending_retry.is_some() {
            button("取消重试")
                .style(button::danger)
                .on_press(Message::Stop(tunnel.id))
        } else {
            button("启动")
                .style(button::primary)
                .on_press(Message::Start(tunnel.id))
        };

        let mut actions = row![action].spacing(10).align_y(Alignment::Center);
        if self.remote_port_closing(tunnel.id) {
            // Confirmed close is already in flight; do not allow editing its destination.
        } else if self.pending_delete == Some(tunnel.id) {
            actions = actions
                .push(
                    button("确认删除")
                        .style(button::danger)
                        .on_press(Message::ConfirmDelete(tunnel.id)),
                )
                .push(
                    button("取消")
                        .style(button::text)
                        .on_press(Message::CancelDelete),
                );
        } else {
            actions = actions
                .push(
                    button("编辑")
                        .style(button::secondary)
                        .on_press(Message::Edit(tunnel.id)),
                )
                .push(
                    button("删除")
                        .style(button::text)
                        .on_press(Message::RequestDelete(tunnel.id)),
                );
        }

        let top = row![
            column![
                text(&tunnel.name).size(19),
                text(status).size(11).color(status_color)
            ]
            .spacing(5)
            .width(Fill),
            actions,
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        let destination = tunnel.destination();
        let mapping = tunnel.mapping();
        let jump = tunnel.proxy_jump.as_deref().unwrap_or("直连");
        let automation = if tunnel.auto_reconnect {
            format!(
                "启动：{} · 重连：{} 次 / {} 秒起递增",
                if tunnel.autostart { "开" } else { "关" },
                tunnel.reconnect_attempts,
                tunnel.reconnect_interval_secs
            )
        } else {
            format!(
                "启动：{} · 重连：关",
                if tunnel.autostart { "开" } else { "关" }
            )
        };
        let details = row![
            detail("服务器", destination),
            detail("连接方式", jump),
            detail("模式", tunnel.kind.label()),
            detail("端口映射", mapping),
            detail("自动化", automation),
        ]
        .spacing(30);

        let mut body = column![top, rule::horizontal(1), details].spacing(14);
        if let Some(error) = self.errors.get(&tunnel.id) {
            body = body.push(text(error).size(12).color(Color::from_rgb8(248, 113, 113)));
        }
        if let Some(state) = self.remote_ports.get(&tunnel.id) {
            body = body.push(self.remote_port_panel(tunnel, state));
        } else if !running && tunnel.kind == ForwardKind::Remote {
            body = body.push(
                button("检查远端端口")
                    .style(button::secondary)
                    .on_press(Message::InspectRemotePort(tunnel.id)),
            );
        }

        container(body)
            .padding(18)
            .width(Fill)
            .style(container::rounded_box)
            .into()
    }

    fn remote_port_panel<'a>(
        &'a self,
        tunnel: &'a TunnelConfig,
        state: &'a RemotePortState,
    ) -> Element<'a, Message> {
        let mut body = column![
            text(format!(
                "远端端口检查 · {} · 端口 {}",
                tunnel.destination(),
                tunnel.bind_port
            ))
            .size(16),
        ]
        .spacing(10);
        match &state.phase {
            RemotePortPhase::Inspecting => {
                body = body
                    .push(text("正在读取监听与进程信息，不会关闭任何进程…").size(13))
                    .push(
                        button("取消检查")
                            .style(button::secondary)
                            .on_press(Message::CancelRemotePort(tunnel.id)),
                    );
            }
            RemotePortPhase::Closing => {
                body = body.push(text(
                    "已收到本次手动确认。正在重新核对进程身份并正常终止；完成后自动重连原端口。",
                ));
            }
            RemotePortPhase::Failed(error) => {
                body = body
                    .push(text(error).size(13).color(Color::from_rgb8(248, 113, 113)))
                    .push(text("不会自动重复关闭进程。请重新检查，取得新结果后再次确认。").size(12))
                    .push(
                        row![
                            button("重新检查")
                                .style(button::secondary)
                                .on_press(Message::InspectRemotePort(tunnel.id)),
                            button("取消")
                                .style(button::text)
                                .on_press(Message::CancelRemotePort(tunnel.id)),
                        ]
                        .spacing(10),
                    );
            }
            RemotePortPhase::Review(inspection) => {
                if inspection.listeners.is_empty() {
                    body = body.push(text("当前端口没有监听，无需关闭进程。")).push(
                        button("直接重连")
                            .style(button::primary)
                            .on_press(Message::ResumeAfterInspection(tunnel.id, state.token)),
                    );
                } else {
                    for listener in &inspection.listeners {
                        body = body.push(
                            text(format!("监听：{}:{}", listener.address, listener.port)).size(13),
                        );
                    }
                    for process in &inspection.processes {
                        body = body
                            .push(
                                text(format!(
                                    "进程：{} · PID {} · UID {}",
                                    process.comm, process.pid, process.uid
                                ))
                                .size(14),
                            )
                            .push(text(format!("程序：{}", process.exe)).size(12))
                            .push(text(format!("启动时间（UTC）：{}", process.started)).size(12))
                            .push(
                                text(format!(
                                    "此端口连接数：{}，其中待关闭连接：{}",
                                    process.connections, process.close_wait
                                ))
                                .size(12),
                            );
                    }
                    for blocker in &inspection.blockers {
                        body =
                            body.push(text(blocker).size(13).color(Color::from_rgb8(250, 204, 21)));
                    }
                    if inspection.can_confirm(tunnel.bind_port) {
                        body = body.push(text("请确认这是可以中断的旧会话。程序无法仅凭占用信息判断是否失效；关闭会中断该 SSH 会话的全部转发连接。").size(13))
                            .push(button("确认关闭并重连").style(button::danger)
                                .on_press(Message::ConfirmRemoteClose(tunnel.id, state.token)));
                    }
                }
                body = body.push(
                    row![
                        button("重新检查")
                            .style(button::secondary)
                            .on_press(Message::InspectRemotePort(tunnel.id)),
                        button("取消，保持停止")
                            .style(button::text)
                            .on_press(Message::CancelRemotePort(tunnel.id)),
                    ]
                    .spacing(10),
                );
            }
        }
        container(body)
            .padding(16)
            .width(Fill)
            .style(container::dark)
            .into()
    }

    fn editor_page(&self) -> Element<'_, Message> {
        let title = if self.form.editing.is_some() {
            "编辑隧道"
        } else {
            "新建隧道"
        };
        let subtitle = match self.form.kind {
            ForwardKind::Remote => "将本地服务暴露到远程 SSH 服务器",
            ForwardKind::Local => "通过本地监听端口访问远程服务",
        };

        let connection = section(
            "SSH 连接",
            column![
                field(
                    "名称",
                    text_input("例如：example-remote", &self.form.name)
                        .on_input(Message::NameChanged)
                ),
                row![
                    field(
                        "服务器",
                        text_input("203.0.113.10", &self.form.host).on_input(Message::HostChanged)
                    ),
                    field(
                        "用户名",
                        text_input("developer", &self.form.user).on_input(Message::UserChanged)
                    ),
                    field(
                        "SSH 端口",
                        text_input("2222", &self.form.ssh_port)
                            .on_input(Message::SshPortChanged)
                            .width(Length::Fixed(150.0))
                    ),
                ]
                .spacing(12),
                field(
                    "私钥文件（可选）",
                    text_input("C:\\Users\\you\\.ssh\\id_ed25519", &self.form.identity_file,)
                        .on_input(Message::IdentityFileChanged)
                ),
                field(
                    "跳板机（可选）",
                    text_input(
                        "bastion 或 bastion,ops@edge.example:2222",
                        &self.form.proxy_jump,
                    )
                    .on_input(Message::ProxyJumpChanged)
                ),
                text("导入的 Host 别名会继续使用 ~/.ssh/config 中的匹配选项；跳板机链使用 OpenSSH ProxyJump 语法。")
                    .size(12)
                    .color(Color::from_rgb8(148, 163, 184)),
            ]
            .spacing(14),
        );

        let mapping = section(
            "端口映射",
            column![
                column![
                    text("方向").size(12).color(Color::from_rgb8(148, 163, 184)),
                    pick_list(ForwardKind::ALL, Some(self.form.kind), Message::KindChanged)
                        .width(Fill)
                ]
                .spacing(6),
                row![
                    field(
                        "监听地址",
                        text_input("127.0.0.1", &self.form.bind_address)
                            .on_input(Message::BindAddressChanged)
                    ),
                    field(
                        "监听端口",
                        text_input("7897", &self.form.bind_port).on_input(Message::BindPortChanged)
                    ),
                    text("→").size(22),
                    field(
                        "目标地址",
                        text_input("127.0.0.1", &self.form.target_host)
                            .on_input(Message::TargetHostChanged)
                    ),
                    field(
                        "目标端口",
                        text_input("7897", &self.form.target_port)
                            .on_input(Message::TargetPortChanged)
                    ),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
                checkbox(self.form.autostart)
                    .label("PortWeave 启动时自动启动此隧道")
                    .on_toggle(Message::AutostartChanged),
            ]
            .spacing(14),
        );

        let recovery = section(
            "断线恢复",
            column![
                checkbox(self.form.auto_reconnect)
                    .label("SSH 异常退出或启动失败后自动重连")
                    .on_toggle(Message::AutoReconnectChanged),
                row![
                    field(
                        "最大重试次数",
                        text_input("10", &self.form.reconnect_attempts)
                            .on_input(Message::ReconnectAttemptsChanged)
                    ),
                    field(
                        "初始重试间隔（秒）",
                        text_input("5", &self.form.reconnect_interval_secs)
                            .on_input(Message::ReconnectIntervalChanged)
                    ),
                ]
                .spacing(12),
                text("第 1 次按初始间隔等待，之后每次翻倍，单次最长 5 分钟；手动停止会取消重试。连接稳定运行 30 秒后会重置次数。")
                    .size(12)
                    .color(Color::from_rgb8(148, 163, 184)),
            ]
            .spacing(14),
        );

        let mut form = column![
            self.page_header(title, subtitle),
            connection,
            mapping,
            recovery
        ]
        .spacing(18);
        if let Some(error) = self.form.error.as_deref() {
            form = form.push(text(error).size(13).color(Color::from_rgb8(248, 113, 113)));
        }
        form = form.push(
            row![
                button("取消")
                    .style(button::secondary)
                    .on_press(Message::CancelEdit),
                button("保存隧道")
                    .style(button::primary)
                    .on_press(Message::SaveTunnel),
            ]
            .spacing(10),
        );

        scrollable(container(form).padding(30).max_width(900)).into()
    }

    fn import_page(&self) -> Element<'_, Message> {
        let source = self
            .import_source
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "~/.ssh/config".into());
        let subtitle = if !self.importing {
            "选择一个具体的 Host 别名，然后补充端口映射"
        } else if self.import_source.is_none() {
            "正在读取 SSH 配置…"
        } else {
            "正在解析 SSH 配置，已显示的连接可以使用。"
        };
        let header = row![
            self.page_header("导入 SSH 连接", subtitle),
            button("返回")
                .style(button::secondary)
                .on_press(Message::CancelImport),
        ]
        .spacing(20)
        .align_y(Alignment::Center);

        let mut connections = keyed::Column::new().spacing(12);
        let hosts = self.imported_connections.iter();
        let ready = hosts
            .clone()
            .filter(|(_, host)| matches!(host, ImportedHost::Ready(_)));
        let deferred = hosts.filter(|(_, host)| matches!(host, ImportedHost::Deferred(_)));
        for (&index, host) in ready.chain(deferred) {
            let (details, label, enabled) = match host {
                ImportedHost::Ready(connection) => {
                    let route = connection
                        .proxy_jump
                        .as_deref()
                        .map(|jump| format!("通过 {jump}"))
                        .unwrap_or_else(|| "直接连接".into());
                    (
                        column![
                            text(&connection.alias).size(18),
                            text(connection.destination())
                                .size(13)
                                .color(Color::from_rgb8(148, 163, 184)),
                            text(route).size(12).color(Color::from_rgb8(148, 163, 184)),
                        ],
                        "使用此连接",
                        true,
                    )
                }
                ImportedHost::Deferred(alias) => (
                    column![text(alias).size(18)],
                    if self.resolving_import == Some(index) {
                        "正在解析…"
                    } else {
                        "解析并使用"
                    },
                    self.resolving_import.is_none(),
                ),
            };
            connections = connections.push(
                index,
                container(
                    row![
                        details.spacing(5).width(Fill),
                        button(label).style(button::primary).on_press_maybe(
                            enabled.then_some(Message::SelectImportedConnection(index))
                        ),
                    ]
                    .align_y(Alignment::Center),
                )
                .padding(16)
                .width(Fill)
                .style(container::rounded_box),
            );
        }

        let connections = column![
            text(format!("来源：{source}"))
                .size(12)
                .color(Color::from_rgb8(148, 163, 184)),
            connections
        ]
        .spacing(12);
        container(column![header, scrollable(connections).height(Fill)].spacing(24))
            .padding(30)
            .width(Fill)
            .height(Fill)
            .into()
    }

    fn logs_page(&self) -> Element<'_, Message> {
        let mut lines = column![].spacing(8);
        if self.logs.is_empty() {
            lines =
                lines.push(text("隧道活动将显示在这里。").color(Color::from_rgb8(148, 163, 184)));
        } else {
            for line in self.logs.iter().rev() {
                lines = lines.push(text(line).size(13));
            }
        }
        container(
            column![
                self.page_header("活动日志", "本次会话最近的 500 条事件"),
                container(scrollable(lines).height(Fill))
                    .padding(18)
                    .height(Fill)
                    .width(Fill)
                    .style(container::rounded_box)
            ]
            .spacing(24),
        )
        .padding(30)
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn settings_page(&self) -> Element<'_, Message> {
        let launch_checkbox =
            checkbox(self.launch_at_login).label("登录 Windows 时自动启动 PortWeave");
        let launch_checkbox = if self.launch_at_login_supported {
            launch_checkbox.on_toggle(Message::LaunchAtLoginChanged)
        } else {
            launch_checkbox
        };
        let minimize_checkbox =
            checkbox(self.config.minimize_to_tray).label("关闭窗口后继续运行隧道");
        let minimize_checkbox = if self.tray_available {
            minimize_checkbox.on_toggle(Message::MinimizeToTrayChanged)
        } else {
            minimize_checkbox
        };
        let start_hidden_checkbox = checkbox(self.config.start_minimized).label("启动时隐藏窗口");
        let start_hidden_checkbox = if self.tray_available {
            start_hidden_checkbox.on_toggle(Message::StartMinimizedChanged)
        } else {
            start_hidden_checkbox
        };
        let failure_notification = row![
            text("自动重连全部失败后始终发送 Windows 系统通知").width(Fill),
            button("发送测试通知")
                .style(button::secondary)
                .on_press(Message::TestNotification),
        ]
        .spacing(12)
        .align_y(Alignment::Center);

        let behavior = section(
            "应用行为",
            column![
                launch_checkbox,
                minimize_checkbox,
                start_hidden_checkbox,
                failure_notification,
                text(if self.launch_at_login_supported {
                    "开机启动仅对当前 Windows 用户生效；移动程序后请重新关闭再开启此选项。"
                } else {
                    "当前系统尚不支持开机启动设置。"
                })
                .size(12)
                .color(Color::from_rgb8(148, 163, 184)),
                text(if self.tray_available {
                    "系统托盘已就绪。"
                } else {
                    "此系统不支持托盘集成。"
                })
                .size(12)
                .color(Color::from_rgb8(148, 163, 184)),
            ]
            .spacing(14),
        );

        let storage = section(
            "本地数据",
            column![
                text("配置文件")
                    .size(12)
                    .color(Color::from_rgb8(148, 163, 184)),
                text(self.config_path.display().to_string()).size(13),
                text("不会存储密码或私钥内容。身份验证由 OpenSSH、您的密钥文件和 ssh-agent 处理。")
                    .size(13)
                    .color(Color::from_rgb8(148, 163, 184)),
            ]
            .spacing(8),
        );

        let about = section(
            "关于",
            column![
                text(format!("PortWeave {}", env!("CARGO_PKG_VERSION"))).size(16),
                text("Iced 0.14 · tiny-skia 渲染器 · 系统 OpenSSH")
                    .size(13)
                    .color(Color::from_rgb8(148, 163, 184)),
                button("退出 PortWeave")
                    .style(button::danger)
                    .on_press(Message::Quit),
            ]
            .spacing(10),
        );

        scrollable(
            container(
                column![
                    self.page_header("设置", "轻量设计，默认保护隐私"),
                    behavior,
                    storage,
                    about
                ]
                .spacing(18),
            )
            .padding(30)
            .max_width(900),
        )
        .into()
    }
}

#[derive(Debug, Clone)]
struct TunnelForm {
    editing: Option<Uuid>,
    name: String,
    host: String,
    user: String,
    ssh_port: String,
    kind: ForwardKind,
    bind_address: String,
    bind_port: String,
    target_host: String,
    target_port: String,
    identity_file: String,
    proxy_jump: String,
    autostart: bool,
    auto_reconnect: bool,
    reconnect_attempts: String,
    reconnect_interval_secs: String,
    error: Option<String>,
}

impl Default for TunnelForm {
    fn default() -> Self {
        Self {
            editing: None,
            name: String::new(),
            host: String::new(),
            user: String::new(),
            ssh_port: "22".into(),
            kind: ForwardKind::Remote,
            bind_address: "127.0.0.1".into(),
            bind_port: String::new(),
            target_host: "127.0.0.1".into(),
            target_port: String::new(),
            identity_file: String::new(),
            proxy_jump: String::new(),
            autostart: false,
            auto_reconnect: true,
            reconnect_attempts: DEFAULT_RECONNECT_ATTEMPTS.to_string(),
            reconnect_interval_secs: DEFAULT_RECONNECT_INTERVAL_SECS.to_string(),
            error: None,
        }
    }
}

impl TunnelForm {
    fn from_tunnel(tunnel: &TunnelConfig) -> Self {
        Self {
            editing: Some(tunnel.id),
            name: tunnel.name.clone(),
            host: tunnel.host.clone(),
            user: tunnel.user.clone(),
            ssh_port: tunnel.ssh_port.to_string(),
            kind: tunnel.kind,
            bind_address: tunnel.bind_address.clone(),
            bind_port: tunnel.bind_port.to_string(),
            target_host: tunnel.target_host.clone(),
            target_port: tunnel.target_port.to_string(),
            identity_file: tunnel
                .identity_file
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            proxy_jump: tunnel.proxy_jump.clone().unwrap_or_default(),
            autostart: tunnel.autostart,
            auto_reconnect: tunnel.auto_reconnect,
            reconnect_attempts: tunnel.reconnect_attempts.to_string(),
            reconnect_interval_secs: tunnel.reconnect_interval_secs.to_string(),
            error: None,
        }
    }

    fn from_ssh_connection(connection: &SshConnection) -> Self {
        Self {
            name: connection.alias.clone(),
            host: connection.alias.clone(),
            user: connection.user.clone(),
            ssh_port: connection.port.to_string(),
            proxy_jump: connection.proxy_jump.clone().unwrap_or_default(),
            ..Self::default()
        }
    }

    fn to_tunnel(&self) -> Result<TunnelConfig, String> {
        let parse_port = |label: &str, value: &str| {
            value
                .parse::<u16>()
                .ok()
                .filter(|port| *port > 0)
                .ok_or_else(|| format!("{label}必须介于 1 到 65535 之间"))
        };
        let identity_file = (!self.identity_file.trim().is_empty())
            .then(|| PathBuf::from(self.identity_file.trim()));
        let proxy_jump =
            (!self.proxy_jump.trim().is_empty()).then(|| self.proxy_jump.trim().to_string());
        let (reconnect_attempts, reconnect_interval_secs) = if self.auto_reconnect {
            (
                self.reconnect_attempts
                    .parse::<u16>()
                    .map_err(|_| "请输入有效的重试次数".to_string())?,
                self.reconnect_interval_secs
                    .parse::<u16>()
                    .map_err(|_| "请输入有效的初始重试间隔".to_string())?,
            )
        } else {
            (
                self.reconnect_attempts
                    .parse::<u16>()
                    .unwrap_or(DEFAULT_RECONNECT_ATTEMPTS),
                self.reconnect_interval_secs
                    .parse::<u16>()
                    .unwrap_or(DEFAULT_RECONNECT_INTERVAL_SECS),
            )
        };
        let tunnel = TunnelConfig {
            id: self.editing.unwrap_or_else(Uuid::new_v4),
            name: self.name.trim().into(),
            host: self.host.trim().into(),
            user: self.user.trim().into(),
            ssh_port: parse_port("SSH 端口", &self.ssh_port)?,
            kind: self.kind,
            bind_address: self.bind_address.trim().into(),
            bind_port: parse_port("监听端口", &self.bind_port)?,
            target_host: self.target_host.trim().into(),
            target_port: parse_port("目标端口", &self.target_port)?,
            identity_file,
            proxy_jump,
            autostart: self.autostart,
            auto_reconnect: self.auto_reconnect,
            reconnect_attempts,
            reconnect_interval_secs,
        };
        tunnel.validate()?;
        Ok(tunnel)
    }
}

fn digits_only(value: String) -> String {
    value.chars().filter(char::is_ascii_digit).collect()
}

fn nav_button(label: &str, page: Page, current: Page) -> Element<'_, Message> {
    let style = if page == current {
        button::primary
    } else {
        button::text
    };
    button(text(label).width(Fill))
        .width(Fill)
        .padding([10, 12])
        .style(style)
        .on_press(Message::Navigate(page))
        .into()
}

fn background_task<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
    done: impl FnOnce(Result<T, String>) -> Message + Send + 'static,
) -> Task<Message> {
    Task::perform(async move { start_background_work(work).await }, done)
}

fn start_background_work<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> impl Future<Output = Result<T, String>> {
    let (tx, rx) = iced::futures::channel::oneshot::channel();
    let started = std::thread::Builder::new().spawn(move || {
        let _ = tx.send(work());
    });
    async move {
        started.map_err(|error| format!("无法启动后台任务：{error}"))?;
        rx.await
            .unwrap_or_else(|_| Err("后台任务异常结束，请重试".into()))
    }
}

fn ssh_import_task() -> Task<Message> {
    use iced::futures::{StreamExt, channel::mpsc, stream};

    let (tx, rx) = mpsc::unbounded();
    let result = start_background_work(move || {
        import_default_ssh_config_with_progress(move |progress| {
            let _ = tx.unbounded_send(progress);
        })
    });
    // Deliver the completed import after every progress message.
    Task::stream(
        rx.map(Message::SshImportProgress)
            .chain(stream::once(async {
                Message::SshConfigImported(result.await)
            })),
    )
}

fn detail<'a>(
    label: &'a str,
    value: impl iced::widget::text::IntoFragment<'a>,
) -> Element<'a, Message> {
    column![
        text(label).size(10).color(Color::from_rgb8(148, 163, 184)),
        text(value).size(13)
    ]
    .spacing(4)
    .into()
}

fn section<'a>(title: &'a str, body: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(column![text(title).size(17), body.into()].spacing(14))
        .padding(18)
        .width(Fill)
        .style(container::rounded_box)
        .into()
}

fn field<'a>(label: &'a str, input: iced::widget::TextInput<'a, Message>) -> Element<'a, Message> {
    column![
        text(label).size(12).color(Color::from_rgb8(148, 163, 184)),
        input.padding(11).size(14)
    ]
    .spacing(6)
    .width(Fill)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> (PortWeave, Uuid) {
        let id = Uuid::new_v4();
        let tunnel: TunnelConfig = serde_json::from_value(serde_json::json!({
            "id": id, "name": "test", "host": "example.invalid", "user": "developer",
            "ssh_port": 22, "kind": "remote", "bind_port": 17897, "target_port": 7897
        }))
        .unwrap();
        let (event_tx, event_rx) = mpsc::channel();
        let (notification_tx, notification_rx) = mpsc::channel();
        (
            PortWeave {
                config: AppConfig {
                    tunnels: vec![tunnel],
                    ..AppConfig::default()
                },
                config_path: PathBuf::new(),
                page: Page::Tunnels,
                form: TunnelForm::default(),
                manager: TunnelManager::default(),
                event_tx,
                event_rx,
                notification_tx,
                notification_rx,
                reconnect: ReconnectTracker::default(),
                logs: VecDeque::new(),
                errors: HashMap::new(),
                banner: None,
                window_id: None,
                initial_window_event_seen: true,
                tray_available: false,
                launch_at_login_supported: false,
                launch_at_login: false,
                pending_delete: None,
                imported_connections: BTreeMap::new(),
                import_source: None,
                importing: false,
                resolving_import: None,
                remote_conflicts: HashSet::new(),
                remote_ports: HashMap::new(),
                latest_ssh_pids: HashMap::new(),
            },
            id,
        )
    }

    fn report() -> Inspection {
        serde_json::from_value(serde_json::json!({
            "version": 1, "port": 17897, "listeners": [{"address": "127.0.0.1", "port": 17897, "inode": "100", "state": "0A"}],
            "processes": [{"pid": 123, "uid": 1000, "comm": "sshd", "exe": "/usr/sbin/sshd", "start_ticks": 1,
                "started": "2026-10-20T00:00:00Z", "other_ports": [], "children": [], "connections": 2,
                "close_wait": 1, "is_ssh_session": true}], "blockers": [], "can_terminate": true, "identity": {}
        })).unwrap()
    }

    fn state(app: &mut PortWeave, id: Uuid, phase: RemotePortPhase) -> Uuid {
        let token = Uuid::new_v4();
        app.remote_ports.insert(
            id,
            RemotePortState {
                token,
                config: app.config.tunnels[0].clone(),
                phase,
            },
        );
        token
    }

    #[test]
    fn ssh_import_allows_selection_before_all_hosts_are_resolved() {
        let (mut app, _) = app();
        app.page = Page::Import;
        app.importing = true;
        let path = PathBuf::from("config");
        let connection = SshConnection {
            alias: "app".into(),
            host_name: "example.invalid".into(),
            user: "deploy".into(),
            port: 2202,
            proxy_jump: Some("bastion".into()),
        };
        let _ = app.update(Message::SshImportProgress(SshImportProgress::HostsFound {
            config_path: path.clone(),
            deferred: vec![(0, "bootstrap".into()), (1, "other".into())],
        }));
        let _ = app.update(Message::SshImportProgress(SshImportProgress::HostResolved(
            2,
            connection.clone(),
        )));
        assert_eq!(app.resolving_import, None);
        let _ = app.update(Message::SelectImportedConnection(0));
        assert_eq!(app.resolving_import, Some(0));
        assert_eq!(app.page, Page::Import);
        let _ = app.update(Message::SelectImportedConnection(1));
        assert_eq!(app.resolving_import, Some(0));

        let _ = app.update(Message::ImportedConnectionResolved(
            0,
            Err("解析失败".into()),
        ));
        assert_eq!(app.resolving_import, None);
        assert!(matches!(
            app.imported_connections.get(&0),
            Some(ImportedHost::Deferred(_))
        ));
        let _ = app.update(Message::SelectImportedConnection(0));
        assert_eq!(app.resolving_import, Some(0));

        let _ = app.update(Message::SelectImportedConnection(2));

        assert!(app.importing);
        assert_eq!(app.page, Page::Editor);
        assert_eq!(app.form.host, "app");
        assert_eq!(app.form.proxy_jump, "bastion");
        let _ = app.update(Message::ImportedConnectionResolved(
            0,
            Ok(SshConnection {
                alias: "bootstrap".into(),
                ..connection.clone()
            }),
        ));
        assert_eq!(app.resolving_import, None);
        assert!(matches!(
            app.imported_connections.get(&0),
            Some(ImportedHost::Ready(_))
        ));
        assert_eq!(app.form.host, "app");

        let _ = app.update(Message::SshConfigImported(Ok(SshConfigImport {
            config_path: path,
            connections: vec![connection],
            warnings: Vec::new(),
        })));
        assert!(!app.importing);
        assert_eq!(app.page, Page::Editor);
    }

    #[test]
    fn selecting_a_deferred_host_opens_the_editor_when_it_resolves() {
        let (mut app, _) = app();
        app.page = Page::Import;
        let _ = app.update(Message::SshImportProgress(SshImportProgress::HostsFound {
            config_path: PathBuf::from("config"),
            deferred: vec![(0, "bootstrap".into())],
        }));
        let _ = app.update(Message::SelectImportedConnection(0));
        let _ = app.update(Message::ImportedConnectionResolved(
            0,
            Ok(SshConnection {
                alias: "bootstrap".into(),
                host_name: "example.invalid".into(),
                user: "deploy".into(),
                port: 2202,
                proxy_jump: None,
            }),
        ));

        assert_eq!(app.page, Page::Editor);
        assert_eq!(app.form.host, "bootstrap");
        assert_eq!(app.form.ssh_port, "2202");
    }

    #[test]
    fn inspection_result_waits_for_confirmation_and_cancel_never_closes() {
        let (mut app, id) = app();
        let token = state(&mut app, id, RemotePortPhase::Inspecting);
        let _ = app.update(Message::RemotePortInspected(id, token, Ok(report())));
        assert!(matches!(
            app.remote_ports[&id].phase,
            RemotePortPhase::Review(_)
        ));
        let _ = app.update(Message::CancelRemotePort(id));
        assert!(!app.remote_ports.contains_key(&id));
        let _ = app.update(Message::ConfirmRemoteClose(id, token));
        assert!(!app.remote_port_closing(id));
        assert_eq!(app.manager.running_count(), 0);
    }

    #[test]
    fn ignores_results_and_confirmations_after_config_changes_or_new_inspection() {
        let (mut app, id) = app();
        let token = state(&mut app, id, RemotePortPhase::Review(report()));
        let _ = app.update(Message::ConfirmRemoteClose(id, Uuid::new_v4()));
        assert!(!app.remote_port_closing(id));
        app.config.tunnels[0].host = "another.invalid".into();
        let _ = app.update(Message::ConfirmRemoteClose(id, token));
        let _ = app.update(Message::RemotePortInspected(
            id,
            token,
            Err("stale result".into()),
        ));
        assert!(matches!(
            app.remote_ports[&id].phase,
            RemotePortPhase::Review(_)
        ));
    }

    #[test]
    fn automatic_start_and_duplicate_confirmation_cannot_bypass_review() {
        let (mut app, id) = app();
        let token = state(&mut app, id, RemotePortPhase::Review(report()));
        let _ = app.update(Message::StartAll);
        assert_eq!(app.manager.running_count(), 0);
        // Dropping the lazy task prevents any external command; state transition alone is tested.
        let task = app.update(Message::ConfirmRemoteClose(id, token));
        assert!(app.remote_port_closing(id));
        drop(task);
        let _ = app.update(Message::ConfirmRemoteClose(id, token));
        let _ = app.update(Message::CancelRemotePort(id));
        assert!(app.remote_port_closing(id));
        let _ = app.update(Message::RemotePortClosed(id, token, Err("changed".into())));
        assert!(matches!(
            app.remote_ports[&id].phase,
            RemotePortPhase::Failed(_)
        ));
        let _ = app.update(Message::ConfirmRemoteClose(id, token));
        assert!(!app.remote_port_closing(id));
    }

    #[test]
    fn forward_failure_pauses_retries_but_old_stderr_cannot_affect_new_process() {
        let (mut app, id) = app();
        app.latest_ssh_pids.insert(id, 200);
        let line = "Error: remote port forwarding failed for listen port 17897".to_string();
        app.event_tx
            .send(ProcessEvent::Output {
                id,
                pid: 100,
                line: line.clone(),
            })
            .unwrap();
        let _ = app.on_tick();
        assert!(!app.remote_conflicts.contains(&id));
        app.event_tx
            .send(ProcessEvent::Output { id, pid: 200, line })
            .unwrap();
        let _ = app.on_tick();
        assert!(app.remote_conflicts.contains(&id));
        app.handle_disconnect(id, Duration::from_secs(1), "exit 255".into());
        assert!(!app.reconnect.contains(id));
        assert!(app.errors[&id].contains("自动重试已暂停"));
    }
}
