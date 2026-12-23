use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use rquickjs::{Context, Ctx, Function, Object, Promise, Runtime};
use scraper::{Html, Selector};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{AppError, AppResult};
use crate::ext::manifest::{ExtensionOp, Manifest};
use crate::ext::net::{is_private_host, public_https_url, HostRule};
use crate::ext::package::{ExtPackage, MAX_CODE_BYTES};
use crate::profiling;

pub const TIMEOUT_SECS: u64 = 8;
pub const RESOLVE_TIMEOUT_SECS: u64 = 15;
pub const MEMORY_BYTES: usize = 64 * 1024 * 1024;
pub const STACK_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 5 * 1024 * 1024;
const MAX_FETCH_TIMEOUT_SECS: u64 = 10;
const MAX_FETCH_BODY_BYTES: usize = 64 * 1024;
const MAX_HEADER_VALUE_BYTES: usize = 1024;
const MAX_SELECT_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_SELECT_NODES: usize = 500;
const MAX_SELECT_TEXT_BYTES: usize = 64 * 1024;
const MAX_SELECT_HTML_BYTES: usize = 256 * 1024;
const MAX_SELECT_ATTRS: usize = 64;
const MAX_SELECT_ATTR_NAME_BYTES: usize = 256;
const MAX_SELECT_OUTPUT_BYTES: usize = 1024 * 1024;
const SELECT_ROW_OVERHEAD_BYTES: usize = 512;
const MAX_ATTR_BYTES: usize = 64 * 1024;
const MAX_RANDOM_BYTES: usize = 4096;

pub trait ExtStorage: Send + Sync {
    fn get(&self, key: &str) -> AppResult<Option<String>>;
    fn set(&self, key: &str, value: &str) -> AppResult<()>;
    fn remove(&self, key: &str) -> AppResult<()>;
}

pub trait ExtLogger: Send + Sync {
    fn log(&self, level: &str, message: &str);
}

#[derive(Debug, Clone, Copy)]
pub struct HostLimits {
    pub timeout: Duration,
    pub resolve_timeout: Duration,
    pub memory_bytes: usize,
    pub stack_bytes: usize,
}

impl Default for HostLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(TIMEOUT_SECS),
            resolve_timeout: Duration::from_secs(RESOLVE_TIMEOUT_SECS),
            memory_bytes: MEMORY_BYTES,
            stack_bytes: STACK_BYTES,
        }
    }
}

impl HostLimits {
    pub fn for_op(op: ExtensionOp) -> Self {
        let mut limits = Self::default();
        if op.is_resolve() {
            limits.timeout = limits.resolve_timeout;
        }
        limits
    }
}

#[derive(Debug, Clone)]
pub struct HostOutput {
    pub value: Value,
    pub duration_ms: u64,
}

struct HostContext {
    allow: Vec<HostRule>,
    network: bool,
    storage: Arc<dyn ExtStorage>,
    logger: Arc<dyn ExtLogger>,
    fetch_timeout: Duration,
    deadline: Instant,
    extension_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct FetchOptions {
    method: Option<String>,
    headers: Option<HashMap<String, String>>,
    body: Option<String>,
}

#[derive(Debug)]
struct BridgeError {
    code: &'static str,
    message: String,
}

impl BridgeError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn envelope(&self) -> String {
        json!({ "ok": false, "code": self.code, "message": self.message }).to_string()
    }
}

/// Run one operation in a new QuickJS runtime and context. Every call is
/// independent: no state survives except the host-brokered storage namespace.
pub fn run(
    package: &ExtPackage,
    op: ExtensionOp,
    args: &Value,
    storage: Arc<dyn ExtStorage>,
    logger: Arc<dyn ExtLogger>,
    limits: &HostLimits,
) -> AppResult<HostOutput> {
    package.manifest.validate()?;
    if package.code.len() > MAX_CODE_BYTES {
        return Err(AppError::extension_invalid(
            "Extension code is larger than 2 MB.",
        ));
    }
    if let Some(capability) = op.required_capability() {
        if !package.manifest.capabilities.contains(&capability) {
            return Err(AppError::extension_denied(format!(
                "The extension did not declare the {} capability.",
                capability.as_str()
            )));
        }
    }

    let started = Instant::now();
    let deadline = started + limits.timeout;
    let host = Arc::new(HostContext {
        allow: package.manifest.allowed_rules()?,
        network: package.manifest.permissions.network,
        storage,
        logger,
        fetch_timeout: Duration::from_secs(MAX_FETCH_TIMEOUT_SECS),
        deadline,
        extension_id: package.manifest.id.clone(),
    });

    let runtime = Runtime::new()
        .map_err(|_| AppError::extension_invalid("The QuickJS runtime could not start."))?;
    runtime.set_memory_limit(limits.memory_bytes);
    runtime.set_max_stack_size(limits.stack_bytes);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));

    let context = Context::full(&runtime)
        .map_err(|_| AppError::extension_invalid("The QuickJS context could not start."))?;
    let result = context.with(|ctx| {
        inject_bridge(&ctx, host.clone())?;
        ctx.eval::<(), _>(BRIDGE_SHIM)
            .map_err(|error| runtime_error(error, deadline))?;
        ctx.eval::<(), _>(package.code.as_str())
            .map_err(|error| runtime_error(error, deadline))?;

        if op == ExtensionOp::HealthCheck {
            return health_value(&ctx, &package.manifest);
        }

        let globals = ctx.globals();
        globals
            .set("__marquee_op", op.as_str().to_string())
            .map_err(|_| AppError::extension_invalid("The extension bridge is unavailable."))?;
        globals
            .set("__marquee_args", args.to_string())
            .map_err(|_| AppError::extension_invalid("The extension arguments are invalid."))?;

        let promise: Promise = ctx
            .eval(DISPATCH)
            .map_err(|error| runtime_error(error, deadline))?;
        let raw = finish_promise(&ctx, promise, deadline, limits.timeout)?;
        let envelope: Value = serde_json::from_str(&raw)
            .map_err(|_| AppError::extension_invalid("The extension returned invalid JSON."))?;
        if envelope.get("ok").and_then(Value::as_bool) == Some(false) {
            return Err(map_extension_error(&envelope));
        }
        Ok(envelope.get("value").cloned().unwrap_or(Value::Null))
    });

    let result = if result.is_err() && Instant::now() >= deadline {
        Err(AppError::extension_timeout(limits.timeout.as_secs()))
    } else {
        result
    };
    if profiling::active().is_some() {
        record_run(&package.manifest.id, op, &result, started, &runtime);
    }
    result.map(|value| HostOutput {
        value,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Profiling only. The heap figure is what QuickJS still holds when the op
/// returns, read before the runtime is dropped. It is not a peak.
fn record_run(
    extension_id: &str,
    op: ExtensionOp,
    result: &AppResult<Value>,
    started: Instant,
    runtime: &Runtime,
) {
    let outcome = match result {
        Ok(_) => "ok",
        Err(error) => error.code.as_str(),
    };
    profiling::observe(
        &profiling::registry::EXTENSION_RUN,
        &[
            ("extension", extension_id),
            ("op", op.as_str()),
            ("outcome", outcome),
        ],
        started.elapsed().as_secs_f64(),
    );
    let heap = runtime.memory_usage().malloc_size.max(0) as f64;
    profiling::observe(
        &profiling::registry::EXTENSION_HEAP,
        &[("extension", extension_id), ("op", op.as_str())],
        heap,
    );
}

fn record_fetch(extension_id: &str, result: &Result<Value, BridgeError>, started: Instant) {
    let outcome = match result {
        Ok(value) => profiling::status_outcome(
            value
                .get("status")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok())
                .unwrap_or(0),
        ),
        Err(error) => error.code,
    };
    profiling::observe(
        &profiling::registry::EXTENSION_FETCH,
        &[("extension", extension_id), ("outcome", outcome)],
        started.elapsed().as_secs_f64(),
    );
    if let Some(body) = result
        .as_ref()
        .ok()
        .and_then(|value| value.get("body"))
        .and_then(Value::as_str)
    {
        profiling::add(
            &profiling::registry::EXTENSION_FETCH_BYTES,
            &[("extension", extension_id)],
            body.len() as u64,
        );
    }
}

fn health_value(ctx: &Ctx<'_>, manifest: &Manifest) -> AppResult<Value> {
    let expected = serde_json::to_string(&manifest.expected_methods())
        .map_err(|_| AppError::extension_invalid("The manifest operations are invalid."))?;
    ctx.globals()
        .set("__marquee_expected", expected)
        .map_err(|_| AppError::extension_invalid("The health check is unavailable."))?;
    let raw: String = ctx
        .eval(HEALTH_CHECK)
        .map_err(|error| runtime_error(error, Instant::now()))?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|_| AppError::extension_invalid("The health check returned invalid JSON."))?;
    Ok(value)
}

fn finish_promise(
    ctx: &Ctx<'_>,
    promise: Promise<'_>,
    deadline: Instant,
    timeout: Duration,
) -> AppResult<String> {
    loop {
        if let Some(result) = promise.result::<String>() {
            return result.map_err(|error| runtime_error(error, deadline));
        }
        if Instant::now() >= deadline {
            return Err(AppError::extension_timeout(timeout.as_secs()));
        }
        if !ctx.execute_pending_job() {
            return Err(AppError::extension_invalid(
                "The extension did not finish. It is waiting on an unsupported asynchronous operation.",
            ));
        }
    }
}

fn runtime_error(error: rquickjs::Error, deadline: Instant) -> AppError {
    if Instant::now() >= deadline {
        return AppError::extension_timeout(TIMEOUT_SECS);
    }
    let lower = error.to_string().to_ascii_lowercase();
    if lower.contains("out of memory") || lower.contains("memory limit") {
        return AppError::extension_oom();
    }
    AppError::extension_invalid("The extension code could not run.")
}

fn map_extension_error(envelope: &Value) -> AppError {
    let code = envelope
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("EXTENSION_ERROR");
    let message = envelope
        .get("message")
        .and_then(Value::as_str)
        .map(sanitize_message)
        .unwrap_or_default();
    let lower = message.to_ascii_lowercase();
    if lower.contains("out of memory") || lower.contains("memory limit") {
        return AppError::extension_oom();
    }
    match code {
        "HOST_DENIED" | "NETWORK_DENIED" | "NETWORK_BLOCKED" => {
            AppError::extension_denied("The extension requested a host it may not contact.")
        }
        "DEADLINE" => AppError::extension_timeout(TIMEOUT_SECS),
        "BAD_SELECTOR" => {
            AppError::extension_invalid("The extension used an invalid HTML selector.")
        }
        "STORAGE" => AppError::extension_invalid("Extension storage failed."),
        "RANDOM" => AppError::extension_invalid("Secure random bytes are unavailable."),
        "BASE64" => AppError::extension_invalid("The base64 value is invalid."),
        "MISSING_METHOD" => {
            AppError::extension_invalid("The extension did not provide a declared operation.")
        }
        "NOT_FOUND" if !message.is_empty() => AppError::extension_invalid(message),
        "EXTENSION_ERROR" if !message.is_empty() => {
            AppError::extension_invalid(format!("The extension reported an error: {message}"))
        }
        _ => AppError::extension_invalid("The extension reported an error."),
    }
}

fn sanitize_message(message: &str) -> String {
    let first = message.lines().next().unwrap_or("").trim();
    let cleaned: String = first
        .chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .take(300)
        .collect();
    if cleaned.is_empty() {
        "The extension reported an error.".to_string()
    } else {
        cleaned
    }
}

fn inject_bridge(ctx: &Ctx<'_>, host: Arc<HostContext>) -> AppResult<()> {
    let bridge = Object::new(ctx.clone())
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let fetch_host = host.clone();
    let fetch = Function::new(ctx.clone(), move |url: String, options: String| {
        fetch_host.bridge_fetch(&url, &options)
    })
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("fetch", fetch)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let select_host = host.clone();
    let select = Function::new(ctx.clone(), move |html: String, selector: String| {
        select_host.bridge_select(&html, &selector)
    })
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("select", select)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let attr_host = host.clone();
    let attr = Function::new(
        ctx.clone(),
        move |html: String, selector: String, name: String| {
            attr_host.bridge_attr(&html, &selector, &name)
        },
    )
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("attr", attr)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let sha_host = host.clone();
    let sha = Function::new(ctx.clone(), move |text: String| sha_host.sha256(&text))
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("sha256", sha)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let hmac_host = host.clone();
    let hmac_fn = Function::new(ctx.clone(), move |key: String, data: String| {
        hmac_host.hmac_sha256(&key, &data)
    })
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("hmac", hmac_fn)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let random = Function::new(ctx.clone(), |count: u32| random_bytes(count))
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("random", random)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let encode = Function::new(ctx.clone(), |text: String| {
        json!({ "ok": true, "value": BASE64.encode(text.as_bytes()) }).to_string()
    })
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("base64Encode", encode)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let decode = Function::new(ctx.clone(), |text: String| match BASE64.decode(text) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(value) => json!({ "ok": true, "value": value }).to_string(),
            Err(_) => BridgeError::new("BASE64", "Decoded bytes are not valid UTF-8.").envelope(),
        },
        Err(_) => BridgeError::new("BASE64", "The base64 value is invalid.").envelope(),
    })
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("base64Decode", decode)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let get_host = host.clone();
    let storage_get = Function::new(ctx.clone(), move |key: String| get_host.storage_get(&key))
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("storageGet", storage_get)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let set_host = host.clone();
    let storage_set = Function::new(ctx.clone(), move |key: String, value: String| {
        set_host.storage_set(&key, &value)
    })
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("storageSet", storage_set)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let remove_host = host.clone();
    let storage_remove = Function::new(ctx.clone(), move |key: String| {
        remove_host.storage_remove(&key)
    })
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("storageRemove", storage_remove)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    let log_host = host.clone();
    let log = Function::new(ctx.clone(), move |level: String, message: String| {
        log_host.log(&level, &message)
    })
    .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    bridge
        .set("log", log)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;

    ctx.globals()
        .set("__marquee_host", bridge)
        .map_err(|_| AppError::extension_invalid("The bridge could not start."))?;
    Ok(())
}

impl HostContext {
    fn bridge_fetch(&self, url: &str, options: &str) -> String {
        let timer = profiling::timer();
        let result = self.fetch(url, options);
        if let Some(started) = timer {
            record_fetch(&self.extension_id, &result, started);
        }
        match result {
            Ok(value) => json!({ "ok": true, "value": value }).to_string(),
            Err(error) => error.envelope(),
        }
    }

    fn fetch(&self, raw_url: &str, raw_options: &str) -> Result<Value, BridgeError> {
        if !self.network {
            return Err(BridgeError::new(
                "HOST_DENIED",
                "Network access is not declared by this extension.",
            ));
        }
        let url = public_https_url(raw_url).ok_or_else(|| {
            BridgeError::new("HOST_DENIED", "Only public https URLs are allowed.")
        })?;
        if !self.allow.iter().any(|rule| rule.allows(&url)) {
            return Err(BridgeError::new(
                "HOST_DENIED",
                "The host is not in the manifest media origins.",
            ));
        }
        let options: FetchOptions = serde_json::from_str(raw_options).unwrap_or_default();
        let method = match options
            .method
            .unwrap_or_else(|| "GET".to_string())
            .to_ascii_uppercase()
            .as_str()
        {
            "GET" => reqwest::Method::GET,
            "POST" => reqwest::Method::POST,
            _ => {
                return Err(BridgeError::new(
                    "BAD_OPTIONS",
                    "Only GET and POST are allowed.",
                ))
            }
        };
        if options
            .body
            .as_ref()
            .is_some_and(|body| body.len() > MAX_FETCH_BODY_BYTES)
        {
            return Err(BridgeError::new(
                "BAD_OPTIONS",
                "The request body is too large.",
            ));
        }

        let allow = self.allow.clone();
        let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 3 {
                return attempt.error(std::io::Error::other("too many redirects"));
            }
            if allow.iter().any(|rule| {
                rule.allows(attempt.url())
                    && !is_private_host(attempt.url().host_str().unwrap_or(""))
            }) {
                attempt.follow()
            } else {
                attempt.error(std::io::Error::other("redirect host is not allowlisted"))
            }
        });

        let remaining = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(self.fetch_timeout);
        if remaining.is_zero() {
            return Err(BridgeError::new(
                "DEADLINE",
                "The extension deadline expired.",
            ));
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(remaining)
            .redirect(redirect_policy)
            .build()
            .map_err(|_| BridgeError::new("NETWORK", "The network client could not start."))?;
        let mut request = client.request(method, url);
        if let Some(headers) = options.headers {
            for (name, value) in headers {
                let lower = name.to_ascii_lowercase();
                if !matches!(
                    lower.as_str(),
                    "accept"
                        | "accept-language"
                        | "content-type"
                        | "referer"
                        | "origin"
                        | "user-agent"
                ) {
                    return Err(BridgeError::new(
                        "BAD_OPTIONS",
                        "That request header is not allowed.",
                    ));
                }
                if value.len() > MAX_HEADER_VALUE_BYTES || value.contains(['\r', '\n']) {
                    return Err(BridgeError::new(
                        "BAD_OPTIONS",
                        "A request header is invalid.",
                    ));
                }
                request = request.header(lower, value);
            }
        }
        if let Some(body) = options.body {
            request = request.body(body);
        }
        let response = request
            .send()
            .map_err(|_| BridgeError::new("NETWORK", "The network request failed."))?;
        let status = response.status();
        let headers: Map<String, Value> = response
            .headers()
            .iter()
            .filter(|(name, _)| {
                matches!(
                    name.as_str().to_ascii_lowercase().as_str(),
                    "content-type" | "content-length" | "cache-control" | "etag"
                )
            })
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.to_string(), Value::String(value.to_string())))
            })
            .collect();
        let mut body = Vec::new();
        response
            .take((MAX_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut body)
            .map_err(|_| BridgeError::new("NETWORK", "The response could not be read."))?;
        if body.len() > MAX_RESPONSE_BYTES {
            return Err(BridgeError::new(
                "RESPONSE_TOO_LARGE",
                "The response is larger than 5 MB.",
            ));
        }
        Ok(json!({
            "status": status.as_u16(),
            "headers": headers,
            "body": String::from_utf8_lossy(&body).to_string(),
        }))
    }

    fn bridge_select(&self, html: &str, selector: &str) -> String {
        match select(html, selector, self.deadline) {
            Ok(rows) => json!({ "ok": true, "value": rows }).to_string(),
            Err(error) => error.envelope(),
        }
    }

    fn bridge_attr(&self, html: &str, selector: &str, name: &str) -> String {
        match attr(html, selector, name) {
            Ok(value) => json!({ "ok": true, "value": value }).to_string(),
            Err(error) => error.envelope(),
        }
    }

    fn sha256(&self, text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }

    fn hmac_sha256(&self, key: &str, data: &str) -> String {
        match Hmac::<Sha256>::new_from_slice(key.as_bytes()) {
            Ok(mut mac) => {
                mac.update(data.as_bytes());
                hex::encode(mac.finalize().into_bytes())
            }
            Err(_) => String::new(),
        }
    }

    fn storage_get(&self, key: &str) -> String {
        match self.storage.get(key) {
            Ok(Some(value)) => json!({ "ok": true, "found": true, "value": value }).to_string(),
            Ok(None) => json!({ "ok": true, "found": false, "value": null }).to_string(),
            Err(_) => {
                BridgeError::new("STORAGE", "Extension storage could not be read.").envelope()
            }
        }
    }

    fn storage_set(&self, key: &str, value: &str) -> String {
        match self.storage.set(key, value) {
            Ok(()) => json!({ "ok": true }).to_string(),
            Err(_) => {
                BridgeError::new("STORAGE", "Extension storage could not be written.").envelope()
            }
        }
    }

    fn storage_remove(&self, key: &str) -> String {
        match self.storage.remove(key) {
            Ok(()) => json!({ "ok": true }).to_string(),
            Err(_) => {
                BridgeError::new("STORAGE", "Extension storage could not be changed.").envelope()
            }
        }
    }

    fn log(&self, level: &str, message: &str) {
        self.logger.log(level, message);
    }
}

fn random_bytes(count: u32) -> String {
    let count = (count as usize).min(MAX_RANDOM_BYTES);
    let mut bytes = vec![0u8; count];
    match getrandom::getrandom(&mut bytes) {
        Ok(()) => json!({ "ok": true, "value": bytes }).to_string(),
        Err(_) => BridgeError::new("RANDOM", "Secure random bytes are unavailable.").envelope(),
    }
}

fn select(html: &str, selector: &str, deadline: Instant) -> Result<Value, BridgeError> {
    if html.len() > MAX_SELECT_INPUT_BYTES {
        return Err(BridgeError::new(
            "RESPONSE_TOO_LARGE",
            "The HTML input is larger than 4 MB.",
        ));
    }
    if Instant::now() >= deadline {
        return Err(BridgeError::new(
            "DEADLINE",
            "html.select exceeded the time limit.",
        ));
    }
    let document = Html::parse_document(html);
    let selector = Selector::parse(selector)
        .map_err(|_| BridgeError::new("BAD_SELECTOR", "The selector is not valid."))?;

    let mut rows = Vec::new();
    let mut output_bytes = 2usize;
    for element in document.select(&selector) {
        if Instant::now() >= deadline {
            return Err(BridgeError::new(
                "DEADLINE",
                "html.select exceeded the time limit.",
            ));
        }
        if rows.len() >= MAX_SELECT_NODES {
            break;
        }
        let remaining = MAX_SELECT_OUTPUT_BYTES.saturating_sub(output_bytes);
        if remaining <= SELECT_ROW_OVERHEAD_BYTES {
            break;
        }
        let mut content_budget = remaining - SELECT_ROW_OVERHEAD_BYTES;
        loop {
            let row = build_select_row(element, content_budget);
            let encoded_len = serde_json::to_string(&row)
                .map_err(|_| BridgeError::new("SELECT", "The selection could not be encoded."))?
                .len();
            if output_bytes + encoded_len < MAX_SELECT_OUTPUT_BYTES {
                output_bytes += encoded_len + 1;
                rows.push(row);
                break;
            }
            if content_budget == 0 {
                break;
            }
            content_budget /= 2;
        }
    }
    Ok(Value::Array(rows))
}

fn build_select_row(element: scraper::ElementRef<'_>, budget: usize) -> Value {
    let mut remaining = budget;
    let text = collect_text(element, MAX_SELECT_TEXT_BYTES.min(remaining));
    remaining -= text.len();
    let html_budget = MAX_SELECT_HTML_BYTES.min(remaining);
    let html = if html_budget == 0 {
        String::new()
    } else {
        truncate_utf8(&element.html(), html_budget).to_string()
    };
    remaining -= html.len();
    let mut attrs = Map::new();
    if remaining > 0 {
        for (name, value) in element.value().attrs().take(MAX_SELECT_ATTRS) {
            if remaining == 0 {
                break;
            }
            let name = truncate_utf8(name, MAX_SELECT_ATTR_NAME_BYTES.min(remaining));
            remaining -= name.len();
            if remaining == 0 {
                attrs.insert(name.to_string(), Value::String(String::new()));
                break;
            }
            let value = truncate_utf8(value, remaining);
            remaining -= value.len();
            attrs.insert(name.to_string(), Value::String(value.to_string()));
        }
    }
    json!({ "text": text, "html": html, "attrs": attrs })
}

fn collect_text(element: scraper::ElementRef<'_>, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let mut text = String::new();
    for part in element.text() {
        let remaining = max_bytes.saturating_sub(text.len());
        if remaining == 0 {
            break;
        }
        if part.len() <= remaining {
            text.push_str(part);
        } else {
            text.push_str(truncate_utf8(part, remaining));
            break;
        }
    }
    text
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn attr(html: &str, selector: &str, name: &str) -> Result<Option<String>, BridgeError> {
    if html.len() > MAX_SELECT_INPUT_BYTES {
        return Err(BridgeError::new(
            "RESPONSE_TOO_LARGE",
            "The HTML input is larger than 4 MB.",
        ));
    }
    let document = Html::parse_document(html);
    let selector = Selector::parse(selector)
        .map_err(|_| BridgeError::new("BAD_SELECTOR", "The selector is not valid."))?;
    Ok(document
        .select(&selector)
        .next()
        .and_then(|element| element.value().attr(name))
        .map(|value| truncate_utf8(value, MAX_ATTR_BYTES).to_string()))
}

const BRIDGE_SHIM: &str = r#"
(function () {
  const host = globalThis.__marquee_host;
  const parse = (raw) => JSON.parse(raw);
  const fail = (out) => {
    const error = new Error(out.message || "host error");
    error.code = out.code || "HOST_ERROR";
    throw error;
  };
  const call = (raw) => {
    const out = parse(raw);
    if (!out.ok) fail(out);
    return out.value;
  };

  globalThis.net = Object.freeze({
    fetch(url, options) {
      return call(host.fetch(String(url), JSON.stringify(options || {})));
    }
  });

  globalThis.html = Object.freeze({
    select(html, selector) {
      return call(host.select(String(html), String(selector)));
    },
    attr(html, selector, name) {
      return call(host.attr(String(html), String(selector), String(name)));
    }
  });

  globalThis.crypto = Object.freeze({
    sha256(text) {
      return host.sha256(String(text));
    },
    hmac(key, data) {
      return host.hmac(String(key), String(data));
    },
    random(count) {
      return call(host.random(Number(count) || 0));
    }
  });

  globalThis.base64 = Object.freeze({
    encode(text) {
      return call(host.base64Encode(String(text)));
    },
    decode(text) {
      return call(host.base64Decode(String(text)));
    }
  });

  globalThis.storage = Object.freeze({
    get(key) {
      const out = parse(host.storageGet(String(key)));
      if (!out.ok) fail(out);
      return out.found ? out.value : null;
    },
    set(key, value) {
      const out = parse(host.storageSet(String(key), String(value)));
      if (!out.ok) fail(out);
    },
    remove(key) {
      const out = parse(host.storageRemove(String(key)));
      if (!out.ok) fail(out);
    }
  });

  globalThis.log = Object.freeze({
    info(message) { host.log("info", String(message)); },
    warn(message) { host.log("warn", String(message)); },
    error(message) { host.log("error", String(message)); }
  });

  try { delete globalThis.__marquee_host; } catch (_) {}
  try { delete globalThis.eval; } catch (_) {}
  try { globalThis.Function = undefined; } catch (_) {}
  globalThis.require = undefined;
  globalThis.process = undefined;
  globalThis.env = undefined;
  globalThis.fs = undefined;
  globalThis.WebSocket = undefined;
  globalThis.XMLHttpRequest = undefined;
})();
"#;

const HEALTH_CHECK: &str = r#"
(function () {
  try {
    const provider = globalThis.marquee;
    if (!provider || typeof provider !== "object") {
      return JSON.stringify({ ok: false, message: "The extension did not define globalThis.marquee." });
    }
    const expected = JSON.parse(globalThis.__marquee_expected);
    const missing = expected.filter((name) => typeof provider[name] !== "function");
    if (missing.length > 0) {
      return JSON.stringify({ ok: false, message: "Missing operation: " + missing.join(", ") });
    }
    return JSON.stringify({ ok: true, message: "Bridge loaded. All declared operations are present." });
  } catch (error) {
    return JSON.stringify({ ok: false, message: "The health check failed." });
  }
})()
"#;

const DISPATCH: &str = r#"
(async function () {
  try {
    const op = globalThis.__marquee_op;
    const provider = globalThis.marquee;
    const fn = provider && provider[op];
    if (typeof fn !== "function") {
      const error = new Error("The extension did not provide " + op + ".");
      error.code = "MISSING_METHOD";
      throw error;
    }
    const args = JSON.parse(globalThis.__marquee_args);
    const out = await fn.call(provider, args);
    const value = JSON.stringify(out);
    if (value === undefined) {
      throw new Error("The extension returned no value.");
    }
    return JSON.stringify({ ok: true, value: JSON.parse(value) });
  } catch (error) {
    return JSON.stringify({
      ok: false,
      code: error && error.code ? String(error.code) : "EXTENSION_ERROR",
      message: error && error.message ? String(error.message) : String(error)
    });
  }
})()
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::manifest::{valid_manifest, Capability};
    use crate::ext::package::ExtPackage;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemoryStorage {
        map: Mutex<HashMap<String, String>>,
    }

    impl ExtStorage for MemoryStorage {
        fn get(&self, key: &str) -> AppResult<Option<String>> {
            let map = self
                .map
                .lock()
                .map_err(|_| AppError::extension_invalid("storage lock"))?;
            Ok(map.get(key).cloned())
        }

        fn set(&self, key: &str, value: &str) -> AppResult<()> {
            let mut map = self
                .map
                .lock()
                .map_err(|_| AppError::extension_invalid("storage lock"))?;
            map.insert(key.to_string(), value.to_string());
            Ok(())
        }

        fn remove(&self, key: &str) -> AppResult<()> {
            let mut map = self
                .map
                .lock()
                .map_err(|_| AppError::extension_invalid("storage lock"))?;
            map.remove(key);
            Ok(())
        }
    }

    #[derive(Default)]
    struct MemoryLogger {
        messages: Mutex<Vec<(String, String)>>,
    }

    impl ExtLogger for MemoryLogger {
        fn log(&self, level: &str, message: &str) {
            if let Ok(mut messages) = self.messages.lock() {
                messages.push((level.to_string(), message.to_string()));
            }
        }
    }

    fn package(code: &str) -> ExtPackage {
        ExtPackage {
            manifest: valid_manifest(),
            code: code.to_string(),
            icon_present: false,
        }
    }

    fn package_with(code: &str, manifest: crate::ext::manifest::Manifest) -> ExtPackage {
        ExtPackage {
            manifest,
            code: code.to_string(),
            icon_present: false,
        }
    }

    fn limits(timeout_ms: u64, memory_bytes: usize) -> HostLimits {
        HostLimits {
            timeout: Duration::from_millis(timeout_ms),
            resolve_timeout: Duration::from_millis(timeout_ms),
            memory_bytes,
            stack_bytes: 512 * 1024,
        }
    }

    fn run(
        package: &ExtPackage,
        op: ExtensionOp,
        args: Value,
        limits: &HostLimits,
    ) -> AppResult<Value> {
        run_with_storage(
            package,
            op,
            args,
            limits,
            Arc::new(MemoryStorage::default()),
        )
    }

    fn run_with_storage(
        package: &ExtPackage,
        op: ExtensionOp,
        args: Value,
        limits: &HostLimits,
        storage: Arc<dyn ExtStorage>,
    ) -> AppResult<Value> {
        super::run(
            package,
            op,
            &args,
            storage,
            Arc::new(MemoryLogger::default()),
            limits,
        )
        .map(|output| output.value)
    }

    #[test]
    fn sample_health_and_catalog_are_legal_and_typed() {
        let package = crate::ext::builtin::sample_package().expect("sample");
        let limits = HostLimits::default();
        let health = run(&package, ExtensionOp::HealthCheck, json!({}), &limits).expect("health");
        assert_eq!(health["ok"], true);

        let catalog = run(&package, ExtensionOp::CatalogList, json!({}), &limits).expect("catalog");
        let items = crate::ext::result::validate_catalog(&catalog)
            .expect("valid catalog")
            .value;
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].title, "Night of the Living Dead");
        assert_eq!(items[1].title, "Sintel trailer");
        assert_eq!(items[2].title, "Flower");
        assert!(items.iter().all(|item| item.id.contains("public-domain:")));
        assert!(items.iter().all(|item| !item.license_label.is_empty()));

        let search = run(
            &package,
            ExtensionOp::CatalogSearch,
            json!({ "query": "sintel" }),
            &limits,
        )
        .expect("search");
        let search = crate::ext::result::validate_catalog(&search)
            .expect("valid search")
            .value;
        assert_eq!(search.len(), 1);
        assert_eq!(search[0].id, "public-domain:sintel-trailer");

        let metadata = run(
            &package,
            ExtensionOp::MetadataGet,
            json!({ "id": "public-domain:flower" }),
            &limits,
        )
        .expect("metadata");
        let metadata = crate::ext::result::validate_metadata(&metadata).expect("valid metadata");
        assert_eq!(metadata.title, "Flower");

        let stream = run(
            &package,
            ExtensionOp::StreamResolve,
            json!({ "id": "public-domain:night-of-the-living-dead-1968" }),
            &limits,
        )
        .expect("stream");
        let stream = crate::ext::result::validate_stream(&package, &stream).expect("valid stream");
        assert!(stream.url.starts_with("https://archive.org/download/"));
        assert!(stream.license_label.contains("Public domain"));
    }

    #[test]
    fn a_missing_capability_is_denied_before_code_runs() {
        let mut manifest = valid_manifest();
        manifest.capabilities = vec![Capability::Catalog];
        let package = package_with("globalThis.marquee = {};", manifest);
        let error = run(
            &package,
            ExtensionOp::MetadataGet,
            json!({ "id": "x" }),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect_err("denied");
        assert_eq!(error.code.as_str(), "EXT_DENIED");
    }

    #[test]
    fn async_methods_resolve_through_the_microtask_queue() {
        let package = package(
            r#"
            globalThis.marquee = {
              async "catalog.list"() {
                await Promise.resolve();
                const title = await Promise.resolve("After");
                return { items: [{
                  id: "one", title, year: 2026, kind: "movie",
                  overview: "", runtimeSec: 1, artworkUrl: "",
                  licenseLabel: "CC0",
                  licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
                  sourcePage: "https://example.com/one"
                }] };
              }
            };
            "#,
        );
        let out = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect("catalog");
        assert_eq!(out["items"][0]["title"], "After");
    }

    #[test]
    fn ambient_escape_hatches_are_absent() {
        let package = package(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                return { items: [], probe: {
                  eval: typeof eval,
                  fn: typeof Function,
                  require: typeof require,
                  process: typeof process,
                  env: typeof env,
                  fs: typeof fs,
                  ws: typeof WebSocket,
                  xhr: typeof XMLHttpRequest
                } };
              }
            };
            "#,
        );
        let out = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect("catalog");
        for key in ["eval", "fn", "require", "process", "env", "fs", "ws", "xhr"] {
            assert_eq!(out["probe"][key], "undefined", "{key} leaked");
        }
    }

    #[test]
    fn infinite_loop_hits_the_deadline() {
        let package =
            package("globalThis.marquee = { \"catalog.list\": () => { while (true) {} } };");
        let error = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(100, 8 * 1024 * 1024),
        )
        .expect_err("timeout");
        assert_eq!(error.code.as_str(), "EXT_TIMEOUT");
    }

    #[test]
    fn allocation_hits_the_memory_limit() {
        let package = package(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                const rows = [];
                while (true) rows.push("x".repeat(1024 * 1024));
              }
            };
            "#,
        );
        let error = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(2000, 2 * 1024 * 1024),
        )
        .expect_err("oom");
        assert_eq!(error.code.as_str(), "EXT_OOM");
    }

    #[test]
    fn bridge_host_denial_happens_before_network() {
        let mut manifest = valid_manifest();
        manifest.permissions.network = true;
        let package = package_with(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                net.fetch("https://example.org/secret");
                return { items: [] };
              }
            };
            "#,
            manifest,
        );
        let error = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect_err("denied");
        assert_eq!(error.code.as_str(), "EXT_DENIED");
    }

    #[test]
    fn network_is_denied_when_the_manifest_says_false() {
        let package = package(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                net.fetch("https://example.com");
                return { items: [] };
              }
            };
            "#,
        );
        let error = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect_err("denied");
        assert_eq!(error.code.as_str(), "EXT_DENIED");
    }

    #[test]
    fn storage_survives_a_fresh_runtime() {
        let storage: Arc<dyn ExtStorage> = Arc::new(MemoryStorage::default());
        let write = package(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                storage.set("cursor", "abc");
                return { items: [], cursor: storage.get("cursor") };
              }
            };
            "#,
        );
        let first = run_with_storage(
            &write,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
            storage.clone(),
        )
        .expect("write");
        assert_eq!(first["cursor"], "abc");

        let read = package(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                return { items: [], cursor: storage.get("cursor") };
              }
            };
            "#,
        );
        let second = run_with_storage(
            &read,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
            storage,
        )
        .expect("read");
        assert_eq!(second["cursor"], "abc");
    }

    #[test]
    fn html_select_returns_text_and_attrs_with_caps() {
        let package = package(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                const rows = html.select('<div class="item" data-id="7">Hello</div>', ".item");
                return { items: [], text: rows[0].text, id: rows[0].attrs["data-id"] };
              }
            };
            "#,
        );
        let out = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect("select");
        assert_eq!(out["text"], "Hello");
        assert_eq!(out["id"], "7");
    }

    #[test]
    fn crypto_and_base64_helpers_work() {
        let package = package(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                return {
                  items: [],
                  sha: crypto.sha256("abc"),
                  hmac: crypto.hmac("key", "data"),
                  random: crypto.random(8).length,
                  encoded: base64.decode(base64.encode("héllo"))
                };
              }
            };
            "#,
        );
        let out = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect("helpers");
        assert_eq!(
            out["sha"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(out["random"], 8);
        assert_eq!(out["encoded"], "héllo");
        assert_eq!(out["hmac"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn bad_rows_are_dropped_by_boundary_validation() {
        let package = package(
            r#"
            globalThis.marquee = {
              "catalog.list"() {
                return { items: [
                  { id: 1, title: "Numeric id", licenseLabel: "x",
                    licenseUrl: "https://example.com/l", sourcePage: "https://example.com/s" },
                  { id: "good", title: "Good", year: 2026, kind: "movie", overview: "",
                    runtimeSec: 1, artworkUrl: "", licenseLabel: "CC0",
                    licenseUrl: "https://creativecommons.org/publicdomain/zero/1.0/",
                    sourcePage: "https://example.com/good" }
                ] };
              }
            };
            "#,
        );
        let out = run(
            &package,
            ExtensionOp::CatalogList,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect("catalog");
        let validated = crate::ext::result::validate_catalog(&out).expect("validated");
        assert_eq!(validated.value.len(), 1);
        assert_eq!(validated.dropped, 1);
    }

    #[test]
    fn health_reports_a_missing_declared_operation() {
        let package = package("globalThis.marquee = {};");
        let health = run(
            &package,
            ExtensionOp::HealthCheck,
            json!({}),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect("health");
        assert_eq!(health["ok"], false);
        assert!(health["message"]
            .as_str()
            .unwrap()
            .contains("Missing operation"));
    }

    #[test]
    fn html_select_honors_the_deadline() {
        let error = select(
            "<div>Hello</div>",
            "div",
            Instant::now() - Duration::from_millis(1),
        )
        .expect_err("deadline");
        assert_eq!(error.code, "DEADLINE");
    }

    #[test]
    fn utf8_truncation_never_splits_characters() {
        let text = "日".repeat(10);
        assert_eq!(truncate_utf8(&text, 8), "日日");
        assert_eq!(truncate_utf8("short", 100), "short");
        assert_eq!(truncate_utf8(&text, 0), "");
    }

    fn pstream_manifest() -> crate::ext::manifest::Manifest {
        let mut manifest = valid_manifest();
        manifest.api_version = "1.1".to_string();
        manifest.capabilities = vec![Capability::Pstream];
        manifest.permissions.network = true;
        manifest
    }

    #[test]
    fn pstream_uses_the_resolve_deadline() {
        let limits = HostLimits::for_op(ExtensionOp::PstreamResolve);
        assert_eq!(limits.timeout.as_secs(), RESOLVE_TIMEOUT_SECS);
        assert_eq!(limits.memory_bytes, MEMORY_BYTES);
        assert_eq!(limits.stack_bytes, STACK_BYTES);
    }

    #[test]
    fn pstream_returns_streams_and_embeds() {
        let package = package_with(
            r#"
            globalThis.marquee = {
              "pstream.resolve"(args) {
                return {
                  streams: [{
                    url: "https://example.com/video.mp4",
                    kind: "mp4",
                    headers: { referer: "https://example.com/" },
                    captions: []
                  }],
                  embeds: ["https://example.com/embed/1"]
                };
              }
            };
            "#,
            pstream_manifest(),
        );
        let out = run(
            &package,
            ExtensionOp::PstreamResolve,
            serde_json::json!({ "tmdbId": 550, "type": "movie", "imdbId": "tt0137523" }),
            &limits(2000, 8 * 1024 * 1024),
        )
        .expect("pstream");
        let validated =
            crate::ext::result::validate_pstream(&package, &out).expect("valid pstream");
        assert_eq!(validated.value.streams.len(), 1);
        assert_eq!(validated.value.embeds.len(), 1);
        assert!(validated.value.streams[0].needs_proxy);
    }

    #[test]
    fn pstream_timeout_returns_typed_error() {
        let package = package_with(
            "globalThis.marquee = { \"pstream.resolve\": () => { while (true) {} } };",
            pstream_manifest(),
        );
        let error = run(
            &package,
            ExtensionOp::PstreamResolve,
            serde_json::json!({ "tmdbId": 550, "type": "movie" }),
            &limits(100, 8 * 1024 * 1024),
        )
        .expect_err("timeout");
        assert_eq!(error.code.as_str(), "EXT_TIMEOUT");
    }

    #[test]
    fn pstream_oom_maps_cleanly() {
        let package = package_with(
            r#"
            globalThis.marquee = {
              "pstream.resolve"() {
                const rows = [];
                while (true) rows.push("x".repeat(1024 * 1024));
              }
            };
            "#,
            pstream_manifest(),
        );
        let error = run(
            &package,
            ExtensionOp::PstreamResolve,
            serde_json::json!({ "tmdbId": 550, "type": "movie" }),
            &limits(2000, 2 * 1024 * 1024),
        )
        .expect_err("oom");
        assert_eq!(error.code.as_str(), "EXT_OOM");
    }

    #[test]
    fn pstream_needs_its_capability() {
        let package = package("globalThis.marquee = {};");
        let error = run(
            &package,
            ExtensionOp::PstreamResolve,
            serde_json::json!({ "tmdbId": 550, "type": "movie" }),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect_err("denied");
        assert_eq!(error.code.as_str(), "EXT_DENIED");
    }

    #[test]
    fn redirect_to_undeclared_host_fails_closed() {
        let manifest = pstream_manifest();
        assert!(manifest.allows_media_url("https://example.com/video.mp4"));
        assert!(!manifest.allows_media_url("https://other.example/video.mp4"));
        let package = package_with(
            r#"
            globalThis.marquee = {
              "pstream.resolve"() {
                net.fetch("https://other.example/video.mp4");
                return { streams: [] };
              }
            };
            "#,
            manifest,
        );
        let error = run(
            &package,
            ExtensionOp::PstreamResolve,
            serde_json::json!({ "tmdbId": 550, "type": "movie" }),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect_err("denied");
        assert_eq!(error.code.as_str(), "EXT_DENIED");
    }

    #[test]
    fn malformed_pstream_result_is_invalid() {
        let package = package_with(
            r#"
            globalThis.marquee = {
              "pstream.resolve"() {
                return { nope: true };
              }
            };
            "#,
            pstream_manifest(),
        );
        let out = run(
            &package,
            ExtensionOp::PstreamResolve,
            serde_json::json!({ "tmdbId": 550, "type": "movie" }),
            &limits(1000, 8 * 1024 * 1024),
        )
        .expect("runs");
        let error = crate::ext::result::validate_pstream(&package, &out).expect_err("invalid");
        assert_eq!(error.code.as_str(), "EXT_INVALID");
    }
}
