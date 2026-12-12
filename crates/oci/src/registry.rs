//! Anonymous OCI registry pulls pinned by manifest digest.
//!
//! Pulls fetch the manifest, config, and layer blobs over HTTPS, verify
//! every descriptor, and pass verified MiniBundle bytes through the shared
//! [`crate::import`] core. No credentials are ever sent: a registry
//! that answers 401 is reported, not authenticated against.

use crate::{
    MAX_JSON_LEN, MEDIA_TYPE_CONFIG, MEDIA_TYPE_LAYER, MEDIA_TYPE_MANIFEST, OciError,
    import::{Blob, assemble_bundle, decode_digest, require_media_type, shape},
    parse::{JsonValue, parse_json},
};
use minicontainer_bundle::format_digest;
use sha2::{Digest, Sha256};
use std::{io::Read, time::Duration};

/// Maximum accepted HTTP redirects per fetched blob.
pub const MAX_REDIRECTS: u32 = 5;
/// Default TCP connect timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default whole-request timeout, including the body download.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// One digest-pinned pull reference: `host[:port]/repository@sha256:<hex>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// Registry host with an optional port, without scheme or userinfo.
    pub registry: String,
    /// Repository path inside the registry.
    pub repository: String,
    /// Pinned manifest digest in `sha256:<hex>` form.
    pub digest: String,
}

/// Timeout knobs for one pull. Tests shorten these; the CLI uses [`Default`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullOptions {
    /// TCP connect timeout per request.
    pub connect_timeout: Duration,
    /// Whole-request timeout per blob, including the body download.
    pub request_timeout: Duration,
}

impl Default for PullOptions {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }
}

/// Parses one strict pull reference. The registry host is required, tags
/// are rejected (digest pins only), and userinfo is rejected because pulls
/// are anonymous.
pub fn parse_reference(text: &str) -> Result<Reference, OciError> {
    let registry_error = |message: &str| OciError::Registry {
        message: message.to_owned(),
    };
    let mut parts = text.split('@');
    let (Some(head), Some(digest), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(registry_error(
            "reference must be host/repository@sha256:<hex>",
        ));
    };
    if decode_digest(digest).is_none() {
        return Err(registry_error(
            "reference digest must be sha256:<64 lowercase hex>",
        ));
    }
    let Some((host, repository)) = head.split_once('/') else {
        return Err(registry_error("reference must name a registry host"));
    };
    if !valid_host(host) || !valid_repository(repository) {
        return Err(registry_error("reference host or repository is malformed"));
    }
    Ok(Reference {
        registry: host.to_owned(),
        repository: repository.to_owned(),
        digest: digest.to_owned(),
    })
}

/// Pulls one pinned manifest and returns the verified MiniBundle layer bytes.
pub fn pull_bundle(reference: &Reference, options: &PullOptions) -> Result<Vec<u8>, OciError> {
    pull_from(reference, options, "https")
}

/// Pulls over plain http for loopback fixture tests. Every other caller
/// uses [`pull_bundle`] over https.
#[cfg(test)]
pub(crate) fn pull_bundle_insecure(
    reference: &Reference,
    options: &PullOptions,
) -> Result<Vec<u8>, OciError> {
    pull_from(reference, options, "http")
}

/// Pulls one pinned manifest with the given URL scheme.
fn pull_from(
    reference: &Reference,
    options: &PullOptions,
    scheme: &str,
) -> Result<Vec<u8>, OciError> {
    let agent = pull_agent(options);
    let manifest_url = format!(
        "{scheme}://{registry}/v2/{repository}/manifests/{digest}",
        registry = reference.registry,
        repository = reference.repository,
        digest = reference.digest
    );
    let manifest = fetch_blob(&agent, &manifest_url, MAX_JSON_LEN, "manifest")?;
    let actual = format!("sha256:{}", format_digest(digest_of(&manifest)));
    if actual != reference.digest {
        return Err(OciError::DigestMismatch {
            path: std::path::PathBuf::from(&manifest_url),
            expected: reference.digest.clone(),
            actual,
        });
    }
    let manifest_value = parse_json(&manifest)?;
    require_media_type(&manifest_value, MEDIA_TYPE_MANIFEST, "manifest")?;

    let config_entry = manifest_value
        .get("config")
        .ok_or_else(|| shape("manifest is missing config"))?;
    require_media_type(config_entry, MEDIA_TYPE_CONFIG, "config")?;
    let config = fetch_descriptor(
        &agent,
        reference,
        config_entry,
        MAX_JSON_LEN,
        "config",
        scheme,
    )?;

    let layers = manifest_value
        .get("layers")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| shape("manifest layers must be an array"))?;
    if layers.len() != 1 {
        return Err(shape(&format!(
            "manifest must hold one layer, found {}",
            layers.len()
        )));
    }
    require_media_type(&layers[0], MEDIA_TYPE_LAYER, "layer")?;
    let layer = fetch_descriptor(
        &agent,
        reference,
        &layers[0],
        minicontainer_bundle::MAX_BUNDLE_LEN,
        "layer",
        scheme,
    )?;

    assemble_bundle(&config.bytes, layer)
}

/// Builds the pull agent: no automatic redirects, no status errors, bounded
/// timeouts. Redirects run through the manual policy loop instead.
fn pull_agent(options: &PullOptions) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(options.connect_timeout))
        .timeout_global(Some(options.request_timeout))
        .build()
        .into()
}

/// Fetches one descriptor blob with size-then-digest verification.
fn fetch_descriptor(
    agent: &ureq::Agent,
    reference: &Reference,
    entry: &JsonValue,
    limit: u64,
    role: &str,
    scheme: &str,
) -> Result<Blob, OciError> {
    let expected_size = entry
        .get("size")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| shape(&format!("{role} size must be a plain integer")))?;
    if expected_size > limit {
        return Err(OciError::TooLarge {
            path: std::path::PathBuf::from(format!("{role} descriptor")),
            limit,
        });
    }
    let digest = entry
        .get("digest")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| shape(&format!("{role} is missing digest")))?;
    if decode_digest(digest).is_none() {
        return Err(shape(&format!("{role} digest is not sha256 hex")));
    }
    let url = format!(
        "{scheme}://{registry}/v2/{repository}/blobs/{digest}",
        registry = reference.registry,
        repository = reference.repository,
    );
    let bytes = fetch_blob(agent, &url, limit, role)?;
    let actual_size = bytes.len() as u64;
    if actual_size != expected_size {
        return Err(OciError::SizeMismatch {
            path: std::path::PathBuf::from(&url),
            expected: expected_size,
            actual: actual_size,
        });
    }
    let actual = format!("sha256:{}", format_digest(digest_of(&bytes)));
    if actual != digest {
        return Err(OciError::DigestMismatch {
            path: std::path::PathBuf::from(&url),
            expected: digest.to_owned(),
            actual,
        });
    }
    Ok(Blob {
        bytes,
        digest: digest.to_owned(),
    })
}

/// Fetches one URL with the manual redirect policy: at most
/// [`MAX_REDIRECTS`] hops, every hop over HTTPS except http-to-localhost.
fn fetch_blob(agent: &ureq::Agent, url: &str, limit: u64, role: &str) -> Result<Vec<u8>, OciError> {
    require_secure_url(url)?;
    let mut current = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let mut response = agent
            .get(current.as_str())
            .call()
            .map_err(|error| registry_io(&error))?;
        let status = response.status().as_u16();
        if status == 200 {
            if let Some(declared) = response.body().content_length()
                && declared > limit
            {
                return Err(OciError::TooLarge {
                    path: std::path::PathBuf::from(&current),
                    limit,
                });
            }
            return read_bounded(response.body_mut().as_reader(), limit, &current, role);
        }
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .ok_or_else(|| registry_failure("redirect is missing Location"))?;
            current = resolve_redirect(&current, &location)?;
            require_secure_url(&current)?;
            continue;
        }
        return Err(match status {
            401 => registry_failure("registry requires authentication"),
            404 => registry_failure(&format!("{role} was not found")),
            _ => registry_failure(&format!("registry returned status {status}")),
        });
    }
    Err(registry_failure("redirect limit exceeded"))
}

/// Reads one response body with a take-one-more sentinel against servers
/// that lie about Content-Length.
fn read_bounded(reader: impl Read, limit: u64, url: &str, role: &str) -> Result<Vec<u8>, OciError> {
    let mut bounded = reader.take(limit + 1);
    let mut bytes = Vec::new();
    bounded
        .read_to_end(&mut bytes)
        .map_err(|error| registry_failure(&format!("{role} download failed: {error}")))?;
    if bytes.len() as u64 > limit {
        return Err(OciError::TooLarge {
            path: std::path::PathBuf::from(url),
            limit,
        });
    }
    Ok(bytes)
}

/// Requires an https URL, or http to localhost for fixture tests. Real
/// pulls always start from https; only the loopback carve-out keeps the
/// offline fixture suite possible.
fn require_secure_url(url: &str) -> Result<(), OciError> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(registry_failure("URL must be absolute"));
    };
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        return Err(registry_failure("URL must name a host"));
    }
    if host.contains('@') {
        return Err(registry_failure("URL must not carry userinfo"));
    }
    let bare = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    let loopback = matches!(bare, "localhost" | "127.0.0.1" | "::1");
    if scheme == "https" || (scheme == "http" && loopback) {
        Ok(())
    } else {
        Err(registry_failure("redirect target must be https"))
    }
}

/// Resolves one Location value against the request URL with the reference
/// resolution of RFC 3986 section 5.2. The fragment is dropped because it
/// is never sent to a server, and [`require_secure_url`] still gates the
/// resolved URL.
fn resolve_redirect(base: &str, location: &str) -> Result<String, OciError> {
    let location = location.split('#').next().unwrap_or("");
    if location.is_empty() {
        return Err(registry_failure("redirect Location is empty"));
    }
    if let Some((scheme, rest)) = split_scheme(location) {
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(registry_failure("redirect scheme must be http or https"));
        }
        let Some(rest) = rest.strip_prefix("//") else {
            return Err(registry_failure("redirect target must name a host"));
        };
        return Ok(join_authority(&scheme, rest));
    }
    let Some((scheme, rest)) = base.split_once("://") else {
        return Err(registry_failure("request URL is malformed"));
    };
    let (authority, base_tail) = split_authority(rest);
    if authority.is_empty() || authority.contains('@') {
        return Err(registry_failure("request URL is malformed"));
    }
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(join_authority(scheme, rest));
    }
    let (base_path, _) = split_query(base_tail);
    let (path, query) = split_query(location);
    let path = if path.is_empty() {
        // A query-only reference keeps the request path.
        if base_path.is_empty() {
            "/".to_owned()
        } else {
            base_path.to_owned()
        }
    } else if path.starts_with('/') {
        remove_dot_segments(path)
    } else {
        // A relative path replaces the last segment of the request path.
        let parent = base_path
            .rfind('/')
            .map_or("/", |slash| &base_path[..=slash]);
        remove_dot_segments(&format!("{parent}{path}"))
    };
    Ok(format!("{scheme}://{authority}{path}{query}"))
}

/// Builds `scheme://authority/path?query` from the text after `//`.
fn join_authority(scheme: &str, rest: &str) -> String {
    let (authority, tail) = split_authority(rest);
    let (path, query) = split_query(tail);
    let path = if path.is_empty() {
        "/".to_owned()
    } else {
        remove_dot_segments(path)
    };
    format!("{scheme}://{authority}{path}{query}")
}

/// Splits `scheme:rest` when the reference starts with an RFC 3986 scheme:
/// a letter, then letters, digits, `+`, `-` or `.`. A relative reference,
/// even one whose query holds `://`, returns `None`.
fn split_scheme(reference: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = reference.split_once(':')?;
    let mut bytes = scheme.bytes();
    let valid = bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
    valid.then_some((scheme, rest))
}

/// Splits an authority from the path and query that follow it.
fn split_authority(rest: &str) -> (&str, &str) {
    rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()))
}

/// Splits a path from its query; the query keeps its leading `?`.
fn split_query(text: &str) -> (&str, &str) {
    text.split_at(text.find('?').unwrap_or(text.len()))
}

/// Removes `.` and `..` segments from an absolute path as RFC 3986 section
/// 5.2.4 does, keeping empty segments and a trailing slash.
fn remove_dot_segments(path: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut trailing_slash = false;
    for segment in path.strip_prefix('/').unwrap_or(path).split('/') {
        trailing_slash = matches!(segment, "." | "..");
        match segment {
            "." => {}
            ".." => {
                kept.pop();
            }
            _ => kept.push(segment),
        }
    }
    let mut resolved = format!("/{}", kept.join("/"));
    if trailing_slash && !resolved.ends_with('/') {
        resolved.push('/');
    }
    resolved
}

/// Validates a registry host with an optional port. Userinfo is rejected,
/// IPv6 literals must use brackets, and a port must be 1-65535.
fn valid_host(host: &str) -> bool {
    if host.len() > 253 {
        return false;
    }
    let (name_ok, port) = if let Some(rest) = host.strip_prefix('[') {
        let Some((literal, tail)) = rest.split_once(']') else {
            return false;
        };
        let port = match tail.strip_prefix(':') {
            Some(port) => Some(port),
            None if tail.is_empty() => None,
            None => return false,
        };
        (literal.parse::<std::net::Ipv6Addr>().is_ok(), port)
    } else {
        let (name, port) = match host.rsplit_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        };
        let name_ok = !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'));
        (name_ok, port)
    };
    // `u16::from_str` accepts a leading `+`, so require plain digits first.
    name_ok
        && port.is_none_or(|digits| {
            digits.bytes().all(|byte| byte.is_ascii_digit())
                && digits.parse::<u16>().is_ok_and(|port| port > 0)
        })
}

/// Validates an OCI repository path: lowercase segments without empties.
fn valid_repository(repository: &str) -> bool {
    if repository.is_empty() || repository.len() > 255 {
        return false;
    }
    repository.split('/').all(|segment| {
        !segment.is_empty()
            && segment.len() <= 128
            && segment.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')
            })
            && segment
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && segment
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
    })
}

/// SHA-256 digest of one byte string.
fn digest_of(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// Builds a registry failure without secrets: statuses and hosts only.
fn registry_failure(message: &str) -> OciError {
    OciError::Registry {
        message: message.to_owned(),
    }
}

/// Maps a transport error to a registry failure without a body dump.
fn registry_io(error: &ureq::Error) -> OciError {
    match error {
        ureq::Error::Timeout(_) => registry_failure("request timed out"),
        ureq::Error::HostNotFound => registry_failure("registry host was not found"),
        ureq::Error::Io(error) => registry_failure(&format!("transfer failed: {error}")),
        _ => registry_failure("request failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export_bundle;
    use minicontainer_bundle::ImageSpec;
    use std::{
        collections::HashMap,
        io::Write,
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
    };

    const LAYER_DIGEST: &str = "5b5bfa03d58cf705f1e4b2b25c7deff040dacd6d07c9530bb413af759873b07d";
    const CONFIG_DIGEST: &str = "883d7fa4996b5ab067214dd9b4d64a83805f61bbef9ff30912067d88e9247835";
    const MANIFEST_DIGEST: &str =
        "64287f614ec08171127db4f9e411767d2ea1d635b9ec560377e0cdbed7367eeb";

    /// One scripted route: status, extra headers, body, an optional
    /// pre-response delay, and an optional truncation point with a declared
    /// Content-Length larger than the sent prefix.
    #[derive(Clone)]
    struct Route {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        delay_ms: u64,
        declared_len: Option<usize>,
    }

    impl Route {
        fn ok(body: Vec<u8>) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body,
                delay_ms: 0,
                declared_len: None,
            }
        }
    }

    /// A minimal loopback HTTP server for pull tests. Each connection runs
    /// on its own thread; dropping the server stops the accept loop.
    struct FixtureRegistry {
        base: String,
        shutdown: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FixtureRegistry {
        fn serve(routes: HashMap<String, Route>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
            listener.set_nonblocking(true).expect("nonblocking");
            let base = format!("http://{}", listener.local_addr().expect("addr"));
            let shutdown = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&shutdown);
            let routes = Arc::new(routes);
            let handle = std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let (stream, _) = match listener.accept() {
                        Ok(pair) => pair,
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                    };
                    let routes = Arc::clone(&routes);
                    std::thread::spawn(move || serve_connection(stream, &routes));
                }
            });
            Self {
                base,
                shutdown,
                handle: Some(handle),
            }
        }

        fn host(&self) -> &str {
            self.base.strip_prefix("http://").expect("fixture base")
        }
    }

    impl Drop for FixtureRegistry {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Serves one HTTP/1.0 connection with `Connection: close` framing.
    fn serve_connection(mut stream: std::net::TcpStream, routes: &HashMap<String, Route>) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while head.len() < 16 * 1024 {
            match stream.read_exact(&mut byte) {
                Ok(()) => head.push(byte[0]),
                Err(_) => return,
            }
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&head);
        let path = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let route = routes.get(path).cloned().unwrap_or(Route {
            status: 404,
            headers: Vec::new(),
            body: b"no such fixture\n".to_vec(),
            delay_ms: 0,
            declared_len: None,
        });
        if route.delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(route.delay_ms));
        }
        let sent = route
            .declared_len
            .map_or(route.body.len(), |declared| route.body.len().min(declared));
        let claimed = route.declared_len.unwrap_or(route.body.len());
        let reason = match route.status {
            200 => "OK",
            302 => "Found",
            401 => "Unauthorized",
            404 => "Not Found",
            _ => "Error",
        };
        let mut head = format!(
            "HTTP/1.0 {} {reason}\r\nContent-Length: {claimed}\r\n",
            route.status
        );
        for (name, value) in &route.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("Connection: close\r\n\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&route.body[..sent]);
    }

    /// The golden fixture: name `hello`, no arguments, ELF `0x00..0f`.
    fn golden_bundle() -> Vec<u8> {
        let elf: Vec<u8> = (0..16).collect();
        minicontainer_bundle::build(ImageSpec {
            name: "hello",
            args: &[],
            elf: &elf,
        })
        .expect("golden bundle builds")
    }

    /// Builds the three golden blobs via a real export.
    fn golden_blobs() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        static NEXT_PULL_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_PULL_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("minicontainer-pull-{}-{id}", std::process::id()));
        let dest = root.join("layout");
        export_bundle(&golden_bundle(), &dest).expect("export golden");
        let manifest =
            std::fs::read(dest.join(format!("blobs/sha256/{MANIFEST_DIGEST}"))).expect("manifest");
        let config =
            std::fs::read(dest.join(format!("blobs/sha256/{CONFIG_DIGEST}"))).expect("config");
        let layer =
            std::fs::read(dest.join(format!("blobs/sha256/{LAYER_DIGEST}"))).expect("layer");
        std::fs::remove_dir_all(&root).expect("cleanup");
        (manifest, config, layer)
    }

    fn fast_options() -> PullOptions {
        PullOptions {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(5),
        }
    }

    fn pull_reference(host: &str) -> Reference {
        parse_reference(&format!("{host}/test/hello@sha256:{MANIFEST_DIGEST}")).expect("reference")
    }

    #[test]
    fn parses_strict_references() {
        assert_eq!(
            parse_reference("registry.example.com:5000/a/b@sha256:ab"),
            Err(OciError::Registry {
                message: "reference digest must be sha256:<64 lowercase hex>".to_owned(),
            })
        );
        let good = format!("registry.example.com:5000/a/b@sha256:{}", "ab".repeat(32));
        assert_eq!(
            parse_reference(&good),
            Ok(Reference {
                registry: "registry.example.com:5000".to_owned(),
                repository: "a/b".to_owned(),
                digest: format!("sha256:{}", "ab".repeat(32)),
            })
        );
        let v6 = format!("[::1]:5000/a@sha256:{}", "ab".repeat(32));
        assert_eq!(
            parse_reference(&v6).unwrap().registry,
            "[::1]:5000".to_owned()
        );
        for bad in [
            "a/b@sha256:zz",
            "repo@sha256:",
            "host/repo:tag",
            "host/repo",
            "host//repo@sha256:",
            "user@host/repo@sha256:",
            "host/Repo@sha256:",
            "host/repo/@sha256:",
            "host:0/repo@sha256:",
            "@sha256:",
        ] {
            let text = if bad.ends_with(':') {
                format!("{bad}{}", "ab".repeat(32))
            } else {
                bad.to_owned()
            };
            assert!(parse_reference(&text).is_err(), "{text}");
        }
    }

    // Production break caught: host validation accepting a port past 65535
    // or a signed port, refusing a host without a port (a bare IPv6 literal
    // included), or taking any bracketed text for an IPv6 address.
    #[test]
    fn validates_registry_hosts_and_ports() {
        let digest = "ab".repeat(32);
        let registry_of = |host: &str| {
            parse_reference(&format!("{host}/a@sha256:{digest}")).map(|parsed| parsed.registry)
        };
        for good in [
            "registry.example.com",
            "registry-1.example.com:65535",
            "[::1]",
            "[fe80::1]:1",
        ] {
            assert_eq!(registry_of(good), Ok(good.to_owned()), "{good}");
        }
        for bad in [
            "host:65536",
            "host:+80",
            ":5000",
            "a:b:5000",
            "[abc]:5000",
            "[::1]5000",
            "[::1",
        ] {
            assert!(registry_of(bad).is_err(), "{bad}");
        }
        // 253 bytes is the longest accepted host.
        let longest = format!("{}.com", "a".repeat(249));
        assert_eq!(registry_of(&longest), Ok(longest.clone()));
        assert!(registry_of(&format!("a{longest}")).is_err());
    }

    // Production break caught: repository validation refusing digits and
    // separators inside a segment, or dropping the 255-byte bound.
    #[test]
    fn validates_repository_characters_and_length() {
        let digest = "ab".repeat(32);
        let repository_of = |repository: &str| {
            parse_reference(&format!("host/{repository}@sha256:{digest}"))
                .map(|parsed| parsed.repository)
        };
        assert_eq!(repository_of("a0/b.c_d-e9"), Ok("a0/b.c_d-e9".to_owned()));
        // 255 bytes is the longest accepted repository.
        let longest = format!("{}/{}", "a".repeat(127), "b".repeat(127));
        assert_eq!(repository_of(&longest), Ok(longest.clone()));
        assert!(repository_of(&format!("{longest}c")).is_err());
    }

    #[test]
    fn pulls_the_golden_blobs_from_a_fixture_registry() {
        let (manifest, config, layer) = golden_blobs();
        let routes = HashMap::from([
            (
                format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
                Route::ok(manifest),
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{CONFIG_DIGEST}"),
                Route::ok(config),
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{LAYER_DIGEST}"),
                Route::ok(layer),
            ),
        ]);
        let registry = FixtureRegistry::serve(routes);

        let pulled =
            pull_bundle_insecure(&pull_reference(registry.host()), &fast_options()).expect("pull");
        assert_eq!(pulled, golden_bundle());
    }

    #[test]
    fn reports_missing_and_unauthorized_blobs() {
        let registry = FixtureRegistry::serve(HashMap::new());

        let error = pull_bundle_insecure(&pull_reference(registry.host()), &fast_options())
            .expect_err("missing manifest must fail");
        assert_eq!(
            error,
            OciError::Registry {
                message: "manifest was not found".to_owned(),
            }
        );

        let routes = HashMap::from([(
            format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
            Route {
                status: 401,
                headers: Vec::new(),
                body: Vec::new(),
                delay_ms: 0,
                declared_len: None,
            },
        )]);
        let registry = FixtureRegistry::serve(routes);
        let error = pull_bundle_insecure(&pull_reference(registry.host()), &fast_options())
            .expect_err("401 must fail without credentials");
        assert_eq!(
            error,
            OciError::Registry {
                message: "registry requires authentication".to_owned(),
            }
        );
    }

    #[test]
    fn follows_redirects_within_the_limit() {
        let (manifest, config, layer) = golden_blobs();
        let routes = HashMap::from([
            (
                format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
                Route {
                    status: 302,
                    headers: vec![("Location".to_owned(), "/real-manifest".to_owned())],
                    body: Vec::new(),
                    delay_ms: 0,
                    declared_len: None,
                },
            ),
            ("/real-manifest".to_owned(), Route::ok(manifest)),
            (
                format!("/v2/test/hello/blobs/sha256:{CONFIG_DIGEST}"),
                Route::ok(config),
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{LAYER_DIGEST}"),
                Route::ok(layer),
            ),
        ]);
        let registry = FixtureRegistry::serve(routes);

        let pulled =
            pull_bundle_insecure(&pull_reference(registry.host()), &fast_options()).expect("pull");
        assert_eq!(pulled, golden_bundle());
    }

    // Production break caught: a network-path Location (`//host/path`)
    // resolved as a path on the redirecting host, so a registry that hands a
    // blob to another host by such a Location could not be pulled.
    #[test]
    fn follows_network_path_redirects_to_another_host() {
        let (manifest, config, layer) = golden_blobs();
        let blobs = FixtureRegistry::serve(HashMap::from([(
            "/real-manifest".to_owned(),
            Route::ok(manifest),
        )]));
        let routes = HashMap::from([
            (
                format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
                Route {
                    status: 302,
                    headers: vec![(
                        "Location".to_owned(),
                        format!("//{}/real-manifest", blobs.host()),
                    )],
                    body: Vec::new(),
                    delay_ms: 0,
                    declared_len: None,
                },
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{CONFIG_DIGEST}"),
                Route::ok(config),
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{LAYER_DIGEST}"),
                Route::ok(layer),
            ),
        ]);
        let registry = FixtureRegistry::serve(routes);

        let pulled =
            pull_bundle_insecure(&pull_reference(registry.host()), &fast_options()).expect("pull");
        assert_eq!(pulled, golden_bundle());
    }

    #[test]
    fn rejects_redirect_loops_and_insecure_targets() {
        let routes = HashMap::from([(
            format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
            Route {
                status: 302,
                headers: vec![(
                    "Location".to_owned(),
                    format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
                )],
                body: Vec::new(),
                delay_ms: 0,
                declared_len: None,
            },
        )]);
        let registry = FixtureRegistry::serve(routes);
        let error = pull_bundle_insecure(&pull_reference(registry.host()), &fast_options())
            .expect_err("loop must fail");
        assert_eq!(
            error,
            OciError::Registry {
                message: "redirect limit exceeded".to_owned(),
            }
        );

        let routes = HashMap::from([(
            format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
            Route {
                status: 302,
                headers: vec![("Location".to_owned(), "http://example.com/blob".to_owned())],
                body: Vec::new(),
                delay_ms: 0,
                declared_len: None,
            },
        )]);
        let registry = FixtureRegistry::serve(routes);
        let error = pull_bundle_insecure(&pull_reference(registry.host()), &fast_options())
            .expect_err("downgrade must fail before fetching");
        assert_eq!(
            error,
            OciError::Registry {
                message: "redirect target must be https".to_owned(),
            }
        );
    }

    #[test]
    fn rejects_oversized_truncated_and_tampered_blobs() {
        let (manifest, config, _) = golden_blobs();
        let oversized = Route {
            status: 200,
            headers: Vec::new(),
            body: vec![0u8; 16],
            delay_ms: 0,
            declared_len: Some(minicontainer_bundle::MAX_BUNDLE_LEN as usize + 1),
        };
        let routes = HashMap::from([
            (
                format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
                Route::ok(manifest.clone()),
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{CONFIG_DIGEST}"),
                Route::ok(config.clone()),
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{LAYER_DIGEST}"),
                oversized,
            ),
        ]);
        let registry = FixtureRegistry::serve(routes);
        assert!(matches!(
            pull_bundle_insecure(&pull_reference(registry.host()), &fast_options()),
            Err(OciError::TooLarge { .. })
        ));

        let truncated = Route {
            status: 200,
            headers: Vec::new(),
            body: manifest[..10].to_vec(),
            delay_ms: 0,
            declared_len: Some(manifest.len()),
        };
        let routes = HashMap::from([(
            format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
            truncated,
        )]);
        let registry = FixtureRegistry::serve(routes);
        assert!(matches!(
            pull_bundle_insecure(&pull_reference(registry.host()), &fast_options()),
            Err(OciError::Registry { .. })
        ));

        let mut tampered = golden_bundle();
        tampered[0] ^= 1;
        let routes = HashMap::from([
            (
                format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
                Route::ok(manifest),
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{CONFIG_DIGEST}"),
                Route::ok(config),
            ),
            (
                format!("/v2/test/hello/blobs/sha256:{LAYER_DIGEST}"),
                Route::ok(tampered),
            ),
        ]);
        let registry = FixtureRegistry::serve(routes);
        assert!(matches!(
            pull_bundle_insecure(&pull_reference(registry.host()), &fast_options()),
            Err(OciError::DigestMismatch { .. })
        ));
    }

    #[test]
    fn times_out_a_slow_registry() {
        let routes = HashMap::from([(
            format!("/v2/test/hello/manifests/sha256:{MANIFEST_DIGEST}"),
            Route {
                status: 200,
                headers: Vec::new(),
                body: Vec::new(),
                delay_ms: 3_000,
                declared_len: None,
            },
        )]);
        let registry = FixtureRegistry::serve(routes);
        let options = PullOptions {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_millis(100),
        };
        let error = pull_bundle_insecure(&pull_reference(registry.host()), &options)
            .expect_err("slow server must time out");
        assert_eq!(
            error,
            OciError::Registry {
                message: "request timed out".to_owned(),
            }
        );
    }

    // Production break caught: pull_bundle downgrading to plain http or
    // answering without the network: the public entry point must open its
    // connection with a TLS handshake record.
    #[test]
    fn pull_bundle_opens_with_a_tls_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let host = listener.local_addr().expect("addr").to_string();
        let first_byte = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok()?;
                        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
                        let mut byte = [0u8; 1];
                        stream.read_exact(&mut byte).ok()?;
                        return Some(byte[0]);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            None
        });

        assert!(pull_bundle(&pull_reference(&host), &fast_options()).is_err());
        // 0x16 is the TLS handshake record type; a plain GET would start with `G`.
        assert_eq!(first_byte.join().expect("listener thread"), Some(0x16));
    }

    // Production break caught: the sentinel byte dropped from the bounded
    // read: a body of exactly the limit must arrive whole, and one byte
    // more must be refused rather than truncated.
    #[test]
    fn bounded_reads_take_the_limit_and_refuse_one_byte_more() {
        assert_eq!(
            read_bounded(&b"abcd"[..], 4, "u", "config"),
            Ok(b"abcd".to_vec())
        );
        assert_eq!(
            read_bounded(&b"abcde"[..], 4, "u", "config"),
            Err(OciError::TooLarge {
                path: std::path::PathBuf::from("u"),
                limit: 4,
            })
        );
    }

    // Production break caught: the descriptor size check made inclusive or
    // left to the download: a size equal to the limit is fetched, and a
    // larger one is refused before any request.
    #[test]
    fn descriptor_sizes_are_checked_against_the_limit_before_fetching() {
        let blob = b"abcd".to_vec();
        let digest = format!("sha256:{}", format_digest(digest_of(&blob)));
        let registry = FixtureRegistry::serve(HashMap::from([(
            format!("/v2/test/hello/blobs/{digest}"),
            Route::ok(blob.clone()),
        )]));
        let reference = pull_reference(registry.host());
        let agent = pull_agent(&fast_options());
        let entry = |size: u64| {
            parse_json(format!(r#"{{"size":{size},"digest":"{digest}"}}"#).as_bytes())
                .expect("descriptor")
        };

        let fetched = fetch_descriptor(&agent, &reference, &entry(4), 4, "config", "http")
            .expect("a blob of exactly the limit");
        assert_eq!(fetched.bytes, blob);
        assert_eq!(
            fetch_descriptor(&agent, &reference, &entry(5), 4, "config", "http").err(),
            Some(OciError::TooLarge {
                path: std::path::PathBuf::from("config descriptor"),
                limit: 4,
            })
        );
    }

    #[test]
    fn resolves_redirect_locations() {
        assert_eq!(
            resolve_redirect("https://h:1/a/b", "https://x/y").unwrap(),
            "https://x/y"
        );
        assert_eq!(
            resolve_redirect("https://h:1/a/b", "/root").unwrap(),
            "https://h:1/root"
        );
        assert_eq!(
            resolve_redirect("https://h/a/b", "c").unwrap(),
            "https://h/a/c"
        );
        assert_eq!(
            resolve_redirect("https://h/a/b", "../c/./d").unwrap(),
            "https://h/c/d"
        );
        assert!(resolve_redirect("https://h/a", "ftp://x").is_err());
        assert!(resolve_redirect("https://h/a", "").is_err());
    }

    // Production break caught: redirect resolution departing from RFC 3986:
    // a network-path reference kept on the old host, a query-only reference
    // dropping the last segment, the request's own query leaking into the
    // merge, `://` inside a query read as a scheme, a fragment sent on, or a
    // trailing slash lost.
    #[test]
    fn resolves_redirects_as_rfc_3986_does() {
        for (base, location, expected) in [
            (
                "https://h/a/b",
                "//cdn.example/x/../blob",
                "https://cdn.example/blob",
            ),
            ("https://h/a/b", "?sig=1", "https://h/a/b?sig=1"),
            ("https://h", "?sig=1", "https://h/?sig=1"),
            ("https://h", "c", "https://h/c"),
            ("https://h/a/b?x=1/2", "c", "https://h/a/c"),
            (
                "https://h/a/b",
                "/next?u=https://x/y",
                "https://h/next?u=https://x/y",
            ),
            (
                "https://h/a/b",
                "next?u=https://x/y",
                "https://h/a/next?u=https://x/y",
            ),
            ("https://h/a/b", "c/?k=../v", "https://h/a/c/?k=../v"),
            ("https://h/a/b", "c#part", "https://h/a/c"),
            ("https://h/a/b", "..", "https://h/"),
            ("https://h/a/b", "HTTPS://X/a/./y/", "https://X/a/y/"),
            ("https://h/a/b", "https://x", "https://x/"),
        ] {
            assert_eq!(
                resolve_redirect(base, location).as_deref(),
                Ok(expected),
                "{base} + {location}"
            );
        }
        for location in ["mailto:a@b", "https:x", "git+ssh://x/y", "#part"] {
            assert!(
                resolve_redirect("https://h/a/b", location).is_err(),
                "{location}"
            );
        }
    }

    // Production break caught: a malformed request URL anchoring a relative
    // redirect: an empty authority or one carrying userinfo is refused.
    #[test]
    fn relative_redirects_need_a_well_formed_base() {
        for base in ["https:///v2/a", "https://user@h/v2/a"] {
            assert_eq!(
                resolve_redirect(base, "b"),
                Err(registry_failure("request URL is malformed")),
                "{base}"
            );
        }
    }

    // Production break caught: a transport error falling through to the
    // generic message, hiding whether the host was unknown or the transfer
    // broke.
    #[test]
    fn transport_errors_keep_their_own_diagnostics() {
        assert_eq!(
            registry_io(&ureq::Error::HostNotFound),
            registry_failure("registry host was not found")
        );
        assert_eq!(
            registry_io(&ureq::Error::Io(std::io::Error::other("reset"))),
            registry_failure("transfer failed: reset")
        );
        assert_eq!(
            registry_io(&ureq::Error::Timeout(ureq::Timeout::Global)),
            registry_failure("request timed out")
        );
        assert_eq!(
            registry_io(&ureq::Error::ConnectionFailed),
            registry_failure("request failed")
        );
    }

    #[test]
    fn accepts_https_and_loopback_http_only() {
        for url in [
            "https://registry.example.com/v2/",
            "https://127.0.0.1:5000/v2/",
            "http://localhost:5000/v2/",
            "http://127.0.0.1:5000/v2/",
            "http://[::1]:5000/v2/",
        ] {
            assert!(require_secure_url(url).is_ok(), "{url}");
        }
        for url in [
            "http://registry.example.com/v2/",
            "http://example.com:80/v2/",
            "https://user@example.com/v2/",
            "ftp://h/v2/",
            "not-a-url",
            "https://",
        ] {
            assert!(require_secure_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn diagnostics_carry_no_urls_or_secrets() {
        let registry = FixtureRegistry::serve(HashMap::new());
        let host = registry.host().to_owned();
        drop(registry);
        let error = pull_bundle_insecure(&pull_reference(&host), &fast_options())
            .expect_err("closed port must fail");
        let message = error.to_string();
        assert!(
            !message.contains(&host),
            "diagnostics must not echo the host: {message}"
        );
        assert!(
            !message.contains("sha256:"),
            "diagnostics must not echo digests: {message}"
        );
    }
}
