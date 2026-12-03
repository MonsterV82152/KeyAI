//! Shared security policy for tools.
//!
//! File tools (path security), two layers:
//! 1. [`is_sensitive`] — name-based deny patterns (key material, credentials,
//!    private config dirs) applied to every path component, case-insensitive.
//! 2. [`resolve_within_roots`] — canonicalize the requested path (resolving
//!    symlinks and `..`), require it to stay inside one of the configured
//!    canonical roots, and reject sensitive names. This defeats traversal and
//!    symlink-escape attempts.
//!
//! Network fetches (SSRF security): [`validate_fetch_url`] /
//! [`resolve_fetch_target`] allow only public http/https targets. Hostnames
//! are resolved and every resulting IP is checked too, so a public name that
//! points at loopback/private space is rejected (DNS-rebinding mitigation);
//! callers can pin the vetted addresses on the HTTP client.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};

use url::Url;

use crate::error::{KeyAiError, Result};

/// Directory names that are never searchable/readable, at any depth.
const SENSITIVE_DIRS: &[&str] = &[".ssh", ".gnupg", ".aws", ".git", "node_modules"];

/// Whether any component of `path` matches a sensitive-name pattern.
/// Works on non-existent paths (pure string policy, no I/O).
pub fn is_sensitive(path: &Path) -> bool {
    path.components().any(|comp| {
        let name = comp.as_os_str().to_string_lossy().to_ascii_lowercase();
        if SENSITIVE_DIRS.contains(&name.as_str()) {
            return true;
        }
        is_sensitive_name(&name)
    })
}

/// File-name deny patterns: `.env`, `.env.*`, `*.pem`, `*.key`, `*.p12`,
/// `*.pfx`, `id_rsa*`, `id_ed25519*`, `*.kdbx`, `*.token`, `*secret*`,
/// `credentials*`.
fn is_sensitive_name(name: &str) -> bool {
    if name == ".env" || name.starts_with(".env.") {
        return true;
    }
    for ext in [".pem", ".key", ".p12", ".pfx", ".kdbx", ".token"] {
        if name.ends_with(ext) {
            return true;
        }
    }
    if name.starts_with("id_rsa") || name.starts_with("id_ed25519") {
        return true;
    }
    if name.contains("secret") || name.starts_with("credentials") {
        return true;
    }
    false
}

/// Resolve `path` to a canonical absolute path that is guaranteed to live
/// inside one of `roots` (which must already be expanded and canonicalized)
/// and to not be sensitive.
///
/// Rejects: empty root lists, missing paths, traversal/symlink escapes, and
/// sensitive names (checked on both the requested and the resolved path).
pub fn resolve_within_roots(path: &Path, roots: &[PathBuf]) -> Result<PathBuf> {
    if roots.is_empty() {
        return Err(KeyAiError::Tool(
            "no allowed roots configured; set tools.file_search.roots".to_string(),
        ));
    }
    if is_sensitive(path) {
        return Err(KeyAiError::Tool(format!(
            "'{}' matches a sensitive-path pattern and cannot be accessed",
            path.display()
        )));
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| KeyAiError::Tool(format!("cannot access '{}': {e}", path.display())))?;
    if !roots.iter().any(|root| canonical.starts_with(root)) {
        return Err(KeyAiError::Tool(format!(
            "'{}' is outside the allowed roots",
            path.display()
        )));
    }
    if is_sensitive(&canonical) {
        return Err(KeyAiError::Tool(format!(
            "'{}' resolves to a sensitive path and cannot be accessed",
            path.display()
        )));
    }
    Ok(canonical)
}

/// Validate a URL for `web_fetch`: http/https only, and neither the host nor
/// any IP it resolves to may be loopback/private/link-local/unique-local.
/// Pure policy + DNS resolution; no HTTP is performed.
pub fn validate_fetch_url(raw: &str) -> Result<()> {
    let url = parse_fetch_url(raw)?;
    resolve_fetch_target(&url).map(|_| ())
}

/// Parse a fetch URL, enforcing the http/https scheme and a present host.
pub fn parse_fetch_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw)
        .map_err(|e| KeyAiError::Tool(format!("web_fetch: invalid URL '{raw}': {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(KeyAiError::Tool(format!(
            "web_fetch: only http/https URLs can be fetched (got '{}')",
            url.scheme()
        )));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(KeyAiError::Tool(format!(
            "web_fetch: URL '{raw}' has no host"
        )));
    }
    Ok(url)
}

/// Apply the SSRF host policy to `url` and return the vetted socket addresses
/// (the resolved IPs, or the literal IP itself). Callers can pin these on the
/// HTTP client so the connection uses exactly the addresses that were
/// checked. Fails closed: unresolvable hosts are rejected.
pub fn resolve_fetch_target(url: &Url) -> Result<Vec<SocketAddr>> {
    check_with_resolver(url, &|host, port| {
        (host, port)
            .to_socket_addrs()
            .map(|iter| iter.collect::<Vec<_>>())
    })
}

/// Whether an IP is in a range that must never be fetched: loopback,
/// private (RFC 1918), link-local, unique-local (IPv6), unspecified,
/// broadcast, or an IPv4-mapped IPv6 address wrapping any of those.
fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()          // 127.0.0.0/8
                || v4.is_private()    // 10/8, 172.16/12, 192.168/16
                || v4.is_link_local() // 169.254.0.0/16
                || v4.is_unspecified() // 0.0.0.0
                || v4.is_broadcast()
                || v4.octets()[0] == 0 // 0.0.0.0/8 "this network"
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_is_blocked(IpAddr::V4(v4));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback() // ::1
                || v6.is_unspecified() // ::
                || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 unique-local
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
        }
    }
}

/// Policy core with an injectable resolver so it is unit-testable offline.
fn check_with_resolver(
    url: &Url,
    resolve: &dyn Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>>,
) -> Result<Vec<SocketAddr>> {
    let host = url
        .host_str()
        .ok_or_else(|| KeyAiError::Tool(format!("web_fetch: URL '{url}' has no host")))?
        .to_ascii_lowercase();
    // url keeps IPv6 literals bracketed; strip them for parsing.
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare == "localhost" || bare.ends_with(".localhost") {
        return Err(KeyAiError::Tool(format!(
            "web_fetch: '{host}' is a loopback host and cannot be fetched"
        )));
    }
    let port = url.port_or_known_default().unwrap_or(443);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if ip_is_blocked(ip) {
            return Err(KeyAiError::Tool(format!(
                "web_fetch: '{host}' is a private/loopback address and cannot be fetched"
            )));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs = resolve(&host, port).map_err(|e| {
        KeyAiError::Tool(format!("web_fetch: could not resolve host '{host}': {e}"))
    })?;
    if addrs.is_empty() {
        return Err(KeyAiError::Tool(format!(
            "web_fetch: host '{host}' resolved to no addresses"
        )));
    }
    for addr in &addrs {
        if ip_is_blocked(addr.ip()) {
            return Err(KeyAiError::Tool(format!(
                "web_fetch: '{host}' resolves to a private/loopback address ({}) and cannot be \
                 fetched",
                addr.ip()
            )));
        }
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_files_are_denied() {
        for name in [
            ".env",
            ".env.local",
            ".env.production",
            "server.pem",
            "private.key",
            "cert.p12",
            "cert.pfx",
            "id_rsa",
            "id_rsa.pub",
            "id_ed25519",
            "id_ed25519.pub",
            "vault.kdbx",
            "api.token",
            "my_secret.txt",
            "SECRET_NOTES.md",
            "credentials",
            "credentials.json",
        ] {
            assert!(
                is_sensitive(Path::new("/home/user/projects").join(name).as_path()),
                "should deny: {name}"
            );
        }
    }

    #[test]
    fn sensitive_dirs_are_denied_at_any_depth() {
        for path in [
            "/home/user/.ssh/config",
            "/home/user/.gnupg/pubring.kbx",
            "/home/user/.aws/config",
            "/proj/.git/config",
            "/proj/node_modules/left-pad/index.js",
            "/proj/sub/.ssh/id_rsa",
        ] {
            assert!(is_sensitive(Path::new(path)), "should deny: {path}");
        }
    }

    #[test]
    fn ordinary_paths_are_allowed() {
        for path in [
            "/home/user/projects/main.rs",
            "/home/user/Documents/notes.txt",
            "/proj/src/environment.rs",
            "/proj/monkey.txt",
            "/proj/.envrc", // not .env nor .env.*
        ] {
            assert!(!is_sensitive(Path::new(path)), "should allow: {path}");
        }
    }

    #[test]
    fn resolve_accepts_file_inside_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let file = root.join("notes.txt");
        std::fs::write(&file, "hello").unwrap();
        let resolved = resolve_within_roots(&file, std::slice::from_ref(&root)).unwrap();
        assert_eq!(resolved, file.canonicalize().unwrap());
    }

    #[test]
    fn resolve_rejects_outside_traversal_symlink_and_sensitive() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let root = root.canonicalize().unwrap();
        let secret_outside = outside.join("data.txt");
        std::fs::write(&secret_outside, "x").unwrap();

        // Plain outside path.
        assert!(resolve_within_roots(&secret_outside, std::slice::from_ref(&root)).is_err());
        // Traversal via `..`.
        let traversal = root.join("..").join("outside").join("data.txt");
        assert!(resolve_within_roots(&traversal, std::slice::from_ref(&root)).is_err());
        // Symlink inside the root pointing outside.
        let link = root.join("link.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret_outside, &link).unwrap();
        #[cfg(unix)]
        assert!(resolve_within_roots(&link, std::slice::from_ref(&root)).is_err());
        // Sensitive file inside the root.
        let env_file = root.join(".env");
        std::fs::write(&env_file, "KEY=x").unwrap();
        assert!(resolve_within_roots(&env_file, std::slice::from_ref(&root)).is_err());
        // Missing path.
        assert!(resolve_within_roots(&root.join("nope.txt"), std::slice::from_ref(&root)).is_err());
        // No roots configured.
        assert!(resolve_within_roots(&env_file, &[]).is_err());
    }

    // ---- SSRF guard (web_fetch) ----

    #[test]
    fn fetch_guard_rejects_non_http_schemes_and_garbage() {
        for raw in [
            "file:///etc/passwd",
            "ftp://example.com/x",
            "data:text/html,hi",
            "javascript:alert(1)",
            "gopher://example.com/",
            "not a url",
            "",
            "http:///no-host",
        ] {
            assert!(validate_fetch_url(raw).is_err(), "should reject: {raw}");
        }
    }

    #[test]
    fn fetch_guard_rejects_loopback_and_private_ip_literals() {
        for raw in [
            "http://localhost/x",
            "http://LOCALHOST:8080/",
            "http://foo.localhost/",
            "http://127.0.0.1/",
            "http://127.5.5.5:9000/",
            "http://10.0.0.1/",
            "http://10.255.255.255/",
            "http://172.16.0.1/",
            "http://172.31.255.254/",
            "http://192.168.1.20/",
            "http://169.254.169.254/latest/meta-data/", // cloud metadata
            "http://0.0.0.0/",
            "http://0.1.2.3/",
            "http://255.255.255.255/",
            "http://[::1]/",
            "http://[::1]:8080/",
            "http://[::]/",
            "http://[fc00::1]/",
            "http://[fd12:3456::1]/",
            "http://[fe80::1]/",
            "http://[::ffff:127.0.0.1]/", // IPv4-mapped loopback
            "http://[::ffff:10.0.0.1]/",
        ] {
            assert!(validate_fetch_url(raw).is_err(), "should reject: {raw}");
        }
    }

    #[test]
    fn fetch_guard_accepts_public_ip_literals_without_dns() {
        for raw in [
            "https://8.8.8.8/",
            "http://93.184.216.34/page",
            "https://1.1.1.1:443/",
            "https://[2606:4700:4700::1111]/",
        ] {
            validate_fetch_url(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
        }
        // The vetted addresses carry the URL's port (or the scheme default).
        let url = Url::parse("https://8.8.8.8:8443/x").unwrap();
        let addrs = resolve_fetch_target(&url).unwrap();
        assert_eq!(addrs, vec!["8.8.8.8:8443".parse().unwrap()]);
        let url = Url::parse("http://1.1.1.1/").unwrap();
        assert_eq!(
            resolve_fetch_target(&url).unwrap(),
            vec!["1.1.1.1:80".parse().unwrap()]
        );
    }

    #[test]
    fn fetch_guard_rejects_localhost_via_real_resolver() {
        // localhost resolves through /etc/hosts — no network needed.
        assert!(validate_fetch_url("http://localhost:8080/admin").is_err());
    }

    /// Offline resolver-injection tests: public names pass, names resolving
    /// to internal space fail (DNS-rebinding mitigation), and resolution
    /// failures fail closed.
    #[test]
    fn fetch_guard_checks_resolved_ips_with_injected_resolver() {
        let public: Vec<SocketAddr> = vec!["93.184.216.34:443".parse().unwrap()];
        let url = Url::parse("https://example.com/page").unwrap();

        let ok = check_with_resolver(&url, &|host, port| {
            assert_eq!((host, port), ("example.com", 443));
            Ok(public.clone())
        })
        .unwrap();
        assert_eq!(ok, public);

        // A public-looking name that resolves to internal space is rejected.
        for internal in [
            "127.0.0.1:443",
            "10.1.2.3:443",
            "192.168.0.9:443",
            "[::1]:443",
        ] {
            let addr: SocketAddr = internal.parse().unwrap();
            let err = check_with_resolver(&url, &|_, _| Ok(vec![addr])).unwrap_err();
            assert!(err.to_string().contains("resolves to"), "{err}");
        }
        // Mixed answers: one bad IP poisons the whole name.
        let mixed = vec![public[0], "169.254.1.1:443".parse().unwrap()];
        assert!(check_with_resolver(&url, &|_, _| Ok(mixed.clone())).is_err());
        // Resolution failure and empty answers fail closed.
        assert!(check_with_resolver(&url, &|_, _| {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "nx"))
        })
        .is_err());
        assert!(check_with_resolver(&url, &|_, _| Ok(vec![])).is_err());
    }
}
