//! HTTP 传输抽象（`HttpTransport`）与两种实现：`reqwest`（生产）+ 内存 mock（测试）。
//!
//! # 为什么要 trait（core/01 §13「net 层」）
//!
//! 业务代码（[`super::client::ApiClient`]）只依赖 [`HttpTransport`]，因此：
//!
//! - 单元/集成测试用 [`MemoryTransport`] 预置响应并断言请求构造，**不联网**；
//! - 桌面/Android 宿主可注入自定义传输（代理、诊断、离线回放）；
//! - `net` 的其余模块不出现 `reqwest` 类型（生产实现隔离在 [`ReqwestTransport`]）。
//!
//! # 线程与敏感数据
//!
//! - trait 要求 `Send + Sync + 'static`，返回 [`BoxFuture`]（`Send`），因此可跨 `tokio` 任务；
//! - [`HttpRequest`] 的 `Debug` **脱敏**：`Authorization` 头显示 `<redacted>`、请求体只显示
//!   字节数（注册体含密码、登录体含签名，都不得进日志）；
//! - [`HttpResponse`] 的 `Debug` 只打印状态码与体长度（响应体可能含消息正文）。

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::StreamExt;

use crate::config::HttpSettings;
use crate::error::{CoreError, TransportKind};

use super::NET_USER_AGENT;

/// `Send` 的装箱 future（避免引入 `async-trait`/`futures` 宏依赖）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// HTTP 方法（协议只用 GET/POST/PATCH/DELETE，草案 §10）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    /// `GET`（读端点；不含 body）。
    Get,
    /// `POST`（写端点/登录/发送）。
    Post,
    /// `PATCH`（设备名/群资料等；本批次仅保留能力）。
    Patch,
    /// `DELETE`（登出以外的最小集预留）。
    Delete,
}

impl HttpMethod {
    /// 线上方法名。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// 流式文件上传 body 引用：路径 **只留在本地传输层，不进 HTTP 头/日志**。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadFileBody {
    /// 本地文件路径。
    pub path: PathBuf,
    /// 文件实际字节数（Content-Length / 进度总量）。
    pub size: u64,
}

/// 一次 HTTP 请求（绝对 URL + 头 + 可选 body）。
///
/// `Debug` 脱敏（见模块文档）：`Authorization` 头与请求体内容不输出。
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// 方法。
    pub method: HttpMethod,
    /// 绝对 URL（`http(s)://host[:port]/path?query`）。
    pub url: String,
    /// 请求头（`(name, value)`；名字大小写不敏感比较）。
    pub headers: Vec<(String, String)>,
    /// 请求体字节（JSON 或裸文件字节；`None` = 无 body）。
    pub body: Option<Vec<u8>>,
    /// 上传专用：按路径流式发送文件（`body` 必须为 `None`）；不读整文件入内存。
    pub file_body: Option<UploadFileBody>,
}

impl HttpRequest {
    /// 构造无 body 请求。
    #[must_use]
    pub fn new(method: HttpMethod, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: None,
            file_body: None,
        }
    }

    /// 追加/覆盖一个请求头（同名先删后加，避免重复）。
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        self.headers
            .retain(|(existing, _)| !existing.eq_ignore_ascii_case(&name));
        self.headers.push((name, value.into()));
        self
    }

    /// 设置请求体（调用方负责 `Content-Type`/`Content-Length` 语义）。
    #[must_use]
    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// 设置上传文件 body（流式；`Content-Length` 由调用方设为 `size`）。
    #[must_use]
    pub fn with_file_body(mut self, path: impl Into<PathBuf>, size: u64) -> Self {
        self.file_body = Some(UploadFileBody {
            path: path.into(),
            size,
        });
        self
    }

    /// 读取请求头（名字大小写不敏感）。
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// `Authorization` 头是否为 `Bearer <token>`（只判断形态，不返回 token）。
    #[must_use]
    pub fn has_bearer_auth(&self) -> bool {
        self.header("authorization")
            .is_some_and(|value| value.starts_with("Bearer ") && value.len() > "Bearer ".len())
    }
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let value = if name.eq_ignore_ascii_case("authorization") {
                    "<redacted>"
                } else {
                    value.as_str()
                };
                (name.as_str(), value)
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("body_len", &self.body.as_ref().map(Vec::len))
            .field("file_size", &self.file_body.as_ref().map(|file| file.size))
            .finish()
    }
}

/// 一次 HTTP 响应（状态码 + 头 + 完整 body）。
#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// 响应头（名字保留服务端大小写）。
    pub headers: Vec<(String, String)>,
    /// 响应体字节。
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// 构造响应。
    #[must_use]
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// 读取响应头（名字大小写不敏感）。
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// 是否为 2xx。
    #[must_use]
    pub const fn is_success(&self) -> bool {
        self.status >= 200 && self.status < 300
    }

    /// 响应体按 UTF-8 文本视图（诊断用；失败返回 `None`，不吞字节）。
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        std::str::from_utf8(&self.body).ok()
    }
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// 可注入的 HTTP 传输。
///
/// 实现必须是 `Send + Sync + 'static`；返回的 future 必须 `Send`（宿主可能在多线程
/// runtime 上 `spawn`）。契约：
///
/// - 只负责发请求/收完整响应，**不做错误信封解析**（由 [`super::client::ApiClient`] 统一做）；
/// - 状态码非 2xx **不返回 `Err`**（交给上层映射，保证 `Protocol.details` 不丢）；
/// - 传输层错误（DNS/连接/超时/响应不完整）返回 [`CoreError::Transport`]。
pub trait HttpTransport: Send + Sync + 'static {
    /// 发送一次请求并等待完整响应。
    fn execute<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>>;

    /// 发送一次流式文件上传并回报已写出的字节数（0..=total）。
    ///
    /// 约定：
    /// - 请求的 `file_body` 必须由实现按块读取并发送，**不得把整文件读入 Vec**（生产实现）；
    /// - 测试/自定义 transport 默认实现可退化为读文件后调用 `execute`（仅测试便利）；
    /// - `progress(sent,total)` 单调、total 为文件大小；是否节流由调用方做；
    /// - 调用方 drop 返回的 future 即取消请求（reqwest 中止连接）。
    fn execute_upload_with_progress<'a>(
        &'a self,
        mut request: HttpRequest,
        progress: &'a (dyn Fn(u64, u64) + Send + Sync),
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>> {
        let file_body = request.file_body.take();
        Box::pin(async move {
            if let Some(file) = file_body {
                let mut source = match std::fs::File::open(&file.path) {
                    Ok(file) => file,
                    Err(error) => {
                        return Err(CoreError::Transport {
                            kind: TransportKind::Http,
                            message: format!("打开上传文件失败：{error}"),
                            retryable: false,
                        });
                    }
                };
                let mut buffer = vec![0_u8; 64 * 1024];
                let mut bytes = Vec::with_capacity(
                    usize::try_from(file.size).unwrap_or(0).min(8 * 1024 * 1024),
                );
                loop {
                    let read = match std::io::Read::read(&mut source, &mut buffer) {
                        Ok(read) => read,
                        Err(error) => {
                            return Err(CoreError::Transport {
                                kind: TransportKind::Http,
                                message: format!("读取上传文件失败：{error}"),
                                retryable: false,
                            });
                        }
                    };
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                    progress(bytes.len() as u64, file.size);
                }
                request.body = Some(bytes);
            }
            self.execute(request).await
        })
    }

    /// 发送一次下载请求并在收到字节时回报进度（`received`、`total` 可未知）。
    ///
    /// 默认实现退化为 [`Self::execute`]（一次性完成；测试/自定义传输无需实现）。
    /// `reqwest` 实现使用 `bytes_stream()` 实时分块，以支持下载进度与取消（调用方
    /// 可 drop 返回的 future 来中止请求）。
    fn execute_with_download_progress<'a>(
        &'a self,
        request: HttpRequest,
        progress: &'a (dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>> {
        let future = self.execute(request);
        Box::pin(async move {
            let response = future.await?;
            let total = response.body.len() as u64;
            progress(total, Some(total));
            Ok(response)
        })
    }
}

/// 生产实现：`reqwest`（rustls，无 OpenSSL）。
///
/// 连接超时/总超时取 [`HttpSettings`]（core/02 §6.1）；SSE 不走本实现
/// （由 `sync::client` 自己建流式请求）。
#[derive(Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    /// 按内核 HTTP 设置构建连接池（不联网；仅创建客户端）。
    pub fn new(settings: &HttpSettings) -> Result<Self, CoreError> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(settings.connect_timeout)
            .user_agent(NET_USER_AGENT)
            .tcp_nodelay(true);
        if let Some(timeout) = settings.request_timeout {
            builder = builder.timeout(timeout);
        }
        let client = builder.build().map_err(|error| CoreError::Transport {
            kind: TransportKind::Connect,
            message: format!("构建 HTTP 客户端失败：{}", sanitize_reqwest(&error)),
            retryable: false,
        })?;
        Ok(Self { client })
    }
}

impl fmt::Debug for ReqwestTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReqwestTransport")
    }
}

impl HttpTransport for ReqwestTransport {
    fn execute<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>> {
        Box::pin(async move {
            let method = match request.method {
                HttpMethod::Get => reqwest::Method::GET,
                HttpMethod::Post => reqwest::Method::POST,
                HttpMethod::Patch => reqwest::Method::PATCH,
                HttpMethod::Delete => reqwest::Method::DELETE,
            };
            let mut builder = self.client.request(method, &request.url);
            for (name, value) in &request.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = request.body {
                builder = builder.body(body);
            }
            let response = builder
                .send()
                .await
                .map_err(|error| map_reqwest_error(&error))?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|value| (name.as_str().to_owned(), value.to_owned()))
                })
                .collect();
            let body = response
                .bytes()
                .await
                .map_err(|error| map_reqwest_error(&error))?
                .to_vec();
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }

    fn execute_upload_with_progress<'a>(
        &'a self,
        mut request: HttpRequest,
        progress: &'a (dyn Fn(u64, u64) + Send + Sync),
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>> {
        Box::pin(async move {
            let Some(file) = request.file_body.take() else {
                return self.execute(request).await;
            };
            let total = file.size;
            let source = match tokio::fs::File::open(&file.path).await {
                Ok(source) => source,
                Err(error) => {
                    return Err(CoreError::Transport {
                        kind: TransportKind::Http,
                        message: format!("打开上传文件失败：{error}"),
                        retryable: false,
                    });
                }
            };
            let sent = Arc::new(AtomicU64::new(0));
            let sent_stream = Arc::clone(&sent);
            let stream =
                futures_util::stream::unfold((source, 0_u64), move |(mut source, offset)| {
                    let sent_counter = Arc::clone(&sent_stream);
                    async move {
                        let mut buffer = vec![0_u8; 64 * 1024];
                        match tokio::io::AsyncReadExt::read(&mut source, &mut buffer).await {
                            Ok(0) => None,
                            Ok(read) => {
                                let next = offset + read as u64;
                                sent_counter.store(next, Ordering::SeqCst);
                                Some((
                                    Ok::<Vec<u8>, std::io::Error>(buffer[..read].to_vec()),
                                    (source, next),
                                ))
                            }
                            Err(error) => Some((Err(error), (source, offset))),
                        }
                    }
                });
            let mut builder = self
                .client
                .request(reqwest::Method::POST, &request.url)
                .timeout(Duration::from_secs(35 * 60))
                .body(reqwest::Body::wrap_stream(stream));
            for (name, value) in &request.headers {
                if name.eq_ignore_ascii_case("content-length") {
                    continue;
                }
                builder = builder.header(name.as_str(), value.as_str());
            }
            builder = builder.header("Content-Length", total.to_string());
            let send = async move {
                let response = builder
                    .send()
                    .await
                    .map_err(|error| map_reqwest_error(&error))?;
                let status = response.status().as_u16();
                let headers = response
                    .headers()
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|value| (name.as_str().to_owned(), value.to_owned()))
                    })
                    .collect();
                let body = response
                    .bytes()
                    .await
                    .map_err(|error| map_reqwest_error(&error))?
                    .to_vec();
                Ok::<HttpResponse, CoreError>(HttpResponse {
                    status,
                    headers,
                    body,
                })
            };
            tokio::pin!(send);
            let mut last = 0_u64;
            loop {
                tokio::select! {
                    result = &mut send => {
                        let result = result?;
                        let sent_now = sent.load(Ordering::SeqCst);
                        if sent_now > last {
                            progress(sent_now, total);
                        }
                        return Ok(result);
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        let sent_now = sent.load(Ordering::SeqCst);
                        if sent_now > last {
                            last = sent_now;
                            progress(last, total);
                        }
                    }
                }
            }
        })
    }

    fn execute_with_download_progress<'a>(
        &'a self,
        request: HttpRequest,
        progress: &'a (dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>> {
        Box::pin(async move {
            let method = match request.method {
                HttpMethod::Get => reqwest::Method::GET,
                HttpMethod::Post => reqwest::Method::POST,
                HttpMethod::Patch => reqwest::Method::PATCH,
                HttpMethod::Delete => reqwest::Method::DELETE,
            };
            let mut builder = self.client.request(method, &request.url);
            for (name, value) in &request.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = request.body {
                builder = builder.body(body);
            }
            let response = builder
                .send()
                .await
                .map_err(|error| map_reqwest_error(&error))?;
            let status = response.status().as_u16();
            let total = response
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let headers = response
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|value| (name.as_str().to_owned(), value.to_owned()))
                })
                .collect();
            progress(0, total);
            let mut body = Vec::with_capacity(
                total
                    .and_then(|size| usize::try_from(size).ok())
                    .unwrap_or(0)
                    .min(8 * 1024 * 1024),
            );
            let mut received = 0_u64;
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|error| map_reqwest_error(&error))?;
                received = received.saturating_add(chunk.len() as u64);
                body.extend_from_slice(&chunk);
                progress(received, total);
            }
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }
}

/// 传输层错误 → `CoreError::Transport`（不含 URL 中的敏感 query；core/03 §8）。
fn map_reqwest_error(error: &reqwest::Error) -> CoreError {
    let (kind, retryable) = if error.is_timeout() {
        (TransportKind::Timeout, true)
    } else if error.is_connect() {
        (TransportKind::Connect, true)
    } else if error.is_decode() {
        (TransportKind::Decode, false)
    } else {
        (TransportKind::Http, true)
    };
    CoreError::Transport {
        kind,
        message: sanitize_reqwest(error),
        retryable,
    }
}

/// `reqwest::Error` 文本清理：去掉 URL（可能含 query）与内部来源链，只留类型化描述。
#[must_use]
pub fn sanitize_reqwest(error: &reqwest::Error) -> String {
    let url = error.url().map(reqwest::Url::as_str);
    let text = error.to_string();
    match url {
        Some(url) if !url.is_empty() => text.replace(url, "<url>"),
        _ => text,
    }
}

/// 内存 mock 传输（测试/诊断；记录全部请求、按队列返回预置响应）。
///
/// 线程安全；`respond_*` 追加响应，`requests()` 取已记录请求快照。
#[derive(Default)]
pub struct MemoryTransport {
    inner: Mutex<MemoryInner>,
}

#[derive(Default)]
struct MemoryInner {
    responses: VecDeque<Result<HttpResponse, CoreError>>,
    requests: Vec<HttpRequest>,
}

impl MemoryTransport {
    /// 空 mock（无预置响应时请求返回 `Internal` 错误，测试应立即失败）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 预置一个 200 成功响应；`body` 为业务 JSON 对象，自动补 `ok:true`。
    pub fn respond_ok(&self, body: serde_json::Value) {
        let mut value = match body {
            serde_json::Value::Object(map) => serde_json::Value::Object(map),
            other => {
                let mut map = serde_json::Map::new();
                map.insert("data".to_owned(), other);
                serde_json::Value::Object(map)
            }
        };
        if let serde_json::Value::Object(map) = &mut value {
            map.insert("ok".to_owned(), serde_json::Value::Bool(true));
        }
        self.push_response(Ok(HttpResponse {
            status: 200,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: serde_json::to_vec(&value).unwrap_or_default(),
        }));
    }

    /// 预置任意状态码的失败信封（`{ok:false,code,message,details?}`）。
    pub fn respond_error(&self, status: u16, code: &str, message: &str) {
        self.respond_error_with_details(status, code, message, None);
    }

    /// 预置带 `details` 的失败信封（草案 §1.2）。
    pub fn respond_error_with_details(
        &self,
        status: u16,
        code: &str,
        message: &str,
        details: Option<serde_json::Value>,
    ) {
        let mut body = serde_json::json!({
            "ok": false,
            "code": code,
            "message": message,
        });
        if let Some(details) = details
            && let serde_json::Value::Object(map) = &mut body
        {
            map.insert("details".to_owned(), details);
        }
        self.push_response(Ok(HttpResponse {
            status,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: serde_json::to_vec(&body).unwrap_or_default(),
        }));
    }

    /// 预置原始响应（二进制下载等）。
    pub fn respond_raw(&self, response: HttpResponse) {
        self.push_response(Ok(response));
    }

    /// 预置一次传输层失败（模拟断网/超时）。
    pub fn fail_next(&self, error: CoreError) {
        self.push_response(Err(error));
    }

    fn push_response(&self, response: Result<HttpResponse, CoreError>) {
        lock(&self.inner).responses.push_back(response);
    }

    /// 已记录请求的快照（按发送顺序）。
    #[must_use]
    pub fn requests(&self) -> Vec<HttpRequest> {
        lock(&self.inner).requests.clone()
    }

    /// 取走已记录请求（测试断言后清空）。
    #[must_use]
    pub fn take_requests(&self) -> Vec<HttpRequest> {
        std::mem::take(&mut lock(&self.inner).requests)
    }

    /// 最近一条请求。
    #[must_use]
    pub fn last_request(&self) -> Option<HttpRequest> {
        lock(&self.inner).requests.last().cloned()
    }

    /// 已记录的请求数。
    #[must_use]
    pub fn request_count(&self) -> usize {
        lock(&self.inner).requests.len()
    }

    /// 尚未消费的预置响应数（测试可断言「请求数 == 响应数」）。
    #[must_use]
    pub fn pending_responses(&self) -> usize {
        lock(&self.inner).responses.len()
    }
}

impl fmt::Debug for MemoryTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = lock(&self.inner);
        f.debug_struct("MemoryTransport")
            .field("requests", &inner.requests.len())
            .field("pending_responses", &inner.responses.len())
            .finish()
    }
}

impl HttpTransport for MemoryTransport {
    fn execute<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>> {
        let response = {
            let mut inner = lock(&self.inner);
            inner.requests.push(request);
            inner.responses.pop_front().unwrap_or_else(|| {
                Err(CoreError::Internal {
                    incident_id: "memory-transport-no-response".to_owned(),
                })
            })
        };
        Box::pin(async move { response })
    }
}

/// 取锁并忽略 poison（poison 只说明某次持锁线程 panic，数据仍可用）。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
