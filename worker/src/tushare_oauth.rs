//! Tushare OAuth uses the fixed official rmcp authorization state machine and
//! Codex's Keyring-only storage. We own only the callback/cancellation lifetime.
//! No platform credential is serialized onto the owner control channel.
#[cfg(test)]
use axum::http::StatusCode;
use axum::{
    Router,
    extract::{Query, State},
    response::Response,
    routing::get,
};
use codex_config::types::{AuthKeyringBackendKind, OAuthCredentialsStoreMode};
use codex_exec_server::{
    ExecServerError, HttpClient, HttpHeader, HttpRedirectPolicy, HttpRequestParams,
    HttpRequestResponse, HttpResponseBodyStream, ReqwestHttpClient,
};
use codex_rmcp_client::{McpAuthState, StoredOAuthTokens, WrappedOAuthTokenResponse};
use oauth2::TokenResponse;
use rmcp::transport::auth::{
    AuthorizationManager, AuthorizationMetadata, AuthorizationSession, OAuthHttpClient,
    OAuthHttpClientError, OAuthHttpClientFuture, OAuthHttpRequest,
};
use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::oneshot, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

mod callback_page;

pub const TUSHARE_RESOURCE: &str = "https://api.tushare.pro/mcp/";
pub const TUSHARE_ISSUER: &str = "https://tushare.pro";
pub const TUSHARE_SCOPE: &str = "mcp:tools";
const MAX_OAUTH_BYTES: usize = 1024 * 1024;
const MAX_FLOW_TTL: Duration = Duration::from_secs(300);
const WORKER_USER_AGENT: &str = concat!("yijie-mcp-worker/", env!("CARGO_PKG_VERSION"));
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Cancelled,
    Expired,
    Unavailable,
    VaultUnavailable,
    InvalidMetadata,
    NotAuthorized,
    CleanupPending,
}
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    ModelCredentialBinding,
    ModelPreparation,
    WebHttpSend,
    WebHttpResponse,
    WebNormalize,
    KeyringPreflight,
    CallbackBind,
    ManagerNew,
    Discovery,
    ResourceChallenge,
    ResourceMetadata,
    AuthorizationMetadata,
    MetadataValidation,
    Registration,
    AuthorizationUrlValidation,
    AwaitingCallback,
    TokenExchange,
    KeyringCommit,
    MetadataInitialize,
    MetadataHttpAdmission,
    MetadataHttpSend,
    MetadataHttpResponse,
    ShopifyMetadataHttpShape,
    ShopifyInitializedAck,
    MetadataToolsList,
    MetadataCatalogPolicy,
    MetadataRegistration,
    MetadataArtifact,
    Cleanup,
    UnrecognizedEndpoint,
    CallApproval,
    CallAdmission,
    DailyExecute,
    DailyHttpAdmission,
    DailyHttpPermit,
    DailyHttpSend,
    DailyHttpResponse,
    DailyClientResult,
    DailyNormalize,
    DailyResultEnvelope,
    DailyResultRows,
    DailyResultIdentity,
    DailyResultNumeric,
}
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    UrlBlocked,
    Started,
    Succeeded,
    Failed,
    Request,
    Response,
    TransportUnavailable,
    ResponseUnavailable,
    PolicyRejected,
    RedirectRejected,
    ResponseLimit,
    Cancelled,
    Expired,
    Rejected,
    Stopped,
    Consumed,
    Unverified,
    ProviderError,
    Structured,
    TextJson,
    TextInvalid,
    ContentUnsupported,
    Records,
    DataWrapper,
    FieldsItems,
    SingleRecord,
    UnknownShape,
}
struct DiagnosticFile {
    transport: &'static str,
    sink: DiagnosticSink,
    count: usize,
}
enum DiagnosticSink {
    File(std::fs::File),
    ServiceStderr,
}
pub enum ProviderTrace {
    Authorization,
    Probe,
    Call,
}
#[derive(Clone, Default)]
pub struct Diagnostic(Option<Arc<Mutex<DiagnosticFile>>>);
impl Diagnostic {
    // The service owner accepts only the bounded enum/numeric web records below
    // and supplies the operation identity itself. No provider body is logged.
    pub fn service_stderr() -> Self {
        Self(Some(Arc::new(Mutex::new(DiagnosticFile {
            sink: DiagnosticSink::ServiceStderr,
            transport: "uncertain",
            count: 0,
        }))))
    }
    pub fn for_operation(operation: &str) -> Self {
        use std::os::unix::fs::OpenOptionsExt;
        let create = || -> Option<DiagnosticFile> {
            let id = Uuid::parse_str(operation).ok()?;
            if id.is_nil() || id.to_string() != operation {
                return None;
            }
            let directory = validate_library_home()
                .ok()?
                .join("diagnostics")
                .join("provider");
            std::fs::create_dir_all(&directory).ok()?;
            // One worker owns this home. Keep new diagnostic allocation bounded
            // across normal Host restarts without deleting historical evidence.
            static CREATION: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
            let _creation = CREATION.get_or_init(|| Mutex::new(())).lock().ok()?;
            let directory_info = std::fs::symlink_metadata(&directory).ok()?;
            if !directory_info.is_dir() || directory_info.file_type().is_symlink() {
                return None;
            }
            let mut count = 0usize;
            let mut total = 0u64;
            for entry in std::fs::read_dir(&directory).ok()? {
                count += 1;
                total = total.saturating_add(entry.ok()?.metadata().ok()?.len());
                if count >= 128 || total >= 8 * 1024 * 1024 {
                    return None;
                }
            }
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(directory.join(format!("{operation}.jsonl")))
                .ok()?;
            Some(DiagnosticFile {
                sink: DiagnosticSink::File(file),
                transport: "uncertain",
                count: 0,
            })
        };
        Self(create().map(|file| Arc::new(Mutex::new(file))))
    }
    // Only the built-in service executor writes a supplier billing fact. The
    // marketplace adapter uses the customer's own account.
    pub fn builtin_web_usage(&self, billable: bool) {
        let builtin = self
            .0
            .as_ref()
            .and_then(|s| s.lock().ok())
            .is_some_and(|d| matches!(d.sink, DiagnosticSink::ServiceStderr));
        if builtin {
            self.append(&serde_json::json!({"schemaVersion":1,"unixMs":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
                "stage":"web_usage","event":if billable {"billable"} else {"free"}}));
        }
    }
    pub fn web_transport(&self) -> &'static str {
        self.0
            .as_ref()
            .and_then(|s| s.lock().ok().map(|f| f.transport))
            .unwrap_or("uncertain")
    }
    pub fn for_provider(operation: &str, service: &str, kind: ProviderTrace) -> Self {
        let archived = Self::for_operation(operation);
        if archived.0.is_some() {
            return archived;
        }
        let directory = match kind {
            ProviderTrace::Authorization => "latest-auth",
            ProviderTrace::Probe => "latest-probe",
            ProviderTrace::Call => "latest-call",
        };
        let recent = validate_library_home().ok().and_then(|home| {
            Self::latest_file(
                &home.join("diagnostics").join(directory),
                operation,
                service,
            )
        });
        Self(recent.map(|file| Arc::new(Mutex::new(file))))
    }
    // The history has a fixed capacity. An atomic file per registered service
    // and operation kind keeps the latest trace visible when the archive is full.
    fn latest_file(directory: &Path, operation: &str, service: &str) -> Option<DiagnosticFile> {
        use std::io::Write;
        let id = Uuid::parse_str(operation).ok()?;
        let service = &crate::provider_registry::get(service)?.service_id;
        if id.is_nil()
            || id.to_string() != operation
            || Path::new(service).file_name()?.to_str()? != service
        {
            return None;
        }
        std::fs::create_dir_all(directory).ok()?;
        if !std::fs::symlink_metadata(directory).ok()?.is_dir() {
            return None;
        }
        let mut next = tempfile::NamedTempFile::new_in(directory).ok()?;
        writeln!(
            next,
            "{}",
            serde_json::json!({"schemaVersion":1,"operationId":id})
        )
        .ok()?;
        let file = next
            .persist(directory.join(format!("{service}.jsonl")))
            .ok()?;
        Some(DiagnosticFile {
            transport: "uncertain",
            sink: DiagnosticSink::File(file),
            count: 1,
        })
    }
    pub fn catalog_validated(&self, count: usize) {
        self.append(&serde_json::json!({"schemaVersion":1,"stage":"metadata_definitions","event":"succeeded","toolCount":count}));
    }
    pub fn catalog_issue(&self, issue: &crate::generic::CatalogIssue, count: usize) {
        self.append(&serde_json::json!({"schemaVersion":1,"unixMs":SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|v|v.as_millis() as u64),"stage":"metadata_definitions","event":"failed","toolCount":count,"issue":issue}));
    }
    pub fn validation_issue(&self, stage: &'static str, field: &'static str) {
        self.append(&serde_json::json!({"schemaVersion":1,"unixMs":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),"stage":stage,"event":"invalid_field","field":field,"httpStatus":null,"safeFailure":null}));
    }
    pub fn web_tls_failure(&self, operation: &str, reason: &'static str) {
        self.append(
            &serde_json::json!({"schemaVersion":1, "unixMs":crate::builtin_web_executor::now_ms(),
            "stage":"web_gateway_tls", "event":"failed", "operationId":operation, "reason":reason}),
        );
    }
    pub fn emit(
        &self,
        stage: Stage,
        event: Event,
        http_status: Option<u16>,
        failure: Option<Failure>,
    ) {
        if let Some(file) = &self.0
            && let Ok(mut d) = file.lock()
        {
            match (stage, event) {
                (Stage::WebHttpSend, Event::Request) => d.transport = "attempted",
                (Stage::WebHttpResponse, Event::Response) if http_status.is_some() => {
                    d.transport = "responded"
                }
                _ => {}
            }
        }
        let record = serde_json::json!({"schemaVersion":1,"unixMs":SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|v|v.as_millis() as u64),"stage":stage,"event":event,"httpStatus":http_status,"safeFailure":failure});
        self.append(&record);
    }
    fn shopify_http_shape(
        &self,
        method: ShopifyMetadataMethod,
        ack_candidate: bool,
        response: &HttpRequestResponse,
    ) {
        let record = serde_json::json!({"schemaVersion":1,"unixMs":SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|v|v.as_millis() as u64),"stage":Stage::ShopifyMetadataHttpShape,"event":Event::Response,"httpStatus":response.status,"safeFailure":null,"shape":shopify_response_shape(method,ack_candidate,response)});
        self.append(&record);
    }
    fn append(&self, record: &serde_json::Value) {
        use std::io::Write;
        let Some(file) = &self.0 else {
            return;
        };
        let Ok(mut file) = file.lock() else {
            return;
        };
        if file.count >= 128 {
            return;
        }
        // Every field is an enum or numeric observation. Never accept upstream
        // text, URL, headers, scope, alias, identifiers, callback codes or tokens.
        if let Ok(mut bytes) = serde_json::to_vec(record) {
            bytes.push(b'\n');
            if bytes.len() > 512 {
                return;
            }
            let written = match &mut file.sink {
                DiagnosticSink::File(output) => output.write_all(&bytes),
                DiagnosticSink::ServiceStderr => std::io::stderr().lock().write_all(&bytes),
            };
            if written.is_ok() {
                file.count += 1;
            }
        }
    }
    fn result<T>(&self, stage: Stage, result: Result<T, Failure>) -> Result<T, Failure> {
        self.emit(
            stage,
            if result.is_ok() {
                Event::Succeeded
            } else {
                Event::Failed
            },
            None,
            result.as_ref().err().copied(),
        );
        result
    }
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ShopifyMetadataMethod {
    Initialize,
    Initialized,
    ToolsList,
}

fn shopify_response_shape(
    method: ShopifyMetadataMethod,
    ack_candidate: bool,
    response: &HttpRequestResponse,
) -> serde_json::Value {
    let values = |name: &'static str| {
        response
            .headers
            .iter()
            .filter(move |header| header.name.eq_ignore_ascii_case(name))
    };
    let content_length = values("content-length")
        .next()
        .and_then(|header| header.value.parse::<u64>().ok());
    let content_type = values("content-type")
        .next()
        .map(|header| header.value.split(';').next().unwrap_or("").trim());
    serde_json::json!({
        "method":method,"ackCandidate":ack_candidate,
        "contentLengthCount":values("content-length").count(),"contentLength":content_length,
        "contentTypeCount":values("content-type").count(),
        "json":content_type.is_some_and(|value|value.eq_ignore_ascii_case("application/json")),
        "eventStream":content_type.is_some_and(|value|value.eq_ignore_ascii_case("text/event-stream")),
        "transferEncoding":values("transfer-encoding").next().is_some()
    })
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Starting,
    AwaitingUser,
    Succeeded,
    Failed,
    Cancelled,
}
#[derive(Clone)]
pub struct Observation {
    pub phase: Phase,
    pub authorization_url: Option<String>,
    pub failure: Option<Failure>,
}
impl Observation {
    fn failed(failure: Failure) -> Self {
        Self {
            phase: if failure == Failure::Cancelled {
                Phase::Cancelled
            } else {
                Phase::Failed
            },
            authorization_url: None,
            failure: Some(failure),
        }
    }
}

/// Pure internal target, never deserialized from control/renderer input.
#[derive(Clone)]
struct Target {
    service_id: &'static str,
    resource: String,
    issuer: String,
    policy: Option<Arc<crate::oauth_policy::DiscoveryPolicy>>,
    google_client: Option<Arc<crate::google_calendar::ClientConfig>>,
}
impl Target {
    fn is_keyless(&self) -> bool {
        crate::provider_registry::services().iter().any(|spec| {
            crate::provider_registry::keyless(&spec.service_id)
                && spec.transport == "http"
                && spec.resource.as_deref() == Some(self.resource.as_str())
        })
    }
    fn official() -> Self {
        Self {
            service_id: "tushareMcp",
            resource: TUSHARE_RESOURCE.into(),
            issuer: TUSHARE_ISSUER.into(),
            policy: None,
            google_client: None,
        }
    }
    fn for_service(service: &str) -> Result<Self, Failure> {
        if service == "tushareMcp" {
            return Ok(Self::official());
        }
        if service == crate::google_calendar::SERVICE {
            return Ok(Self {
                service_id: crate::google_calendar::SERVICE,
                resource: crate::google_calendar::RESOURCE.into(),
                issuer: crate::google_calendar::ISSUER.into(),
                policy: Some(Arc::new(
                    crate::oauth_policy::DiscoveryPolicy::google_calendar()?,
                )),
                google_client: None,
            });
        }
        let spec = crate::provider_registry::get(service)
            .filter(|s| {
                s.auth_mode == "oauth"
                    || crate::credentials::supports(service)
                    || crate::provider_registry::keyless(service)
            })
            .ok_or(Failure::InvalidMetadata)?;
        let resource = spec.resource.clone().ok_or(Failure::InvalidMetadata)?;
        Ok(Self {
            service_id: &spec.service_id,
            policy: if spec.auth_mode == "oauth" {
                Some(Arc::new(crate::oauth_policy::DiscoveryPolicy::new(
                    resource.clone(),
                )?))
            } else {
                None
            },
            resource,
            issuer: String::new(),
            google_client: None,
        })
    }
    fn observe_challenges(
        &self,
        endpoint: &str,
        response: &HttpRequestResponse,
    ) -> Result<(), Failure> {
        if let Some(policy) = &self.policy {
            for header in &response.headers {
                if header.name.eq_ignore_ascii_case("www-authenticate") {
                    policy.observe_challenge(endpoint, response.status, &header.value)?;
                }
            }
        }
        Ok(())
    }
    fn observe(&self, url: &str, bytes: &[u8]) -> Result<(), Failure> {
        match &self.policy {
            Some(policy) => policy.observe(url, bytes),
            None => Ok(()),
        }
    }
    fn permits(&self, method: &str, url: &str) -> bool {
        if let Some(policy) = &self.policy {
            return policy.permits(method, url);
        }

        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return false;
        }
        if self.is_keyless() {
            // The reviewed public catalog has no OAuth discovery or token flow.
            return url == self.resource && matches!(method, "GET" | "POST" | "DELETE");
        }
        if url == self.resource {
            return matches!(method, "GET" | "POST" | "DELETE");
        }
        let resource_origin = Url::parse(&self.resource)
            .expect("fixed target")
            .origin()
            .ascii_serialization();
        if method == "GET"
            && [
                format!("{resource_origin}/.well-known/oauth-protected-resource"),
                format!("{resource_origin}/.well-known/oauth-protected-resource/mcp/"),
                format!("{resource_origin}/.well-known/oauth-protected-resource/mcp"),
                format!("{}/.well-known/oauth-authorization-server", self.issuer),
            ]
            .contains(&url.to_string())
        {
            return true;
        }
        method == "POST"
            && [
                format!("{}/oauth/register", self.issuer),
                format!("{}/oauth/token", self.issuer),
            ]
            .contains(&url.to_string())
    }
    fn validate_metadata(&self, value: &AuthorizationMetadata) -> Result<(), Failure> {
        if let Some(policy) = &self.policy {
            return policy.validate_metadata(value);
        }
        if value.issuer.as_deref() != Some(&self.issuer)
            || value.authorization_endpoint != format!("{}/oauth/authorize", self.issuer)
            || value.token_endpoint != format!("{}/oauth/token", self.issuer)
            || value.registration_endpoint.as_deref()
                != Some(format!("{}/oauth/register", self.issuer).as_str())
            || !value
                .scopes_supported
                .as_ref()
                .is_some_and(|v| v.iter().any(|s| s == TUSHARE_SCOPE))
            || !value
                .code_challenge_methods_supported
                .as_ref()
                .is_some_and(|v| v.iter().any(|s| s == "S256"))
            || !value
                .response_types_supported
                .as_ref()
                .is_some_and(|v| v.iter().any(|s| s == "code"))
            || !value
                .additional_fields
                .get("token_endpoint_auth_methods_supported")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|v| v.iter().any(|s| s == "none"))
        {
            return Err(Failure::InvalidMetadata);
        }
        Ok(())
    }
    fn validate_authorization_url(&self, url: &str, callback: &str) -> Result<(), Failure> {
        if let Some(policy) = &self.policy {
            return policy.validate_authorization_url(url, callback);
        }
        let parsed = Url::parse(url).map_err(|_| Failure::InvalidMetadata)?;
        if parsed.origin().ascii_serialization() != self.issuer
            || parsed.path() != "/oauth/authorize"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err(Failure::InvalidMetadata);
        }
        let pairs: HashMap<_, _> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        for (key, expected) in [
            ("redirect_uri", callback),
            ("response_type", "code"),
            ("scope", TUSHARE_SCOPE),
            ("code_challenge_method", "S256"),
            ("resource", &self.resource),
        ] {
            if pairs.get(key).map(String::as_str) != Some(expected) {
                return Err(Failure::InvalidMetadata);
            }
        }
        if ["state", "client_id", "code_challenge"]
            .iter()
            .any(|key| pairs.get(*key).is_none_or(String::is_empty))
        {
            return Err(Failure::InvalidMetadata);
        }
        Ok(())
    }
}

// Reuse the login discovery observer on reconnect. The fixed rmcp client reads
// OAuth metadata through a streaming transport, which otherwise never sees the
// parsed resource/issuer documents needed to admit a separate token server.
async fn configured_oauth_manager(
    target: &Target,
    http: Arc<dyn HttpClient>,
    cancelled: &CancellationToken,
    diagnostic: &Diagnostic,
) -> Result<Option<AuthorizationManager>, Failure> {
    use rmcp::transport::auth::AuthError;
    let oauth_http = Arc::new(OAuthHttp {
        target: target.clone(),
        http,
        cancellation: cancelled.clone(),
        diagnostic: diagnostic.clone(),
    });
    diagnostic.emit(Stage::ManagerNew, Event::Started, None, None);
    let mut manager = diagnostic.result(
        Stage::ManagerNew,
        AuthorizationManager::new_with_oauth_http_client(&target.resource, oauth_http)
            .await
            .map_err(|_| Failure::Unavailable),
    )?;
    diagnostic.emit(Stage::Discovery, Event::Started, None, None);
    let metadata = if target.resource == crate::google_calendar::RESOURCE {
        crate::google_calendar::metadata()
    } else {
        match manager.discover_metadata().await {
            Ok(metadata) => diagnostic.result(Stage::Discovery, Ok(metadata))?,
            Err(AuthError::NoAuthorizationSupport) => {
                diagnostic.emit(Stage::Discovery, Event::Unverified, None, None);
                return Ok(None);
            }
            Err(_) => return diagnostic.result(Stage::Discovery, Err(Failure::Unavailable)),
        }
    };
    diagnostic.result(
        Stage::MetadataValidation,
        target.validate_metadata(&metadata),
    )?;
    manager.set_metadata(metadata);
    Ok(Some(manager))
}

/// A narrow OAuth HTTP adapter. Protocol/PKCE/token exchange remain rmcp-owned.
/// All responses are bounded; errors never format upstream bodies or URLs.
struct OAuthHttp {
    target: Target,
    http: Arc<dyn HttpClient>,
    cancellation: CancellationToken,
    diagnostic: Diagnostic,
}
impl OAuthHttpClient for OAuthHttp {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let (parts, body) = request.request.into_parts();
            let endpoint = parts.uri.to_string();
            let stage = if endpoint == self.target.resource {
                Stage::ResourceChallenge
            } else if endpoint.contains("/.well-known/oauth-protected-resource") {
                Stage::ResourceMetadata
            } else if endpoint.contains("/.well-known/oauth-authorization-server") {
                Stage::AuthorizationMetadata
            } else if endpoint == format!("{}/oauth/register", self.target.issuer) {
                Stage::Registration
            } else if endpoint == format!("{}/oauth/token", self.target.issuer) {
                Stage::TokenExchange
            } else {
                Stage::UnrecognizedEndpoint
            };
            if self.cancellation.is_cancelled()
                || !self
                    .target
                    .permits(parts.method.as_str(), &parts.uri.to_string())
                || body.len() > MAX_OAUTH_BYTES
            {
                self.diagnostic
                    .emit(stage, Event::PolicyRejected, None, None);
                return Err(OAuthHttpClientError::new("OAuth operation unavailable"));
            }
            let headers = parts
                .headers
                .iter()
                .map(|(name, value)| {
                    Ok(HttpHeader {
                        name: name.to_string(),
                        value: value
                            .to_str()
                            .map_err(|_| OAuthHttpClientError::new("OAuth headers unavailable"))?
                            .into(),
                    })
                })
                .collect::<Result<Vec<_>, OAuthHttpClientError>>()?;
            let operation = async {
                self.diagnostic.emit(stage, Event::Request, None, None);
                let (response, mut stream) = self
                    .http
                    .http_request_stream(HttpRequestParams {
                        method: parts.method.to_string(),
                        url: parts.uri.to_string(),
                        headers,
                        body: (!body.is_empty()).then_some(body.into()),
                        timeout_ms: Some(15_000),
                        redirect_policy: HttpRedirectPolicy::Stop,
                        request_id: Uuid::new_v4().to_string(),
                        stream_response: true,
                    })
                    .await
                    .map_err(|_| {
                        self.diagnostic
                            .emit(stage, Event::TransportUnavailable, None, None);
                        OAuthHttpClientError::new("OAuth transport unavailable")
                    })?;
                self.diagnostic
                    .emit(stage, Event::Response, Some(response.status), None);
                // Registered Tushare endpoints do not require redirects. Reject
                // any redirect so credentials cannot follow a new destination.
                if (300..400).contains(&response.status) {
                    self.diagnostic.emit(
                        stage,
                        Event::RedirectRejected,
                        Some(response.status),
                        None,
                    );
                    return Err(OAuthHttpClientError::new(
                        "OAuth redirect requires qualification",
                    ));
                }
                self.target
                    .observe_challenges(&endpoint, &response)
                    .map_err(|_| OAuthHttpClientError::new("OAuth discovery unavailable"))?;
                let mut bytes = Vec::new();
                while let Some(chunk) = stream.recv().await.map_err(|_| {
                    self.diagnostic
                        .emit(stage, Event::ResponseUnavailable, None, None);
                    OAuthHttpClientError::new("OAuth response unavailable")
                })? {
                    if bytes.len().saturating_add(chunk.len()) > MAX_OAUTH_BYTES {
                        self.diagnostic
                            .emit(stage, Event::ResponseLimit, None, None);
                        return Err(OAuthHttpClientError::new("OAuth response exceeds limit"));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if (200..300).contains(&response.status) && parts.method == "GET" {
                    self.target
                        .observe(&endpoint, &bytes)
                        .map_err(|_| OAuthHttpClientError::new("OAuth discovery unavailable"))?;
                }
                let mut result = oauth2::http::Response::builder().status(response.status);
                for header in response.headers {
                    result = result.header(header.name, header.value);
                }
                result
                    .body(bytes)
                    .map_err(|_| OAuthHttpClientError::new("OAuth response unavailable"))
            };
            tokio::select! { biased; _=self.cancellation.cancelled()=>Err(OAuthHttpClientError::new("OAuth operation cancelled")), value=operation=>value }
        })
    }
}

// A second check at the actual HTTP boundary prevents the fixed client's
// documented Keyring-read-error fallback from sending anonymous MCP POSTs.
// Public unauthenticated GET is retained only for OAuth challenge discovery.
pub struct TushareHttpClient {
    credential: Option<crate::credentials::HeaderCredential>,
    target: Target,
    permit: Option<Arc<crate::daily::HttpPermit>>,
    metadata_diagnostic: Diagnostic,
}
impl Default for TushareHttpClient {
    fn default() -> Self {
        Self {
            target: Target::official(),
            permit: None,
            credential: None,
            metadata_diagnostic: Diagnostic::default(),
        }
    }
}
impl TushareHttpClient {
    fn is_shopify_initialized_notification(&self, request: &HttpRequestParams) -> bool {
        self.target.is_keyless()
            && request.url == self.target.resource
            && request.method == "POST"
            && request
                .body
                .as_ref()
                .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body.0).ok())
                .is_some_and(|body| {
                    body == serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"})
                })
    }

    fn request_diagnostic(&self, request: &HttpRequestParams) -> (Diagnostic, Stage, Stage, Stage) {
        if request.url == self.target.resource
            && request.method == "POST"
            && request
                .body
                .as_ref()
                .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body.0).ok())
                .is_some_and(|value| {
                    value.get("method").and_then(serde_json::Value::as_str) == Some("tools/call")
                })
        {
            let diagnostic = self
                .permit
                .as_ref()
                .map(|permit| permit.diagnostic())
                .unwrap_or_default();
            return (
                diagnostic,
                Stage::DailyHttpAdmission,
                Stage::DailyHttpSend,
                Stage::DailyHttpResponse,
            );
        }
        (
            self.metadata_diagnostic.clone(),
            Stage::MetadataHttpAdmission,
            Stage::MetadataHttpSend,
            Stage::MetadataHttpResponse,
        )
    }
    fn admitted(
        &self,
        mut request: HttpRequestParams,
    ) -> Result<HttpRequestParams, ExecServerError> {
        let safe =
            || ExecServerError::HttpRequest("Tushare transport admission unavailable".into());
        if !self.target.permits(&request.method, &request.url) {
            return Err(safe());
        }
        if let Some(credential) = &self.credential
            && (request.url != self.target.resource
                || (credential.query_name().is_none()
                    && !request.headers.iter().any(|h| {
                        h.name.eq_ignore_ascii_case(&credential.name) && h.value == credential.value
                    })))
        {
            return Err(safe());
        }
        if self.credential.is_none()
            && !self.target.is_keyless()
            && request.url == self.target.resource
            && request.method != "GET"
        {
            let authorized = request.headers.iter().any(|h| {
                h.name.eq_ignore_ascii_case("authorization")
                    && h.value
                        .strip_prefix("Bearer ")
                        .is_some_and(|token| !token.is_empty())
            });
            if !authorized {
                return Err(safe());
            }
        }
        if self.credential.is_none()
            && !self.target.is_keyless()
            && request.url == self.target.resource
            && request.method == "GET"
        {
            let session = request
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("mcp-session-id"));
            let authorized = request.headers.iter().any(|h| {
                h.name.eq_ignore_ascii_case("authorization")
                    && h.value
                        .strip_prefix("Bearer ")
                        .is_some_and(|token| !token.is_empty())
            });
            if session && !authorized {
                return Err(safe());
            }
        }
        // Metadata clients have no permit. The daily client receives exactly
        // one permit after Broker approval, checked at the actual send boundary.
        if request.url == self.target.resource && request.method == "POST" {
            let message = request
                .body
                .as_ref()
                .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body.0).ok());
            let method = message
                .as_ref()
                .and_then(|v| v.get("method"))
                .and_then(serde_json::Value::as_str);
            if method == Some("tools/call") {
                if !self
                    .permit
                    .as_ref()
                    .is_some_and(|permit| permit.take(message.as_ref().expect("method")))
                {
                    return Err(safe());
                }
            } else if !method.is_some_and(|method| {
                matches!(
                    method,
                    "initialize"
                        | "notifications/initialized"
                        | "tools/list"
                        | "ping"
                        | "notifications/cancelled"
                )
            }) {
                return Err(safe());
            }
        }
        if let Some(permit) = &self.permit {
            for header in &request.headers {
                if header.name.eq_ignore_ascii_case("authorization")
                    || self
                        .credential
                        .as_ref()
                        .is_some_and(|c| header.name.eq_ignore_ascii_case(&c.name))
                {
                    permit.1.remember(&header.value);
                }
            }
            if request.url != self.target.resource
                && let Some(body) = &request.body
            {
                for (key, value) in url::form_urlencoded::parse(&body.0) {
                    if matches!(key.as_ref(), "refresh_token" | "client_secret") {
                        permit.1.remember(&value);
                    }
                }
            }
        }
        if let Some(config) = &self.target.google_client {
            if let Some(permit) = &self.permit {
                permit.1.remember(&config.client_secret);
            }
            if request.method == "POST" && request.url == crate::google_calendar::TOKEN {
                let body = request.body.as_ref().ok_or_else(safe)?;
                request
                    .headers
                    .retain(|header| !header.name.eq_ignore_ascii_case("content-length"));
                request.body = Some(
                    crate::google_calendar::token_body(config, &body.0)
                        .map_err(|_| safe())?
                        .into(),
                );
            }
        }
        if let Some(credential) = &self.credential
            && credential.query_name().is_some()
        {
            request.url = credential
                .resource_url(&self.target.resource)
                .map_err(|_| safe())?;
            if let Some(permit) = &self.permit {
                permit.1.remember(&credential.value);
                permit.1.remember(&request.url);
                let encoded = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("value", &credential.value)
                    .finish();
                permit
                    .1
                    .remember(encoded.strip_prefix("value=").ok_or_else(safe)?);
            }
        }
        request.redirect_policy = HttpRedirectPolicy::Stop;
        request.timeout_ms = Some(request.timeout_ms.unwrap_or(15_000).min(15_000));
        // Identify the actual worker on every admitted MCP HTTP request.
        // Sorftime's prior verified transport required a User-Agent; the fixed
        // rmcp/Reqwest adapters do not supply one. Do not imitate another client.
        request
            .headers
            .retain(|header| !header.name.eq_ignore_ascii_case("user-agent"));
        request.headers.push(HttpHeader {
            name: "User-Agent".into(),
            value: WORKER_USER_AGENT.into(),
        });
        Ok(request)
    }
}
impl HttpClient for TushareHttpClient {
    fn http_request(
        &self,
        request: HttpRequestParams,
    ) -> Pin<Box<dyn Future<Output = Result<HttpRequestResponse, ExecServerError>> + Send + '_>>
    {
        Box::pin(async move {
            let (diagnostic, admission, send, response_stage) = self.request_diagnostic(&request);
            let request = self.admitted(request).inspect_err(|_| {
                diagnostic.emit(admission, Event::PolicyRejected, None, None);
            })?;
            diagnostic.emit(send, Event::Request, None, None);
            let endpoint = request.url.clone();
            let method = request.method.clone();
            let response = ReqwestHttpClient.http_request(request).await.map_err(|_| {
                diagnostic.emit(response_stage, Event::TransportUnavailable, None, None);
                ExecServerError::HttpRequest("Tushare transport unavailable".into())
            })?;
            diagnostic.emit(response_stage, Event::Response, Some(response.status), None);
            if endpoint != self.target.resource
                && (200..300).contains(&response.status)
                && let (Some(permit), Ok(value)) = (
                    &self.permit,
                    serde_json::from_slice::<serde_json::Value>(&response.body.0),
                )
            {
                permit.1.remember_tokens(&value);
            }
            if method == "GET" && (200..300).contains(&response.status) {
                self.target
                    .observe(&endpoint, &response.body.0)
                    .map_err(|_| {
                        ExecServerError::HttpRequest("OAuth discovery unavailable".into())
                    })?;
            }
            Ok(response)
        })
    }
    fn http_request_stream(
        &self,
        request: HttpRequestParams,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>,
                > + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let (diagnostic, admission, send, response_stage) = self.request_diagnostic(&request);
            let request = self.admitted(request).inspect_err(|_| {
                diagnostic.emit(admission, Event::PolicyRejected, None, None);
            })?;
            let shopify_initialized_notification =
                self.is_shopify_initialized_notification(&request);
            let shopify_method = (self.target.is_keyless()
                && request.url == self.target.resource
                && request.method == "POST")
                .then(|| {
                    request
                        .body
                        .as_ref()
                        .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body.0).ok())
                })
                .flatten()
                .and_then(
                    |body| match body.get("method").and_then(serde_json::Value::as_str) {
                        Some("initialize") => Some(ShopifyMetadataMethod::Initialize),
                        Some("notifications/initialized") => {
                            Some(ShopifyMetadataMethod::Initialized)
                        }
                        Some("tools/list") => Some(ShopifyMetadataMethod::ToolsList),
                        _ => None,
                    },
                );
            diagnostic.emit(send, Event::Request, None, None);
            let endpoint = request.url.clone();
            let result = ReqwestHttpClient
                .http_request_stream(request)
                .await
                .map_err(|_| {
                    diagnostic.emit(response_stage, Event::TransportUnavailable, None, None);
                    ExecServerError::HttpRequest("Tushare transport unavailable".into())
                })?;
            diagnostic.emit(response_stage, Event::Response, Some(result.0.status), None);
            if let Some(method) = shopify_method {
                diagnostic.shopify_http_shape(method, shopify_initialized_notification, &result.0);
            }
            self.target
                .observe_challenges(&endpoint, &result.0)
                .map_err(|_| ExecServerError::HttpRequest("OAuth discovery unavailable".into()))?;
            if shopify_initialized_notification {
                let normalized = normalize_shopify_initialized_ack(result).await;
                diagnostic.emit(
                    Stage::ShopifyInitializedAck,
                    match &normalized {
                        Ok((response, _)) if matches!(response.status, 202 | 204) => {
                            Event::Succeeded
                        }
                        Ok(_) => Event::Unverified,
                        Err(_) => Event::Failed,
                    },
                    normalized.as_ref().ok().map(|value| value.0.status),
                    None,
                );
                return normalized;
            }
            // The fixed public stream type has no wrapper constructor. Body/
            // protocol failures remain visible as the safe client-result class.
            Ok(result)
        })
    }
}

// The reviewed Shopify endpoint acknowledges this one notification with HTTP
// 200 application/json and literal `null`, with either Content-Length: 4
// (2026-10-11) or chunked framing without a length (2026-10-13). Fixed RMCP
// requires Accepted or a JSON-RPC message. Accept only the complete four-byte
// acknowledgement, preserving original HTTP observations in diagnostics.
// Other content types and known-length JSON remain untouched. A chunked JSON
// acknowledgement must match exactly or fail closed: the fixed public stream
// cannot replay consumed bytes. This does not handle business or SSE responses.
async fn normalize_shopify_initialized_ack(
    (mut response, mut stream): (HttpRequestResponse, HttpResponseBodyStream),
) -> Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError> {
    let lengths: Vec<_> = response
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("content-length"))
        .collect();
    let types: Vec<_> = response
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("content-type"))
        .collect();
    let transfers: Vec<_> = response
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("transfer-encoding"))
        .collect();
    let known_framing = (lengths.len() == 1 && lengths[0].value == "4" && transfers.is_empty())
        || (lengths.is_empty()
            && transfers.len() == 1
            && transfers[0].value.trim().eq_ignore_ascii_case("chunked"));
    let known_null_shape = response.status == 200
        && known_framing
        && types.len() == 1
        && types[0]
            .value
            .split(';')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if !known_null_shape {
        return Ok((response, stream));
    }
    let unavailable =
        || ExecServerError::Protocol("Shopify initialization acknowledgement unavailable".into());
    let mut body = Vec::with_capacity(4);
    while let Some(chunk) = stream.recv().await? {
        if body.len().saturating_add(chunk.len()) > 4 {
            return Err(unavailable());
        }
        body.extend_from_slice(&chunk);
    }
    if body != b"null" {
        return Err(unavailable());
    }
    response.status = 204;
    response.body = Vec::new().into();
    response.headers.retain(|header| {
        !header.name.eq_ignore_ascii_case("content-length")
            && !header.name.eq_ignore_ascii_case("content-type")
            && !header.name.eq_ignore_ascii_case("transfer-encoding")
    });
    Ok((response, stream))
}

pub async fn connect_for_metadata(
    alias: &str,
    permit: Option<Arc<crate::daily::HttpPermit>>,
) -> Result<codex_rmcp_client::RmcpClient, Failure> {
    connect_for_service(alias, "tushareMcp", permit).await
}
pub async fn connect_for_service(
    alias: &str,
    service: &str,
    permit: Option<Arc<crate::daily::HttpPermit>>,
) -> Result<codex_rmcp_client::RmcpClient, Failure> {
    connect_for_service_with_diagnostic(alias, service, permit, Diagnostic::default()).await
}
pub async fn connect_for_service_with_diagnostic(
    alias: &str,
    service: &str,
    permit: Option<Arc<crate::daily::HttpPermit>>,
    metadata_diagnostic: Diagnostic,
) -> Result<codex_rmcp_client::RmcpClient, Failure> {
    if service == crate::web_retrieval_generated::SERVICE_ID {
        // Kimi is an owned REST adapter; never send an MCP handshake to /models.
        return Err(Failure::InvalidMetadata);
    }
    let mut target = Target::for_service(service)?;
    if service == crate::google_calendar::SERVICE {
        target.google_client = Some(Arc::new(
            crate::google_calendar::load(alias)?.ok_or(Failure::NotAuthorized)?,
        ));
    }
    metadata_diagnostic.emit(Stage::KeyringPreflight, Event::Started, None, None);
    let ready = keyring_readiness_for(alias, service).await;
    metadata_diagnostic.emit(
        Stage::KeyringPreflight,
        if matches!(ready, Ok(true)) {
            Event::Succeeded
        } else {
            Event::Failed
        },
        None,
        ready.as_ref().err().copied(),
    );
    if !ready? {
        return Err(Failure::NotAuthorized);
    }
    let credential = if crate::credentials::supports(service) {
        crate::credentials::load(alias, service)?
    } else {
        None
    };
    if target.policy.is_some() && service != crate::google_calendar::SERVICE {
        // No registration or credentials are used here. Keep rmcp's existing
        // stored-bearer fallback for services without authorization metadata.
        configured_oauth_manager(
            &target,
            Arc::new(ReqwestHttpClient),
            &CancellationToken::new(),
            &metadata_diagnostic,
        )
        .await?;
    }
    let headers = credential
        .as_ref()
        .filter(|credential| credential.query_name().is_none())
        .map(|c| HashMap::from([(c.name.clone(), c.value.clone())]));
    let client = codex_rmcp_client::RmcpClient::new_streamable_http_client(
        alias,
        &target.resource.clone(),
        None,
        headers,
        None,
        OAuthCredentialsStoreMode::Keyring,
        AuthKeyringBackendKind::Direct,
        Arc::new(TushareHttpClient {
            permit,
            target,
            credential,
            metadata_diagnostic,
        }),
        None,
    )
    .await
    .map_err(|_| Failure::Unavailable)?;
    let outcome = client
        .initialize(
            rmcp::model::InitializeRequestParams::new(
                rmcp::model::ClientCapabilities::default(),
                rmcp::model::Implementation::new("yijie-market-provider", "0.2.0"),
            ),
            Some(Duration::from_secs(15)),
            Box::new(|_, _| {
                Box::pin(async {
                    Ok(codex_rmcp_client::ElicitationResponse {
                        action: codex_rmcp_client::ElicitationAction::Decline,
                        content: None,
                        meta: None,
                    })
                })
            }),
        )
        .await;
    if outcome.is_err() {
        client.shutdown().await;
        return Err(Failure::Unavailable);
    }
    Ok(client)
}

/// Storage is only substituted by an in-process memory implementation in tests.
/// Production exclusively calls fixed Codex Keyring functions and never File/Auto.
trait Vault: Send + Sync {
    fn save(&self, alias: &str, tokens: &StoredOAuthTokens) -> Result<(), Failure>;
    fn remove(&self, alias: &str) -> Result<(), Failure>;
}
struct KeyringVault {
    resource: String,
}
impl Vault for KeyringVault {
    fn remove(&self, alias: &str) -> Result<(), Failure> {
        forget_keyring_resource(alias, &self.resource)
    }
    fn save(&self, alias: &str, tokens: &StoredOAuthTokens) -> Result<(), Failure> {
        validate_library_home()?;
        codex_rmcp_client::save_oauth_tokens(
            alias,
            tokens,
            OAuthCredentialsStoreMode::Keyring,
            AuthKeyringBackendKind::Direct,
        )
        .map_err(|_| Failure::VaultUnavailable)
    }
}
pub fn validate_library_home() -> Result<PathBuf, Failure> {
    let home = std::env::var_os("YIJIE_MARKET_WORKER_HOME")
        .map(PathBuf::from)
        .ok_or(Failure::VaultUnavailable)?;
    if !home.is_absolute()
        || home.file_name() != Some(std::ffi::OsStr::new("library-home"))
        || home.parent().and_then(Path::file_name) != Some(std::ffi::OsStr::new("market-worker"))
        || std::env::var_os("CODEX_HOME").map(PathBuf::from).as_ref() != Some(&home)
        || !home.is_dir()
    {
        return Err(Failure::VaultUnavailable);
    }
    Ok(home)
}
pub fn credential_alias(
    owner: &str,
    tenant: &str,
    installation: &str,
    generation: i64,
    credential_ref: &str,
) -> String {
    let scope = serde_json::to_string(&(owner, tenant)).expect("scope identity");
    let connection = serde_json::to_string(&(installation, generation, credential_ref))
        .expect("connection identity");
    crate::native_library::account_alias(&scope, &connection)
}
pub async fn keyring_readiness(alias: &str) -> Result<bool, Failure> {
    keyring_readiness_for(alias, "tushareMcp").await
}
pub async fn keyring_readiness_for(alias: &str, service: &str) -> Result<bool, Failure> {
    if service == crate::web_retrieval_generated::SERVICE_ID {
        return Ok(crate::model_credentials::kimi().is_some());
    }
    if crate::provider_registry::keyless(service) {
        return Ok(true); // No account credential; Enable must still discover tools.
    }
    if service == crate::google_calendar::SERVICE && crate::google_calendar::load(alias)?.is_none()
    {
        return Ok(false);
    }
    if crate::credentials::supports(service) {
        return Ok(crate::credentials::load(alias, service)?.is_some());
    }
    let target = Target::for_service(service)?;
    validate_library_home()?;
    let state = codex_rmcp_client::determine_streamable_http_auth_status_with_http_client(
        alias,
        &target.resource.clone(),
        None,
        None,
        None,
        OAuthCredentialsStoreMode::Keyring,
        AuthKeyringBackendKind::Direct,
        Arc::new(TushareHttpClient {
            target,
            credential: None,
            permit: None,
            metadata_diagnostic: Diagnostic::default(),
        }),
    )
    .await
    .map_err(|_| Failure::VaultUnavailable)?;
    Ok(matches!(state, McpAuthState::OAuth))
}
pub fn forget_keyring(alias: &str) -> Result<(), Failure> {
    forget_keyring_resource(alias, TUSHARE_RESOURCE)
}
pub fn forget_for_service(alias: &str, service: &str) -> Result<(), Failure> {
    if service == crate::web_retrieval_generated::SERVICE_ID {
        return Ok(()); // no separate Kimi vault value; model snapshot is retained
    }
    if crate::provider_registry::keyless(service) {
        return Ok(()); // Broker revocation/normal transport shutdown still run.
    }
    if service == crate::google_calendar::SERVICE {
        crate::google_calendar::forget(alias)?;
    }
    if crate::credentials::supports(service) {
        return crate::credentials::forget(alias);
    }
    forget_keyring_resource(alias, &Target::for_service(service)?.resource)
}
fn forget_keyring_resource(alias: &str, resource: &str) -> Result<(), Failure> {
    validate_library_home()?;
    codex_rmcp_client::delete_oauth_tokens(
        alias,
        resource,
        OAuthCredentialsStoreMode::Keyring,
        AuthKeyringBackendKind::Direct,
    )
    .map_err(|_| Failure::VaultUnavailable)?;
    Ok(())
}

struct Callback {
    code: String,
    state: String,
    issuer: Option<String>,
}
struct CallbackExchange {
    submit: oneshot::Sender<Result<Callback, Failure>>,
    outcome: oneshot::Receiver<Result<(), Failure>>,
}
#[derive(Clone)]
struct CallbackState {
    display_name: &'static str,
    exchange: Arc<Mutex<Option<CallbackExchange>>>,
}
async fn callback(
    State(state): State<CallbackState>,
    Query(values): Query<HashMap<String, String>>,
) -> Response {
    let exchange = state.exchange.lock().expect("callback owner").take();
    let Some(exchange) = exchange else {
        return callback_page::already_handled(state.display_name);
    };
    let decoded = match (values.get("code"), values.get("state")) {
        (Some(code), Some(state))
            if !values.contains_key("error")
                && !code.is_empty()
                && code.len() <= 4096
                && !state.is_empty()
                && state.len() <= 1024 =>
        {
            Ok(Callback {
                code: code.clone(),
                state: state.clone(),
                issuer: values.get("iss").cloned(),
            })
        }
        _ => Err(Failure::NotAuthorized),
    };
    let _ = exchange.submit.send(decoded);
    let outcome = exchange.outcome.await.unwrap_or(Err(Failure::Unavailable));
    callback_page::result(state.display_name, outcome)
}

#[derive(Clone)]
pub struct AuthControl {
    observation: Arc<Mutex<Observation>>,
    cancellation: CancellationToken,
}
pub struct AuthRun {
    control: AuthControl,
    task: Option<JoinHandle<()>>,
}
impl AuthControl {
    pub fn observe(&self) -> Observation {
        self.observation.lock().expect("auth state").clone()
    }
    pub fn cancel(&self) -> Observation {
        let mut state = self.observation.lock().expect("auth state");
        if matches!(state.phase, Phase::Starting | Phase::AwaitingUser) {
            self.cancellation.cancel();
            *state = Observation::failed(Failure::Cancelled);
        }
        state.clone()
    }
}
impl AuthRun {
    pub fn start(
        alias: String,
        remaining_scope: Duration,
        diagnostic: Diagnostic,
    ) -> Result<Self, Failure> {
        Self::start_for_service(alias, "tushareMcp", remaining_scope, diagnostic)
    }
    pub fn start_for_service(
        alias: String,
        service: &str,
        remaining_scope: Duration,
        diagnostic: Diagnostic,
    ) -> Result<Self, Failure> {
        validate_library_home()?;
        if crate::credentials::supports(service) {
            return Self::start_configuration(alias, service.into(), remaining_scope);
        }
        let mut target = Target::for_service(service)?;
        if service == crate::google_calendar::SERVICE {
            let Some(config) = crate::google_calendar::load(&alias)? else {
                return Self::start_configuration(alias, service.into(), remaining_scope);
            };
            target.google_client = Some(Arc::new(config));
        }
        let vault = Arc::new(KeyringVault {
            resource: target.resource.clone(),
        });
        Self::start_with(
            alias,
            remaining_scope,
            target,
            Arc::new(ReqwestHttpClient),
            vault,
            diagnostic,
        )
    }
    fn start_configuration(
        alias: String,
        service: String,
        remaining: Duration,
    ) -> Result<Self, Failure> {
        let ttl = remaining.min(MAX_FLOW_TTL);
        if ttl.is_zero() {
            return Err(Failure::Expired);
        }
        let observation = Arc::new(Mutex::new(Observation {
            phase: Phase::Starting,
            authorization_url: None,
            failure: None,
        }));
        let cancellation = CancellationToken::new();
        let view = observation.clone();
        let cancelled = cancellation.clone();
        let task = tokio::spawn(async move {
            if let Err(failure) = crate::credentials::configure(
                &alias,
                &service,
                Instant::now() + ttl,
                &view,
                &cancelled,
            )
            .await
            {
                let mut state = view.lock().expect("configuration");
                if !matches!(state.phase, Phase::Succeeded | Phase::Cancelled) {
                    *state = Observation::failed(failure);
                }
            }
        });
        Ok(Self {
            control: AuthControl {
                observation,
                cancellation,
            },
            task: Some(task),
        })
    }
    fn start_with(
        alias: String,
        remaining_scope: Duration,
        target: Target,
        http: Arc<dyn HttpClient>,
        vault: Arc<dyn Vault>,
        diagnostic: Diagnostic,
    ) -> Result<Self, Failure> {
        let ttl = remaining_scope.min(MAX_FLOW_TTL);
        if ttl.is_zero() {
            return Err(Failure::Expired);
        }
        let deadline = Instant::now() + ttl;
        let observation = Arc::new(Mutex::new(Observation {
            phase: Phase::Starting,
            authorization_url: None,
            failure: None,
        }));
        let cancellation = CancellationToken::new();
        let view = observation.clone();
        let cancelled = cancellation.clone();
        let task = tokio::spawn(async move {
            let result = run_flow(
                &alias,
                deadline,
                target,
                http,
                vault,
                &view,
                &cancelled,
                &diagnostic,
            )
            .await;
            if let Err(error) = result {
                let mut state = view.lock().expect("auth state");
                if !matches!(state.phase, Phase::Succeeded | Phase::Cancelled) {
                    *state = Observation::failed(error);
                }
            }
        });
        Ok(Self {
            control: AuthControl {
                observation,
                cancellation,
            },
            task: Some(task),
        })
    }
    pub fn control(&self) -> AuthControl {
        self.control.clone()
    }
    pub fn observe(&self) -> Observation {
        self.control.observe()
    }
    pub fn cancel(&self) -> Observation {
        self.control.cancel()
    }
    pub async fn close(&mut self) -> Result<(), Failure> {
        self.cancel();
        let Some(mut task) = self.task.take() else {
            return Ok(());
        };
        match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(Failure::Unavailable),
            Err(_) => {
                self.task = Some(task);
                Err(Failure::CleanupPending)
            }
        }
    }
}
pub(crate) async fn authorize_google_configured(
    alias: &str,
    deadline: Instant,
    view: &Arc<Mutex<Observation>>,
    cancel: &CancellationToken,
) -> Result<(), Failure> {
    let mut target = Target::for_service(crate::google_calendar::SERVICE)?;
    target.google_client = Some(Arc::new(
        crate::google_calendar::load(alias)?.ok_or(Failure::NotAuthorized)?,
    ));
    let vault = Arc::new(KeyringVault {
        resource: target.resource.clone(),
    });
    run_flow(
        alias,
        deadline,
        target,
        Arc::new(ReqwestHttpClient),
        vault,
        view,
        cancel,
        &Diagnostic::default(),
    )
    .await
}
#[allow(clippy::too_many_arguments)]
async fn run_flow(
    alias: &str,
    deadline: Instant,
    target: Target,
    http: Arc<dyn HttpClient>,
    vault: Arc<dyn Vault>,
    view: &Arc<Mutex<Observation>>,
    cancelled: &CancellationToken,
    diagnostic: &Diagnostic,
) -> Result<(), Failure> {
    diagnostic.emit(Stage::CallbackBind, Event::Started, None, None);
    let google = target.resource == crate::google_calendar::RESOURCE;
    let listener = tokio::net::TcpListener::bind(if google {
        crate::google_calendar::CALLBACK_BIND
    } else {
        "127.0.0.1:0"
    })
    .await
    .map_err(|_| Failure::Unavailable)?;
    diagnostic.emit(Stage::CallbackBind, Event::Succeeded, None, None);
    let callback_path = if google {
        crate::google_calendar::CALLBACK_PATH.into()
    } else {
        format!("/oauth/callback/{}", Uuid::new_v4())
    };
    let callback_url = format!(
        "http://{}{}",
        listener.local_addr().map_err(|_| Failure::Unavailable)?,
        callback_path
    );
    let (tx, rx) = oneshot::channel();
    let (finish, outcome) = oneshot::channel();
    let service = crate::provider_registry::get(target.service_id);
    let server_stop = CancellationToken::new();
    let stop = server_stop.clone();
    let router = Router::new()
        .route(&callback_path, get(callback))
        .with_state(CallbackState {
            display_name: service.map_or("此连接器", |spec| spec.display_name.as_str()),
            exchange: Arc::new(Mutex::new(Some(CallbackExchange {
                submit: tx,
                outcome,
            }))),
        });
    let mut server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
    });
    let flow = async {
        let manager = configured_oauth_manager(&target, http, cancelled, diagnostic)
            .await?
            .ok_or(Failure::Unavailable)?;
        diagnostic.emit(Stage::Registration, Event::Started, None, None);
        let session = if google {
            let config = target
                .google_client
                .as_ref()
                .ok_or(Failure::NotAuthorized)?;
            crate::google_calendar::session(manager, config, &callback_url).await?
        } else {
            diagnostic.result(
                Stage::Registration,
                AuthorizationSession::new(
                    manager,
                    &if target.policy.is_some() {
                        service
                            .map(|spec| spec.oauth_scopes.iter().map(String::as_str).collect())
                            .unwrap_or_default()
                    } else {
                        vec![TUSHARE_SCOPE]
                    },
                    &callback_url,
                    Some("Yijie Market"),
                    None,
                )
                .await
                .map_err(|_| Failure::Unavailable),
            )?
        };
        diagnostic.result(
            Stage::AuthorizationUrlValidation,
            target.validate_authorization_url(session.get_authorization_url(), &callback_url),
        )?;
        {
            let mut state = view.lock().expect("auth state");
            if cancelled.is_cancelled() || !matches!(state.phase, Phase::Starting) {
                return Err(Failure::Cancelled);
            }
            state.phase = Phase::AwaitingUser;
            state.authorization_url = Some(session.get_authorization_url().into());
        }
        diagnostic.emit(Stage::AwaitingCallback, Event::Started, None, None);
        let callback = rx.await.map_err(|_| Failure::Unavailable)??;
        diagnostic.emit(Stage::TokenExchange, Event::Started, None, None);
        session
            .handle_callback_with_issuer(
                &callback.code,
                &callback.state,
                callback.issuer.as_deref(),
            )
            .await
            .map_err(|error| {
                // rmcp preserves callback validation as typed auth errors but
                // folds token transport/server failures into TokenExchangeFailed.
                // Those failures do not establish that the user denied access.
                let failure = match error {
                    rmcp::transport::auth::AuthError::TokenExchangeFailed(_)
                    | rmcp::transport::auth::AuthError::HttpError(_)
                    | rmcp::transport::auth::AuthError::InternalError(_) => Failure::Unavailable,
                    _ => Failure::NotAuthorized,
                };
                diagnostic.emit(Stage::TokenExchange, Event::Failed, None, Some(failure));
                failure
            })?;
        diagnostic.emit(Stage::TokenExchange, Event::Succeeded, None, None);
        let (client_id, tokens) = session
            .get_credentials()
            .await
            .map_err(|_| Failure::NotAuthorized)?;
        let tokens = tokens.ok_or(Failure::NotAuthorized)?;
        if client_id.is_empty() || tokens.access_token().secret().is_empty() {
            return Err(Failure::NotAuthorized);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Failure::Unavailable)?
            .as_millis() as u64;
        let expires_at = tokens
            .expires_in()
            .map(|ttl| now.saturating_add(ttl.as_millis() as u64));
        let stored = StoredOAuthTokens {
            server_name: alias.into(),
            url: target.resource.clone(),
            client_id,
            token_response: WrappedOAuthTokenResponse(tokens),
            expires_at,
        };
        // Cancellation and Keyring commit share one state lock. An accepted
        // cancel cannot race a late callback into saving/re-enabling credentials.
        let mut state = view.lock().expect("auth state");
        if cancelled.is_cancelled() || !matches!(state.phase, Phase::AwaitingUser) {
            return Err(Failure::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(Failure::Expired);
        }
        diagnostic.emit(Stage::KeyringCommit, Event::Started, None, None);
        diagnostic.result(Stage::KeyringCommit, vault.save(alias, &stored))?;
        if Instant::now() >= deadline {
            vault.remove(alias).map_err(|_| Failure::CleanupPending)?;
            return Err(Failure::Expired);
        }
        state.phase = Phase::Succeeded;
        state.authorization_url = None;
        state.failure = None;
        Ok(())
    };
    let result = tokio::select! {biased;_=cancelled.cancelled()=>Err(Failure::Cancelled),_=tokio::time::sleep_until(deadline.into())=>Err(Failure::Expired),result=flow=>result};
    // Release the browser response before joining its listener. The OAuth flow
    // owns the commit and still completes if the user has already closed the tab.
    let _ = finish.send(result);
    diagnostic.emit(
        Stage::Cleanup,
        Event::Started,
        None,
        result.as_ref().err().copied(),
    );
    server_stop.cancel();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), &mut server).await {
            Ok(Ok(Ok(()))) => {
                diagnostic.emit(Stage::Cleanup, Event::Succeeded, None, None);
                return result;
            }
            Ok(_) => return Err(Failure::Unavailable),
            Err(_) => {
                // Retain the actual callback owner until its graceful shutdown
                // joins. A pending cleanup must never detach a live listener.
                let mut state = view.lock().expect("auth state");
                if state.phase != Phase::Succeeded {
                    *state = Observation::failed(Failure::CleanupPending);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "shopify_ack_tests.rs"]
mod shopify_ack_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn newest_probe_keeps_concurrent_operation_records_separate() {
        let directory = tempfile::tempdir().unwrap();
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        let writer = |id: &str| {
            Diagnostic(Some(Arc::new(Mutex::new(
                Diagnostic::latest_file(directory.path(), id, "caoliao").unwrap(),
            ))))
        };
        let older = writer(&first);
        let current = writer(&second);
        older.emit(Stage::MetadataRegistration, Event::Failed, None, None);
        current.emit(Stage::MetadataRegistration, Event::Succeeded, None, None);
        let contents = std::fs::read_to_string(directory.path().join("caoliao.jsonl")).unwrap();
        let records: Vec<serde_json::Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["operationId"], second);
        assert_eq!(records[1]["event"], "succeeded");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    fn feat158_normal_metadata_request(url: &str, method: &str) -> HttpRequestParams {
        HttpRequestParams {
            method: "POST".into(),
            url: url.into(),
            headers: vec![],
            body: Some(
                serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":method}))
                    .unwrap()
                    .into(),
            ),
            timeout_ms: Some(60_000),
            redirect_policy: HttpRedirectPolicy::Stop,
            request_id: Uuid::new_v4().to_string(),
            stream_response: false,
        }
    }
    #[test]
    fn feat158_keyless_shopify_normal_metadata_is_admitted_without_credentials() {
        let target = Target::for_service(crate::shopify::SERVICE).unwrap();
        assert!(target.is_keyless());
        let client = TushareHttpClient {
            target,
            credential: None,
            permit: None,
            metadata_diagnostic: Diagnostic::default(),
        };
        for method in [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "ping",
        ] {
            let request = client
                .admitted(feat158_normal_metadata_request(
                    &client.target.resource,
                    method,
                ))
                .unwrap();
            assert_eq!(request.url, client.target.resource);
            assert_eq!(request.timeout_ms, Some(15_000));
            assert!(
                !request
                    .headers
                    .iter()
                    .any(|header| header.name.eq_ignore_ascii_case("authorization"))
            );
            assert!(
                request
                    .headers
                    .iter()
                    .any(|header| header.name.eq_ignore_ascii_case("user-agent")
                        && header.value == WORKER_USER_AGENT)
            );
        }
        // A normal established MCP stream and its normal shutdown need no token.
        for method in ["GET", "DELETE"] {
            let mut request = feat158_normal_metadata_request(&client.target.resource, "ping");
            request.method = method.into();
            request.body = None;
            request.headers.push(HttpHeader {
                name: "mcp-session-id".into(),
                value: "normal-public-catalog-session".into(),
            });
            assert!(client.admitted(request).is_ok());
        }
    }
    #[test]
    fn feat158_authenticated_metadata_keeps_its_declared_header_mode() {
        for service in crate::provider_registry::services() {
            assert_eq!(
                Target::for_service(&service.service_id)
                    .unwrap()
                    .is_keyless(),
                service.service_id == crate::shopify::SERVICE
            );
        }
        for (service, header, value, uses_credential) in [
            (
                "tushareMcp",
                "Authorization",
                "Bearer ordinary-local-oauth",
                false,
            ),
            (
                "sorftime",
                "Authorization",
                "Bearer ordinary-local-key",
                true,
            ),
            (
                "chuhaijiang",
                "Authorization",
                "Bearer ordinary-local-oauth",
                false,
            ),
            (
                "linkfox",
                "Authorization",
                "Bearer ordinary-local-oauth",
                false,
            ),
            ("FTShare", "FTSHARE_API_KEY", "ordinary-local-key", true),
        ] {
            let target = Target::for_service(service).unwrap();
            let credential = uses_credential.then(|| {
                serde_json::from_value(
                    serde_json::json!({"serviceId":service,"name":header,"value":value}),
                )
                .unwrap()
            });
            let client = TushareHttpClient {
                target,
                credential,
                permit: None,
                metadata_diagnostic: Diagnostic::default(),
            };
            let mut request =
                feat158_normal_metadata_request(&client.target.resource, "tools/list");
            request.headers.push(HttpHeader {
                name: header.into(),
                value: value.into(),
            });
            let admitted = client.admitted(request).unwrap();
            assert!(
                admitted
                    .headers
                    .iter()
                    .any(|item| item.name == header && item.value == value)
            );
        }
    }
    #[test]
    fn feat158_shopify_pending_and_approved_call_keep_one_shot_permit() {
        let gate = Arc::new(crate::daily::HttpPermit::default());
        let client = TushareHttpClient {
            target: Target::for_service(crate::shopify::SERVICE).unwrap(),
            credential: None,
            permit: Some(gate.clone()),
            metadata_diagnostic: Diagnostic::default(),
        };
        let arguments = serde_json::json!({"catalog":{"query":"ordinary sample bag"},"meta":{"ucp-agent":{"profile":crate::shopify::PROFILE}}});
        let request = || {
            let mut value = feat158_normal_metadata_request(&client.target.resource, "tools/call");
            value.body = Some(serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search_catalog","arguments":arguments}})).unwrap().into());
            value
        };
        // Ordinary pending approval is not execution authority. No request is sent.
        assert!(client.admitted(request()).is_err());
        gate.arm(
            crate::daily::Permit {
                tool: "search_catalog".into(),
                arguments: arguments.clone(),
                request: CancellationToken::new(),
                lease: CancellationToken::new(),
                backend: CancellationToken::new(),
                deadline: Instant::now() + Duration::from_secs(1),
            },
            Diagnostic::default(),
        );
        assert!(client.admitted(request()).is_ok());
        assert!(client.admitted(request()).is_err());
    }
    use axum::{Json, extract::Form, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[test]
    fn diagnostic_is_bounded_to_enum_and_numeric_fields() {
        let path =
            std::env::temp_dir().join(format!("yijie-normal-diagnostic-{}.jsonl", Uuid::new_v4()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let diagnostic = Diagnostic(Some(Arc::new(Mutex::new(DiagnosticFile {
            sink: DiagnosticSink::File(file),
            transport: "uncertain",
            count: 0,
        }))));
        for _ in 0..140 {
            diagnostic.emit(Stage::Registration, Event::Response, Some(201), None);
        }
        drop(diagnostic);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(text.lines().count(), 128);
        for line in text.lines() {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(value.as_object().unwrap().len(), 6);
            assert_eq!(value["stage"], "registration");
            assert_eq!(value["event"], "response");
            assert_eq!(value["httpStatus"], 201);
            assert!(line.len() < 512);
        }
    }
    #[test]
    fn metadata_client_requires_owned_authorization_and_never_calls_tools() {
        let request = |method: &str, authorized: bool| HttpRequestParams {
            method: "POST".into(),
            url: TUSHARE_RESOURCE.into(),
            headers: if authorized {
                vec![HttpHeader {
                    name: "authorization".into(),
                    value: "Bearer ordinary-local-test".into(),
                }]
            } else {
                vec![]
            },
            body: Some(
                serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":method}))
                    .unwrap()
                    .into(),
            ),
            timeout_ms: Some(60_000),
            redirect_policy: HttpRedirectPolicy::Stop,
            request_id: Uuid::new_v4().to_string(),
            stream_response: false,
        };
        assert!(
            TushareHttpClient::default()
                .admitted(request("tools/list", false))
                .is_err()
        );
        assert!(
            TushareHttpClient::default()
                .admitted(request("tools/call", true))
                .is_err()
        );
        let admitted = TushareHttpClient::default()
            .admitted(request("tools/list", true))
            .unwrap();
        assert_eq!(admitted.timeout_ms, Some(15_000));
    }
    #[tokio::test]
    async fn ordinary_http_metadata_sends_worker_identity_and_records_only_safe_status() {
        use axum::{
            Json, Router, extract::State, http::HeaderMap, response::IntoResponse, routing::post,
        };
        type Observed = Arc<Mutex<Vec<(String, bool, bool)>>>;
        async fn rpc(
            State(observed): State<Observed>,
            headers: HeaderMap,
            Json(body): Json<serde_json::Value>,
        ) -> axum::response::Response {
            let method = body["method"].as_str().unwrap().to_string();
            observed.lock().unwrap().push((
                method.clone(),
                headers.get("user-agent").and_then(|v| v.to_str().ok()) == Some(WORKER_USER_AGENT),
                headers.get("authorization").and_then(|v| v.to_str().ok())
                    == Some("Bearer ordinary-local-key"),
            ));
            let result = match method.as_str() {
                "initialize" => {
                    serde_json::json!({"protocolVersion":body["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"ordinary-local-mcp","version":"1"}})
                }
                "tools/list" => serde_json::json!({"tools":[]}),
                "notifications/initialized" => return StatusCode::NO_CONTENT.into_response(),
                _ => panic!("only normal metadata expected"),
            };
            Json(serde_json::json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
                .into_response()
        }
        let observed: Observed = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let resource = format!("http://{}/mcp", listener.local_addr().unwrap());
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let server = Router::new()
            .route("/mcp", post(rpc))
            .with_state(observed.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, server)
                .with_graceful_shutdown(stopped.cancelled_owned())
                .await
                .unwrap();
        });
        let path = std::env::temp_dir().join(format!(
            "yijie-metadata-diagnostic-{}.jsonl",
            Uuid::new_v4()
        ));
        let diagnostic = Diagnostic(Some(Arc::new(Mutex::new(DiagnosticFile {
            transport: "uncertain",
            sink: DiagnosticSink::File(
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .unwrap(),
            ),
            count: 0,
        }))));
        let credential = serde_json::from_value(serde_json::json!({"serviceId":"sorftime","name":"Authorization","value":"Bearer ordinary-local-key"})).unwrap();
        // Only the ordinary test owns this loopback target; product targets still
        // come exclusively from the reviewed HTTPS registry and Keyring.
        let client = codex_rmcp_client::RmcpClient::new_streamable_http_client(
            "ordinary-local-metadata",
            &resource,
            None,
            Some(HashMap::from([(
                "Authorization".into(),
                "Bearer ordinary-local-key".into(),
            )])),
            None,
            OAuthCredentialsStoreMode::Keyring,
            AuthKeyringBackendKind::Direct,
            Arc::new(TushareHttpClient {
                target: Target {
                    service_id: "sorftime",
                    resource: resource.clone(),
                    issuer: String::new(),
                    policy: None,
                    google_client: None,
                },
                credential: Some(credential),
                permit: None,
                metadata_diagnostic: diagnostic.clone(),
            }),
            None,
        )
        .await
        .unwrap();
        client
            .initialize(
                rmcp::model::InitializeRequestParams::new(
                    rmcp::model::ClientCapabilities::default(),
                    rmcp::model::Implementation::new("ordinary-local-test", "1"),
                ),
                Some(Duration::from_secs(2)),
                Box::new(|_, _| {
                    Box::pin(async {
                        Ok(codex_rmcp_client::ElicitationResponse {
                            action: codex_rmcp_client::ElicitationAction::Decline,
                            content: None,
                            meta: None,
                        })
                    })
                }),
            )
            .await
            .unwrap();
        assert!(
            client
                .list_tools(None, Some(Duration::from_secs(2)))
                .await
                .unwrap()
                .tools
                .is_empty()
        );
        client.shutdown().await;
        drop(client);
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        let records = observed.lock().unwrap();
        assert!(records.iter().any(|r| r.0 == "initialize"));
        assert!(records.iter().any(|r| r.0 == "tools/list"));
        assert!(records.iter().all(|r| r.1 && r.2));
        drop(records);
        drop(diagnostic);
        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(!log.contains("ordinary-local-key"));
        assert!(!log.contains(&resource));
        assert!(log.lines().any(|line| {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            v["stage"] == "metadata_http_response" && v["httpStatus"] == 200
        }));
        assert!(log.lines().all(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .unwrap()
                .as_object()
                .unwrap()
                .len()
                == 6
        }));
    }
    #[test]
    fn normal_zerone_query_is_injected_after_single_call_admission() {
        let credential:crate::credentials::HeaderCredential=serde_json::from_value(serde_json::json!({"serviceId":"zerone","name":"api_key","value":"ordinary-local-value"})).unwrap();
        let permit = Arc::new(crate::daily::HttpPermit::default());
        let client = TushareHttpClient {
            credential: Some(credential),
            target: Target::for_service("zerone").unwrap(),
            permit: Some(permit.clone()),
            metadata_diagnostic: Diagnostic::default(),
        };
        let args = serde_json::json!({"name":"普通合成企业"});
        permit.arm(
            crate::daily::Permit {
                tool: "entity_profile".into(),
                arguments: args.clone(),
                request: CancellationToken::new(),
                lease: CancellationToken::new(),
                backend: CancellationToken::new(),
                deadline: Instant::now() + Duration::from_secs(30),
            },
            Diagnostic::default(),
        );
        let request = || {
            HttpRequestParams {method:"POST".into(),url:client.target.resource.clone(),headers:vec![],body:Some(serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"entity_profile","arguments":args}})).unwrap().into()),timeout_ms:None,redirect_policy:HttpRedirectPolicy::Stop,request_id:Uuid::new_v4().to_string(),stream_response:true}
        };
        let admitted = client.admitted(request()).unwrap();
        assert_eq!(
            admitted.url,
            "https://ai.zerone.com.cn/mcp/pe?api_key=ordinary-local-value"
        );
        assert_eq!(admitted.headers.len(), 1);
        assert_eq!(admitted.headers[0].name, "User-Agent");
        assert_eq!(admitted.headers[0].value, WORKER_USER_AGENT);
        assert_eq!(client.target.resource, "https://ai.zerone.com.cn/mcp/pe");
        assert_eq!(admitted.timeout_ms, Some(15_000));
        assert!(client.admitted(request()).is_err());
    }
    #[derive(Default)]
    struct MemoryVault {
        saved: Mutex<Option<StoredOAuthTokens>>,
        writes: AtomicUsize,
    }
    impl Vault for MemoryVault {
        fn remove(&self, _alias: &str) -> Result<(), Failure> {
            *self.saved.lock().unwrap() = None;
            Ok(())
        }
        fn save(&self, _alias: &str, tokens: &StoredOAuthTokens) -> Result<(), Failure> {
            *self.saved.lock().unwrap() = Some(tokens.clone());
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    #[derive(Clone)]
    struct LocalProvider {
        base: String,
        registrations: Arc<AtomicUsize>,
        exchanges: Arc<AtomicUsize>,
    }
    async fn challenge(
        State(provider): State<LocalProvider>,
    ) -> (StatusCode, [(String, String); 1], Json<serde_json::Value>) {
        (
            StatusCode::UNAUTHORIZED,
            [(
                "www-authenticate".into(),
                format!(
                    "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp/\"",
                    provider.base
                ),
            )],
            Json(serde_json::json!({"error":"missing_token"})),
        )
    }
    async fn resource_metadata(State(provider): State<LocalProvider>) -> Json<serde_json::Value> {
        Json(
            serde_json::json!({"resource":format!("{}/mcp/",provider.base),"authorization_servers":[provider.base]}),
        )
    }
    async fn auth_metadata(State(provider): State<LocalProvider>) -> Json<serde_json::Value> {
        Json(
            serde_json::json!({"issuer":provider.base,"authorization_endpoint":format!("{}/oauth/authorize",provider.base),"token_endpoint":format!("{}/oauth/token",provider.base),"registration_endpoint":format!("{}/oauth/register",provider.base),"response_types_supported":["code"],"grant_types_supported":["authorization_code","refresh_token"],"token_endpoint_auth_methods_supported":["none"],"code_challenge_methods_supported":["S256"],"scopes_supported":[TUSHARE_SCOPE]}),
        )
    }
    async fn registration(
        State(provider): State<LocalProvider>,
        Json(request): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        provider.registrations.fetch_add(1, Ordering::SeqCst);
        Json(
            serde_json::json!({"client_id":"ordinary-local-client","redirect_uris":request["redirect_uris"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"}),
        )
    }
    async fn exchange(
        State(provider): State<LocalProvider>,
        Form(request): Form<HashMap<String, String>>,
    ) -> (StatusCode, Json<serde_json::Value>) {
        provider.exchanges.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            request.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert!(request.get("code_verifier").is_some_and(|v| !v.is_empty()));
        assert!(
            request
                .get("code")
                .is_some_and(|v| v == "ordinary-local-code")
        );
        (
            StatusCode::OK,
            Json(
                serde_json::json!({"access_token":"ordinary-local-access","refresh_token":"ordinary-local-refresh","token_type":"Bearer","expires_in":3600,"scope":TUSHARE_SCOPE}),
            ),
        )
    }
    async fn local_provider() -> (
        LocalProvider,
        Target,
        CancellationToken,
        JoinHandle<std::io::Result<()>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let provider = LocalProvider {
            base: base.clone(),
            registrations: Arc::new(AtomicUsize::new(0)),
            exchanges: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/mcp/", get(challenge))
            .route(
                "/.well-known/oauth-protected-resource/mcp/",
                get(resource_metadata),
            )
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(resource_metadata),
            )
            .route(
                "/.well-known/oauth-protected-resource",
                get(resource_metadata),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(auth_metadata),
            )
            .route("/oauth/register", post(registration))
            .route("/oauth/token", post(exchange))
            .with_state(provider.clone());
        let stop = CancellationToken::new();
        let done = stop.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(done.cancelled_owned())
                .await
        });
        (
            provider,
            Target {
                service_id: "tushareMcp",
                resource: format!("{base}/mcp/"),
                issuer: base,
                policy: None,
                google_client: None,
            },
            stop,
            task,
        )
    }
    async fn wait_phase(run: &AuthRun, expected: Phase) -> Observation {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let view = run.observe();
                if view.phase == expected {
                    return view;
                }
                assert!(
                    !matches!(view.phase, Phase::Failed),
                    "ordinary OAuth operation failed: {:?}",
                    view.failure
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("normal OAuth phase should finish")
    }
    #[tokio::test]
    async fn reconnect_discovers_streamed_metadata_without_registering_or_exchanging_credentials() {
        let (provider, target, stop, task) = local_provider().await;
        let manager = configured_oauth_manager(
            &target,
            Arc::new(ReqwestHttpClient),
            &CancellationToken::new(),
            &Diagnostic::default(),
        )
        .await
        .unwrap();
        assert!(manager.is_some());
        assert_eq!(provider.registrations.load(Ordering::SeqCst), 0);
        assert_eq!(provider.exchanges.load(Ordering::SeqCst), 0);
        provider_close(stop, task).await;
    }

    async fn provider_close(stop: CancellationToken, task: JoinHandle<std::io::Result<()>>) {
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn ordinary_oauth_pkce_callback_saves_only_inside_owned_vault() {
        let (provider, target, stop, task) = local_provider().await;
        let vault = Arc::new(MemoryVault::default());
        let mut run = AuthRun::start_with(
            "ordinary-local-namespace".into(),
            Duration::from_secs(30),
            target,
            Arc::new(ReqwestHttpClient),
            vault.clone(),
            Diagnostic::default(),
        )
        .unwrap();
        let ready = wait_phase(&run, Phase::AwaitingUser).await;
        let authorize = Url::parse(ready.authorization_url.as_ref().unwrap()).unwrap();
        let pairs: HashMap<_, _> = authorize
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        let mut callback = Url::parse(pairs.get("redirect_uri").unwrap()).unwrap();
        callback
            .query_pairs_mut()
            .append_pair("code", "ordinary-local-code")
            .append_pair("state", pairs.get("state").unwrap())
            .append_pair("iss", &provider.base);
        let response = ReqwestHttpClient
            .http_request(HttpRequestParams {
                method: "GET".into(),
                url: callback.to_string(),
                headers: vec![],
                body: None,
                timeout_ms: Some(3000),
                redirect_policy: HttpRedirectPolicy::Stop,
                request_id: Uuid::new_v4().to_string(),
                stream_response: false,
            })
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        let page = std::str::from_utf8(&response.body.0).unwrap();
        assert!(page.contains("<h1 id=\"result-title\">授权成功</h1>"));
        assert!(
            page.contains(
                &crate::provider_registry::get("tushareMcp")
                    .unwrap()
                    .display_name
            )
        );
        assert!(page.contains(r#"href="yijie://connectors/return""#));
        for private_value in [
            "ordinary-local-code",
            "ordinary-local-access",
            &pairs["state"],
        ] {
            assert!(!page.contains(private_value));
        }
        for (name, value) in [
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
        ] {
            assert!(
                response
                    .headers
                    .iter()
                    .any(|h| h.name.eq_ignore_ascii_case(name) && h.value == value)
            );
        }
        let completed = wait_phase(&run, Phase::Succeeded).await;
        assert!(completed.authorization_url.is_none());
        assert_eq!(vault.writes.load(Ordering::SeqCst), 1);
        assert_eq!(provider.registrations.load(Ordering::SeqCst), 1);
        assert_eq!(provider.exchanges.load(Ordering::SeqCst), 1);
        {
            let stored = vault.saved.lock().unwrap();
            let tokens = stored.as_ref().unwrap();
            assert!(tokens.token_response.0.access_token().secret() == "ordinary-local-access");
            assert!(tokens.expires_at.is_some());
        }
        run.close().await.unwrap();
        provider_close(stop, task).await;
    }
    #[tokio::test]
    async fn ordinary_oauth_denial_shows_the_result_without_exchanging_or_saving() {
        let (provider, target, stop, task) = local_provider().await;
        let vault = Arc::new(MemoryVault::default());
        let mut run = AuthRun::start_with(
            "ordinary-local-namespace".into(),
            Duration::from_secs(30),
            target,
            Arc::new(ReqwestHttpClient),
            vault.clone(),
            Diagnostic::default(),
        )
        .unwrap();
        let ready = wait_phase(&run, Phase::AwaitingUser).await;
        let authorize = Url::parse(ready.authorization_url.as_ref().unwrap()).unwrap();
        let pairs: HashMap<_, _> = authorize.query_pairs().collect();
        let mut redirect = Url::parse(&pairs["redirect_uri"]).unwrap();
        redirect
            .query_pairs_mut()
            .append_pair("error", "access_denied")
            .append_pair("state", &pairs["state"]);
        let response = reqwest::get(redirect).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = response.text().await.unwrap();
        assert!(page.contains("<h1 id=\"result-title\">授权未完成</h1>"));
        assert!(!page.contains("授权成功"));
        run.close().await.unwrap();
        assert_eq!(vault.writes.load(Ordering::SeqCst), 0);
        assert_eq!(provider.exchanges.load(Ordering::SeqCst), 0);
        provider_close(stop, task).await;
    }

    #[tokio::test]
    async fn ordinary_oauth_callback_waits_for_commit_and_handles_a_second_navigation() {
        let (submit, received) = oneshot::channel();
        let (finish, outcome) = oneshot::channel();
        let state = CallbackState {
            display_name: "草料二维码",
            exchange: Arc::new(Mutex::new(Some(CallbackExchange { submit, outcome }))),
        };
        let query = HashMap::from([
            ("code".to_owned(), "ordinary-local-code".to_owned()),
            ("state".to_owned(), "ordinary-local-state".to_owned()),
        ]);
        let first = tokio::spawn(callback(State(state.clone()), Query(query.clone())));
        assert!(received.await.unwrap().is_ok());
        assert!(!first.is_finished());
        let duplicate = callback(State(state), Query(query)).await;
        assert_eq!(duplicate.status(), StatusCode::GONE);
        finish.send(Err(Failure::Cancelled)).unwrap();
        let page = axum::body::to_bytes(first.await.unwrap().into_body(), 64 * 1024)
            .await
            .unwrap();
        let page = std::str::from_utf8(&page).unwrap();
        assert!(page.contains("<h1 id=\"result-title\">授权已取消</h1>"));
        assert!(!page.contains("授权成功"));
    }

    #[tokio::test]
    async fn ordinary_cancel_stops_callback_and_never_commits_tokens() {
        let (provider, target, stop, task) = local_provider().await;
        let vault = Arc::new(MemoryVault::default());
        let mut run = AuthRun::start_with(
            "ordinary-local-namespace".into(),
            Duration::from_secs(30),
            target,
            Arc::new(ReqwestHttpClient),
            vault.clone(),
            Diagnostic::default(),
        )
        .unwrap();
        wait_phase(&run, Phase::AwaitingUser).await;
        assert_eq!(run.cancel().phase, Phase::Cancelled);
        run.close().await.unwrap();
        assert_eq!(vault.writes.load(Ordering::SeqCst), 0);
        assert_eq!(provider.exchanges.load(Ordering::SeqCst), 0);
        provider_close(stop, task).await;
    }
    #[tokio::test]
    async fn ordinary_owner_close_before_start_does_not_register_or_save() {
        let (provider, target, stop, task) = local_provider().await;
        let vault = Arc::new(MemoryVault::default());
        let mut run = AuthRun::start_with(
            "ordinary-local-namespace".into(),
            Duration::from_secs(30),
            target,
            Arc::new(ReqwestHttpClient),
            vault.clone(),
            Diagnostic::default(),
        )
        .unwrap();
        run.close().await.unwrap();
        assert_eq!(vault.writes.load(Ordering::SeqCst), 0);
        assert_eq!(provider.registrations.load(Ordering::SeqCst), 0);
        assert_eq!(provider.exchanges.load(Ordering::SeqCst), 0);
        provider_close(stop, task).await;
    }
    #[test]
    fn persistent_alias_excludes_runtime_epochs_and_preserves_installation_isolation() {
        let alias = credential_alias("owner-a", "tenant-a", "installation-a", 1, "cref-a");
        assert_eq!(
            alias,
            credential_alias("owner-a", "tenant-a", "installation-a", 1, "cref-a")
        );
        assert_ne!(
            alias,
            credential_alias("owner-a", "tenant-a", "installation-a", 2, "cref-a")
        );
        assert_ne!(
            alias,
            credential_alias("owner-a", "tenant-b", "installation-a", 1, "cref-a")
        );
        assert!(!alias.contains("owner-a"));
    }
}
