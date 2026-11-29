//! Owned Kimi REST adapter. The MCP Gateway still owns selection and approval.
//! No target-page request, model credential lookup, redirect, or retry occurs here.
use crate::{
    broker_generated as broker_wire,
    credentials::HeaderCredential,
    daily::{HttpPermit, Permit},
    tushare_oauth::{Diagnostic, Event, Failure, Stage},
    web_retrieval_generated as wire,
};
use codex_exec_server::{HttpHeader, HttpRedirectPolicy, HttpRequestParams};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    net::Ipv4Addr,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use wire::ErrorCode;

const API_ORIGIN: &str = "https://api.moonshot.cn";

pub fn legacy_descriptors() -> Vec<Tool> {
    serde_json::from_str(wire::LEGACY_TOOLS_JSON).expect("canonical legacy descriptors")
}

#[path = "kimi_web_content.rs"]
mod content;

pub fn requires_full_budget(tool: &str, args: &Map<String, Value>) -> Result<bool, ErrorCode> {
    Ok(Arguments::parse(tool, args)?.content_mode())
}

pub fn descriptors() -> Vec<Tool> {
    serde_json::from_str(wire::TOOLS_JSON).expect("canonical web retrieval descriptors")
}

fn public_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && octets[0] != 0
        && octets[0] < 240
        && !(octets[0] == 100 && (64..=127).contains(&octets[1]))
}

// This is a parameter constraint, not a local crawler or DNS lookup.
fn public_url(value: &str) -> bool {
    if value.chars().any(char::is_control) || value.chars().count() > 4096 {
        return false;
    }
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => public_ipv4(ip),
        Some(url::Host::Ipv6(ip)) => {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_unique_local()
                && !ip.is_unicast_link_local()
                && ip.to_ipv4_mapped().is_none_or(public_ipv4)
        }
        Some(url::Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            !host.is_empty()
                && host != "localhost"
                && !host.ends_with(".localhost")
                && !host.ends_with(".local")
                && !host.ends_with(".internal")
        }
        None => false,
    }
}

enum Arguments {
    Search(wire::SearchArguments),
    Fetch(wire::FetchArguments),
    Pro(wire::ProArguments),
}
impl Arguments {
    fn parse(name: &str, args: &Map<String, Value>) -> Result<Self, ErrorCode> {
        let value = Value::Object(args.clone());
        match name {
            wire::SEARCH_TOOL_NAME => serde_json::from_value(value)
                .map(Self::Search)
                .map_err(|_| ErrorCode::InvalidArguments),
            wire::PRO_TOOL_NAME => serde_json::from_value(value)
                .map(Self::Pro)
                .map_err(|_| ErrorCode::InvalidArguments),
            wire::FETCH_TOOL_NAME => {
                let args: wire::FetchArguments =
                    serde_json::from_value(value).map_err(|_| ErrorCode::InvalidArguments)?;
                if !public_url(&args.url) {
                    return Err(ErrorCode::InvalidArguments);
                }
                Ok(Self::Fetch(args))
            }
            _ => Err(ErrorCode::InvalidArguments),
        }
    }
    fn content_mode(&self) -> bool {
        matches!(self, Self::Pro(_))
            || matches!(self, Self::Search(a) if a.include_content.unwrap_or(false))
    }
    fn path(&self) -> &'static str {
        match self {
            Self::Search(_) => wire::SEARCH_PATH,
            Self::Fetch(_) => wire::FETCH_PATH,
            Self::Pro(_) => wire::PRO_PATH,
        }
    }
    fn body(&self) -> Value {
        match self {
            Self::Search(args) => json!({"text_query": args.query, "limit": args.effective_limit(),
                "timeout_seconds": if self.content_mode() {wire::CONTENT_SEARCH_TIMEOUT_SECONDS} else {wire::SEARCH_TIMEOUT_SECONDS}, "include_content": args.include_content.unwrap_or(false)}),
            Self::Pro(args) => {
                let mut body = json!({"text_query":args.query,"limit":args.effective_limit(),"timeout_seconds":wire::CONTENT_SEARCH_TIMEOUT_SECONDS});
                if let Some(sites) = &args.sites {
                    body["sites"] = json!(sites);
                }
                if let Some(window) = &args.time_window {
                    body["time_window"] = json!(window);
                }
                body
            }
            Self::Fetch(args) => json!({"url": args.url}),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RetrievalFailure {
    Tool(ErrorCode),
    UrlBlocked,
}

impl From<ErrorCode> for RetrievalFailure {
    fn from(code: ErrorCode) -> Self {
        Self::Tool(code)
    }
}

struct HttpReply {
    status: u16,
    body: Vec<u8>,
}
type HttpFuture<'a> = Pin<Box<dyn Future<Output = Result<HttpReply, ErrorCode>> + Send + 'a>>;
trait Transport: Send + Sync {
    fn request(&self, request: HttpRequestParams) -> HttpFuture<'_>;
}
struct StreamingHttp;
fn append_chunk(bytes: &mut Vec<u8>, chunk: &[u8]) -> Result<(), ErrorCode> {
    if bytes.len().saturating_add(chunk.len()) > wire::MAX_RESPONSE_BYTES {
        return Err(ErrorCode::ResponseTooLarge);
    }
    bytes.extend_from_slice(chunk);
    Ok(())
}
impl Transport for StreamingHttp {
    fn request(&self, request: HttpRequestParams) -> HttpFuture<'_> {
        Box::pin(async move {
            let started = Instant::now();
            let budget =
                Duration::from_millis(request.timeout_ms.unwrap_or(wire::HTTP_TIMEOUT_MS as u64));
            let failed = || {
                if started.elapsed() >= budget {
                    ErrorCode::Timeout
                } else {
                    ErrorCode::Unavailable
                }
            };
            // The general fixed HttpClient retains reqwest's protocol retry
            // default. This adapter explicitly disables it for paid requests.
            let client = reqwest::Client::builder()
                .retry(reqwest::retry::never())
                .redirect(reqwest::redirect::Policy::none())
                .timeout(budget)
                .connect_timeout(budget)
                .build()
                .map_err(|_| ErrorCode::Unavailable)?;
            let method = reqwest::Method::from_bytes(request.method.as_bytes())
                .map_err(|_| ErrorCode::InvalidArguments)?;
            let mut outgoing = client.request(method, &request.url);
            for header in request.headers {
                outgoing = outgoing.header(header.name.as_str(), header.value.as_str());
            }
            if let Some(body) = request.body {
                outgoing = outgoing.body(body.0);
            }
            let mut response = outgoing.send().await.map_err(|_| failed())?;
            let status = response.status().as_u16();
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
                append_chunk(&mut body, &chunk)?;
            }
            Ok(HttpReply { status, body })
        })
    }
}

pub struct Backend {
    credential: HeaderCredential,
    http: Arc<dyn Transport>,
    permit: Arc<HttpPermit>,
    serial: tokio::sync::Mutex<()>,
    cancelled: CancellationToken,
}
impl Backend {
    pub fn load() -> Result<Arc<Self>, Failure> {
        let credential = crate::model_credentials::kimi().ok_or(Failure::NotAuthorized)?;
        Ok(Self::new(credential, Arc::new(StreamingHttp)))
    }
    fn new(credential: HeaderCredential, http: Arc<dyn Transport>) -> Arc<Self> {
        let permit = Arc::new(HttpPermit::default());
        permit.1.remember(&credential.value);
        Arc::new(Self {
            credential,
            http,
            permit,
            serial: tokio::sync::Mutex::new(()),
            cancelled: CancellationToken::new(),
        })
    }
    pub fn available(&self) -> bool {
        !self.cancelled.is_cancelled() && self.permit.1.available()
    }
    pub fn revoke(&self) {
        self.cancelled.cancel();
    }
    pub async fn close(&self) {
        self.revoke();
        // The bounded original HTTP operation retains its owner until completion.
        let _guard = self.serial.lock().await;
    }
    pub fn contains(&self, tool: &str) -> bool {
        matches!(
            tool,
            wire::SEARCH_TOOL_NAME | wire::PRO_TOOL_NAME | wire::FETCH_TOOL_NAME
        )
    }
    pub fn review(
        &self,
        tool: &str,
        args: &Map<String, Value>,
    ) -> Result<broker_wire::ReviewProjection, ErrorCode> {
        self.review_profile(tool, args, false)
    }
    pub fn review_legacy(
        &self,
        tool: &str,
        args: &Map<String, Value>,
    ) -> Result<broker_wire::ReviewProjection, ErrorCode> {
        self.review_profile(tool, args, true)
    }
    fn review_profile(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        legacy: bool,
    ) -> Result<broker_wire::ReviewProjection, ErrorCode> {
        let arguments = Value::Object(args.clone());
        if !self.permit.1.safe(&arguments) {
            return Err(ErrorCode::InvalidArguments);
        }
        let parsed = Arguments::parse(tool, args)?;
        let (title, summary) = match parsed {
            Arguments::Search(args) => ("Kimi Basic 网页搜索", format!("只读搜索，最多 {} 条；请求正文：{}。按次计费0.01元；本次批准一次请求，不自动重试，正文可能缺失或截断。", args.effective_limit(), if args.include_content.unwrap_or(false) {"是"} else {"否"})),
            Arguments::Pro(args) => ("Kimi Pro 网页搜索",format!("只读问答检索，最多 {} 条相关正文片段；站点/日期以完整参数为准。按次计费0.015元，本次批准一次请求；缺片段不等于免费，不自动重试。",args.effective_limit())),
            Arguments::Fetch(_) => ("Kimi 网页读取", "只读获取指定公开网页的 Markdown 正文。网页地址将发给 Kimi，服务按次计费；本次批准仅允许一次请求，不自动重试，不承诺 JavaScript 渲染。".into()),
        };
        let definition = (if legacy {
            legacy_descriptors()
        } else {
            descriptors()
        })
        .into_iter()
        .find(|d| d.name == tool)
        .ok_or(ErrorCode::InvalidArguments)?;
        let bytes = serde_json::to_vec(&definition).map_err(|_| ErrorCode::InvalidArguments)?;
        let encoded = serde_json::to_string(&arguments).map_err(|_| ErrorCode::InvalidArguments)?;
        if encoded.len() > broker_wire::GENERIC_MAX_REVIEW_ARGUMENTS_BYTES {
            return Err(ErrorCode::InvalidArguments);
        }
        Ok(broker_wire::ReviewProjection {
            title: title.into(),
            summary,
            risk: "read".into(),
            arguments_json: Some(encoded),
            schema_digest: Some(format!("{:x}", Sha256::digest(bytes))),
        })
    }
    fn request(
        &self,
        url: String,
        body: Option<Value>,
        deadline: Instant,
        full_budget: bool,
    ) -> Result<HttpRequestParams, ErrorCode> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let budget = if full_budget {
            wire::CONTENT_HTTP_TIMEOUT_MS
        } else {
            wire::HTTP_TIMEOUT_MS
        };
        if full_budget && remaining < Duration::from_millis(budget as u64) {
            return Err(ErrorCode::Timeout);
        }
        let timeout = remaining
            .min(Duration::from_millis(budget as u64))
            .as_millis() as u64;
        if timeout == 0 {
            return Err(ErrorCode::Timeout);
        }
        let method = if body.is_some() { "POST" } else { "GET" };
        if !(method == "POST"
            && [
                format!("{API_ORIGIN}{}", wire::SEARCH_PATH),
                format!("{API_ORIGIN}{}", wire::PRO_PATH),
                format!("{API_ORIGIN}{}", wire::FETCH_PATH),
            ]
            .contains(&url))
        {
            return Err(ErrorCode::InvalidArguments);
        }
        Ok(HttpRequestParams {
            method: method.into(),
            url,
            headers: vec![
                HttpHeader {
                    name: "Authorization".into(),
                    value: self.credential.value.clone(),
                },
                HttpHeader {
                    name: "Content-Type".into(),
                    value: "application/json".into(),
                },
                HttpHeader {
                    name: "Accept".into(),
                    value: "application/json".into(),
                },
            ],
            body: body.map(|v| serde_json::to_vec(&v).expect("JSON request").into()),
            timeout_ms: Some(timeout),
            redirect_policy: HttpRedirectPolicy::Stop,
            request_id: uuid::Uuid::new_v4().to_string(),
            stream_response: true,
        })
    }
    async fn send(
        &self,
        mut request: HttpRequestParams,
        deadline: Instant,
        diagnostic: &Diagnostic,
    ) -> Result<HttpReply, ErrorCode> {
        let budget = Duration::from_millis(request.timeout_ms.expect("bounded HTTP request"));
        let deadline = deadline.min(Instant::now() + budget);
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        if timeout == 0 {
            return Err(ErrorCode::Timeout);
        }
        request.timeout_ms = Some(timeout);
        diagnostic.emit(Stage::WebHttpSend, Event::Request, None, None);
        let result =
            match tokio::time::timeout_at(deadline.into(), self.http.request(request)).await {
                Ok(result) => result,
                Err(_) => {
                    diagnostic.emit(Stage::WebHttpResponse, Event::Expired, None, None);
                    return Err(ErrorCode::Timeout);
                }
            };
        match &result {
            Ok(reply) => diagnostic.emit(
                Stage::WebHttpResponse,
                Event::Response,
                Some(reply.status),
                None,
            ),
            Err(ErrorCode::Timeout) => {
                diagnostic.emit(Stage::WebHttpResponse, Event::Expired, None, None)
            }
            Err(_) => diagnostic.emit(
                Stage::WebHttpResponse,
                Event::TransportUnavailable,
                None,
                None,
            ),
        }
        result
    }
    pub fn prepare(&self) -> Result<(), Failure> {
        // REST invocation support is local; credentials/entitlement are checked
        // only by the user's actual approved Search/Fetch request.
        if !self.available() {
            return Err(Failure::Cancelled);
        }
        if descriptors().len() != 3 {
            return Err(Failure::InvalidMetadata);
        }
        Ok(())
    }
    pub async fn execute(
        &self,
        tool: &str,
        args: Map<String, Value>,
        permit: Permit,
        diagnostic: Diagnostic,
    ) -> CallToolResult {
        let result = self.retrieve(tool, args, permit, &diagnostic).await;
        result.unwrap_or_else(|failure| {
            error_result(match failure {
                RetrievalFailure::Tool(code) => code,
                RetrievalFailure::UrlBlocked => ErrorCode::PermissionDenied,
            })
        })
    }
    pub(crate) async fn retrieve(
        &self,
        tool: &str,
        args: Map<String, Value>,
        permit: Permit,
        diagnostic: &Diagnostic,
    ) -> Result<CallToolResult, RetrievalFailure> {
        let _guard = self.serial.lock().await;
        self.review(tool, &args)?;
        if !self.available() || permit.request.is_cancelled() || permit.lease.is_cancelled() {
            return Err(ErrorCode::Cancelled.into());
        }
        if Instant::now() >= permit.deadline {
            return Err(ErrorCode::Timeout.into());
        }
        let arguments = Arguments::parse(tool, &args)?;
        let request = self.request(
            format!("{API_ORIGIN}{}", arguments.path()),
            Some(arguments.body()),
            permit.deadline,
            arguments.content_mode(),
        )?;
        let reviewed = Value::Object(args);
        self.permit.arm(
            Permit {
                tool: tool.into(),
                arguments: reviewed.clone(),
                request: permit.request.clone(),
                lease: permit.lease.clone(),
                backend: self.cancelled.clone(),
                deadline: permit.deadline,
            },
            diagnostic.clone(),
        );
        if !self.permit.take_call(tool, &reviewed) {
            self.permit.clear();
            return Err(ErrorCode::Cancelled.into());
        }
        // Consume before the sole send. No retries or alternate endpoint follows.
        if arguments.content_mode()
            && permit.deadline.saturating_duration_since(Instant::now())
                < Duration::from_millis(wire::CONTENT_HTTP_TIMEOUT_MS as u64)
        {
            return Err(ErrorCode::Timeout.into());
        }
        let response = self.send(request, permit.deadline, diagnostic).await;
        if !self.available() || permit.request.is_cancelled() || permit.lease.is_cancelled() {
            return Err(ErrorCode::Cancelled.into());
        }
        if Instant::now() >= permit.deadline {
            return Err(ErrorCode::Timeout.into());
        }
        let reply = response?;
        let fetch = matches!(arguments, Arguments::Fetch(_));
        if fetch
            && reply.status == 403
            && serde_json::from_slice::<Value>(&reply.body).is_ok_and(|body| {
                body.pointer("/error/type").and_then(Value::as_str) == Some("security_risk")
            })
        {
            diagnostic.emit(Stage::WebNormalize, Event::UrlBlocked, None, None);
            return Err(RetrievalFailure::UrlBlocked);
        }
        status_error(reply.status, fetch)?;
        let value: Value = serde_json::from_slice(&reply.body).map_err(|_| {
            diagnostic.validation_issue("web_decode", "result");
            ErrorCode::InvalidResponse
        })?;
        if reply.status == 200 {
            let billable = if fetch {
                value
                    .get("markdown")
                    .and_then(Value::as_str)
                    .map(|s| !s.trim().is_empty())
            } else {
                value
                    .get("search_results")
                    .and_then(Value::as_array)
                    .map(|items| !items.is_empty())
            };
            if let Some(billable) = billable {
                diagnostic.builtin_web_usage(billable);
            }
        }
        if !self.permit.1.safe(&value) {
            return Err(ErrorCode::InvalidResponse.into());
        }
        let result = match arguments {
            Arguments::Search(args) if args.include_content.unwrap_or(false) => {
                content::normalize(&value, args.effective_limit() as usize, false, diagnostic)?
            }
            Arguments::Pro(args) => {
                content::normalize(&value, args.effective_limit() as usize, true, diagnostic)?
            }
            Arguments::Search(args) => normalize_search(&value, args.effective_limit() as usize)?,
            Arguments::Fetch(_) => normalize_fetch(&value)?,
        };
        if !self
            .permit
            .1
            .safe(&serde_json::to_value(&result).map_err(|_| ErrorCode::InvalidResponse)?)
        {
            return Err(ErrorCode::InvalidResponse.into());
        }
        diagnostic.emit(Stage::WebNormalize, Event::Succeeded, None, None);
        Ok(result)
    }
}

fn status_error(status: u16, fetch: bool) -> Result<(), ErrorCode> {
    match status {
        200..=299 => Ok(()),
        401 => Err(ErrorCode::AuthenticationFailed),
        403 => Err(ErrorCode::PermissionDenied),
        429 => Err(ErrorCode::RateLimited),
        408 | 504 => Err(ErrorCode::Timeout),
        404 if fetch => Err(ErrorCode::NoContent),
        400 | 422 => Err(ErrorCode::InvalidArguments),
        _ => Err(ErrorCode::Unavailable),
    }
}
fn error_result(code: ErrorCode) -> CallToolResult {
    let value = wire::ErrorOutput::new(code);
    value.validate().expect("canonical error");
    CallToolResult::structured_error(serde_json::to_value(value).expect("canonical error"))
}
fn fits(result: &CallToolResult) -> bool {
    serde_json::to_vec(result).is_ok_and(|bytes| bytes.len() <= wire::MAX_RESULT_BYTES)
}
fn text(value: &Value, key: &str, optional: bool) -> Result<String, ErrorCode> {
    match value.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
        None | Some(Value::Null) if optional => Ok(String::new()),
        _ => Err(ErrorCode::InvalidResponse),
    }
}
fn shrink(value: &mut String) {
    let mut boundary = value.len() / 2;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value.truncate(boundary);
}
fn normalize_search(value: &Value, limit: usize) -> Result<CallToolResult, ErrorCode> {
    let source = value
        .get("search_results")
        .and_then(Value::as_array)
        .ok_or(ErrorCode::InvalidResponse)?;
    let mut output = wire::SearchSuccess {
        results: Vec::new(),
        truncated: source.len() > limit,
    };
    for item in source.iter().take(limit) {
        let url = text(item, "url", false)?;
        if !public_url(&url) {
            return Err(ErrorCode::InvalidResponse);
        }
        let title = text(item, "title", true)?;
        let mut snippet = text(item, "snippet", true)?;
        while snippet.chars().count() > 65536 {
            shrink(&mut snippet);
            output.truncated = true;
        }
        output.results.push(wire::SearchResult {
            title,
            url,
            snippet,
        });
    }
    loop {
        let result = CallToolResult::structured(
            serde_json::to_value(&output).map_err(|_| ErrorCode::InvalidResponse)?,
        );
        if fits(&result) {
            output.validate().map_err(|_| ErrorCode::InvalidResponse)?;
            return Ok(result);
        }
        output.truncated = true;
        if let Some(longest) = output
            .results
            .iter_mut()
            .filter(|r| !r.snippet.is_empty())
            .max_by_key(|r| r.snippet.len())
        {
            shrink(&mut longest.snippet);
        } else if output.results.len() > 1 {
            output.results.pop();
        } else {
            return Err(ErrorCode::ResponseTooLarge);
        }
    }
}
fn normalize_fetch(value: &Value) -> Result<CallToolResult, ErrorCode> {
    let mut output = wire::FetchSuccess {
        url: text(value, "url", false)?,
        title: text(value, "title", true)?,
        markdown: text(value, "markdown", false)?,
        truncated: false,
    };
    if !public_url(&output.url) {
        return Err(ErrorCode::InvalidResponse);
    }
    if output.markdown.trim().is_empty() || amazon_continue_shopping_page(&output) {
        return Err(ErrorCode::NoContent);
    }
    loop {
        let result = CallToolResult::structured(
            serde_json::to_value(&output).map_err(|_| ErrorCode::InvalidResponse)?,
        );
        if fits(&result) {
            output.validate().map_err(|_| ErrorCode::InvalidResponse)?;
            return Ok(result);
        }
        output.truncated = true;
        shrink(&mut output.markdown);
        if output.markdown.trim().is_empty() {
            return Err(ErrorCode::ResponseTooLarge);
        }
    }
}

// Fetch can return HTTP 200 with Amazon's interstitial instead of the requested
// document. Match the whole notice so an article discussing it stays readable.
fn amazon_continue_shopping_page(page: &wire::FetchSuccess) -> bool {
    let mut lines = page
        .markdown
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    page.title.trim().eq_ignore_ascii_case("Server Busy")
        && lines.next().is_some_and(|line| {
            line.trim_end_matches('.')
                .eq_ignore_ascii_case("Click the button below to continue shopping")
        })
        && lines.all(|line| {
            line.starts_with('©') && line.ends_with("Amazon.com, Inc. or its affiliates")
        })
}

#[cfg(test)]
#[path = "kimi_web_tests.rs"]
pub(crate) mod tests;
