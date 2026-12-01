//! 核心控制器（对应 `Controller/ShadowsocksController.cs`）。
//!
//! 运行于 tokio 运行时，聚合引擎、插件、PAC 服务与系统代理；通过无界 mpsc
//! 接收命令（GUI/托盘任意线程可发），通过 broadcast 广播事件，并维护一份
//! 供 UI 只读的配置快照。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, RwLock};

use tokio::sync::{broadcast, mpsc, watch};

use crate::config::{GuiConfig, LogViewerConfig, Server};
use crate::logging::LogBuffer;
use crate::net::Fetcher;
use crate::pac::{self, PacServer};
use crate::plugin::{PluginError, PluginManager};
use crate::ssengine::{EngineStartError, SsEngine};
use crate::sysproxy::SystemProxyManager;

// ---------------------------------------------------------------------------
// 命令与事件
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum Command {
    /// 系统代理三态（Disable / PAC / Global）
    SetProxyMode { enabled: bool, global: bool },
    /// 切换系统代理开关（保持当前模式）
    ToggleEnable(bool),
    /// 选中服务器（托盘菜单）
    SelectServer(usize),
    /// 配置窗口 OK/Apply：整体替换配置
    SaveConfig(Box<GuiConfig>),
    /// 托盘小开关
    SetShareOverLan(bool),
    SetVerboseLogging(bool),
    SetShowPluginOutput(bool),
    /// 安全本地 PAC（PAC URL 带 secret）开关
    SetSecureLocalPac(bool),
    /// 本地 / 在线 PAC 二选一（对应 C# `UseOnlinePAC`）
    SetUseOnlinePac(bool),
    /// 保存在线 PAC 地址（对应 C# `SavePACUrl`）；在线 PAC 启用时系统代理随之刷新
    SetPacUrl(String),
    /// 日志窗口偏好（置顶/换行）持久化，对应 `SaveLogViewerConfig`
    SaveLogViewerConfig(LogViewerConfig),
    /// 配置窗口首次关闭：首次运行引导结束
    FirstRunDone,
    /// 从文本（剪贴板）导入 ss:// URL，追加到列表并选中新导入的第一个
    ImportServersFromText(String),
    /// 请求退出：停止一切并广播 QuitReady
    Quit,
}

/// 需要用户关注的错误（对应 C# controller_Errored 弹窗）。
///
/// 结构化：ss-core 不产生用户文案，由界面层按当前语言翻译
/// （`Display` 只用于日志，保持英文）。
#[derive(Debug, Clone, thiserror::Error)]
pub enum AppError {
    #[error("failed to start the local server: {0}")]
    Engine(#[from] EngineStartError),
    #[error("failed to start the PAC server: {0}")]
    Pac(String),
    #[error("plugin {plugin:?}: {source}")]
    Plugin { plugin: String, source: PluginError },
    #[error("failed to set the system proxy: {0}")]
    Sysproxy(String),
    #[error("failed to save the config: {0}")]
    Save(String),
    /// 多个服务同时失败（如 reload 时 PAC 与引擎都没起来）
    #[error("{}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))]
    Multiple(Vec<AppError>),
}

#[derive(Debug, Clone)]
pub enum Event {
    /// 配置发生变化（含启动时的首次推送）
    ConfigChanged(Box<GuiConfig>),
    /// 剪贴板导入结果：新增数，以及其中来自 legacy `ss://` 链接的条数
    ServersImported { count: usize, legacy: usize },
    /// 需要用户关注的错误（对应 C# controller_Errored 弹窗）
    Errored(AppError),
    /// 一切已停止，可以退出进程
    QuitReady,
}

/// 发给 UI 的只读句柄。
#[derive(Clone)]
pub struct AppHandle {
    pub cmd_tx: mpsc::UnboundedSender<Command>,
    pub events: broadcast::Sender<Event>,
    /// 最新配置快照（controller 单写；UI 读）
    state: Arc<RwLock<GuiConfig>>,
    /// 当前 PAC URL，在线 PAC 优先（controller 单写；供"复制 PAC URL"读取）
    pac_url: Arc<RwLock<String>>,
    /// 引擎（本地 SOCKS5）端口，0 表示没在运行（controller 单写；下载器据此决定直连还是经代理）
    engine_port: Arc<AtomicU16>,
    pub log_buffer: Arc<LogBuffer>,
}

impl AppHandle {
    pub fn send(&self, cmd: Command) {
        if let Err(e) = self.cmd_tx.send(cmd) {
            tracing::warn!("controller command channel closed: {e}");
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn snapshot(&self) -> GuiConfig {
        self.state.read().expect("state lock").clone()
    }

    pub fn pac_url(&self) -> String {
        self.pac_url.read().expect("pac url lock").clone()
    }

    /// 引擎的本地端口；`None` 表示引擎没在运行（服务器未配置或启动失败）。
    pub fn engine_port(&self) -> Option<u16> {
        match self.engine_port.load(Ordering::Acquire) {
            0 => None,
            port => Some(port),
        }
    }

    /// 按当前配置与引擎状态构造下载器：引擎在运行就经它访问，否则直连。
    pub fn fetcher(&self) -> Fetcher {
        Fetcher::new(&self.snapshot(), self.engine_port())
    }

    fn set_engine_port(&self, port: Option<u16>) {
        self.engine_port.store(port.unwrap_or(0), Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// 控制器
// ---------------------------------------------------------------------------

pub struct CoreController {
    dir: PathBuf,
    cfg: GuiConfig,
    engine: Option<SsEngine>,
    pac: Option<PacServer>,
    pac_secret: String,
    plugins: PluginManager,
    sysproxy: SystemProxyManager,

    cmd_rx: mpsc::UnboundedReceiver<Command>,
    app: AppHandle,
    pac_file_changed: watch::Receiver<String>,
    /// PAC 服务的通知通道是否仍有效（发送端随 PAC 服务停止而 drop，
    /// 此时 `changed()` 会立即返回 Err，必须停用该 select 分支以免忙循环）
    pac_watch_alive: bool,
}

impl CoreController {
    /// 创建控制器并启动全部服务（引擎 + PAC + 系统代理），返回 UI 句柄。
    ///
    /// 服务启动失败不会阻止启动（对应 C# `Reload()` 的 try/catch + ReportError）：
    /// 托盘与配置窗口保持可用，用户可以改端口/服务器后恢复。启动错误通过第二个
    /// 返回值交给 UI 展示（此时还没有事件订阅者，走事件会丢失）。
    /// 需在 tokio 运行时上下文中调用。
    pub async fn start(
        dir: PathBuf,
        cfg: GuiConfig,
        log_buffer: Arc<LogBuffer>,
    ) -> (AppHandle, Option<AppError>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(64);
        let (_pac_tx, pac_rx) = watch::channel(String::new());

        let app = AppHandle {
            cmd_tx,
            events: event_tx,
            state: Arc::new(RwLock::new(cfg.clone())),
            pac_url: Arc::new(RwLock::new(String::new())),
            engine_port: Arc::new(AtomicU16::new(0)),
            log_buffer,
        };

        let pac_secret = pac::generate_secret();

        // 对应 C# 构造函数里 Load 之后的 Configuration.Process：
        // 不假设调用方已规范化（补空服务器、修正 index 与端口）
        let mut cfg = cfg;
        cfg.process();

        let mut controller = Self {
            sysproxy: SystemProxyManager::new(dir.join("ss_win_temp")),
            dir,
            cfg,
            engine: None,
            pac: None,
            pac_secret,
            plugins: PluginManager::new(),
            cmd_rx,
            app: app.clone(),
            pac_file_changed: pac_rx,
            pac_watch_alive: false,
        };

        // 对应 ShadowsocksController.Start() → Reload()
        let startup_error = controller.reload_services().await.err();
        if let Some(e) = &startup_error {
            tracing::error!("startup failed: {e:#}");
        }
        // 首次推送配置快照
        controller.publish();

        tokio::spawn(async move {
            controller.run().await;
        });
        (app, startup_error)
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(c) => {
                            if !self.handle(c).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                changed = self.pac_file_changed.changed(), if self.pac_watch_alive => {
                    match changed {
                        // pac.txt 变化：PAC URL 中的 hash 改变 → 刷新系统代理指向
                        Ok(()) => {
                            tracing::debug!("pac file changed event");
                            self.apply_system_proxy();
                        }
                        Err(_) => self.pac_watch_alive = false,
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 命令处理
    // -----------------------------------------------------------------------

    /// 返回 false 表示退出循环。
    async fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::SetProxyMode { enabled, global } => {
                self.cfg.enabled = enabled;
                self.cfg.global = global;
                self.apply_system_proxy();
                self.save_and_publish().await;
            }
            Command::ToggleEnable(enable) => {
                self.cfg.enabled = enable;
                self.apply_system_proxy();
                self.save_and_publish().await;
            }
            Command::SelectServer(index) => {
                if index < self.cfg.configs.len() {
                    // 对应 SelectServerIndex：选中具体服务器即放弃负载策略
                    self.cfg.index = index as i32;
                    self.cfg.strategy.clear();
                    self.reload_or_report().await;
                    self.save_and_publish().await;
                }
            }
            Command::SaveConfig(new_cfg) => {
                let mut new_cfg = *new_cfg;
                new_cfg.process();
                self.cfg = new_cfg;
                self.reload_or_report().await;
                self.save_and_publish().await;
            }
            Command::SetShareOverLan(v) => {
                self.cfg.shareOverLan = v;
                self.reload_or_report().await;
                self.save_and_publish().await;
            }
            Command::SetVerboseLogging(v) => {
                self.cfg.isVerboseLogging = v;
                crate::logging::set_verbose(v);
                self.save_and_publish().await;
            }
            Command::SetShowPluginOutput(v) => {
                self.cfg.showPluginOutput = v;
                // 插件进程在 reload 时重启，新的输出设置随之生效
                self.reload_or_report().await;
                self.save_and_publish().await;
            }
            Command::SetSecureLocalPac(v) => {
                self.cfg.secureLocalPac = v;
                self.reload_or_report().await;
                self.save_and_publish().await;
            }
            Command::SetUseOnlinePac(v) => {
                self.cfg.useOnlinePac = v;
                // 两个 PAC 的内容都没变，只有系统代理指向的 URL 变了
                self.apply_system_proxy();
                self.save_and_publish().await;
            }
            Command::SetPacUrl(url) => {
                self.cfg.pacUrl = url;
                self.apply_system_proxy();
                self.save_and_publish().await;
            }
            Command::SaveLogViewerConfig(log_viewer) => {
                self.cfg.logViewer = log_viewer;
                self.save_and_publish().await;
            }
            Command::FirstRunDone => {
                self.cfg.firstRun = false;
                self.save_and_publish().await;
            }
            Command::ImportServersFromText(text) => {
                let servers = Server::get_servers(&text);
                let count = servers.len();
                let legacy = servers.iter().filter(|s| s.warnLegacyUrl).count();
                if count > 0 {
                    let first_new = self.cfg.configs.len();
                    self.cfg.configs.extend(servers);
                    self.cfg.index = first_new as i32;
                    self.reload_or_report().await;
                    self.save_and_publish().await;
                } else {
                    tracing::warn!("no valid ss:// URL found");
                }
                let _ = self
                    .app
                    .events
                    .send(Event::ServersImported { count, legacy });
            }
            Command::Quit => {
                self.shutdown().await;
                let _ = self.app.events.send(Event::QuitReady);
                return false;
            }
        }
        true
    }

    fn report_error(&self, error: AppError) {
        tracing::error!("{error:#}");
        let _ = self.app.events.send(Event::Errored(error));
    }

    async fn reload_or_report(&mut self) {
        if let Err(e) = self.reload_services().await {
            self.report_error(e);
        }
    }

    // -----------------------------------------------------------------------
    // 服务生命周期
    // -----------------------------------------------------------------------

    /// 对应 `ShadowsocksController.Reload()`：按当前配置重建引擎/PAC/插件。
    ///
    /// 各服务独立启动：任一失败不影响其余服务，错误汇总后返回。
    async fn reload_services(&mut self) -> Result<(), AppError> {
        // 1. 停旧的
        if let Some(e) = self.engine.as_mut() {
            e.stop().await;
        }
        self.engine = None;
        self.app.set_engine_port(None);
        self.plugins.stop_all();
        if let Some(p) = self.pac.as_mut() {
            p.stop().await;
        }
        self.pac = None;
        self.pac_watch_alive = false;

        // 缺失的 pac.txt / user-rule.txt 补上（对应 PACDaemon 构造函数）
        if let Err(e) = pac::touch_pac_files(&self.dir) {
            tracing::warn!("failed to create PAC files: {e}");
        }

        let mut errors: Vec<AppError> = Vec::new();

        // 2. PAC 服务（端口/绑定变化后重启；URL 由 content+secret 决定）
        let (pac_tx, pac_rx) = watch::channel(String::new());
        match PacServer::start(
            self.cfg.clone(),
            self.dir.clone(),
            Some(self.pac_secret.clone()),
            pac_tx,
        ) {
            Ok(server) => {
                self.pac = Some(server);
                self.pac_file_changed = pac_rx;
                self.pac_watch_alive = true;
            }
            Err(e) => {
                tracing::error!("failed to start PAC server: {e:#}");
                errors.push(AppError::Pac(format!("{e:#}")));
            }
        }

        // 3. 插件（仅当前服务器）
        let current = self.cfg.current_server_or_default();

        // 尚未配置服务器（首次运行，或用户还没填地址）：这是正常的初始状态而不是错误。
        // 本地代理先不启动，等配置保存后再起；C# 版在此处同样不报错。
        let unconfigured = current.is_unconfigured();
        let endpoint: Option<SocketAddr> = if unconfigured {
            tracing::info!(
                "no server configured yet; the local proxy stays off until one is saved"
            );
            None
        } else {
            match self
                .plugins
                .ensure_running(&current, self.cfg.showPluginOutput)
            {
                Ok(endpoint) => endpoint,
                Err(source) => {
                    tracing::error!("failed to start plugin {:?}: {source}", current.plugin);
                    errors.push(AppError::Plugin {
                        plugin: current.plugin.clone(),
                        source,
                    });
                    None
                }
            }
        };

        // 4. 引擎
        if !unconfigured {
            match SsEngine::start(&self.cfg, endpoint).await {
                Ok(engine) => {
                    self.engine = Some(engine);
                    self.app.set_engine_port(Some(self.cfg.localPort));
                }
                Err(e) => {
                    tracing::error!("failed to start local server: {e}");
                    errors.push(AppError::Engine(e));
                }
            }
        }

        // 5. 系统代理（与 C# 一致：即使上面的服务启动失败也照常应用，
        //    "已启用"的状态对用户是可见、一致的，失败原因由错误提示给出）
        self.apply_system_proxy();

        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.pop().expect("one error")),
            _ => Err(AppError::Multiple(errors)),
        }
    }

    /// 对应 `SystemProxy.Update`。
    fn apply_system_proxy(&mut self) {
        let online = self.cfg.online_pac_url();
        let local_pac_url = pac::pac_url(
            &self.cfg,
            &pac::pac_content(&self.dir),
            Some(&self.pac_secret),
        );
        let result = self.sysproxy.update(
            self.cfg.enabled,
            self.cfg.global,
            self.cfg.localPort,
            online,
            Some(local_pac_url.as_str()),
        );
        // 实际生效的 PAC URL：全局模式或未启用时系统代理不指向 PAC
        let effective = match (&result, self.cfg.enabled, self.cfg.global) {
            (Ok(()), true, false) => online.unwrap_or(local_pac_url.as_str()).to_string(),
            _ => String::new(),
        };
        *self.app.pac_url.write().expect("pac url lock") = effective;

        if let Err(e) = result {
            self.report_error(AppError::Sysproxy(format!("{e:#}")));
        }
    }

    async fn save_and_publish(&mut self) {
        if let Err(e) = self.cfg.save(&self.dir) {
            self.report_error(AppError::Save(e.to_string()));
        }
        self.publish();
        // 事件在接收端尚未建立时发送失败是正常的（如启动阶段）
        let _ = self
            .app
            .events
            .send(Event::ConfigChanged(Box::new(self.cfg.clone())));
    }

    fn publish(&self) {
        *self.app.state.write().expect("state lock") = self.cfg.clone();
    }

    /// 退出清理（对应 `ShadowsocksController.Stop()`）。
    async fn shutdown(&mut self) {
        tracing::info!("controller shutting down");
        // 先恢复系统代理，再停服务
        if let Err(e) = self.sysproxy.restore() {
            tracing::error!("failed to restore system proxy: {e:#}");
        }
        if let Some(e) = self.engine.as_mut() {
            e.stop().await;
        }
        self.engine = None;
        self.app.set_engine_port(None);
        self.plugins.stop_all();
        if let Some(p) = self.pac.as_mut() {
            p.stop().await;
        }
        self.pac = None;
    }
}
