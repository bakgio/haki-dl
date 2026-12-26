//! HTTP request and response abstractions.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

use brotli::Decompressor;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::{
    Client as AsyncClient, RequestBuilder as AsyncRequestBuilder, Response as AsyncResponse,
};

use crate::cancellation::CancellationToken;
use crate::config::DownloadOptions;
use crate::error::{Error, Result};

pub(crate) const HTTP_CONNECTION_POOL_LIMIT: usize = 1024;
pub(crate) const SOURCE_RETRY_ATTEMPTS: usize = 10;
pub(crate) const SOURCE_RETRY_DELAY: Duration = Duration::from_millis(1500);
pub(crate) const SOURCE_RETRY_DELAY_INCREMENT: Duration = Duration::from_millis(0);
pub(crate) const LIVE_REFRESH_RETRY_ATTEMPTS: usize = 5;
pub(crate) const LIVE_REFRESH_RETRY_DELAY: Duration = Duration::from_millis(1000);

/// HTTP request model used by transport implementations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpRequest {
    /// Request URL.
    pub url: String,
    /// Request headers.
    pub headers: BTreeMap<String, String>,
}

impl HttpRequest {
    /// Creates a request model.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: BTreeMap::new(),
        }
    }
}

/// HTTP response model used by manifest and segment loaders.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    /// Numeric status code.
    pub status: u16,
    /// Final URL after manual redirect handling.
    pub final_url: String,
    /// Response headers.
    pub headers: BTreeMap<String, String>,
    /// Response body bytes.
    pub body: Vec<u8>,
    /// Debug lines collected while following redirects for source requests.
    pub debug_logs: Vec<String>,
}

/// The portion read during probing belongs to the response and is consumed once.
/// Keep only the request headers still applicable at the final redirect.
pub(crate) struct DirectResponse {
    pub response: AsyncResponse,
    pub prefix: Vec<u8>,
    pub headers: BTreeMap<String, String>,
}

/// Default async HTTP transport used by manifest and segment loaders.
#[derive(Clone, Debug)]
pub struct DefaultHttpClient {
    timeout: Duration,
    proxy_mode: ProxyMode,
    allow_insecure_tls: bool,
    http_version: crate::HttpVersion,
    cookies: Option<std::path::PathBuf>,
    interface: Option<String>,
    async_client: Arc<OnceCell<AsyncClient>>,
}

/// Proxy mode for HTTP transport.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ProxyMode {
    /// Use transport/system defaults.
    #[default]
    System,
    /// Do not configure a custom proxy.
    Disabled,
    /// Use a custom proxy URL.
    Custom(String),
}

impl Default for DefaultHttpClient {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(100),
            proxy_mode: ProxyMode::System,
            allow_insecure_tls: false,
            http_version: crate::HttpVersion::default(),
            cookies: None,
            interface: None,
            async_client: Arc::new(OnceCell::new()),
        }
    }
}

impl DefaultHttpClient {
    /// Creates a client with compatibility defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a client from public download options.
    pub fn from_options(options: &DownloadOptions) -> Self {
        let proxy_mode = match (&options.custom_proxy, options.use_system_proxy) {
            (Some(proxy), _) => ProxyMode::Custom(proxy.clone()),
            (None, true) => ProxyMode::System,
            (None, false) => ProxyMode::Disabled,
        };
        Self {
            http_version: options.http_version,
            cookies: options.cookies.clone(),
            interface: options.interface.clone(),
            ..Self::new()
        }
        .with_timeout(options.http_request_timeout)
        .with_proxy_mode(proxy_mode)
        .with_insecure_tls(options.allow_insecure_tls)
    }

    /// Overrides the request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self.reset_clients();
        self
    }

    /// Overrides proxy behavior.
    pub fn with_proxy_mode(mut self, proxy_mode: ProxyMode) -> Self {
        self.proxy_mode = proxy_mode;
        self.reset_clients();
        self
    }

    /// Enables or disables invalid TLS certificate acceptance.
    pub fn with_insecure_tls(mut self, allow: bool) -> Self {
        self.allow_insecure_tls = allow;
        self.reset_clients();
        self
    }

    /// Returns configured timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Returns configured proxy mode.
    pub fn proxy_mode(&self) -> &ProxyMode {
        &self.proxy_mode
    }

    /// Returns whether invalid TLS certificates are accepted.
    pub fn allow_insecure_tls(&self) -> bool {
        self.allow_insecure_tls
    }

    /// Sends one GET request with manual redirect handling.
    pub async fn send(&self, request: HttpRequest) -> Result<HttpResponse> {
        let client = self.async_client().await?;
        let mut headers = request.headers;
        let mut redirects = 0;
        let mut current_url = request.url.clone();
        let mut debug_logs = Vec::new();
        loop {
            let response = self.single_get(&client, &current_url, &headers).await?;
            let status = response.status().as_u16();
            if is_redirect(status)
                && let Some(location) = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
            {
                let redirected = resolve_redirect(&current_url, location);
                if redirected != current_url {
                    redirect_headers(&mut headers, &current_url, &redirected, &mut redirects)?;
                    debug_logs.push(format_response_headers(response.headers()));
                    debug_logs.push(format!("Fetch: {redirected}"));
                    debug_logs.push(format_source_http_request_headers(&headers));
                    current_url = redirected;
                    let _ = response.bytes().await;
                    continue;
                }
            }
            if !(200..=299).contains(&status) {
                let _ = response.bytes().await;
                return Err(Error::http(format!(
                    "HTTP status {status} for {current_url}"
                )));
            }
            let headers = response_headers(response.headers());
            let body = response
                .bytes()
                .await
                .map_err(|error| Error::http(self.redact_error(error.to_string())))?
                .to_vec();
            let body = decode_content_body(body, &headers)?;
            return Ok(HttpResponse {
                status,
                final_url: current_url,
                headers,
                body,
                debug_logs,
            });
        }
    }

    /// Sends one source-probe GET without draining MPEG-TS live streams.
    pub async fn send_source(&self, request: HttpRequest) -> Result<HttpResponse> {
        self.probe_source(request).await.map(|(probe, _)| probe)
    }

    pub(crate) async fn probe_source(
        &self,
        request: HttpRequest,
    ) -> Result<(HttpResponse, DirectResponse)> {
        let client = self.async_client().await?;
        let mut headers = request.headers;
        let mut redirects = 0;
        let mut current_url = request.url.clone();
        let mut debug_logs = Vec::new();
        loop {
            let response = self.single_get(&client, &current_url, &headers).await?;
            let status = response.status().as_u16();
            if is_redirect(status)
                && let Some(location) = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
            {
                let redirected = resolve_redirect(&current_url, location);
                if redirected != current_url {
                    redirect_headers(&mut headers, &current_url, &redirected, &mut redirects)?;
                    debug_logs.push(format_response_headers(response.headers()));
                    debug_logs.push(format!("Fetch: {redirected}"));
                    debug_logs.push(format_source_http_request_headers(&headers));
                    current_url = redirected;
                    let _ = response.bytes().await;
                    continue;
                }
            }
            if !(200..=299).contains(&status) {
                let _ = response.bytes().await;
                return Err(Error::http(format!(
                    "HTTP status {status} for {current_url}"
                )));
            }
            let mut response = response;
            let response_headers = response_headers(response.headers());
            let body = read_source_probe_body(&mut response, self).await?;
            let direct = DirectResponse {
                response,
                headers,
                prefix: Vec::new(),
            };
            let headers = response_headers;
            let body = decode_content_body(body, &headers)?;
            return Ok((
                HttpResponse {
                    status,
                    final_url: current_url,
                    headers,
                    body,
                    debug_logs,
                },
                direct,
            ));
        }
    }

    fn reset_clients(&mut self) {
        self.async_client = Arc::new(OnceCell::new());
    }

    pub(crate) async fn async_client(&self) -> Result<AsyncClient> {
        self.async_client
            .get_or_try_init(|| async {
                let client = self.clone();
                tokio::task::spawn_blocking(move || client.build())
                    .await
                    .map_err(|_| Error::http("HTTP client setup interrupted"))?
            })
            .await
            .cloned()
    }

    fn build(&self) -> Result<AsyncClient> {
        let mut builder = AsyncClient::builder()
            .redirect(Policy::none())
            .read_timeout(self.timeout)
            .connect_timeout(self.timeout)
            .pool_max_idle_per_host(HTTP_CONNECTION_POOL_LIMIT)
            .danger_accept_invalid_certs(self.allow_insecure_tls);
        if self.http_version == crate::HttpVersion::Http11 {
            builder = builder.http1_only();
        }
        if let Some(name) = &self.interface {
            let interfaces = if_addrs::get_if_addrs()
                .map_err(|_| Error::config("could not enumerate network interfaces"))?;
            let ip = name.parse::<std::net::IpAddr>().ok();
            let addr = interfaces
                .iter()
                .filter(|i| ip.map_or_else(|| i.name == *name, |a| a == i.ip()))
                .map(if_addrs::Interface::ip)
                .filter(|a| !a.is_unspecified())
                .min_by_key(|a| a.is_ipv6())
                .ok_or_else(|| Error::config("no usable local interface or address"))?;
            builder = builder.local_address(addr);
        }
        if let Some(path) = &self.cookies {
            builder = builder.cookie_provider(Arc::new(load_cookies(path)?));
        }
        match &self.proxy_mode {
            ProxyMode::Disabled => builder = builder.no_proxy(),
            ProxyMode::Custom(proxy) => {
                builder = builder.no_proxy().proxy(
                    reqwest::Proxy::all(proxy)
                        .map_err(|_| Error::config("invalid custom proxy"))?,
                )
            }
            ProxyMode::System => {}
        }
        builder
            .build()
            .map_err(|e| Error::http(self.redact_error(e.to_string())))
    }

    async fn single_get(
        &self,
        client: &AsyncClient,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<AsyncResponse> {
        let mut request = client
            .get(url)
            .header("Accept-Encoding", "gzip, deflate")
            .header("Cache-Control", "no-cache");
        request = apply_request_headers(request, headers);
        request
            .send()
            .await
            .map_err(|error| Error::http(self.redact_error(error.to_string())))
    }

    fn redact_error(&self, message: String) -> String {
        match &self.proxy_mode {
            ProxyMode::Custom(proxy) => redact_proxy_error_message(proxy, &message),
            ProxyMode::System | ProxyMode::Disabled => message,
        }
    }
}

fn load_cookies(path: &std::path::Path) -> Result<reqwest::cookie::Jar> {
    let file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::config("expected a regular Netscape cookie file"));
    }
    let mut text = String::new();
    const LIMIT: u64 = 8 * 1024 * 1024;
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(Error::config("cookie file exceeds 8 MiB"));
    }
    let jar = reqwest::cookie::Jar::default();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let invalid = || Error::config(format!("invalid Netscape cookie on line {}", i + 1));
        let fields = line.split('\t').collect::<Vec<_>>();
        let [domain, subdomains, path, secure, expires, name, value] = fields.as_slice() else {
            return Err(invalid());
        };
        let host = domain.trim_start_matches('.');
        if host.is_empty()
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
            || !path.starts_with('/')
            || [*name, *value, *path]
                .iter()
                .any(|f| f.contains(';') || f.chars().any(char::is_control))
            || name.is_empty()
            || name.contains('=')
        {
            return Err(invalid());
        }
        let secure = secure
            .to_ascii_lowercase()
            .parse::<bool>()
            .map_err(|_| invalid())?;
        let include = subdomains
            .to_ascii_lowercase()
            .parse::<bool>()
            .map_err(|_| invalid())?;
        let expiry = expires.parse::<i64>().map_err(|_| invalid())?;
        if expiry != 0 && expiry <= now {
            continue;
        }
        let origin = reqwest::Url::parse(&format!("https://{host}/")).map_err(|_| invalid())?;
        let mut header = format!("{name}={value}; Path={path}");
        if include {
            header.push_str(&format!("; Domain={host}"));
        }
        if secure {
            header.push_str("; Secure");
        }
        if expiry > 0 {
            header.push_str(&format!("; Max-Age={}", expiry - now));
        }
        jar.add_cookie_str(&header, &origin);
    }
    Ok(jar)
}

pub(crate) fn private_header(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "cookie" | "set-cookie" | "authorization" | "proxy-authorization" | "x-api-key"
    )
}

pub(crate) fn redirect_headers(
    headers: &mut BTreeMap<String, String>,
    from: &str,
    to: &str,
    redirects: &mut usize,
) -> Result<()> {
    *redirects += 1;
    if *redirects > 50 {
        return Err(Error::http("too many HTTP redirects"));
    }
    let origin = |s: &str| reqwest::Url::parse(s).map(|u| u.origin()).ok();
    if origin(from) != origin(to) {
        headers.retain(|name, _| !private_header(name));
    }
    Ok(())
}

impl crate::traits::HttpClient for DefaultHttpClient {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl std::future::Future<Output = Result<HttpResponse>> + Send + '_ {
        self.send(request)
    }
}

pub(crate) async fn sleep_for_retry(
    duration: Duration,
    cancellation_token: Option<&CancellationToken>,
) -> Result<()> {
    let Some(cancellation_token) = cancellation_token else {
        tokio::time::sleep(duration).await;
        return Ok(());
    };
    let started = std::time::Instant::now();
    loop {
        cancellation_token.check()?;
        let elapsed = started.elapsed();
        if elapsed >= duration {
            return Ok(());
        }
        tokio::time::sleep(
            duration
                .saturating_sub(elapsed)
                .min(Duration::from_millis(50)),
        )
        .await;
    }
}

pub(crate) fn apply_request_headers(
    mut request: AsyncRequestBuilder,
    headers: &BTreeMap<String, String>,
) -> AsyncRequestBuilder {
    for (key, value) in headers {
        let Ok(name) = HeaderName::from_bytes(key.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_str(value) else {
            continue;
        };
        request = request.header(name, value);
    }
    request
}

fn redact_proxy_error_message(proxy: &str, message: &str) -> String {
    message.replace(proxy, &redact_proxy_url(proxy))
}

fn redact_proxy_url(value: &str) -> String {
    let Some(scheme_end) = value.find("://") else {
        return value.to_string();
    };
    let authority_start = scheme_end + 3;
    let Some(at_offset) = value[authority_start..].find('@') else {
        return value.to_string();
    };
    let at = authority_start + at_offset;
    format!("{}***@{}", &value[..authority_start], &value[at + 1..])
}

fn is_redirect(status: u16) -> bool {
    (300..=399).contains(&status)
}

fn response_headers(headers_map: &HeaderMap) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for (name, value) in headers_map {
        if let Ok(value) = value.to_str() {
            headers.insert(name.as_str().to_ascii_lowercase(), value.to_string());
        }
    }
    headers
}

fn format_response_headers(headers: &HeaderMap) -> String {
    let mut text = String::new();
    for (name, value) in headers {
        if let Ok(value) = value.to_str() {
            text.push_str(name.as_str());
            text.push_str(": ");
            text.push_str(if private_header(name.as_str()) {
                "[redacted]"
            } else {
                value
            });
            text.push('\n');
        }
    }
    text.trim_end().to_string()
}

fn format_source_http_request_headers(headers: &BTreeMap<String, String>) -> String {
    let mut lines = vec![
        "Accept-Encoding: gzip, deflate".to_string(),
        "Cache-Control: no-cache".to_string(),
    ];
    lines.extend(headers.iter().map(|(key, value)| {
        format!(
            "{key}: {}",
            if private_header(key) {
                "[redacted]"
            } else {
                value
            }
        )
    }));
    lines.join("\n")
}

fn decode_content_body(body: Vec<u8>, headers: &BTreeMap<String, String>) -> Result<Vec<u8>> {
    let Some(encoding) = headers.get("content-encoding") else {
        return Ok(body);
    };
    let mut decoded = body;
    for value in encoding
        .split(',')
        .map(|value| value.trim().to_ascii_lowercase())
    {
        decoded = match value.as_str() {
            "" | "identity" => decoded,
            "gzip" if decoded.starts_with(&[0x1f, 0x8b]) => {
                decode_with(GzDecoder::new(&decoded[..]))?
            }
            "gzip" => decoded,
            "deflate" => decode_deflate(decoded)?,
            "br" => match decode_with(Decompressor::new(&decoded[..], 4096)) {
                Ok(decoded_body) => decoded_body,
                Err(_) => decoded,
            },
            _ => decoded,
        };
    }
    Ok(decoded)
}

fn decode_deflate(body: Vec<u8>) -> Result<Vec<u8>> {
    match decode_with(ZlibDecoder::new(&body[..])) {
        Ok(decoded) => Ok(decoded),
        Err(_) => decode_with(DeflateDecoder::new(&body[..])).or(Ok(body)),
    }
}

fn decode_with(mut reader: impl Read) -> Result<Vec<u8>> {
    let mut decoded = Vec::new();
    reader.read_to_end(&mut decoded)?;
    Ok(decoded)
}

async fn read_source_probe_body(
    response: &mut AsyncResponse,
    transport: &DefaultHttpClient,
) -> Result<Vec<u8>> {
    const PROBE_SIZE: usize = 188 * 5;
    let mut body = Vec::new();
    while body.len() < PROBE_SIZE {
        let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| Error::http(transport.redact_error(error.to_string())))?
        else {
            return Ok(body);
        };
        // A network read may end in the middle of the first TS packet. A
        // binary signature is conclusive only once TS framing is ruled out.
        body.extend_from_slice(&chunk);
        let sample = &body[..body.len().min(PROBE_SIZE)];
        if source_probe_is_mpeg2_ts(sample)
            || (sample.len() >= 188 * 3 || sample.first() != Some(&0x47))
                && source_probe_looks_binary(sample)
        {
            return Ok(body);
        }
    }
    if binary_mime(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        &body,
    ) {
        return Ok(body);
    }
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Error::http(transport.redact_error(error.to_string())))?
    {
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(crate) fn binary_mime(content_type: Option<&str>, body: &[u8]) -> bool {
    let mime = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let prefix = String::from_utf8_lossy(&body[..body.len().min(256)]);
    let text = prefix.trim_start_matches('\u{feff}').trim_start();
    !text.starts_with("#EXTM3U")
        && !text.starts_with('<')
        && !body.starts_with(&[0xff, 0xfe])
        && !body.starts_with(&[0xfe, 0xff])
        && (mime == "application/octet-stream"
            || mime.starts_with("video/")
            || mime.starts_with("audio/") && !mime.contains("mpegurl"))
}

fn source_probe_is_mpeg2_ts(buffer: &[u8]) -> bool {
    const PACKET_SIZE: usize = 188;
    if buffer.len() < PACKET_SIZE {
        return false;
    }
    let packet_count = std::cmp::min(buffer.len() / PACKET_SIZE, 5);
    let sync_count = (0..packet_count)
        .filter(|index| buffer[index * PACKET_SIZE] == 0x47)
        .count();
    sync_count >= 3
}

fn source_probe_looks_binary(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let mut non_text = 0_usize;
    let mut total = 0_usize;
    let mut index = 0_usize;
    while index < data.len() {
        let byte = data[index];
        total += 1;
        if byte == 0 {
            return true;
        }
        if (0x20..=0x7e).contains(&byte) || matches!(byte, 0x09 | 0x0a | 0x0d) {
            index += 1;
            continue;
        }
        let seq_len = source_probe_utf8_sequence_length(byte);
        if seq_len > 1
            && index + seq_len <= data.len()
            && source_probe_valid_utf8_sequence(&data[index..index + seq_len])
        {
            index += seq_len;
            continue;
        }
        non_text += 1;
        index += 1;
    }
    (non_text as f64 / total as f64) > 0.3
}

fn source_probe_utf8_sequence_length(byte: u8) -> usize {
    if byte & 0x80 == 0x00 {
        1
    } else if byte & 0xe0 == 0xc0 {
        2
    } else if byte & 0xf0 == 0xe0 {
        3
    } else if byte & 0xf8 == 0xf0 {
        4
    } else {
        1
    }
}

fn source_probe_valid_utf8_sequence(seq: &[u8]) -> bool {
    if seq.len() <= 1 {
        return false;
    }
    seq.iter().skip(1).all(|byte| byte & 0xc0 == 0x80)
}

fn resolve_redirect(base: &str, location: &str) -> String {
    if let Ok(base_url) = reqwest::Url::parse(base)
        && let Ok(joined) = base_url.join(location)
    {
        return joined.to_string();
    }
    if reqwest::Url::parse(location).is_ok() {
        return location.to_string();
    }
    let Some((origin, base_path)) = split_url_origin_and_path(base) else {
        return location.to_string();
    };
    let (location_path, suffix) = split_path_suffix(location);
    let joined = if location_path.starts_with('/') {
        normalize_url_path(location_path)
    } else {
        let base_dir = base_path
            .rsplit_once('/')
            .map(|(prefix, _)| format!("{prefix}/"))
            .unwrap_or_else(|| "/".to_string());
        normalize_url_path(&format!("{base_dir}{location_path}"))
    };
    format!("{origin}{joined}{suffix}")
}

fn split_url_origin_and_path(url: &str) -> Option<(&str, &str)> {
    let scheme_end = url.find("://")?;
    let after_scheme = scheme_end + 3;
    let rest = url.get(after_scheme..)?;
    let path_start = rest.find('/').map(|index| after_scheme + index);
    let index = path_start.unwrap_or(url.len());
    let origin = url.get(..index)?;
    let path = url.get(index..).unwrap_or("/");
    Some((origin, path))
}

fn split_path_suffix(value: &str) -> (&str, &str) {
    let query = value.find('?');
    let fragment = value.find('#');
    let split = match (query, fragment) {
        (Some(left), Some(right)) => left.min(right),
        (Some(index), None) | (None, Some(index)) => index,
        (None, None) => value.len(),
    };
    (&value[..split], &value[split..])
}

fn normalize_url_path(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            value => parts.push(value),
        }
    }
    format!("/{}", parts.join("/"))
}
