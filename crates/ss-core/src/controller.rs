//! 核心控制器（对应 `Controller/ShadowsocksController.cs`）。
//!
//! 运行于 tokio 运行时，聚合引擎、插件、PAC 服务与系统代理；通过无界 mpsc
//! 接收命令（GUI/托盘任意线程可发），通过 broadcast 广播事件，并维护一份
//! 供 UI 只读的配置快照。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use shadowsocks_service::net::FlowStat;
use tokio::sync::{broadcast, mpsc, watch};

use crate::config::{ForwardProxyConfig, GuiConfig, HotkeyConfig, LogViewerConfig, Server};
use crate::logging::LogBuffer;
use crate::net::{redact_url, FetchError, Fetcher, SUBSCRIPTION_MAX_BYTES};
use crate::pac::{self, PacServer};
use crate::plugin::{PluginError, PluginManager};
use crate::ssengine::{BalancingScheduleOptions, EngineStartError, ServerEndpoint, SsEngine};
use crate::strategy::LoadStrategy;
use crate::subscription::{self, ParseError, Usage};
use crate::sysproxy::SystemProxyManager;
use crate::update::{self, Release, UpdateCheck, UpdateCheckError};

/// 启动后延迟多久自动更新全部订阅来源（对应 C# 的 10 秒）。
pub const AUTO_UPDATE_DELAY: Duration = Duration::from_secs(10);

/// 启动后延迟多久自动检查软件更新（对应 C# 的 3 秒）。
pub const AUTO_CHECK_UPDATE_DELAY: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------
// 命令与事件
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum Command {
    /// 系统代理三态（Disable / PAC / Global）
    SetProxyMode { enabled: bool, global: bool },
    /// 切换系统代理开关（保持当前模式）
    ToggleEnable(bool),
    /// 仅在系统代理已启用时切换 PAC / Global 模式（对应 C# `SwitchSystemProxyModeCallback`）
    ToggleProxyMode,
    /// 选中服务器（托盘菜单）
    SelectServer(usize),
    /// 按相对偏移循环切换服务器并清除负载均衡策略
    SelectRelativeServer(i32),
    /// 切换负载策略（对应 C# `SelectStrategyIndex`）；策略 ID 非法时忽略
    SelectStrategy(String),
    /// 保存热键配置（不重启代理引擎、不改系统代理）
    SaveHotkeyConfig(HotkeyConfig),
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
    /// 保存在线 PAC 地址（对应 C# `SavePacUrl`）；在线 PAC 启用时系统代理随之刷新
    SetPacUrl(String),
    /// 更新一个订阅来源；`quiet` 为真时界面不逐条提示
    UpdateOnlineConfig { url: String, quiet: bool },
    /// 更新全部订阅来源（结束时给一条汇总）；`quiet` 为真时连汇总也不提示（启动后的自动更新）
    UpdateAllOnlineConfig { quiet: bool },
    /// 订阅下载任务的回报（仅控制器内部使用）：单个来源下载结束，回到命令循环里解析与重载。
    /// `registered` 记下发起下载时该来源是否在列表里——下载期间被移除的就不再应用。
    OnlineConfigDownloaded {
        url: String,
        quiet: bool,
        registered: bool,
        result: Result<Vec<u8>, FetchError>,
    },
    /// 订阅下载任务的回报（仅控制器内部使用）：「全部更新」各来源并发下载结束，按来源顺序逐个应用
    OnlineConfigAllDownloaded {
        results: Vec<(String, Result<Vec<u8>, FetchError>)>,
        quiet: bool,
    },
    /// 保存订阅来源列表（对应 C# `SaveOnlineConfigSource`）；新加进来的来源会立即更新
    SaveOnlineConfigSource(Vec<String>),
    /// 移除一个订阅来源及其服务器（对应 C# `RemoveOnlineConfig`）
    RemoveOnlineConfig(String),
    /// 保存正向代理设置（对应 C# `SaveProxy`）：重启引擎后生效
    SaveForwardProxy(ForwardProxyConfig),
    /// 日志窗口偏好（置顶/换行）持久化，对应 `SaveLogViewerConfig`
    SaveLogViewerConfig(LogViewerConfig),
    /// 配置窗口首次关闭：首次运行引导结束
    FirstRunDone,
    /// 从文本（剪贴板）导入 ss:// URL，追加到列表并选中新导入的第一个
    ImportServersFromText(String),
    /// 检查软件更新；`quiet` 为真时无更新或出错不弹窗
    CheckUpdate { quiet: bool },
    /// 跳过指定版本的更新提示
    SkipUpdateVersion(String),
    /// 自动检查更新开关
    SetAutoCheckUpdate(bool),
    /// 检查测试版更新开关
    SetCheckPreRelease(bool),
    /// 升级时自动重新生成 PAC 开关
    SetRegeneratePacOnUpdate(bool),
    /// 下载指定 Release 的 `.zip` 附件
    DownloadUpdate(Box<Release>),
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

/// 订阅更新失败原因（下载或解析）。文案由界面层翻译。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OnlineConfigError {
    #[error("download failed: {0}")]
    Fetch(#[from] FetchError),
    #[error("invalid subscription: {0}")]
    Parse(#[from] ParseError),
}

/// 更新附件下载失败原因。文案由界面层翻译。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateDownloadError {
    #[error("no .zip asset found in release")]
    NoZipAsset,
    #[error("download failed: {0}")]
    Failed(String),
}

/// 一个订阅来源最近一次更新的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceStatus {
    /// 还没更新过
    NeverUpdated,
    Ok { count: usize },
    Failed { error: OnlineConfigError },
}

/// 订阅来源的状态，供"在线配置"窗口显示。只在内存里，不落盘。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineSource {
    pub url: String,
    /// 最近一次成功响应里的流量信息
    pub usage: Usage,
    pub status: SourceStatus,
}

#[derive(Debug, Clone)]
pub enum Event {
    /// 配置发生变化（含启动时的首次推送）
    ConfigChanged(Box<GuiConfig>),
    /// 剪贴板导入结果：新增数，以及其中来自 legacy `ss://` 链接的条数
    ServersImported { count: usize, legacy: usize },
    /// 一个订阅来源更新结束（成功时带服务器数）；`quiet` 为真时界面不逐条提示
    OnlineConfigUpdated {
        url: String,
        result: Result<usize, OnlineConfigError>,
        quiet: bool,
    },
    /// 全部订阅来源更新结束，`failed` 为失败的来源；`quiet` 为真时界面不提示
    OnlineConfigUpdateAllDone { failed: Vec<String>, quiet: bool },
    /// 更新检查结果；`quiet` 为真时无更新或出错不弹窗
    UpdateChecked {
        result: Result<UpdateCheck, UpdateCheckError>,
        quiet: bool,
    },
    /// 更新附件下载结果
    UpdateDownloadFinished {
        result: Result<PathBuf, UpdateDownloadError>,
    },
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
    /// 当前运行中引擎的流量统计句柄（controller 单写；UI 轮询只读）
    flow_stat: Arc<RwLock<Option<Arc<FlowStat>>>>,
    /// 订阅来源的状态（controller 单写；"在线配置"窗口读）
    online_sources: Arc<RwLock<Vec<OnlineSource>>>,
    /// 控制器已开始退出：延迟任务（启动后的自动更新）据此作废
    quitting: Arc<AtomicBool>,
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

    /// 订阅来源及其最近一次更新的状态，顺序同配置里的 `onlineConfigSource`。
    pub fn online_sources(&self) -> Vec<OnlineSource> {
        self.online_sources.read().expect("online sources lock").clone()
    }

    fn set_engine_port(&self, port: Option<u16>) {
        self.engine_port.store(port.unwrap_or(0), Ordering::Release);
    }

    /// 引擎累计发送与接收字节数 `(tx, rx)`；`None` 表示引擎未运行。
    pub fn flow_totals(&self) -> Option<(u64, u64)> {
        self.flow_stat
            .read()
            .expect("flow stat lock")
            .as_ref()
            .map(|s| (s.tx(), s.rx()))
    }

    fn set_flow_stat(&self, stat: Option<Arc<FlowStat>>) {
        *self.flow_stat.write().expect("flow stat lock") = stat;
    }

    #[cfg(test)]
    fn flow_stat_ptr(&self) -> Option<usize> {
        self.flow_stat
            .read()
            .expect("flow stat lock")
            .as_ref()
            .map(|s| Arc::as_ptr(s) as usize)
    }

    /// 控制器是否已开始退出。
    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::Acquire)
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
    /// 各订阅来源的流量信息与最近一次结果（键为来源地址）
    source_states: HashMap<String, (Usage, SourceStatus)>,
    pac_file_changed: watch::Receiver<String>,
    /// PAC 服务的通知通道是否仍有效（发送端随 PAC 服务停止而 drop，
    /// 此时 `changed()` 会立即返回 Err，必须停用该 select 分支以免忙循环）
    pac_watch_alive: bool,
    /// 启动后延迟自动更新订阅的任务；退出时取消
    auto_update_task: Option<tokio::task::AbortHandle>,
    /// 启动后延迟自动检查更新的任务；退出时取消
    auto_check_update_task: Option<tokio::task::AbortHandle>,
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
        Self::start_with_auto_update_delay(dir, cfg, log_buffer, AUTO_UPDATE_DELAY).await
    }

    /// [`CoreController::start`]，并可指定启动后自动更新订阅的延迟（测试用）。
    pub async fn start_with_auto_update_delay(
        dir: PathBuf,
        cfg: GuiConfig,
        log_buffer: Arc<LogBuffer>,
        auto_update_delay: Duration,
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
            flow_stat: Arc::new(RwLock::new(None)),
            online_sources: Arc::new(RwLock::new(Vec::new())),
            quitting: Arc::new(AtomicBool::new(false)),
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
            source_states: HashMap::new(),
            pac_file_changed: pac_rx,
            pac_watch_alive: false,
            auto_update_task: None,
            auto_check_update_task: None,
        };

        // 对应 ShadowsocksController.Start() → Reload()
        let startup_error = controller.reload_services().await.err();
        if let Some(e) = &startup_error {
            tracing::error!("startup failed: {e:#}");
        }
        // 首次推送配置快照
        controller.publish();

        controller.publish_online_sources();

        // 对应 C# Program.cs：启动 10 秒后自动更新全部订阅来源，失败只记日志
        if !controller.cfg.onlineConfigSource.is_empty() {
            let timer = tokio::spawn({
                let app = app.clone();
                async move {
                    tokio::time::sleep(auto_update_delay).await;
                    if !app.is_quitting() {
                        tracing::info!("auto-updating online config sources");
                        app.send(Command::UpdateAllOnlineConfig { quiet: true });
                    }
                }
            });
            controller.auto_update_task = Some(timer.abort_handle());
        }

        // 启动后延迟自动检查更新（仅在启用更新源、非首次运行且开关打开时派生）
        if controller.cfg.autoCheckUpdate
            && !controller.cfg.firstRun
            && update::update_check_enabled()
        {
            let timer = tokio::spawn({
                let app = app.clone();
                async move {
                    tokio::time::sleep(AUTO_CHECK_UPDATE_DELAY).await;
                    if !app.is_quitting() {
                        tracing::info!("auto-checking for updates");
                        app.send(Command::CheckUpdate { quiet: true });
                    }
                }
            });
            controller.auto_check_update_task = Some(timer.abort_handle());
        }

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
            Command::ToggleProxyMode => {
                if toggle_proxy_mode(&mut self.cfg) {
                    self.apply_system_proxy();
                    self.save_and_publish().await;
                }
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
            Command::SelectRelativeServer(delta) => {
                if select_relative_server(&mut self.cfg, delta) {
                    self.reload_or_report().await;
                    self.save_and_publish().await;
                }
            }
            Command::SelectStrategy(id) => {
                // 对应 SelectStrategyIndex：选中策略即放弃具体服务器（index == -1）
                if let Some(strategy) = LoadStrategy::from_id(&id) {
                    self.cfg.strategy = strategy.id().to_string();
                    self.cfg.index = -1;
                    self.reload_or_report().await;
                    self.save_and_publish().await;
                } else {
                    tracing::warn!("ignored unknown strategy id {id:?}");
                }
            }
            Command::SaveHotkeyConfig(hotkey) => {
                self.cfg.hotkey = hotkey;
                self.save_and_publish().await;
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
                    // 选中具体服务器即放弃负载策略（同 SelectServer）
                    self.cfg.index = first_new as i32;
                    self.cfg.strategy.clear();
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
            Command::UpdateOnlineConfig { url, quiet } => {
                self.spawn_download(&url, quiet);
            }
            Command::UpdateAllOnlineConfig { quiet } => {
                let fetcher = self.app.fetcher();
                let sources = self.cfg.onlineConfigSource.clone();
                let app = self.app.clone();
                // 各来源并发下载；结束后按来源顺序回到命令循环
                tokio::spawn(async move {
                    let downloads = sources
                        .iter()
                        .map(|url| fetcher.fetch(url, SUBSCRIPTION_MAX_BYTES));
                    let results = futures::future::join_all(downloads).await;
                    app.send(Command::OnlineConfigAllDownloaded {
                        results: sources.into_iter().zip(results).collect(),
                        quiet,
                    });
                });
            }
            Command::OnlineConfigDownloaded {
                url,
                quiet,
                registered,
                result,
            } => {
                // 下载期间被移除的来源不再应用，否则它的服务器会去而复返
                let removed = registered && !self.cfg.onlineConfigSource.contains(&url);
                if removed {
                    tracing::debug!(
                        "skipping the update of removed online config source {}",
                        redact_url(&url)
                    );
                } else {
                    self.apply_source_update(&url, result, quiet).await;
                }
            }
            Command::OnlineConfigAllDownloaded { results, quiet } => {
                let mut failed = Vec::new();
                for (url, result) in results {
                    if !self.cfg.onlineConfigSource.contains(&url) {
                        tracing::debug!(
                            "skipping the update of removed online config source {}",
                            redact_url(&url)
                        );
                        continue;
                    }
                    // 逐条只刷新窗口；提示由循环之后的汇总承担
                    self.apply_source_update(&url, result, true).await;
                    if matches!(
                        self.source_states.get(&url),
                        Some((_, SourceStatus::Failed { .. }))
                    ) {
                        failed.push(url);
                    }
                }
                let _ = self.app.events.send(Event::OnlineConfigUpdateAllDone { failed, quiet });
            }
            Command::SaveOnlineConfigSource(sources) => {
                let previous = self.cfg.onlineConfigSource.clone();
                self.cfg.onlineConfigSource = sources.clone();
                self.source_states.retain(|url, _| sources.contains(url));
                self.publish_online_sources();
                self.save_and_publish().await;
                // 新加进来的来源立即更新（C# 不更新，这里是有意改进）
                for url in sources.iter().filter(|url| !previous.contains(url)) {
                    self.spawn_download(url, false);
                }
            }
            Command::RemoveOnlineConfig(url) => {
                self.cfg.onlineConfigSource.retain(|source| source != &url);
                self.source_states.remove(&url);
                let previous = self.cfg.current_server().cloned();
                subscription::remove_group(&mut self.cfg.configs, &url);
                if self.cfg.configs.is_empty() {
                    self.cfg.configs.push(Server::default());
                }
                // 策略模式：保持 index == -1 不改回单服，直接重载策略引擎
                if self.cfg.active_strategy().is_some() {
                    self.cfg.index = -1;
                    self.reload_or_report().await;
                } else {
                    self.relocate_selection(previous.as_ref());
                    if previous.as_ref() != self.cfg.current_server() {
                        self.reload_or_report().await;
                    }
                }
                self.publish_online_sources();
                self.save_and_publish().await;
            }
            Command::SaveForwardProxy(proxy) => {
                let mut proxy = proxy;
                proxy.check_config();
                self.cfg.proxy = proxy;
                self.reload_or_report().await;
                self.save_and_publish().await;
            }
            Command::SkipUpdateVersion(tag) => {
                self.cfg.skippedUpdateVersion = tag;
                self.save_and_publish().await;
            }
            Command::SetAutoCheckUpdate(v) => {
                self.cfg.autoCheckUpdate = v;
                self.save_and_publish().await;
            }
            Command::SetCheckPreRelease(v) => {
                self.cfg.checkPreRelease = v;
                self.save_and_publish().await;
            }
            Command::SetRegeneratePacOnUpdate(v) => {
                self.cfg.regeneratePacOnUpdate = v;
                self.save_and_publish().await;
            }
            Command::CheckUpdate { quiet } => {
                if !update::update_check_enabled() {
                    if !quiet {
                        let _ = self.app.events.send(Event::UpdateChecked {
                            result: Err(UpdateCheckError::Disabled),
                            quiet: false,
                        });
                    }
                } else {
                    let fetcher = self.app.fetcher();
                    let skipped = self.cfg.skippedUpdateVersion.clone();
                    let prerelease = self.cfg.checkPreRelease;
                    let events = self.app.events.clone();
                    tokio::spawn(async move {
                        let result = update::check_for_update(
                            &fetcher,
                            update::RELEASE_FEED_URL,
                            crate::CONFIG_VERSION,
                            &skipped,
                            prerelease,
                        )
                        .await;
                        match &result {
                            Ok(UpdateCheck::Available(rel)) => {
                                tracing::info!("update available: {}", rel.tag_name);
                            }
                            Ok(UpdateCheck::UpToDate) => {
                                tracing::info!("application is up to date");
                            }
                            Err(e) => {
                                tracing::warn!("update check failed: {e}");
                            }
                        }
                        let _ = events.send(Event::UpdateChecked { result, quiet });
                    });
                }
            }
            Command::DownloadUpdate(release) => {
                let Some(asset) = update::zip_asset(&release).cloned() else {
                    let _ = self.app.events.send(Event::UpdateDownloadFinished {
                        result: Err(UpdateDownloadError::NoZipAsset),
                    });
                    return true;
                };
                let fetcher = self.app.fetcher();
                let dir = self.dir.clone();
                let events = self.app.events.clone();
                tokio::spawn(async move {
                    let result = match update::download_asset(&fetcher, &dir, &asset).await {
                        Ok(path) => Ok(path),
                        Err(e) => {
                            tracing::warn!("update download failed: {e}");
                            Err(UpdateDownloadError::Failed(e.to_string()))
                        }
                    };
                    let _ = events.send(Event::UpdateDownloadFinished { result });
                });
            }
            Command::Quit => {
                self.app.quitting.store(true, Ordering::Release);
                if let Some(task) = self.auto_update_task.take() {
                    task.abort();
                }
                if let Some(task) = self.auto_check_update_task.take() {
                    task.abort();
                }
                self.shutdown().await;
                let _ = self.app.events.send(Event::QuitReady);
                return false;
            }
        }
        true
    }

    // -----------------------------------------------------------------------
    // SIP008 订阅
    // -----------------------------------------------------------------------

    /// 订阅下载放到独立任务：命令循环不等网络（一次下载最长 60 秒，期间切换代理、选服务器、
    /// 退出都要照常处理），下载结束后用一条命令回到循环里解析与重载。
    fn spawn_download(&self, url: &str, quiet: bool) {
        let fetcher = self.app.fetcher();
        let app = self.app.clone();
        let registered = self.cfg.onlineConfigSource.iter().any(|s| s == url);
        let url = url.to_string();
        tokio::spawn(async move {
            let result = fetcher.fetch(&url, SUBSCRIPTION_MAX_BYTES).await;
            app.send(Command::OnlineConfigDownloaded {
                url,
                quiet,
                registered,
                result,
            });
        });
    }

    /// 下载已结束的来源：解析、整组替换、按需重载并广播结果（单条命令与"全部更新"共用）。
    async fn apply_source_update(
        &mut self,
        url: &str,
        downloaded: Result<Vec<u8>, FetchError>,
        quiet: bool,
    ) {
        let result = match downloaded {
            Ok(body) => self.update_online_config(url, &body).await,
            Err(error) => Err(OnlineConfigError::Fetch(error)),
        };
        if let Err(error) = &result {
            tracing::warn!(
                "failed to update online config source {}: {error}",
                redact_url(url)
            );
            self.source_states.insert(
                url.to_string(),
                (Usage::default(), SourceStatus::Failed { error: error.clone() }),
            );
        }
        self.publish_online_sources();
        self.save_and_publish().await;
        let _ = self.app.events.send(Event::OnlineConfigUpdated {
            url: url.to_string(),
            result,
            quiet,
        });
    }

    /// 对应 C# `UpdateOnlineConfigInternal` + `UpdateOnlineConfig`：
    /// 解析已下载的订阅，整组替换后按 host:port 找回选中项（找不到回到第 0 台）。
    /// 只有选中服务器的定义变了才重启引擎（C# 每次更新都重启）。
    /// 策略模式下保持 `index == -1` 不改回单服，直接整池重载策略引擎。
    async fn update_online_config(
        &mut self,
        url: &str,
        body: &[u8],
    ) -> Result<usize, OnlineConfigError> {
        let fresh = subscription::parse_subscription(body)?;

        let previous = self.cfg.current_server().cloned();
        let count = fresh.servers.len();
        subscription::replace_group(&mut self.cfg.configs, url, fresh.servers);
        if self.cfg.active_strategy().is_some() {
            self.cfg.index = -1;
            self.reload_or_report().await;
        } else {
            self.relocate_selection(previous.as_ref());
            if previous.as_ref() != self.cfg.current_server() {
                self.reload_or_report().await;
            }
        }
        tracing::info!("updated {count} server(s) from {}", redact_url(url));
        self.source_states.insert(
            url.to_string(),
            (fresh.usage, SourceStatus::Ok { count }),
        );
        Ok(count)
    }

    /// 更新后重新定位选中项（见 [`subscription::locate_selected`]）。
    fn relocate_selection(&mut self, previous: Option<&Server>) {
        let index = subscription::locate_selected(&self.cfg.configs, previous);
        self.cfg.index = index as i32;
    }

    /// 把来源状态按配置顺序推给界面。
    fn publish_online_sources(&self) {
        let sources = self
            .cfg
            .onlineConfigSource
            .iter()
            .map(|url| {
                let (usage, status) = self
                    .source_states
                    .get(url)
                    .cloned()
                    .unwrap_or((Usage::default(), SourceStatus::NeverUpdated));
                OnlineSource {
                    url: url.clone(),
                    usage,
                    status,
                }
            })
            .collect();
        *self.app.online_sources.write().expect("online sources lock") = sources;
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
        self.app.set_flow_stat(None);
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
        )
        .await
        {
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

        // 3+4. 插件与引擎：单服模式（现状） vs 负载策略模式（WP10）
        match self.cfg.active_strategy() {
            Some(strategy) => {
                // 尚未配置任何服务器：静默不启动引擎（同单服未配置）
                if !self.cfg.has_configured_servers() {
                    tracing::info!(
                        "strategy {strategy:?} with no configured server; the local proxy stays off until one is saved"
                    );
                } else {
                    self.run_strategy_mode(&mut errors).await;
                }
            }
            None => {
                // 插件（仅当前服务器）
                let current = self.cfg.current_server_or_default();

                // 尚未配置服务器（首次运行，或用户还没填地址）：这是正常的初始状态而不是错误。
                // 本地代理先不启动，等配置保存后再起；C# 版在此处同样不报错。
                let unconfigured = current.is_unconfigured();
                let mut plugin_failed = false;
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
                            plugin_failed = true;
                            None
                        }
                    }
                };

                // 引擎。插件起不来就不启动：带着插件配置的服务器若直连，本应经插件
                // 混淆的握手会被直接发往服务器（C# 在这里抛异常，整个重载中止）
                if !unconfigured && !plugin_failed {
                    match SsEngine::start(&self.cfg, endpoint).await {
                        Ok(engine) => {
                            let flow_stat = engine.flow_stat();
                            self.engine = Some(engine);
                            self.app.set_engine_port(Some(self.cfg.localPort));
                            self.app.set_flow_stat(Some(flow_stat));
                        }
                        Err(e) => {
                            tracing::error!("failed to start local server: {e}");
                            errors.push(AppError::Engine(e));
                        }
                    }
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

    /// 负载策略模式下的插件与引擎启动（对应 C# 多服策略 + WP10 P1 规则）。
    ///
    /// 插件：为每台已配置服务器各起一个插件进程并指向各自端点；
    /// 开着转发代理且池里存在无插件已配置服务器时（P1），跳过带插件的服务器，
    /// 不启动它们的插件进程（引擎侧 `filter_strategy_endpoints` 会做同样的筛选）。
    /// 单台插件失败记 warn 跳过；全部失败则不启动引擎并返回错误。
    async fn run_strategy_mode(&mut self, errors: &mut Vec<AppError>) {
        let use_proxy = self.cfg.proxy.useProxy;
        let has_plain = self
            .cfg
            .configs
            .iter()
            .any(|s| !s.is_unconfigured() && s.plugin.trim().is_empty());
        let skip_plugin_servers = use_proxy && has_plain;

        let mut endpoints: Vec<ServerEndpoint> = Vec::new();
        let mut plugin_failures: Vec<AppError> = Vec::new();
        for server in &self.cfg.configs {
            if server.is_unconfigured() {
                continue;
            }
            if skip_plugin_servers && !server.plugin.trim().is_empty() {
                tracing::warn!(
                    "forward proxy is on with mixed plugin/plain servers; skipping plugin server {:?}",
                    server.identifier()
                );
                continue;
            }
            match self
                .plugins
                .ensure_running(server, self.cfg.showPluginOutput)
            {
                Ok(plugin_endpoint) => endpoints.push(ServerEndpoint {
                    server: server.clone(),
                    plugin_endpoint,
                }),
                Err(source) => {
                    tracing::warn!("failed to start plugin {:?}: {source}", server.plugin);
                    plugin_failures.push(AppError::Plugin {
                        plugin: server.plugin.clone(),
                        source,
                    });
                }
            }
        }

        if endpoints.is_empty() {
            // 全部插件的启动都失败：不启动引擎，把错误交给用户
            tracing::error!("every strategy server failed to start its plugin; engine stays off");
            errors.extend(plugin_failures);
            return;
        }

        match SsEngine::start_with_endpoints(&self.cfg, endpoints, BalancingScheduleOptions::default())
            .await
        {
            Ok(engine) => {
                let flow_stat = engine.flow_stat();
                self.engine = Some(engine);
                self.app.set_engine_port(Some(self.cfg.localPort));
                self.app.set_flow_stat(Some(flow_stat));
            }
            Err(e) => {
                tracing::error!("failed to start local server: {e}");
                errors.push(AppError::Engine(e));
            }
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
        self.app.set_flow_stat(None);
        self.plugins.stop_all();
        if let Some(p) = self.pac.as_mut() {
            p.stop().await;
        }
        self.pac = None;
    }
}

// ---------------------------------------------------------------------------
// 纯状态转移（便于无副作用单测，不触碰真实系统代理）
// ---------------------------------------------------------------------------

/// 仅在系统代理启用时翻转 `global`（PAC ↔ Global）；未启用时 no-op。
fn toggle_proxy_mode(cfg: &mut GuiConfig) -> bool {
    if !cfg.enabled {
        return false;
    }
    cfg.global = !cfg.global;
    true
}

/// 在服务器列表内按 `delta` 做欧几里得循环回绕并清空 `strategy`。
/// 列表为空，或目标下标与当前一致且 `strategy` 本身为空时返回 `false`（no-op）。
fn select_relative_server(cfg: &mut GuiConfig, delta: i32) -> bool {
    if cfg.configs.is_empty() {
        return false;
    }
    let len = cfg.configs.len() as i64;
    let target = (cfg.index as i64 + delta as i64).rem_euclid(len) as i32;
    if target == cfg.index && cfg.strategy.is_empty() {
        return false;
    }
    cfg.index = target;
    cfg.strategy.clear();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free_port_pair() -> (u16, u16) {
        let a = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port a");
        let b = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port b");
        (
            a.local_addr().expect("local addr a").port(),
            b.local_addr().expect("local addr b").port(),
        )
    }

    async fn next_config_changed(rx: &mut broadcast::Receiver<Event>) -> GuiConfig {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("wait for event")
                .expect("event channel open")
            {
                Event::ConfigChanged(cfg) => return *cfg,
                _ => continue,
            }
        }
    }

    /// H4 + J4：ToggleProxyMode 仅在代理启用时翻转 global，纯函数单测不触碰真实系统代理。
    #[test]
    fn toggle_proxy_mode_only_flips_when_enabled() {
        let mut cfg = GuiConfig {
            enabled: false,
            global: false,
            ..Default::default()
        };
        assert_eq!((toggle_proxy_mode(&mut cfg), cfg.global), (false, false));

        cfg.enabled = true;
        let first = (toggle_proxy_mode(&mut cfg), cfg.global);
        let second = (toggle_proxy_mode(&mut cfg), cfg.global);
        assert_eq!((first, second), ((true, true), (true, false)));
    }

    /// H5 边界：空列表与单台空策略不触发无谓重启。
    #[test]
    fn select_relative_server_skips_no_op_cases() {
        let mut empty = GuiConfig::default();
        let mut single = GuiConfig {
            configs: vec![Server::default()],
            index: 0,
            ..Default::default()
        };
        assert_eq!(
            (
                select_relative_server(&mut empty, 1),
                select_relative_server(&mut single, -1),
            ),
            (false, false)
        );
    }

    /// H5 + H6 + J4：控制器在 enabled=false 下执行 SelectRelativeServer 循环回绕并清策略，
    /// 以及 SaveHotkeyConfig 落盘同步且不触发服务重载。
    #[tokio::test]
    async fn relative_server_wraps_and_save_hotkey_persists_without_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (pac_port, local_port) = free_port_pair();
        let cfg = GuiConfig {
            enabled: false,
            localPort: local_port,
            pacPort: pac_port,
            index: 0,
            strategy: "com.shadowsocks.strategy.balancing".into(),
            configs: vec![
                Server {
                    server: "127.0.0.1".into(),
                    password: "secret".into(),
                    remarks: "s0".into(),
                    ..Default::default()
                },
                Server {
                    server: "127.0.0.1".into(),
                    password: "secret".into(),
                    remarks: "s1".into(),
                    ..Default::default()
                },
                Server {
                    server: "127.0.0.1".into(),
                    password: "secret".into(),
                    remarks: "s2".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let log_buffer = crate::logging::init(dir.path(), false);
        let (app, startup_err) = CoreController::start_with_auto_update_delay(
            dir.path().to_path_buf(),
            cfg,
            log_buffer,
            Duration::from_secs(3600),
        )
        .await;
        assert!(startup_err.is_none(), "startup error: {startup_err:?}");

        let mut rx = app.subscribe();

        // 0 - 1 → 2，同时清空 strategy
        app.send(Command::SelectRelativeServer(-1));
        let after_up = next_config_changed(&mut rx).await;
        assert_eq!((after_up.index, after_up.strategy.as_str()), (2, ""));

        // 2 + 1 → 0
        app.send(Command::SelectRelativeServer(1));
        let after_down = next_config_changed(&mut rx).await;
        assert_eq!(after_down.index, 0);

        // 记录当前运行中引擎的 FlowStat 指针：SaveHotkeyConfig 不重启引擎则指针严格不变
        let before_ptr = app.flow_stat_ptr();
        assert!(before_ptr.is_some(), "engine should be running before SaveHotkeyConfig");

        let hk = HotkeyConfig {
            SwitchSystemProxy: "Ctrl+Alt+A".into(),
            RegHotkeysAtStartup: true,
            ..Default::default()
        };
        app.send(Command::SaveHotkeyConfig(hk));
        let _after_hk = next_config_changed(&mut rx).await;
        let snap = app.snapshot();
        let persisted = GuiConfig::load(dir.path());
        assert_eq!(
            (
                snap.hotkey.SwitchSystemProxy.as_str(),
                snap.hotkey.RegHotkeysAtStartup,
                persisted.hotkey.SwitchSystemProxy.as_str(),
                persisted.hotkey.RegHotkeysAtStartup,
                app.flow_stat_ptr(),
            ),
            ("Ctrl+Alt+A", true, "Ctrl+Alt+A", true, before_ptr)
        );

        app.send(Command::Quit);
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("wait for quit")
                .expect("event channel open")
            {
                Event::QuitReady => break,
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn update_settings_persist_without_reload_and_disabled_check_or_missing_zip_reports_error() {
        let dir = tempfile::tempdir().unwrap();
        let (pac_port, local_port) = free_port_pair();
        let cfg = GuiConfig {
            enabled: false,
            localPort: local_port,
            pacPort: pac_port,
            index: 0,
            configs: vec![Server {
                server: "127.0.0.1".into(),
                password: "secret".into(),
                remarks: "s0".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let log_buffer = crate::logging::init(dir.path(), false);
        let (app, startup_err) = CoreController::start_with_auto_update_delay(
            dir.path().to_path_buf(),
            cfg,
            log_buffer,
            Duration::from_secs(3600),
        )
        .await;
        assert!(startup_err.is_none(), "startup error: {startup_err:?}");

        let mut rx = app.subscribe();
        let before_ptr = app.flow_stat_ptr();

        app.send(Command::SetRegeneratePacOnUpdate(false));
        let _ = next_config_changed(&mut rx).await;
        app.send(Command::SetAutoCheckUpdate(false));
        let _ = next_config_changed(&mut rx).await;
        app.send(Command::SetCheckPreRelease(true));
        let _ = next_config_changed(&mut rx).await;
        app.send(Command::SkipUpdateVersion("9.9.9".into()));
        let _ = next_config_changed(&mut rx).await;

        let persisted = GuiConfig::load(dir.path());
        assert_eq!(
            (
                persisted.regeneratePacOnUpdate,
                persisted.autoCheckUpdate,
                persisted.checkPreRelease,
                persisted.skippedUpdateVersion.as_str(),
                app.flow_stat_ptr(),
            ),
            (false, false, true, "9.9.9", before_ptr)
        );

        app.send(Command::CheckUpdate { quiet: false });
        let checked = loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("wait for UpdateChecked")
                .expect("event channel open")
            {
                Event::UpdateChecked { result, quiet } => break (result, quiet),
                _ => continue,
            }
        };
        assert_eq!(checked, (Err(UpdateCheckError::Disabled), false));

        app.send(Command::DownloadUpdate(Box::new(Release {
            tag_name: "9.9.9".into(),
            prerelease: false,
            body: String::new(),
            assets: Vec::new(),
        })));
        let download_res = loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("wait for UpdateDownloadFinished")
                .expect("event channel open")
            {
                Event::UpdateDownloadFinished { result } => break result,
                _ => continue,
            }
        };
        assert_eq!(download_res, Err(UpdateDownloadError::NoZipAsset));

        app.send(Command::Quit);
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("wait for quit")
                .expect("event channel open")
            {
                Event::QuitReady => break,
                _ => continue,
            }
        }
    }
}
