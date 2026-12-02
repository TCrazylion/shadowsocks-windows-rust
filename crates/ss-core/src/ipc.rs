//! 基于 `tokio::net::windows::named_pipe` 的本机实例间转发通信（对应 C# `Controller/Service/IPCService.cs`）。
//!
//! 帧格式与 C# 版保持一致：
//! - 4 字节大端 `i32`：操作码（`OP_OPEN_URL = 1`）
//! - 4 字节大端 `i32`：UTF-8 载荷字节长度（`1..=MAX_PAYLOAD_BYTES`）
//! - 变长 UTF-8 字节：URL 字符串
//!
//! 所有命名管道服务端实例均启用 `reject_remote_clients(true)`，拒绝局域网 SMB 远端连接。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio::sync::oneshot;

/// 打开 `ss://` URL 的 IPC 操作码（与 C# `IPCService.OP_OPEN_URL` 一致）。
pub const OP_OPEN_URL: i32 = 1;
/// 单条 IPC 载荷字节上限（64 KiB），防止畸形帧触发大内存分配。
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
/// 第二实例连接并发送 URL 的默认超时时间。
pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);

const READ_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY_INTERVAL: Duration = Duration::from_millis(20);
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;

/// 生成与单实例互斥量共用同一套 exe 哈希的本机命名管道路径。
pub fn pipe_name(exe: &Path) -> String {
    format!(
        r"\\.\pipe\ShadowsocksRust-{:016x}",
        crate::startup::stable_exe_hash(exe)
    )
}

/// IPC 命名管道服务端生命周期守卫。
///
/// 持有停止信号发送端；调用 [`shutdown`](Self::shutdown) 或被 `Drop` 时通知监听任务退出。
#[derive(Debug)]
pub struct IpcServerGuard {
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl IpcServerGuard {
    /// 主动停止 IPC 服务端监听循环（幂等）。
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for IpcServerGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn create_pipe_server(pipe_name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let mut opts = ServerOptions::new();
    opts.reject_remote_clients(true);
    if first {
        opts.first_pipe_instance(true);
    }
    opts.create(pipe_name)
}

/// 在当前 tokio runtime 上启动命名管道 IPC 服务端。
///
/// 首个管道实例在返回前同步创建（启用 `first_pipe_instance(true)` 与 `reject_remote_clients(true)`），
/// 若管道已被占用或名称非法会立即返回错误。
pub fn spawn_server<F>(pipe_name: String, on_open_url: F) -> anyhow::Result<IpcServerGuard>
where
    F: Fn(String) + Send + Sync + 'static,
{
    let mut server = create_pipe_server(&pipe_name, true)
        .with_context(|| format!("failed to create named pipe server `{pipe_name}`"))?;
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let handler = Arc::new(on_open_url);

    tokio::spawn(async move {
        loop {
            let connected = tokio::select! {
                biased;
                _ = &mut shutdown_rx => {
                    tracing::debug!(pipe = %pipe_name, "IPC named pipe server shutting down");
                    break;
                }
                res = server.connect() => res,
            };

            match connected {
                Ok(()) => {
                    let connected_pipe = server;
                    match create_pipe_server(&pipe_name, false) {
                        Ok(next) => server = next,
                        Err(e) => {
                            tracing::warn!(
                                pipe = %pipe_name,
                                error = %e,
                                "failed to create next IPC pipe instance; stopping listener after current connection"
                            );
                            let handler = Arc::clone(&handler);
                            tokio::spawn(async move {
                                handle_connection(connected_pipe, handler).await;
                            });
                            break;
                        }
                    }

                    let handler = Arc::clone(&handler);
                    tokio::spawn(async move {
                        handle_connection(connected_pipe, handler).await;
                    });
                }
                Err(e) => {
                    tracing::warn!(pipe = %pipe_name, error = %e, "IPC pipe connect failed");
                    match create_pipe_server(&pipe_name, false) {
                        Ok(next) => server = next,
                        Err(create_err) => {
                            tracing::warn!(
                                pipe = %pipe_name,
                                error = %create_err,
                                "failed to recreate IPC pipe server; stopping listener"
                            );
                            break;
                        }
                    }
                }
            }
        }
    });

    Ok(IpcServerGuard {
        shutdown_tx: Some(shutdown_tx),
    })
}

async fn handle_connection<F>(mut pipe: NamedPipeServer, on_open_url: Arc<F>)
where
    F: Fn(String) + Send + Sync + 'static,
{
    match tokio::time::timeout(READ_TIMEOUT, read_frame(&mut pipe)).await {
        Ok(Ok(Some(url))) => on_open_url(url),
        Ok(Ok(None)) => {}
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "failed to read IPC frame");
        }
        Err(_) => {
            tracing::warn!("timed out reading IPC frame");
        }
    }
}

async fn read_frame(pipe: &mut NamedPipeServer) -> std::io::Result<Option<String>> {
    let mut opcode_buf = [0u8; 4];
    pipe.read_exact(&mut opcode_buf).await?;
    let opcode = i32::from_be_bytes(opcode_buf);
    if opcode != OP_OPEN_URL {
        tracing::warn!(opcode, "ignoring IPC frame with unknown opcode");
        return Ok(None);
    }

    let mut len_buf = [0u8; 4];
    pipe.read_exact(&mut len_buf).await?;
    let raw_len = i32::from_be_bytes(len_buf);
    if raw_len <= 0 || (raw_len as usize) > MAX_PAYLOAD_BYTES {
        tracing::warn!(
            len = raw_len,
            max = MAX_PAYLOAD_BYTES,
            "ignoring IPC frame with invalid payload length"
        );
        return Ok(None);
    }

    let mut payload = vec![0u8; raw_len as usize];
    pipe.read_exact(&mut payload).await?;

    match String::from_utf8(payload) {
        Ok(url) => Ok(Some(url)),
        Err(e) => {
            tracing::warn!(error = %e, "ignoring IPC frame with invalid UTF-8 payload");
            Ok(None)
        }
    }
}

/// 异步向本机运行中的首实例发送一条 `ss://` URL。
///
/// 在 `timeout` 截止时间内重试打开命名管道（处理 `ERROR_PIPE_BUSY` 与首实例启动窗口的
/// `ERROR_FILE_NOT_FOUND`），连接后写入大端帧并刷新。
pub async fn send_open_url(pipe_name: &str, url: &str, timeout: Duration) -> anyhow::Result<()> {
    if url.is_empty() {
        anyhow::bail!("IPC URL payload must not be empty");
    }
    if url.len() > MAX_PAYLOAD_BYTES {
        anyhow::bail!(
            "IPC URL payload too large ({} bytes > {} bytes limit)",
            url.len(),
            MAX_PAYLOAD_BYTES
        );
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let mut client = loop {
        match ClientOptions::new().open(pipe_name) {
            Ok(c) => break c,
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(ERROR_PIPE_BUSY) | Some(ERROR_FILE_NOT_FOUND)
                ) =>
            {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return Err(e)
                        .with_context(|| format!("timed out connecting to IPC pipe `{pipe_name}`"));
                }
                let remaining = deadline.saturating_duration_since(now);
                tokio::time::sleep(RETRY_INTERVAL.min(remaining)).await;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("failed to open IPC pipe `{pipe_name}`"));
            }
        }
    };

    let payload = url.as_bytes();
    let mut frame = Vec::with_capacity(8 + payload.len());
    frame.extend_from_slice(&OP_OPEN_URL.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as i32).to_be_bytes());
    frame.extend_from_slice(payload);

    tokio::time::timeout_at(deadline, async {
        client.write_all(&frame).await?;
        client.flush().await?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out writing to IPC pipe `{pipe_name}`"))?
    .with_context(|| format!("failed to write to IPC pipe `{pipe_name}`"))?;

    Ok(())
}

/// 同步阻塞版 `send_open_url`，供第二实例在无多线程 tokio runtime 时直接调用。
pub fn send_open_url_blocking(pipe_name: &str, url: &str, timeout: Duration) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build tokio runtime for IPC client")?;
    rt.block_on(send_open_url(pipe_name, url, timeout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn test_pipe_name(tag: &str) -> String {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).expect("system RNG is available");
        let rand = u64::from_ne_bytes(bytes);
        format!(
            r"\\.\pipe\ShadowsocksRust-test-{}-{}-{:016x}",
            std::process::id(),
            tag,
            rand
        )
    }

    async fn write_raw_frame(pipe: &str, bytes: &[u8]) {
        let deadline = tokio::time::Instant::now() + CLIENT_TIMEOUT;
        let mut client = loop {
            match ClientOptions::new().open(pipe) {
                Ok(c) => break c,
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(ERROR_PIPE_BUSY) | Some(ERROR_FILE_NOT_FOUND)
                    ) && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(RETRY_INTERVAL).await;
                }
                Err(e) => panic!("failed to open test pipe `{pipe}`: {e}"),
            }
        };
        client.write_all(bytes).await.unwrap();
        client.flush().await.unwrap();
    }

    #[test]
    fn pipe_name_uses_stable_exe_hash() {
        let exe = Path::new(r"C:\App\ss-rust.exe");
        assert_eq!(
            pipe_name(exe),
            format!(
                r"\\.\pipe\ShadowsocksRust-{:016x}",
                crate::startup::stable_exe_hash(exe)
            )
        );
    }

    #[tokio::test]
    async fn roundtrip_two_urls_and_clean_shutdown() {
        let pipe = test_pipe_name("s5");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let guard = spawn_server(pipe.clone(), move |url| {
            let _ = tx.send(url);
        })
        .unwrap();

        let url1 = "ss://YWVzLTI1Ni1nY206cGFzcw@127.0.0.1:8388#first";
        let url2 = "ss://YWVzLTI1Ni1nY206cGFzcw@127.0.0.1:8389#second";
        send_open_url(&pipe, url1, CLIENT_TIMEOUT).await.unwrap();
        send_open_url(&pipe, url2, CLIENT_TIMEOUT).await.unwrap();

        let r1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let r2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!([r1, r2], [url1.to_string(), url2.to_string()]);

        drop(guard);
        assert!(tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn blocking_client_roundtrip() {
        let pipe = test_pipe_name("blocking");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = spawn_server(pipe.clone(), move |url| {
            let _ = tx.send(url);
        })
        .unwrap();

        let pipe_for_thread = pipe.clone();
        let expected = "ss://YWVzLTI1Ni1nY206cGFzcw@127.0.0.1:8390#blocking";
        let join = std::thread::spawn(move || {
            send_open_url_blocking(&pipe_for_thread, expected, CLIENT_TIMEOUT).unwrap();
        });

        let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        join.join().unwrap();
        assert_eq!(received, expected);
    }

    #[tokio::test]
    async fn rejects_oversized_payload_and_survives_malformed_frames() {
        let pipe = test_pipe_name("s6");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = spawn_server(pipe.clone(), move |url| {
            let _ = tx.send(url);
        })
        .unwrap();

        // 客户端拒绝超过 64 KiB 的载荷
        let huge = "a".repeat(MAX_PAYLOAD_BYTES + 1);
        assert!(send_open_url(&pipe, &huge, CLIENT_TIMEOUT).await.is_err());

        // 直接发送超限长度声明（i32::MAX）：服务端不得分配内存且继续监听
        let mut oversized_header = Vec::with_capacity(8);
        oversized_header.extend_from_slice(&OP_OPEN_URL.to_be_bytes());
        oversized_header.extend_from_slice(&i32::MAX.to_be_bytes());
        write_raw_frame(&pipe, &oversized_header).await;

        // 直接发送未知操作码帧
        let mut unknown_op = Vec::with_capacity(12);
        unknown_op.extend_from_slice(&99i32.to_be_bytes());
        unknown_op.extend_from_slice(&4i32.to_be_bytes());
        unknown_op.extend_from_slice(b"test");
        write_raw_frame(&pipe, &unknown_op).await;

        // 直接发送非法 UTF-8 载荷帧
        let mut bad_utf8 = Vec::with_capacity(10);
        bad_utf8.extend_from_slice(&OP_OPEN_URL.to_be_bytes());
        bad_utf8.extend_from_slice(&2i32.to_be_bytes());
        bad_utf8.extend_from_slice(&[0xff, 0xfe]);
        write_raw_frame(&pipe, &bad_utf8).await;

        // 畸形帧之后合法帧仍能正常投递
        let valid = "ss://YWVzLTI1Ni1nY206cGFzcw@127.0.0.1:8391#survived";
        send_open_url(&pipe, valid, CLIENT_TIMEOUT).await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, valid);
    }

    #[tokio::test]
    async fn client_times_out_when_no_server() {
        let pipe = test_pipe_name("s7-missing");
        let start = std::time::Instant::now();
        let res = send_open_url(&pipe, "ss://timeout-test", Duration::from_millis(150)).await;
        assert!(res.is_err() && start.elapsed() < Duration::from_secs(2));
    }
}
