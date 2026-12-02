//! SIP003 插件子进程管理（对应 `Controller/Service/Sip003Plugin.cs`）。
//!
//! 与 C# 版一致：每个启用的服务器至多一个插件进程；通过环境变量
//! `SS_REMOTE_HOST/PORT`、`SS_LOCAL_HOST/PORT`、`SS_PLUGIN_OPTIONS` 约定参数；
//! 插件进程加入 Windows Job 对象（`KILL_ON_JOB_CLOSE`），宿主崩溃时内核负责回收。
//!
//! 与引擎 crate 内置的插件启动不同：我们完全自管进程生命周期，引擎侧只看到
//! 一个指向插件本地端点的"服务器"，这与 C# 客户端的拓扑完全一致。
//!
//! 插件程序只从程序目录启动：`plugin` 必须是纯文件名（可省略 `.exe`），不从 `PATH` 或绝对路径
//! 查找。这个字段可能来自订阅，放开查找等于让订阅提供方指定本机上的任意程序。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::process::{Child, Command};

use crate::config::Server;

#[cfg(windows)]
mod win {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// Windows Job 对象：句柄关闭（含宿主进程崩溃）时杀死全部成员进程。
    ///
    /// 内核对象句柄可跨线程安全使用；`*mut c_void` 本身不 impl Send，此处显式声明。
    pub struct Job {
        handle: HANDLE,
    }

    // SAFETY: Job 对象句柄是内核对象，其 API 调用线程安全。
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> io::Result<Self> {
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    let err = io::Error::last_os_error();
                    CloseHandle(handle);
                    return Err(err);
                }
                Ok(Self { handle })
            }
        }

        pub fn add_process(&self, child: &Child) -> io::Result<()> {
            unsafe {
                if AssignProcessToJobObject(self.handle, child.as_raw_handle() as _) == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

#[cfg(windows)]
use win::Job;

/// 插件启动失败原因。文案由界面层按语言生成；这里的 Display 只用于日志。
/// `message` 是系统错误（`io::Error`）的文本，随系统语言本地化。
#[derive(Debug, Clone, thiserror::Error)]
pub enum PluginError {
    #[error("server address is empty")]
    EmptyServerAddress,
    #[error("cannot find the plugin program file {plugin:?}")]
    NotFound { plugin: String },
    #[error("failed to start plugin {plugin:?}: {message}")]
    Spawn { plugin: String, message: String },
    #[error("failed to query plugin {plugin:?}: {message}")]
    Running { plugin: String, message: String },
}

/// 运行中的插件实例。
struct RunningPlugin {
    identifier: String,
    child: Child,
    /// 插件监听的本地端点（`SS_LOCAL_HOST:SS_LOCAL_PORT`）。
    local_endpoint: SocketAddr,
}

/// 插件管理器：负责当前会话所需插件进程的启动、重启与回收。
pub struct PluginManager {
    #[cfg(windows)]
    job: Option<Job>,
    running: HashMap<String, RunningPlugin>,
}

impl PluginManager {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            job: match Job::new() {
                Ok(j) => Some(j),
                Err(e) => {
                    tracing::warn!("failed to create plugin job object: {e}");
                    None
                }
            },
            running: HashMap::new(),
        }
    }

    /// 确保指定服务器的插件在运行；返回其本地端点。未配置插件时返回 `Ok(None)`。
    ///
    /// 插件配置变化（identifier 相同但参数不同）时重启进程。
    pub fn ensure_running(
        &mut self,
        server: &Server,
        show_plugin_output: bool,
    ) -> Result<Option<SocketAddr>, PluginError> {
        if server.plugin.trim().is_empty() {
            return Ok(None);
        }
        if server.is_unconfigured() || server.server_port == 0 {
            return Err(PluginError::EmptyServerAddress);
        }

        let identifier = server.identifier();
        // 已在运行且进程未退出：直接复用（配置变化由 controller reload 时 stop_all 处理）
        if let Some(rp) = self.running.get_mut(&identifier) {
            let running = rp
                .child
                .try_wait()
                .map_err(|e| PluginError::Running {
                    plugin: server.plugin.clone(),
                    message: e.to_string(),
                })?
                .is_none();
            if running {
                return Ok(Some(rp.local_endpoint));
            }
        }
        // 已退出：停掉残留句柄后重启
        self.stop(&identifier);

        let endpoint = self.spawn(server, show_plugin_output)?;
        tracing::info!(
            "started plugin \"{}\" for {} -> {}",
            server.plugin,
            identifier,
            endpoint
        );
        Ok(Some(endpoint))
    }

    fn spawn(&mut self, server: &Server, show_plugin_output: bool) -> Result<SocketAddr, PluginError> {
        let local_port = free_tcp_port().map_err(|e| PluginError::Spawn {
            plugin: server.plugin.clone(),
            message: e.to_string(),
        })?;
        let local_endpoint = SocketAddr::from((Ipv4Addr::LOCALHOST, local_port));

        let mut env: HashMap<String, String> = HashMap::new();
        env.insert("SS_REMOTE_HOST".to_string(), server.server.clone());
        env.insert(
            "SS_REMOTE_PORT".to_string(),
            server.server_port.to_string(),
        );
        env.insert(
            "SS_LOCAL_HOST".to_string(),
            local_endpoint.ip().to_string(),
        );
        env.insert("SS_LOCAL_PORT".to_string(), local_port.to_string());
        env.insert("SS_PLUGIN_OPTIONS".to_string(), server.plugin_opts.clone());

        // plugin_args 是原始命令行（对应 C# ProcessStartInfo.Arguments = pluginArgs），
        // 由插件进程自行解析：带引号或空格的参数必须原样透传，不能按空白拆分。
        // 其中 %VAR% 先用插件环境变量、再用父进程环境变量展开
        // （与 C# ExpandEnvironmentVariables 一致）
        let args = expand_env_vars(server.plugin_args.trim(), &env);

        let mut cmd = Command::new(resolve_plugin_program(&crate::working_dir(), &server.plugin)?);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            if !args.is_empty() {
                cmd.raw_arg(&args);
            }
        }
        #[cfg(not(windows))]
        cmd.args(args.split_whitespace());
        cmd.envs(&env).current_dir(crate::working_dir());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW（对应 C# CreateNoWindow = !showPluginOutput）
            if !show_plugin_output {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
        }

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(PluginError::NotFound {
                    plugin: server.plugin.clone(),
                });
            }
            Err(e) => {
                return Err(PluginError::Spawn {
                    plugin: server.plugin.clone(),
                    message: e.to_string(),
                });
            }
        };

        #[cfg(windows)]
        if let Some(job) = &self.job {
            if let Err(e) = job.add_process(&child) {
                tracing::warn!("failed to add plugin to job object: {e}");
            }
        }

        let identifier = server.identifier();
        self.running.insert(
            identifier,
            RunningPlugin {
                identifier: server.identifier(),
                child,
                local_endpoint,
            },
        );
        Ok(local_endpoint)
    }

    /// 停止指定服务器的插件。
    pub fn stop(&mut self, identifier: &str) {
        if let Some(mut rp) = self.running.remove(identifier) {
            tracing::info!("stopping plugin for {identifier}");
            let _ = rp.child.kill();
            let _ = rp.child.wait();
        }
    }

    /// 停止全部插件。
    pub fn stop_all(&mut self) {
        for (_, mut rp) in self.running.drain() {
            tracing::info!("stopping plugin for {}", rp.identifier);
            let _ = rp.child.kill();
            let _ = rp.child.wait();
        }
    }
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PluginManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// 把配置里的 `plugin` 解析为程序目录下的可执行文件。
///
/// 只接受纯文件名：不含路径分隔符与盘符，也不是 `.` / `..`；程序必须就在程序目录里
/// （可省略 `.exe` 后缀）。不从 `PATH` 或绝对路径查找——`plugin` 可能来自订阅，
/// 放开查找等于让订阅提供方指定本机上的任意程序。
fn resolve_plugin_program(dir: &Path, plugin: &str) -> Result<PathBuf, PluginError> {
    let not_found = || PluginError::NotFound {
        plugin: plugin.to_string(),
    };
    let name = plugin.trim();
    let is_bare_name = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['\\', '/', ':']);
    if !is_bare_name {
        tracing::warn!("plugin {plugin:?} is not a plain file name; it must sit in the program directory");
        return Err(not_found());
    }
    let exact = dir.join(name);
    if exact.is_file() {
        return Ok(exact);
    }
    let with_exe = dir.join(format!("{name}.exe"));
    if with_exe.is_file() {
        return Ok(with_exe);
    }
    Err(not_found())
}

/// 对应 C# `GetNextFreeTcpPort`：绑定 port 0 后读取实际端口。
fn free_tcp_port() -> io::Result<u16> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(l.local_addr()?.port())
}

/// `%VAR%` 展开：先自定义变量，再回退到父进程环境变量。
fn expand_env_vars(input: &str, custom: &HashMap<String, String>) -> String {
    let mut result = input.to_string();
    for (k, v) in custom {
        result = result.replace(&format!("%{k}%"), v);
    }
    // vars_os + to_string_lossy：环境变量含非法 Unicode 时不能 panic（这个函数
    // 跑在控制器的命令循环里，panic 会让整个循环停摆）
    for (k, v) in std::env::vars_os() {
        let (k, v) = (k.to_string_lossy(), v.to_string_lossy());
        let pattern = format!("%{k}%");
        if result.contains(&pattern) {
            result = result.replace(&pattern, &v);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_custom_vars_before_parent_env() {
        let mut custom = HashMap::new();
        custom.insert("SS_REMOTE_HOST".to_string(), "192.168.100.1".to_string());
        // 与 ss-c Sip003PluginTest 的 plugin_args 用例一致：逗号分隔的单个参数原样保留
        let args = expand_env_vars("_test,%SS_REMOTE_HOST%", &custom);
        assert_eq!(args, "_test,192.168.100.1");
        // 引号不被改写（由插件进程自己解析）
        let quoted = expand_env_vars("\"C:\\Program Files\\p\\c.json\" -v", &custom);
        assert_eq!(quoted, "\"C:\\Program Files\\p\\c.json\" -v");
    }

    /// 插件只能是程序目录里的纯文件名：不从 PATH、绝对路径或 UNC 路径查找。
    #[test]
    fn plugin_program_must_be_a_file_in_the_program_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("obfs-local.exe"), b"MZ").unwrap();
        let found = resolve_plugin_program(dir.path(), "obfs-local").unwrap();
        assert_eq!(found, dir.path().join("obfs-local.exe"), ".exe may be omitted");
        assert_eq!(resolve_plugin_program(dir.path(), "obfs-local.exe").unwrap(), found);

        // cmd 在 PATH 上，其余是路径写法：一律按找不到处理
        for plugin in [
            "cmd",
            r"C:\Windows\System32\cmd.exe",
            r"\\host\share\p.exe",
            r"..\p.exe",
            ".",
            "",
        ] {
            assert!(
                matches!(
                    resolve_plugin_program(dir.path(), plugin),
                    Err(PluginError::NotFound { .. })
                ),
                "{plugin:?} must not resolve"
            );
        }
    }

    /// 环境变量含非法 Unicode（孤立代理项）时不能 panic：这个函数跑在控制器的
    /// 命令循环里，panic 会让整个循环停摆。
    #[cfg(windows)]
    #[test]
    fn env_var_with_invalid_utf8_does_not_panic() {
        use std::os::windows::ffi::OsStringExt;
        // 0xD800 是孤立代理项，不是合法 Unicode
        let broken = std::ffi::OsString::from_wide(&[0xD800]);
        std::env::set_var("SS_RUST_TEST_BROKEN_UTF8", broken);
        // 断言失败也要把变量摘掉，不让坏环境变量留在测试进程里
        struct RemoveVar(&'static str);
        impl Drop for RemoveVar {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        let _guard = RemoveVar("SS_RUST_TEST_BROKEN_UTF8");
        let expanded = expand_env_vars("x%SS_RUST_TEST_BROKEN_UTF8%", &HashMap::new());
        assert!(expanded.ends_with("x\u{FFFD}"), "got {expanded:?}");
    }
}
