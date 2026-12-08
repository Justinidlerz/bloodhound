//! Resource loading with access control and byte budgets.
//!
//! The loader is the only module that touches the filesystem or the network.
//! It is stateless apart from a shared HTTP client, so the scheduler can call
//! it from many worker threads at once.

use crate::model::{Access, Options, Source, Span};
use crate::resolve;
use crate::scheduler::Cancellation;
use std::fs::{self, File};
use std::io::Read;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;
use url::Url;

/// A loaded resource.
#[derive(Clone, Debug)]
pub struct Loaded {
    pub content: String,
    /// URL after redirects. Equal to the requested URL for files and content.
    pub final_url: String,
    pub bytes: usize,
}

/// Shared loader state. Construct once per scan.
pub struct Loader {
    #[cfg(not(target_arch = "wasm32"))]
    client: Option<reqwest::blocking::Client>,
    #[cfg(target_arch = "wasm32")]
    http: Option<std::sync::Arc<crate::wasi_http::HostHttp>>,
    options: Options,
}

#[derive(serde::Deserialize)]
pub(crate) struct HttpResponse {
    status: u16,
    location: Option<String>,
    content: Result<String, String>,
}

impl Loader {
    pub fn new(
        options: &Options,
        #[cfg(target_arch = "wasm32")] http: Option<std::sync::Arc<crate::wasi_http::HostHttp>>,
    ) -> Result<Self, String> {
        #[cfg(not(target_arch = "wasm32"))]
        let client = {
            let mut builder = reqwest::blocking::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_millis(
                    options.budgets.resource_timeout_ms.max(1),
                ))
                .user_agent(concat!("bloodhound/", env!("CARGO_PKG_VERSION")));
            if let Some(proxy) = &options.proxy {
                builder = builder
                    .proxy(reqwest::Proxy::all(proxy).map_err(|e| e.without_url().to_string())?);
            }
            Some(builder.build().map_err(|e| e.without_url().to_string())?)
        };
        Ok(Self {
            #[cfg(not(target_arch = "wasm32"))]
            client,
            #[cfg(target_arch = "wasm32")]
            http,
            options: options.clone(),
        })
    }

    /// Loads a source, honoring access rules and the default resource byte limit.
    pub fn load(&self, source: &Source, cancel: &Cancellation) -> Result<Loaded, String> {
        self.load_with_limit(source, self.options.budgets.max_resource_bytes, cancel)
    }

    /// Loads a source, honoring access rules and an explicit byte limit.
    pub fn load_with_limit(
        &self,
        source: &Source,
        limit: usize,
        cancel: &Cancellation,
    ) -> Result<Loaded, String> {
        cancel.check()?;
        match source {
            Source::Content { content, .. } => {
                if content.len() > limit {
                    return Err("resource-byte-budget".into());
                }
                Ok(Loaded {
                    content: content.clone(),
                    final_url: source.url()?,
                    bytes: content.len(),
                })
            }
            Source::File { .. } | Source::Url { .. } => {
                let url = source.url()?;
                let parsed = authorize(&url, &self.options.access)?;
                if parsed.scheme() == "file" {
                    self.load_file(&parsed, &url, limit, cancel)
                } else {
                    self.load_http(&url, limit, cancel)
                }
            }
        }
    }

    fn load_file(
        &self,
        parsed: &Url,
        url: &str,
        limit: usize,
        cancel: &Cancellation,
    ) -> Result<Loaded, String> {
        let path = parsed
            .to_file_path()
            .map_err(|_| "invalid-file-url".to_string())?;
        let file = File::open(&path).map_err(|e| format!("file-open-failed: {e}"))?;
        if file.metadata().map_err(|e| e.to_string())?.len() > limit as u64 {
            return Err("resource-byte-budget".into());
        }
        let bytes = read_bounded(file, limit, cancel)?;
        let content = String::from_utf8(bytes).map_err(|_| "invalid-utf8".to_string())?;
        Ok(Loaded {
            bytes: content.len(),
            content,
            final_url: url.to_string(),
        })
    }

    fn load_http(&self, url: &str, limit: usize, cancel: &Cancellation) -> Result<Loaded, String> {
        let budgets = &self.options.budgets;
        let mut last_error = "resource-load-failed".to_string();
        for _attempt in 0..=budgets.retries {
            let mut current = url.to_string();
            for redirect in 0..=budgets.max_redirects {
                cancel.check()?;
                let parsed = authorize(&current, &self.options.access)?;
                let response = match self.request_http(&parsed, limit, cancel) {
                    Ok(r) => r,
                    Err(e) => {
                        last_error = e;
                        break; // retry
                    }
                };
                if (300..400).contains(&response.status) {
                    if redirect == budgets.max_redirects {
                        return Err("redirect-budget".into());
                    }
                    let location = response
                        .location
                        .as_deref()
                        .ok_or("redirect-without-location")?;
                    current = resolve::join(&current, location)?;
                    continue;
                }
                if !(200..300).contains(&response.status) {
                    last_error = format!("http-status-{}", response.status);
                    break;
                }
                let content = response.content?;
                return Ok(Loaded {
                    bytes: content.len(),
                    content,
                    final_url: current,
                });
            }
        }
        Err(last_error)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn request_http(
        &self,
        parsed: &Url,
        limit: usize,
        cancel: &Cancellation,
    ) -> Result<HttpResponse, String> {
        let client = self.client.as_ref().ok_or("http-client-unavailable")?;
        let mut request = client.get(parsed.clone());
        let host = &parsed[url::Position::BeforeHost..url::Position::AfterPort];
        if let Some(headers) = self.options.request_headers.get(host) {
            for (name, value) in headers {
                request = request.header(name, value);
            }
        }
        let response = request.send().map_err(|e| e.without_url().to_string())?;
        let status = response.status();
        let location = response
            .headers()
            .get("location")
            .and_then(|h| h.to_str().ok())
            .map(str::to_owned);
        let content = if !status.is_success() {
            Ok(String::new())
        } else if response.content_length().is_some_and(|n| n > limit as u64) {
            Err("resource-byte-budget".into())
        } else {
            read_bounded(response, limit, cancel)
                .and_then(|bytes| String::from_utf8(bytes).map_err(|_| "invalid-utf8".into()))
        };
        Ok(HttpResponse {
            status: status.as_u16(),
            location,
            content,
        })
    }

    #[cfg(target_arch = "wasm32")]
    fn request_http(
        &self,
        parsed: &Url,
        limit: usize,
        cancel: &Cancellation,
    ) -> Result<HttpResponse, String> {
        cancel.check()?;
        let http = self.http.as_ref().ok_or("http-host-unavailable")?;
        let response = crate::wasi_http::request(http, parsed, &self.options, limit)?;
        cancel.check()?;
        Ok(response)
    }
}

/// Validates a URL against the access policy and returns it parsed.
pub fn authorize(url: &str, access: &Access) -> Result<Url, String> {
    let parsed = Url::parse(url).map_err(|_| "invalid-url".to_string())?;
    resolve::reject_credentials(url)?;
    let scheme = format!("{}:", parsed.scheme());
    match &access.protocols {
        Some(allowed) if !allowed.iter().any(|p| p == &scheme) => {
            return Err("protocol-not-allowed".into());
        }
        None if !["file", "http", "https"].contains(&parsed.scheme()) => {
            return Err("protocol-not-allowed".into());
        }
        _ => {}
    }
    if parsed.scheme() == "file" {
        if let Some(roots) = &access.file_roots {
            let path = parsed
                .to_file_path()
                .map_err(|_| "invalid-file-url".to_string())?;
            let canonical =
                fs::canonicalize(&path).map_err(|e| format!("file-open-failed: {e}"))?;
            let inside = roots
                .iter()
                .any(|root| fs::canonicalize(root).is_ok_and(|root| canonical.starts_with(root)));
            if !inside {
                return Err("file-outside-allowed-roots".into());
            }
        }
    } else if let Some(hosts) = &access.hosts {
        let host = &parsed[url::Position::BeforeHost..url::Position::AfterPort];
        if !hosts.iter().any(|h| h == host) {
            return Err("host-not-allowed".into());
        }
    }
    Ok(parsed)
}

/// Reads at most `limit` bytes, checking for cancellation between chunks.
pub fn read_bounded(
    mut reader: impl Read,
    limit: usize,
    cancel: &Cancellation,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        cancel.check()?;
        let n = reader.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if out.len() + n > limit {
            return Err("resource-byte-budget".into());
        }
        out.extend_from_slice(&buffer[..n]);
    }
    Ok(out)
}

/// Outcome of loading and decoding a referenced source map.
pub enum SourceMapOutcome {
    Loaded(sourcemap::DecodedMap),
    BudgetExceeded { span: Span, detail: Option<String> },
    None,
}

impl SourceMapOutcome {
    pub fn into_map(self) -> Option<sourcemap::DecodedMap> {
        match self {
            Self::Loaded(map) => Some(map),
            Self::BudgetExceeded { .. } | Self::None => None,
        }
    }
}

/// Decodes the source map referenced by a `sourceMappingURL` comment, if
/// any. Inline data URLs are decoded directly; external maps are loaded
/// through the same loader (honoring `resource_mappings`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn source_map(
    loader: &Loader,
    content: &str,
    final_url: &str,
    cancel: &Cancellation,
) -> Option<sourcemap::DecodedMap> {
    source_map_with_outcome(loader, content, final_url, cancel).into_map()
}

/// Decodes the source map referenced by a JS `sourceMappingURL` comment,
/// preserving budget-exceeded outcomes for coverage reporting.
pub fn source_map_with_outcome(
    loader: &Loader,
    content: &str,
    final_url: &str,
    cancel: &Cancellation,
) -> SourceMapOutcome {
    // Only accept directives from parser-recognized comments. A string such
    // as `const x = 'sourceMappingURL=...'` must never trigger a map load.
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, content, oxc_span::SourceType::mjs()).parse();
    let Some((reference, span)) = parsed.program.comments.iter().rev().find_map(|comment| {
        let text = content.get(comment.span.start as usize..comment.span.end as usize)?;
        let text = text
            .strip_prefix("//")
            .or_else(|| text.strip_prefix("/*"))?;
        let directive = text
            .trim_start()
            .strip_prefix('#')
            .or_else(|| text.trim_start().strip_prefix('@'))?
            .trim_start();
        let target = directive
            .strip_prefix("sourceMappingURL=")?
            .split(|c: char| c.is_whitespace() || c == '*')
            .next()?;
        Some((target, Span::new(comment.span.start, comment.span.end)))
    }) else {
        return SourceMapOutcome::None;
    };
    load_source_map_with_outcome(loader, reference, final_url, span, cancel)
}

pub fn load_source_map_with_outcome(
    loader: &Loader,
    reference: &str,
    final_url: &str,
    span: Span,
    cancel: &Cancellation,
) -> SourceMapOutcome {
    use base64::Engine as _;
    let limit = loader.options.budgets.max_source_map_bytes;
    let (bytes, detail) = if let Some(data) = reference.strip_prefix("data:") {
        let Some((meta, body)) = data.split_once(',') else {
            return SourceMapOutcome::None;
        };
        if body.len() > limit.saturating_mul(3) {
            return SourceMapOutcome::BudgetExceeded { span, detail: None };
        }
        let decoded = if meta.ends_with(";base64") {
            base64::engine::general_purpose::STANDARD.decode(body).ok()
        } else {
            percent_decode(body)
        };
        let Some(bytes) = decoded else {
            return SourceMapOutcome::None;
        };
        (bytes, None)
    } else {
        let Ok(url) = resolve::join(final_url, reference) else {
            return SourceMapOutcome::None;
        };
        let detail = Some(resolve::sanitize(&url));
        let source = loader
            .options
            .resource_mappings
            .get(&url)
            .cloned()
            .unwrap_or(Source::Url { url });
        match loader.load_with_limit(&source, limit, cancel) {
            Ok(loaded) => (loaded.content.into_bytes(), detail),
            Err(err) if err == "resource-byte-budget" => {
                return SourceMapOutcome::BudgetExceeded { span, detail };
            }
            Err(_) => return SourceMapOutcome::None,
        }
    };
    if bytes.len() > limit {
        return SourceMapOutcome::BudgetExceeded { span, detail };
    }
    match sourcemap::decode_slice(&bytes) {
        Ok(map) => SourceMapOutcome::Loaded(map),
        Err(_) => SourceMapOutcome::None,
    }
}

fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(s.get(i + 1..i + 3)?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

#[cfg(test)]
#[path = "tests/loader.rs"]
mod tests;
