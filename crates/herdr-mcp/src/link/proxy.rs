//! Outbound proxy discovery and tunneling (HTTP CONNECT and SOCKS5) for Link WSS.
//!
//! Link reads proxy settings from explicit env vars and, on macOS, system proxy
//! configuration. When no proxy is configured, callers connect directly. A
//! macOS PAC configuration is detected but deliberately never evaluated: Link
//! does not fetch or execute PAC scripts and falls back to a direct connection
//! when only a PAC is configured.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
#[cfg(all(target_os = "macos", not(test)))]
use std::process::Command;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::{Host, Url};

pub const ENV_HERDR_LINK_PROXY: &str = "HERDR_LINK_PROXY";
const ENV_HTTPS_PROXY: &str = "HTTPS_PROXY";
const ENV_HTTPS_PROXY_LOWER: &str = "https_proxy";
const ENV_HTTP_PROXY: &str = "HTTP_PROXY";
const ENV_HTTP_PROXY_LOWER: &str = "http_proxy";
const ENV_ALL_PROXY: &str = "ALL_PROXY";
const ENV_ALL_PROXY_LOWER: &str = "all_proxy";
const ENV_NO_PROXY: &str = "NO_PROXY";
const ENV_NO_PROXY_LOWER: &str = "no_proxy";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_RESPONSE_BUDGET: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxySource {
    HerdrLinkProxy,
    HttpsProxy,
    HttpProxy,
    AllProxy,
    MacosSystemHttps,
    MacosSystemHttp,
    MacosSystemSocks,
    WindowsSystemHttps,
    WindowsSystemHttp,
    WindowsSystemSocks,
}

impl ProxySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HerdrLinkProxy => "HERDR_LINK_PROXY",
            Self::HttpsProxy => "HTTPS_PROXY",
            Self::HttpProxy => "HTTP_PROXY",
            Self::AllProxy => "ALL_PROXY",
            Self::MacosSystemHttps => "macos-system-https",
            Self::MacosSystemHttp => "macos-system-http",
            Self::MacosSystemSocks => "macos-system-socks",
            Self::WindowsSystemHttps => "windows-system-https",
            Self::WindowsSystemHttp => "windows-system-http",
            Self::WindowsSystemSocks => "windows-system-socks",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyEnvSnapshot {
    pub herdr_link_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub https_proxy_lower: Option<String>,
    pub http_proxy: Option<String>,
    pub http_proxy_lower: Option<String>,
    pub all_proxy: Option<String>,
    pub all_proxy_lower: Option<String>,
    pub no_proxy: Option<String>,
    pub no_proxy_lower: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsProxyRegistrySnapshot {
    pub proxy_enable: bool,
    pub proxy_server: Option<String>,
    pub proxy_override: Option<String>,
    pub auto_config_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BypassRuleOrigin {
    NoProxy,
    SystemOverride,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BypassPattern {
    Any,
    Ipv4Cidr { network: u32, prefix: u8 },
    Ipv6Cidr { network: u128, prefix: u8 },
    Ip(IpAddr),
    DomainExact(String),
    DomainSuffix(String),
    Glob(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BypassRule {
    scheme: Option<String>,
    port: Option<u16>,
    pattern: BypassPattern,
}

impl BypassRule {
    fn parse(raw: &str, origin: BypassRuleOrigin) -> Option<Self> {
        let mut s = raw.trim();
        if s.is_empty() {
            return None;
        }

        let mut scheme = None;
        if let Some(rest) = strip_ascii_prefix_ignore_case(s, "https://") {
            scheme = Some("https".to_owned());
            s = rest;
        } else if let Some(rest) = strip_ascii_prefix_ignore_case(s, "http://") {
            scheme = Some("http".to_owned());
            s = rest;
        }
        // Drop any trailing path/slash if a user wrote `http://intranet/`.
        if let Some(idx) = s.find('/') {
            // Only strip trailing slash if it isn't a CIDR prefix like `10.0.0.0/8`.
            let after = &s[idx + 1..];
            if after.is_empty() || after.parse::<u8>().is_err() {
                s = &s[..idx];
            }
        }
        let s = s.trim();
        if s.is_empty() {
            return None;
        }

        if s == "*" {
            return Some(Self {
                scheme,
                port: None,
                pattern: BypassPattern::Any,
            });
        }

        // CIDR rules (including macOS shorthand like `169.254/16` or `10/8`).
        if let Some((addr_part, prefix_part)) = s.split_once('/')
            && let Ok(prefix) = prefix_part.trim().parse::<u8>()
        {
            if let Some(network) = parse_ipv4_cidr_base(addr_part.trim())
                && prefix <= 32
            {
                return Some(Self {
                    scheme,
                    port: None,
                    pattern: BypassPattern::Ipv4Cidr { network, prefix },
                });
            }
            let addr_trimmed = addr_part
                .trim()
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .unwrap_or(addr_part.trim());
            if let Ok(v6) = addr_trimmed.parse::<Ipv6Addr>()
                && prefix <= 128
            {
                return Some(Self {
                    scheme,
                    port: None,
                    pattern: BypassPattern::Ipv6Cidr {
                        network: u128::from(v6),
                        prefix,
                    },
                });
            }
        }

        let (host_raw, port) = split_host_and_optional_port(s)?;
        let host = host_raw.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }

        let pattern = if host.contains('*') {
            BypassPattern::Glob(host)
        } else if let Ok(ip) = host.parse::<IpAddr>() {
            BypassPattern::Ip(ip)
        } else if let Some(suffix) = host.strip_prefix('.') {
            if suffix.is_empty() {
                return None;
            }
            BypassPattern::DomainSuffix(suffix.to_owned())
        } else if origin == BypassRuleOrigin::NoProxy {
            BypassPattern::DomainSuffix(host)
        } else {
            BypassPattern::DomainExact(host)
        };

        Some(Self {
            scheme,
            port,
            pattern,
        })
    }

    fn matches(&self, target: &Url) -> bool {
        if let Some(expected_scheme) = self.scheme.as_deref()
            && !target.scheme().eq_ignore_ascii_case(expected_scheme)
        {
            return false;
        }
        if let Some(expected_port) = self.port
            && target.port_or_known_default() != Some(expected_port)
        {
            return false;
        }
        let Some(host) = target.host() else {
            return false;
        };
        match host {
            Host::Domain(domain) => {
                let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
                self.matches_host_str(&normalized, None)
            }
            Host::Ipv4(v4) => self.matches_host_str(&v4.to_string(), Some(IpAddr::V4(v4))),
            Host::Ipv6(v6) => {
                let v6_str = v6.to_string();
                if self.matches_host_str(&v6_str, Some(IpAddr::V6(v6))) {
                    return true;
                }
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return self.matches_host_str(&v4.to_string(), Some(IpAddr::V4(v4)));
                }
                false
            }
        }
    }

    fn matches_host_str(&self, host_lower: &str, ip: Option<IpAddr>) -> bool {
        match &self.pattern {
            BypassPattern::Any => true,
            BypassPattern::Ipv4Cidr { network, prefix } => {
                let Some(IpAddr::V4(v4)) = ip else {
                    return false;
                };
                ipv4_matches_cidr(v4, *network, *prefix)
            }
            BypassPattern::Ipv6Cidr { network, prefix } => {
                let Some(IpAddr::V6(v6)) = ip else {
                    return false;
                };
                ipv6_matches_cidr(v6, *network, *prefix)
            }
            BypassPattern::Ip(expected) => ip.is_some_and(|actual| actual == *expected),
            BypassPattern::DomainExact(expected) => host_lower == expected,
            BypassPattern::DomainSuffix(suffix) => {
                host_lower == suffix
                    || (host_lower.len() > suffix.len()
                        && host_lower.ends_with(suffix.as_str())
                        && host_lower.as_bytes()[host_lower.len() - suffix.len() - 1] == b'.')
            }
            BypassPattern::Glob(glob) => glob_matches_ascii_ci(glob, host_lower),
        }
    }
}

fn strip_ascii_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() >= prefix.len() && input[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

fn split_host_and_optional_port(input: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = input.strip_prefix('[') {
        let close = rest.find(']')?;
        let inside = &rest[..close];
        let after = rest[close + 1..].trim();
        if after.is_empty() {
            return Some((inside.to_owned(), None));
        }
        let port_str = after.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok()?;
        return Some((inside.to_owned(), Some(port)));
    }
    let colon_count = input.bytes().filter(|&b| b == b':').count();
    if colon_count == 1
        && let Some((host, port_str)) = input.split_once(':')
    {
        if let Ok(port) = port_str.parse::<u16>() {
            return Some((host.to_owned(), Some(port)));
        }
        return None;
    }
    // `colon_count == 0` (domain/IPv4/glob) or `colon_count >= 2` (bare IPv6 / IPv6 glob).
    Some((input.to_owned(), None))
}

fn parse_ipv4_cidr_base(input: &str) -> Option<u32> {
    if let Ok(v4) = input.parse::<Ipv4Addr>() {
        return Some(u32::from(v4));
    }
    // Support macOS `scutil` shorthand like `169.254` or `10`.
    let parts: Vec<&str> = input.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut octets = [0_u8; 4];
    for (idx, part) in parts.iter().enumerate() {
        octets[idx] = part.parse::<u8>().ok()?;
    }
    Some(u32::from_be_bytes(octets))
}

fn ipv4_matches_cidr(addr: Ipv4Addr, network: u32, prefix: u8) -> bool {
    if prefix == 0 {
        return true;
    }
    let mask = u32::MAX.checked_shl(u32::from(32 - prefix)).unwrap_or(0);
    (u32::from(addr) & mask) == (network & mask)
}

fn ipv6_matches_cidr(addr: Ipv6Addr, network: u128, prefix: u8) -> bool {
    if prefix == 0 {
        return true;
    }
    let mask = u128::MAX.checked_shl(u32::from(128 - prefix)).unwrap_or(0);
    (u128::from(addr) & mask) == (network & mask)
}

fn glob_matches_ascii_ci(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0_usize, 0_usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0_usize;

    while ti < t.len() {
        if pi < p.len() && p[pi].eq_ignore_ascii_case(&t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(star) = star_idx {
            pi = star + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemProxySnapshot {
    pub https: Option<ResolvedProxy>,
    pub http: Option<ResolvedProxy>,
    pub socks: Option<ResolvedProxy>,
    pub bypass_rules: Vec<BypassRule>,
    pub exclude_simple_hostnames: bool,
    pub pac_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct OutboundProxyConfig {
    herdr_link_proxy: Option<String>,
    https_proxy: Option<String>,
    http_proxy: Option<String>,
    all_proxy: Option<String>,
    no_proxy_rules: Vec<BypassRule>,
    system: SystemProxySnapshot,
}

impl OutboundProxyConfig {
    pub fn discover() -> Self {
        let env = read_proxy_env_snapshot();
        let system = os_system_proxy_snapshot();
        Self::from_inputs(&env, &system)
    }

    pub fn from_inputs(env: &ProxyEnvSnapshot, system: &SystemProxySnapshot) -> Self {
        let herdr_link_proxy = env
            .herdr_link_proxy
            .as_deref()
            .and_then(|v| normalize_proxy_url(v, ProxySource::HerdrLinkProxy).ok())
            .map(|p| p.url);
        let https_proxy = first_valid_proxy_url(
            [
                (ProxySource::HttpsProxy, env.https_proxy.as_deref()),
                (ProxySource::HttpsProxy, env.https_proxy_lower.as_deref()),
            ]
            .into_iter(),
        );
        let http_proxy = first_valid_proxy_url(
            [
                (ProxySource::HttpProxy, env.http_proxy.as_deref()),
                (ProxySource::HttpProxy, env.http_proxy_lower.as_deref()),
            ]
            .into_iter(),
        );
        let all_proxy = first_valid_proxy_url(
            [
                (ProxySource::AllProxy, env.all_proxy.as_deref()),
                (ProxySource::AllProxy, env.all_proxy_lower.as_deref()),
            ]
            .into_iter(),
        );
        let mut no_proxy_rules = Vec::new();
        for raw in [env.no_proxy.as_deref(), env.no_proxy_lower.as_deref()]
            .into_iter()
            .flatten()
        {
            for token in raw.split(',') {
                if let Some(rule) = BypassRule::parse(token, BypassRuleOrigin::NoProxy) {
                    no_proxy_rules.push(rule);
                }
            }
        }
        Self {
            herdr_link_proxy,
            https_proxy,
            http_proxy,
            all_proxy,
            no_proxy_rules,
            system: system.clone(),
        }
    }

    pub fn is_direct_only(&self) -> bool {
        self.herdr_link_proxy.is_none()
            && self.https_proxy.is_none()
            && self.http_proxy.is_none()
            && self.all_proxy.is_none()
            && self.system.https.is_none()
            && self.system.http.is_none()
            && self.system.socks.is_none()
    }

    pub fn proxy_for_url(&self, target: &Url) -> Option<String> {
        if is_loopback_url(target) {
            return None;
        }
        if self.no_proxy_rules.iter().any(|rule| rule.matches(target)) {
            return None;
        }

        let is_https = matches!(target.scheme(), "https" | "wss");
        let is_http = matches!(target.scheme(), "http" | "ws");
        if !is_https && !is_http {
            return None;
        }

        if let Some(proxy) = self.herdr_link_proxy.as_ref() {
            return Some(proxy.clone());
        }
        if is_https && let Some(proxy) = self.https_proxy.as_ref() {
            return Some(proxy.clone());
        }
        if is_http && let Some(proxy) = self.http_proxy.as_ref() {
            return Some(proxy.clone());
        }
        if let Some(proxy) = self.all_proxy.as_ref() {
            return Some(proxy.clone());
        }

        if self.matches_system_bypass(target) {
            return None;
        }

        if is_https {
            self.system
                .https
                .as_ref()
                .or(self.system.socks.as_ref())
                .map(|p| p.url.clone())
        } else {
            self.system
                .http
                .as_ref()
                .or(self.system.socks.as_ref())
                .map(|p| p.url.clone())
        }
    }

    fn matches_system_bypass(&self, target: &Url) -> bool {
        if self.system.exclude_simple_hostnames
            && let Some(Host::Domain(domain)) = target.host()
            && !domain.trim_end_matches('.').contains('.')
        {
            return true;
        }
        self.system
            .bypass_rules
            .iter()
            .any(|rule| rule.matches(target))
    }
}

fn first_valid_proxy_url<'a>(
    candidates: impl Iterator<Item = (ProxySource, Option<&'a str>)>,
) -> Option<String> {
    for (source, value) in candidates {
        let Some(value) = value else {
            continue;
        };
        if let Ok(proxy) = normalize_proxy_url(value, source) {
            return Some(proxy.url);
        }
    }
    None
}

pub fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(v4)) => v4.is_loopback(),
        Some(Host::Ipv6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Some(Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            normalized == "localhost" || normalized.ends_with(".localhost")
        }
        None => false,
    }
}

pub fn apply_blocking_outbound_proxy(
    builder: reqwest::blocking::ClientBuilder,
) -> reqwest::blocking::ClientBuilder {
    apply_blocking_outbound_proxy_with_config(builder, OutboundProxyConfig::discover())
}

pub fn apply_blocking_outbound_proxy_with_config(
    builder: reqwest::blocking::ClientBuilder,
    config: OutboundProxyConfig,
) -> reqwest::blocking::ClientBuilder {
    let builder = builder.no_proxy();
    if config.is_direct_only() {
        return builder;
    }
    builder.proxy(reqwest::Proxy::custom(move |url| config.proxy_for_url(url)))
}

pub fn apply_async_outbound_proxy(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    apply_async_outbound_proxy_with_config(builder, OutboundProxyConfig::discover())
}

pub fn apply_async_outbound_proxy_with_config(
    builder: reqwest::ClientBuilder,
    config: OutboundProxyConfig,
) -> reqwest::ClientBuilder {
    let builder = builder.no_proxy();
    if config.is_direct_only() {
        return builder;
    }
    builder.proxy(reqwest::Proxy::custom(move |url| config.proxy_for_url(url)))
}

fn sanitize_pac_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parsed = Url::parse(trimmed).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
    }
    Some(parsed.to_string())
}

fn normalize_windows_socks_proxy(raw: &str) -> Option<ResolvedProxy> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") {
        let proxy = normalize_proxy_url(trimmed, ProxySource::WindowsSystemSocks).ok()?;
        let mut parsed = Url::parse(&proxy.url).ok()?;
        if !matches!(parsed.scheme(), "socks5" | "socks5h") {
            return None;
        }
        if parsed.port().is_none() {
            let _ = parsed.set_port(Some(1080));
        }
        return Some(ResolvedProxy {
            url: parsed.to_string(),
            source: ProxySource::WindowsSystemSocks,
        });
    }
    let candidate = if trimmed.parse::<Ipv6Addr>().is_ok() {
        format!("[{trimmed}]")
    } else {
        trimmed.to_owned()
    };
    let mut parsed = Url::parse(&format!("socks5h://{candidate}")).ok()?;
    parsed.host_str().filter(|h| !h.is_empty())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.port().is_none() {
        let _ = parsed.set_port(Some(1080));
    }
    Some(ResolvedProxy {
        url: parsed.to_string(),
        source: ProxySource::WindowsSystemSocks,
    })
}

pub fn parse_windows_registry_proxy(
    snapshot: &WindowsProxyRegistrySnapshot,
) -> SystemProxySnapshot {
    let pac_url = snapshot
        .auto_config_url
        .as_deref()
        .and_then(sanitize_pac_url);
    if !snapshot.proxy_enable {
        return SystemProxySnapshot {
            pac_url,
            ..Default::default()
        };
    }

    let mut result = SystemProxySnapshot {
        pac_url,
        ..Default::default()
    };

    if let Some(raw_server) = snapshot.proxy_server.as_deref() {
        let entries: Vec<&str> = raw_server
            .split(';')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .collect();
        let is_per_scheme = entries.iter().any(|entry| entry.contains('='));
        if is_per_scheme {
            for entry in entries {
                let Some((scheme_raw, value_raw)) = entry.split_once('=') else {
                    continue;
                };
                let scheme = scheme_raw.trim().to_ascii_lowercase();
                let value = value_raw.trim();
                if value.is_empty() {
                    continue;
                }
                match scheme.as_str() {
                    "https" => {
                        if result.https.is_none() {
                            result.https =
                                normalize_proxy_url(value, ProxySource::WindowsSystemHttps).ok();
                        }
                    }
                    "http" => {
                        if result.http.is_none() {
                            result.http =
                                normalize_proxy_url(value, ProxySource::WindowsSystemHttp).ok();
                        }
                    }
                    "socks" | "socks5" | "socks5h" if result.socks.is_none() => {
                        result.socks = normalize_windows_socks_proxy(value);
                    }
                    _ => {}
                }
            }
        } else if let Some(first) = entries.first()
            && let Ok(proxy) = normalize_proxy_url(first, ProxySource::WindowsSystemHttp)
        {
            let is_socks = proxy_is_socks(&proxy);
            if is_socks {
                result.socks = Some(ResolvedProxy {
                    url: proxy.url,
                    source: ProxySource::WindowsSystemSocks,
                });
            } else {
                result.https = Some(ResolvedProxy {
                    url: proxy.url.clone(),
                    source: ProxySource::WindowsSystemHttps,
                });
                result.http = Some(ResolvedProxy {
                    url: proxy.url,
                    source: ProxySource::WindowsSystemHttp,
                });
            }
        }
    }

    if let Some(raw_override) = snapshot.proxy_override.as_deref() {
        for token in raw_override
            .split(';')
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            if token.eq_ignore_ascii_case("<local>") {
                result.exclude_simple_hostnames = true;
            } else if let Some(rule) = BypassRule::parse(token, BypassRuleOrigin::SystemOverride) {
                result.bypass_rules.push(rule);
            }
        }
    }

    result
}

pub fn parse_macos_scutil_proxy(text: &str) -> SystemProxySnapshot {
    let mut top_kv: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut exceptions_entries: Vec<String> = Vec::new();
    let mut depth: usize = 0;
    let mut root_depth: Option<usize> = None;
    let mut exceptions_depth: Option<usize> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let opens = line.bytes().filter(|&b| b == b'{').count();
        let closes = line.bytes().filter(|&b| b == b'}').count();

        // Check closing braces before processing content on `}` lines.
        if line == "}" {
            depth = depth.saturating_sub(1);
            if exceptions_depth.is_some_and(|ed| depth < ed) {
                exceptions_depth = None;
            }
            continue;
        }

        if root_depth.is_none() {
            root_depth = Some(if line.ends_with('{') { 1 } else { 0 });
        }

        if exceptions_depth == Some(depth) {
            if let Some((_, val)) = line.split_once(" : ") {
                let entry = val.trim();
                if !entry.is_empty() {
                    exceptions_entries.push(entry.to_owned());
                }
            }
        } else if Some(depth) == root_depth
            && let Some((key_raw, val_raw)) = line.split_once(" : ")
        {
            let key = key_raw.trim();
            let val = val_raw.trim();
            if key == "ExceptionsList" && val.contains("<array>") && line.ends_with('{') {
                exceptions_depth = Some(depth + opens.saturating_sub(closes));
            } else if !line.ends_with('{') {
                top_kv.insert(key.to_owned(), val.to_owned());
            }
        }

        depth = depth.saturating_add(opens).saturating_sub(closes);
        if exceptions_depth.is_some_and(|ed| depth < ed) {
            exceptions_depth = None;
        }
    }

    let flag = |key: &str| {
        top_kv
            .get(key)
            .and_then(|v| v.parse::<u16>().ok())
            .is_some_and(|v| v != 0)
    };
    let port = |key: &str, default: u16| {
        top_kv
            .get(key)
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(default)
    };

    let mut result = SystemProxySnapshot::default();
    if flag("HTTPSEnable")
        && let Some(host) = top_kv.get("HTTPSProxy").filter(|h| !h.is_empty())
    {
        let host_fmt = if host.parse::<Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host.clone()
        };
        result.https = normalize_proxy_url(
            &format!("http://{host_fmt}:{}", port("HTTPSPort", 8080)),
            ProxySource::MacosSystemHttps,
        )
        .ok();
    }
    if flag("HTTPEnable")
        && let Some(host) = top_kv.get("HTTPProxy").filter(|h| !h.is_empty())
    {
        let host_fmt = if host.parse::<Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host.clone()
        };
        result.http = normalize_proxy_url(
            &format!("http://{host_fmt}:{}", port("HTTPPort", 8080)),
            ProxySource::MacosSystemHttp,
        )
        .ok();
    }
    if flag("SOCKSEnable")
        && let Some(host) = top_kv.get("SOCKSProxy").filter(|h| !h.is_empty())
    {
        let host_fmt = if host.parse::<Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host.clone()
        };
        result.socks = normalize_proxy_url(
            &format!("socks5h://{host_fmt}:{}", port("SOCKSPort", 1080)),
            ProxySource::MacosSystemSocks,
        )
        .ok();
    }
    result.exclude_simple_hostnames = flag("ExcludeSimpleHostnames");
    for entry in exceptions_entries {
        if let Some(rule) = BypassRule::parse(&entry, BypassRuleOrigin::SystemOverride) {
            result.bypass_rules.push(rule);
        }
    }
    if flag("ProxyAutoConfigEnable")
        && let Some(raw_pac) = top_kv.get("ProxyAutoConfigURLString")
    {
        result.pac_url = sanitize_pac_url(raw_pac);
    }

    result
}

pub fn resolve_link_proxy_detailed_from_inputs(
    env: &ProxyEnvSnapshot,
    system: &SystemProxySnapshot,
) -> LinkProxyResolution {
    for (source, value) in env_candidates_from_snapshot(env) {
        if let Ok(proxy) = normalize_proxy_url(value, source) {
            return LinkProxyResolution::Proxy(proxy);
        }
    }
    if let Some(proxy) = system
        .https
        .clone()
        .or_else(|| system.http.clone())
        .or_else(|| system.socks.clone())
    {
        return LinkProxyResolution::Proxy(proxy);
    }
    if let Some(url) = system.pac_url.clone() {
        return LinkProxyResolution::PacDetectedNotEvaluated { url };
    }
    LinkProxyResolution::Direct
}

pub fn resolve_link_socks_proxy_from_inputs(
    env: &ProxyEnvSnapshot,
    system: &SystemProxySnapshot,
) -> Option<ResolvedProxy> {
    for (source, value) in env_candidates_from_snapshot(env) {
        let Ok(proxy) = normalize_proxy_url(value, source) else {
            continue;
        };
        if proxy_is_socks(&proxy) {
            return Some(proxy);
        }
    }
    system.socks.clone()
}

fn env_candidates_from_snapshot(env: &ProxyEnvSnapshot) -> Vec<(ProxySource, &str)> {
    [
        (ProxySource::HerdrLinkProxy, env.herdr_link_proxy.as_deref()),
        (ProxySource::HttpsProxy, env.https_proxy.as_deref()),
        (ProxySource::HttpsProxy, env.https_proxy_lower.as_deref()),
        (ProxySource::HttpProxy, env.http_proxy.as_deref()),
        (ProxySource::HttpProxy, env.http_proxy_lower.as_deref()),
        (ProxySource::AllProxy, env.all_proxy.as_deref()),
        (ProxySource::AllProxy, env.all_proxy_lower.as_deref()),
    ]
    .into_iter()
    .filter_map(|(source, value)| value.map(|v| (source, v)))
    .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProxy {
    pub url: String,
    pub source: ProxySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyResolveError {
    InvalidUrl,
    UnsupportedScheme,
    EmptyHost,
}

#[derive(Debug)]
pub enum ProxyTunnelError {
    InvalidProxyUrl,
    UnsupportedProxyScheme,
    InvalidTargetHost,
    ConnectFailed(io::Error),
    ConnectRequestFailed(io::Error),
    ConnectResponseFailed(io::Error),
    ConnectRejected { status: u16, detail: String },
    ConnectResponseTooLarge,
    ConnectResponseMalformed,
    Socks5AuthNotSupported,
    Socks5Rejected { code: u8 },
}

impl std::fmt::Display for ProxyTunnelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidProxyUrl => write!(f, "invalid proxy URL"),
            Self::UnsupportedProxyScheme => write!(f, "unsupported proxy scheme"),
            Self::InvalidTargetHost => write!(f, "invalid tunnel target host"),
            Self::ConnectFailed(error) => write!(f, "proxy connect failed: {error}"),
            Self::ConnectRequestFailed(error) => write!(f, "proxy CONNECT write failed: {error}"),
            Self::ConnectResponseFailed(error) => write!(f, "proxy CONNECT read failed: {error}"),
            Self::ConnectRejected { status, detail } => {
                write!(f, "proxy CONNECT rejected http={status} detail={detail}")
            }
            Self::ConnectResponseTooLarge => write!(f, "proxy CONNECT response too large"),
            Self::ConnectResponseMalformed => write!(f, "proxy CONNECT response malformed"),
            Self::Socks5AuthNotSupported => {
                write!(
                    f,
                    "socks5 proxy requires authentication, which is unsupported"
                )
            }
            Self::Socks5Rejected { code } => {
                write!(
                    f,
                    "socks5 proxy rejected CONNECT code={code} {}",
                    socks5_rep_reason(*code)
                )
            }
        }
    }
}

impl std::error::Error for ProxyTunnelError {}

/// Resolution outcome for Link outbound connections.
///
/// `PacDetectedNotEvaluated` reports a macOS PAC configuration that was seen
/// but deliberately not evaluated: Link never fetches or executes PAC scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkProxyResolution {
    Direct,
    Proxy(ResolvedProxy),
    PacDetectedNotEvaluated { url: String },
}

/// Resolve the effective proxy for outbound `wss://` Link connections.
///
/// Precedence:
/// 1. `HERDR_LINK_PROXY`
/// 2. `https_proxy` / `HTTPS_PROXY`
/// 3. `http_proxy` / `HTTP_PROXY`
/// 4. `all_proxy` / `ALL_PROXY` (HTTP/HTTPS/SOCKS5 schemes)
/// 5. OS system proxy (macOS `scutil --proxy` or Windows Registry `Internet Settings`:
///    HTTPS preferred, then HTTP, then SOCKS)
///
/// When only a PAC is configured, this returns
/// [`LinkProxyResolution::PacDetectedNotEvaluated`] and callers connect
/// directly; a PAC engine is intentionally not implemented.
pub fn resolve_link_proxy_detailed() -> LinkProxyResolution {
    let env = read_proxy_env_snapshot();
    let system = os_system_proxy_snapshot();
    resolve_link_proxy_detailed_from_inputs(&env, &system)
}

/// Backward-compatible view: `Some` only when an explicit proxy resolved.
pub fn resolve_link_proxy() -> Option<ResolvedProxy> {
    match resolve_link_proxy_detailed() {
        LinkProxyResolution::Proxy(proxy) => Some(proxy),
        LinkProxyResolution::Direct | LinkProxyResolution::PacDetectedNotEvaluated { .. } => None,
    }
}

/// Resolve an explicit SOCKS endpoint for callers that must perform trusted
/// local DNS resolution before tunneling. This is a fallback capability only;
/// normal Link proxy precedence remains unchanged.
pub fn resolve_link_socks_proxy() -> Option<ResolvedProxy> {
    let env = read_proxy_env_snapshot();
    let system = os_system_proxy_snapshot();
    resolve_link_socks_proxy_from_inputs(&env, &system)
}

fn proxy_is_socks(proxy: &ResolvedProxy) -> bool {
    Url::parse(&proxy.url)
        .ok()
        .is_some_and(|url| matches!(url.scheme(), "socks5" | "socks5h"))
}

fn read_proxy_env_snapshot() -> ProxyEnvSnapshot {
    #[cfg(test)]
    if !crate::test_env::lock_is_owned_by_current_test() {
        return ProxyEnvSnapshot::default();
    }
    ProxyEnvSnapshot {
        herdr_link_proxy: env_trimmed(ENV_HERDR_LINK_PROXY),
        https_proxy: env_trimmed(ENV_HTTPS_PROXY),
        https_proxy_lower: env_trimmed(ENV_HTTPS_PROXY_LOWER),
        http_proxy: env_trimmed(ENV_HTTP_PROXY),
        http_proxy_lower: env_trimmed(ENV_HTTP_PROXY_LOWER),
        all_proxy: env_trimmed(ENV_ALL_PROXY),
        all_proxy_lower: env_trimmed(ENV_ALL_PROXY_LOWER),
        no_proxy: env_trimmed(ENV_NO_PROXY),
        no_proxy_lower: env_trimmed(ENV_NO_PROXY_LOWER),
    }
}

#[cfg(test)]
fn resolve_link_proxy_from_values(
    candidates: impl IntoIterator<Item = (ProxySource, String)>,
) -> Option<ResolvedProxy> {
    for (source, value) in candidates {
        if let Ok(proxy) = normalize_proxy_url(&value, source) {
            return Some(proxy);
        }
    }
    None
}

pub fn normalize_proxy_url(
    raw: &str,
    source: ProxySource,
) -> Result<ResolvedProxy, ProxyResolveError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProxyResolveError::EmptyHost);
    }

    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };

    let parsed = Url::parse(&with_scheme).map_err(|_| ProxyResolveError::InvalidUrl)?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" && scheme != "socks5" && scheme != "socks5h" {
        return Err(ProxyResolveError::UnsupportedScheme);
    }
    if parsed.host_str().filter(|host| !host.is_empty()).is_none() {
        return Err(ProxyResolveError::EmptyHost);
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err(ProxyResolveError::InvalidUrl);
    }

    Ok(ResolvedProxy {
        url: parsed.to_string(),
        source,
    })
}

fn env_trimmed(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(all(target_os = "macos", not(test)))]
fn os_system_proxy_snapshot() -> SystemProxySnapshot {
    let Ok(output) = Command::new("scutil").arg("--proxy").output() else {
        return SystemProxySnapshot::default();
    };
    if !output.status.success() {
        return SystemProxySnapshot::default();
    }
    parse_macos_scutil_proxy(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(all(target_os = "windows", not(test)))]
fn os_system_proxy_snapshot() -> SystemProxySnapshot {
    read_windows_registry_proxy()
        .map(|snapshot| parse_windows_registry_proxy(&snapshot))
        .unwrap_or_default()
}

#[cfg(any(test, not(any(target_os = "macos", target_os = "windows"))))]
fn os_system_proxy_snapshot() -> SystemProxySnapshot {
    SystemProxySnapshot::default()
}

#[cfg(all(target_os = "windows", not(test)))]
fn read_windows_registry_proxy() -> Option<WindowsProxyRegistrySnapshot> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_DWORD, REG_EXPAND_SZ, REG_SZ, RegCloseKey,
        RegOpenKeyExW, RegQueryValueExW,
    };

    const INTERNET_SETTINGS_SUBKEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    struct OwnedRegKey(HKEY);
    impl Drop for OwnedRegKey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    RegCloseKey(self.0);
                }
            }
        }
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_reg_dword(key: HKEY, name: &str) -> Option<u32> {
        let name_w = wide_z(name);
        let mut value_type = 0_u32;
        let mut buf = [0_u8; 4];
        let mut byte_len = buf.len() as u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                name_w.as_ptr(),
                std::ptr::null(),
                &mut value_type,
                buf.as_mut_ptr(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS || value_type != REG_DWORD || byte_len != 4 {
            return None;
        }
        Some(u32::from_le_bytes(buf))
    }

    fn read_reg_string(key: HKEY, name: &str) -> Option<String> {
        let name_w = wide_z(name);
        let mut value_type = 0_u32;
        let mut byte_len = 0_u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                name_w.as_ptr(),
                std::ptr::null(),
                &mut value_type,
                std::ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS
            || !matches!(value_type, REG_SZ | REG_EXPAND_SZ)
            || byte_len == 0
            || byte_len > 16 * 1024
            || !byte_len.is_multiple_of(2)
        {
            return None;
        }
        let mut data = vec![0_u16; byte_len as usize / 2];
        let mut actual_len = byte_len;
        let status = unsafe {
            RegQueryValueExW(
                key,
                name_w.as_ptr(),
                std::ptr::null(),
                &mut value_type,
                data.as_mut_ptr().cast::<u8>(),
                &mut actual_len,
            )
        };
        if status != ERROR_SUCCESS
            || !matches!(value_type, REG_SZ | REG_EXPAND_SZ)
            || !actual_len.is_multiple_of(2)
            || actual_len as usize > data.len() * 2
        {
            return None;
        }
        data.truncate(actual_len as usize / 2);
        if let Some(nul) = data.iter().position(|&ch| ch == 0) {
            data.truncate(nul);
        }
        let text = String::from_utf16(&data).ok()?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    let subkey = wide_z(INTERNET_SETTINGS_SUBKEY);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND || status != ERROR_SUCCESS {
        return None;
    }
    let key = OwnedRegKey(key);
    Some(WindowsProxyRegistrySnapshot {
        proxy_enable: read_reg_dword(key.0, "ProxyEnable").is_some_and(|v| v != 0),
        proxy_server: read_reg_string(key.0, "ProxyServer"),
        proxy_override: read_reg_string(key.0, "ProxyOverride"),
        auto_config_url: read_reg_string(key.0, "AutoConfigURL"),
    })
}

/// Detect a macOS PAC configuration without evaluating it.
///
/// The PAC URL is returned only as a diagnostic; Link never fetches or
/// executes PAC scripts, so PAC-only configurations fall back to a direct
/// connection.
#[cfg(target_os = "macos")]
pub fn macos_pac_detected() -> Option<String> {
    os_system_proxy_snapshot().pac_url
}

#[cfg(test)]
fn macos_socks_from_scutil(text: &str) -> Option<ResolvedProxy> {
    parse_macos_scutil_proxy(text).socks
}

#[cfg(test)]
fn macos_pac_from_scutil(text: &str) -> Option<String> {
    parse_macos_scutil_proxy(text).pac_url
}

#[cfg(test)]
fn macos_proxy_from_scutil(text: &str, prefer_https: bool) -> Option<ResolvedProxy> {
    let parsed = parse_macos_scutil_proxy(text);
    if prefer_https {
        parsed.https
    } else {
        parsed.http
    }
}

/// Dial `target_host:target_port` through the resolved proxy.
///
/// `socks5`/`socks5h` proxies use the SOCKS5 CONNECT handshake with
/// remote-DNS semantics (the hostname is sent to the proxy unresolved, so
/// `workers.dev` is resolved by the proxy, not by a possibly polluted local
/// resolver). `http`/`https` proxies use the existing HTTP CONNECT path.
pub async fn connect_via_proxy(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, ProxyTunnelError> {
    let proxy = Url::parse(proxy_url).map_err(|_| ProxyTunnelError::InvalidProxyUrl)?;
    match proxy.scheme() {
        "socks5" | "socks5h" => connect_via_socks5_proxy(&proxy, target_host, target_port).await,
        "http" | "https" => connect_via_http_proxy(proxy_url, target_host, target_port).await,
        _ => Err(ProxyTunnelError::UnsupportedProxyScheme),
    }
}

async fn connect_proxy_tcp(
    proxy_host: &str,
    proxy_port: u16,
) -> Result<TcpStream, ProxyTunnelError> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let addrs =
            super::socket_driver::resolve_socket_addrs_off_pool(proxy_host, proxy_port).await?;
        TcpStream::connect(&addrs[..]).await
    })
    .await
    .map_err(|error| {
        ProxyTunnelError::ConnectFailed(io::Error::new(io::ErrorKind::TimedOut, error))
    })?
    .map_err(ProxyTunnelError::ConnectFailed)
}

pub async fn connect_via_http_proxy(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, ProxyTunnelError> {
    let proxy = Url::parse(proxy_url).map_err(|_| ProxyTunnelError::InvalidProxyUrl)?;
    let scheme = proxy.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(ProxyTunnelError::UnsupportedProxyScheme);
    }
    let proxy_host = proxy
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or(ProxyTunnelError::InvalidProxyUrl)?;
    let proxy_port = proxy
        .port()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });

    let mut stream = connect_proxy_tcp(proxy_host, proxy_port).await?;

    let request = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(ProxyTunnelError::ConnectRequestFailed)?;
    stream
        .flush()
        .await
        .map_err(ProxyTunnelError::ConnectRequestFailed)?;

    let mut buffer = vec![0_u8; CONNECT_RESPONSE_BUDGET];
    let mut total = 0_usize;
    loop {
        if total >= buffer.len() {
            return Err(ProxyTunnelError::ConnectResponseTooLarge);
        }
        let read = stream
            .read(&mut buffer[total..])
            .await
            .map_err(ProxyTunnelError::ConnectResponseFailed)?;
        if read == 0 {
            break;
        }
        total += read;
        if buffer[..total]
            .windows(4)
            .any(|window| window == b"\r\n\r\n")
        {
            break;
        }
    }

    let response = String::from_utf8_lossy(&buffer[..total]);
    let status = parse_http_status(&response).ok_or(ProxyTunnelError::ConnectResponseMalformed)?;
    if status != 200 {
        return Err(ProxyTunnelError::ConnectRejected {
            status,
            detail: compact_proxy_detail(&response),
        });
    }
    Ok(stream)
}

const SOCKS5_VERSION: u8 = 0x05;
const SOCKS5_CMD_CONNECT: u8 = 0x01;
const SOCKS5_AUTH_NONE: u8 = 0x00;
const SOCKS5_ATYP_IPV4: u8 = 0x01;
const SOCKS5_ATYP_DOMAIN: u8 = 0x03;
const SOCKS5_ATYP_IPV6: u8 = 0x04;

/// Connect through a SOCKS5 proxy with remote-DNS semantics.
///
/// The target hostname is always sent to the proxy unresolved (ATYP=domain
/// for names, ATYP=1/4 only for IP literals), which matches `socks5h`
/// behavior regardless of whether the configured scheme was `socks5` or
/// `socks5h`. This keeps `workers.dev` resolution at the proxy and away from
/// a locally polluted resolver.
///
/// Only the NO-AUTH method is offered; username/password authentication is
/// deliberately unsupported so proxy credentials can never be sent, stored,
/// or logged.
pub async fn connect_via_socks5_proxy(
    proxy: &Url,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, ProxyTunnelError> {
    let proxy_host = proxy
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or(ProxyTunnelError::InvalidProxyUrl)?;
    let proxy_port = proxy.port().unwrap_or(1080);

    let mut stream = connect_proxy_tcp(proxy_host, proxy_port).await?;

    // Greeting: offer exactly one method, NO-AUTH.
    stream
        .write_all(&[SOCKS5_VERSION, 0x01, SOCKS5_AUTH_NONE])
        .await
        .map_err(ProxyTunnelError::ConnectRequestFailed)?;
    stream
        .flush()
        .await
        .map_err(ProxyTunnelError::ConnectRequestFailed)?;

    let mut method = [0_u8; 2];
    stream
        .read_exact(&mut method)
        .await
        .map_err(ProxyTunnelError::ConnectResponseFailed)?;
    if method[0] != SOCKS5_VERSION {
        return Err(ProxyTunnelError::ConnectResponseMalformed);
    }
    if method[1] != SOCKS5_AUTH_NONE {
        return Err(ProxyTunnelError::Socks5AuthNotSupported);
    }

    let request = socks5_connect_request(target_host, target_port)?;
    stream
        .write_all(&request)
        .await
        .map_err(ProxyTunnelError::ConnectRequestFailed)?;
    stream
        .flush()
        .await
        .map_err(ProxyTunnelError::ConnectRequestFailed)?;

    socks5_read_connect_reply(&mut stream).await?;
    Ok(stream)
}

fn socks5_connect_request(
    target_host: &str,
    target_port: u16,
) -> Result<Vec<u8>, ProxyTunnelError> {
    let mut request = Vec::with_capacity(7 + target_host.len());
    request.push(SOCKS5_VERSION);
    request.push(SOCKS5_CMD_CONNECT);
    request.push(0x00);
    if let Ok(ip) = target_host.parse::<std::net::Ipv4Addr>() {
        request.push(SOCKS5_ATYP_IPV4);
        request.extend_from_slice(&ip.octets());
    } else if let Ok(ip) = target_host.parse::<std::net::Ipv6Addr>() {
        request.push(SOCKS5_ATYP_IPV6);
        request.extend_from_slice(&ip.octets());
    } else {
        let bytes = target_host.as_bytes();
        if bytes.is_empty() || bytes.len() > 255 {
            return Err(ProxyTunnelError::InvalidTargetHost);
        }
        request.push(SOCKS5_ATYP_DOMAIN);
        request.push(bytes.len() as u8);
        request.extend_from_slice(bytes);
    }
    request.extend_from_slice(&target_port.to_be_bytes());
    Ok(request)
}

async fn socks5_read_connect_reply(stream: &mut TcpStream) -> Result<(), ProxyTunnelError> {
    let mut header = [0_u8; 4];
    stream
        .read_exact(&mut header)
        .await
        .map_err(ProxyTunnelError::ConnectResponseFailed)?;
    if header[0] != SOCKS5_VERSION {
        return Err(ProxyTunnelError::ConnectResponseMalformed);
    }
    if header[1] != 0x00 {
        return Err(ProxyTunnelError::Socks5Rejected { code: header[1] });
    }
    // Consume the bound address and port so the stream is clean for TLS.
    match header[3] {
        SOCKS5_ATYP_IPV4 => {
            let mut rest = [0_u8; 4 + 2];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(ProxyTunnelError::ConnectResponseFailed)?;
        }
        SOCKS5_ATYP_DOMAIN => {
            let mut len = [0_u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(ProxyTunnelError::ConnectResponseFailed)?;
            let mut rest = vec![0_u8; usize::from(len[0]) + 2];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(ProxyTunnelError::ConnectResponseFailed)?;
        }
        SOCKS5_ATYP_IPV6 => {
            let mut rest = [0_u8; 16 + 2];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(ProxyTunnelError::ConnectResponseFailed)?;
        }
        _ => return Err(ProxyTunnelError::ConnectResponseMalformed),
    }
    Ok(())
}

fn socks5_rep_reason(code: u8) -> &'static str {
    match code {
        0x01 => "(general socks server failure)",
        0x02 => "(connection not allowed by ruleset)",
        0x03 => "(network unreachable)",
        0x04 => "(host unreachable)",
        0x05 => "(connection refused)",
        0x06 => "(TTL expired)",
        0x07 => "(command not supported)",
        0x08 => "(address type not supported)",
        _ => "(unknown reply code)",
    }
}

fn parse_http_status(response: &str) -> Option<u16> {
    let line = response.lines().next()?;
    let mut parts = line.split_whitespace();
    let scheme = parts.next()?;
    if scheme != "HTTP/1.0" && scheme != "HTTP/1.1" {
        return None;
    }
    parts.next()?.parse().ok()
}

fn compact_proxy_detail(response: &str) -> String {
    response
        .lines()
        .next()
        .unwrap_or("connect-failed")
        .chars()
        .map(|ch| if ch.is_whitespace() { '-' } else { ch })
        .take(120)
        .collect()
}

pub fn wss_target(url: &str) -> Option<(String, u16)> {
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() != "wss" {
        return None;
    }
    let host = parsed.host_str()?.to_owned();
    let port = parsed.port().unwrap_or(443);
    Some((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_prefers_herdr_link_proxy_socks5_over_standard_env() {
        let resolved = resolve_link_proxy_from_values(vec![
            (
                ProxySource::HerdrLinkProxy,
                "socks5://127.0.0.1:1080".to_owned(),
            ),
            (ProxySource::HttpsProxy, "http://127.0.0.1:7890".to_owned()),
        ])
        .expect("proxy");
        assert_eq!(resolved.source, ProxySource::HerdrLinkProxy);
        assert_eq!(
            resolved.url.trim_end_matches('/'),
            "socks5://127.0.0.1:1080"
        );
    }

    #[test]
    fn https_proxy_wins_over_http_proxy() {
        let resolved = resolve_link_proxy_from_values(vec![
            (ProxySource::HttpsProxy, "http://127.0.0.1:7890".to_owned()),
            (ProxySource::HttpProxy, "http://127.0.0.1:8080".to_owned()),
        ])
        .expect("proxy");
        assert_eq!(resolved.source, ProxySource::HttpsProxy);
        assert_eq!(resolved.url, "http://127.0.0.1:7890/");
    }

    #[test]
    fn normalizes_host_port_without_scheme() {
        let resolved =
            normalize_proxy_url("127.0.0.1:7890", ProxySource::HttpProxy).expect("proxy");
        assert_eq!(resolved.url, "http://127.0.0.1:7890/");
        assert_eq!(resolved.source, ProxySource::HttpProxy);
    }

    #[test]
    fn rejects_unsupported_schemes_and_credential_urls() {
        assert_eq!(
            normalize_proxy_url("socks4://127.0.0.1:1080", ProxySource::AllProxy),
            Err(ProxyResolveError::UnsupportedScheme)
        );
        assert_eq!(
            normalize_proxy_url("ftp://127.0.0.1:21", ProxySource::AllProxy),
            Err(ProxyResolveError::UnsupportedScheme)
        );
        assert_eq!(
            normalize_proxy_url("socks5://user:pass@127.0.0.1:1080", ProxySource::AllProxy),
            Err(ProxyResolveError::InvalidUrl)
        );
        assert_eq!(
            normalize_proxy_url("http://user:pass@127.0.0.1:7890", ProxySource::HttpProxy),
            Err(ProxyResolveError::InvalidUrl)
        );
    }

    #[test]
    fn accepts_socks5_and_socks5h_schemes() {
        let socks5 = normalize_proxy_url("socks5://127.0.0.1:1080", ProxySource::HerdrLinkProxy)
            .expect("socks5 proxy");
        assert_eq!(socks5.url.trim_end_matches('/'), "socks5://127.0.0.1:1080");
        let socks5h = normalize_proxy_url("socks5h://127.0.0.1:1080", ProxySource::AllProxy)
            .expect("socks5h proxy");
        assert_eq!(
            socks5h.url.trim_end_matches('/'),
            "socks5h://127.0.0.1:1080"
        );
        assert_eq!(socks5h.source, ProxySource::AllProxy);
        assert!(proxy_is_socks(&socks5));
        assert!(proxy_is_socks(&socks5h));
        let http = normalize_proxy_url("http://127.0.0.1:7890", ProxySource::HttpProxy)
            .expect("http proxy");
        assert!(!proxy_is_socks(&http));
    }

    #[tokio::test]
    async fn dials_local_mock_socks5_with_remote_dns() {
        for scheme in ["socks5", "socks5h"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut greeting = [0_u8; 3];
                sock.read_exact(&mut greeting).await.unwrap();
                assert_eq!(greeting, [0x05, 0x01, 0x00]);
                sock.write_all(&[0x05, 0x00]).await.unwrap();

                let mut header = [0_u8; 4];
                sock.read_exact(&mut header).await.unwrap();
                assert_eq!(header[0], 0x05);
                assert_eq!(header[1], 0x01);
                // ATYP=domain: the hostname is sent unresolved (remote DNS).
                assert_eq!(header[3], 0x03);
                let mut len = [0_u8; 1];
                sock.read_exact(&mut len).await.unwrap();
                let mut host = vec![0_u8; usize::from(len[0])];
                sock.read_exact(&mut host).await.unwrap();
                let mut port = [0_u8; 2];
                sock.read_exact(&mut port).await.unwrap();

                sock.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();

                // Prove the tunnel carries bytes after the handshake.
                let mut echoed = [0_u8; 1];
                sock.read_exact(&mut echoed).await.unwrap();
                sock.write_all(&echoed).await.unwrap();
                (host, u16::from_be_bytes(port))
            });

            let proxy_url = format!("{scheme}://{addr}");
            // A name that cannot resolve locally: dialing must not need local
            // DNS because the hostname is forwarded to the proxy.
            let mut stream = connect_via_proxy(&proxy_url, "edge.example.workers.dev", 443)
                .await
                .expect("socks5 tunnel");
            // The tunnel is bidirectional: bytes flow after the handshake.
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            stream.write_all(b"t").await.unwrap();
            let (host, port) = server.await.unwrap();
            assert_eq!(host, b"edge.example.workers.dev");
            assert_eq!(port, 443);
            let mut echoed = [0_u8; 1];
            stream.read_exact(&mut echoed).await.unwrap();
            assert_eq!(&echoed, b"t");
        }
    }

    #[tokio::test]
    async fn dispatcher_keeps_http_connect_dial_working() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0_u8; 256];
            loop {
                let read = sock.read(&mut chunk).await.unwrap();
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&buffer).to_string();
            sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            let mut echoed = [0_u8; 1];
            sock.read_exact(&mut echoed).await.unwrap();
            sock.write_all(&echoed).await.unwrap();
            request
        });

        let proxy_url = format!("http://{addr}/");
        let mut stream = connect_via_proxy(&proxy_url, "edge.example.workers.dev", 443)
            .await
            .expect("http CONNECT tunnel");
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream.write_all(b"h").await.unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("CONNECT edge.example.workers.dev:443 HTTP/1.1\r\n"));
        let mut echoed = [0_u8; 1];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"h");
    }

    #[test]
    fn parses_connect_response_status() {
        assert_eq!(
            parse_http_status("HTTP/1.1 200 Connection established\r\n\r\n"),
            Some(200)
        );
        assert_eq!(
            parse_http_status("HTTP/1.1 403 Forbidden\r\n\r\n"),
            Some(403)
        );
        assert_eq!(parse_http_status("not-http"), None);
    }

    #[test]
    fn extracts_wss_target_host_and_port() {
        assert_eq!(
            wss_target("wss://edge.example.workers.dev/ws/ws1"),
            Some(("edge.example.workers.dev".to_owned(), 443))
        );
        assert_eq!(
            wss_target("wss://edge.example:8443/ws"),
            Some(("edge.example".to_owned(), 8443))
        );
        assert_eq!(wss_target("ws://edge.example/ws"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn parses_scutil_proxy_dictionary() {
        let sample = r#"<dictionary> {
  HTTPEnable : 0
  HTTPPort : 8080
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7890
  HTTPSProxy : 127.0.0.1
}"#;
        let proxy = macos_proxy_from_scutil(sample, true).expect("https proxy");
        assert_eq!(proxy.source, ProxySource::MacosSystemHttps);
        assert_eq!(proxy.url, "http://127.0.0.1:7890/");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn parses_scutil_socks_entry_as_remote_dns_proxy() {
        let sample = r#"<dictionary> {
  HTTPSEnable : 0
  SOCKSEnable : 1
  SOCKSPort : 1080
  SOCKSProxy : 127.0.0.1
}"#;
        let proxy = macos_socks_from_scutil(sample).expect("socks proxy");
        assert_eq!(proxy.source, ProxySource::MacosSystemSocks);
        assert_eq!(proxy.url.trim_end_matches('/'), "socks5h://127.0.0.1:1080");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ignores_disabled_or_incomplete_scutil_socks_entry() {
        assert_eq!(macos_socks_from_scutil("SOCKSEnable : 0"), None);
        assert_eq!(
            macos_socks_from_scutil("SOCKSEnable : 1\nSOCKSPort : 1080"),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn detects_pac_configuration_without_evaluating_it() {
        let sample = r#"<dictionary> {
  ProxyAutoConfigEnable : 1
  ProxyAutoConfigURLString : http://proxy.example/pac.js
}"#;
        assert_eq!(
            macos_pac_from_scutil(sample),
            Some("http://proxy.example/pac.js".to_owned())
        );
        assert_eq!(
            macos_pac_from_scutil(
                "ProxyAutoConfigEnable : 0\nProxyAutoConfigURLString : http://proxy.example/pac.js"
            ),
            None
        );
    }

    struct ScopedProxyEnv {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl ScopedProxyEnv {
        fn apply(vars: &[(&'static str, Option<&str>)]) -> Self {
            let mut saved = Vec::with_capacity(vars.len());
            for &(key, value) in vars {
                saved.push((key, std::env::var_os(key)));
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
            Self { saved }
        }

        fn clear_all() -> Self {
            Self::apply(&[
                ("HERDR_LINK_PROXY", None),
                ("HTTPS_PROXY", None),
                ("https_proxy", None),
                ("HTTP_PROXY", None),
                ("http_proxy", None),
                ("ALL_PROXY", None),
                ("all_proxy", None),
                ("NO_PROXY", None),
                ("no_proxy", None),
            ])
        }
    }

    impl Drop for ScopedProxyEnv {
        fn drop(&mut self) {
            for (key, prev) in self.saved.drain(..).rev() {
                unsafe {
                    match prev {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[test]
    fn windows_registry_disabled_ignores_stale_proxy_server_and_override() {
        let snapshot = WindowsProxyRegistrySnapshot {
            proxy_enable: false,
            proxy_server: Some("127.0.0.1:7890".to_owned()),
            proxy_override: Some("*.corp.local;<local>".to_owned()),
            auto_config_url: Some("  http://proxy.example/wpad.dat  ".to_owned()),
        };
        let parsed = parse_windows_registry_proxy(&snapshot);
        assert_eq!(parsed.https, None);
        assert_eq!(parsed.http, None);
        assert_eq!(parsed.socks, None);
        assert!(parsed.bypass_rules.is_empty());
        assert!(!parsed.exclude_simple_hostnames);
        assert_eq!(
            parsed.pac_url.as_deref(),
            Some("http://proxy.example/wpad.dat")
        );
    }

    #[test]
    fn windows_registry_single_proxy_applies_to_http_and_https() {
        let snapshot = WindowsProxyRegistrySnapshot {
            proxy_enable: true,
            proxy_server: Some("127.0.0.1:7890".to_owned()),
            proxy_override: None,
            auto_config_url: None,
        };
        let parsed = parse_windows_registry_proxy(&snapshot);
        assert_eq!(
            parsed.https,
            Some(ResolvedProxy {
                url: "http://127.0.0.1:7890/".to_owned(),
                source: ProxySource::WindowsSystemHttps,
            })
        );
        assert_eq!(
            parsed.http,
            Some(ResolvedProxy {
                url: "http://127.0.0.1:7890/".to_owned(),
                source: ProxySource::WindowsSystemHttp,
            })
        );
        assert_eq!(parsed.socks, None);
    }

    #[test]
    fn windows_registry_per_scheme_map_parses_http_https_socks_and_ignores_ftp() {
        let snapshot = WindowsProxyRegistrySnapshot {
            proxy_enable: true,
            proxy_server: Some(
                "http=127.0.0.1:8080;https=127.0.0.1:7890;socks=127.0.0.1:1080;ftp=127.0.0.1:2121"
                    .to_owned(),
            ),
            proxy_override: None,
            auto_config_url: None,
        };
        let parsed = parse_windows_registry_proxy(&snapshot);
        assert_eq!(
            parsed.https,
            Some(ResolvedProxy {
                url: "http://127.0.0.1:7890/".to_owned(),
                source: ProxySource::WindowsSystemHttps,
            })
        );
        assert_eq!(
            parsed.http,
            Some(ResolvedProxy {
                url: "http://127.0.0.1:8080/".to_owned(),
                source: ProxySource::WindowsSystemHttp,
            })
        );
        let socks = parsed.socks.expect("windows socks");
        assert_eq!(socks.source, ProxySource::WindowsSystemSocks);
        assert_eq!(socks.url.trim_end_matches('/'), "socks5h://127.0.0.1:1080");

        // Bare IPv6 literal without port gets default :1080 without mangling IPv6 colons.
        let ipv6_snapshot = WindowsProxyRegistrySnapshot {
            proxy_enable: true,
            proxy_server: Some("socks=::1".to_owned()),
            proxy_override: None,
            auto_config_url: None,
        };
        let ipv6_parsed = parse_windows_registry_proxy(&ipv6_snapshot);
        let ipv6_socks = ipv6_parsed.socks.expect("ipv6 socks");
        assert_eq!(ipv6_socks.url.trim_end_matches('/'), "socks5h://[::1]:1080");
    }

    #[test]
    fn windows_registry_rejects_credentialed_proxy_entries_without_dropping_valid_siblings() {
        let snapshot = WindowsProxyRegistrySnapshot {
            proxy_enable: true,
            proxy_server: Some(
                "http=http://user:secret@127.0.0.1:8080;https=127.0.0.1:7890".to_owned(),
            ),
            proxy_override: None,
            auto_config_url: Some("http://user:secret@proxy.example/pac.js".to_owned()),
        };
        let parsed = parse_windows_registry_proxy(&snapshot);
        assert_eq!(parsed.http, None);
        assert_eq!(
            parsed.https,
            Some(ResolvedProxy {
                url: "http://127.0.0.1:7890/".to_owned(),
                source: ProxySource::WindowsSystemHttps,
            })
        );
        assert_eq!(
            parsed.pac_url.as_deref(),
            Some("http://proxy.example/pac.js")
        );
    }

    #[test]
    fn windows_registry_pac_only_reports_pac_detected_without_evaluating() {
        let snapshot = WindowsProxyRegistrySnapshot {
            proxy_enable: false,
            proxy_server: None,
            proxy_override: None,
            auto_config_url: Some("http://proxy.example/wpad.dat".to_owned()),
        };
        let system = parse_windows_registry_proxy(&snapshot);
        let env = ProxyEnvSnapshot::default();
        assert_eq!(
            resolve_link_proxy_detailed_from_inputs(&env, &system),
            LinkProxyResolution::PacDetectedNotEvaluated {
                url: "http://proxy.example/wpad.dat".to_owned(),
            }
        );
        let outbound = OutboundProxyConfig::from_inputs(&env, &system);
        assert!(outbound.is_direct_only());
        assert_eq!(
            outbound.proxy_for_url(&Url::parse("https://api.github.com/").unwrap()),
            None
        );
    }

    #[test]
    fn windows_registry_socks_proxy_resolution_prefers_env_then_windows_system_socks() {
        let system = parse_windows_registry_proxy(&WindowsProxyRegistrySnapshot {
            proxy_enable: true,
            proxy_server: Some("socks=127.0.0.1:1080".to_owned()),
            proxy_override: None,
            auto_config_url: None,
        });
        let empty_env = ProxyEnvSnapshot::default();
        let resolved =
            resolve_link_socks_proxy_from_inputs(&empty_env, &system).expect("sys socks");
        assert_eq!(resolved.source, ProxySource::WindowsSystemSocks);
        assert_eq!(
            resolved.url.trim_end_matches('/'),
            "socks5h://127.0.0.1:1080"
        );

        let env_socks = ProxyEnvSnapshot {
            all_proxy: Some("socks5://127.0.0.1:9050".to_owned()),
            ..Default::default()
        };
        let from_env =
            resolve_link_socks_proxy_from_inputs(&env_socks, &system).expect("env socks");
        assert_eq!(from_env.source, ProxySource::AllProxy);
        assert_eq!(
            from_env.url.trim_end_matches('/'),
            "socks5://127.0.0.1:9050"
        );
    }

    #[test]
    fn macos_scutil_parses_exceptions_list_exclude_simple_hostnames_and_skips_nested_blocks() {
        let sample = r#"<dictionary> {
  ExceptionsList : <array> {
    0 : localhost
    1 : *.local
    2 : 127.*
    3 : 169.254/16
    4 : qingxian.com
    5 : *.qingxian.com
  }
  NestedBogusDict : <dictionary> {
    HTTPSEnable : 1
    HTTPSProxy : 10.99.99.99
    HTTPSPort : 9999
  }
  ExcludeSimpleHostnames : 1
  HTTPEnable : 1
  HTTPPort : 7890
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7891
  HTTPSProxy : 127.0.0.1
  ProxyAutoConfigEnable : 1
  ProxyAutoConfigURLString : http://user:secret@proxy.example/pac.js
  SOCKSEnable : 1
  SOCKSPort : 7892
  SOCKSProxy : 127.0.0.1
}"#;
        let system = parse_macos_scutil_proxy(sample);
        assert_eq!(
            system.https,
            Some(ResolvedProxy {
                url: "http://127.0.0.1:7891/".to_owned(),
                source: ProxySource::MacosSystemHttps,
            })
        );
        assert_eq!(
            system.http,
            Some(ResolvedProxy {
                url: "http://127.0.0.1:7890/".to_owned(),
                source: ProxySource::MacosSystemHttp,
            })
        );
        let socks = system.socks.as_ref().expect("macos socks");
        assert_eq!(socks.source, ProxySource::MacosSystemSocks);
        assert_eq!(socks.url.trim_end_matches('/'), "socks5h://127.0.0.1:7892");
        assert!(system.exclude_simple_hostnames);
        assert_eq!(system.bypass_rules.len(), 6);
        assert_eq!(
            system.pac_url.as_deref(),
            Some("http://proxy.example/pac.js")
        );
    }

    #[test]
    fn macos_scutil_pac_only_is_direct_for_outbound_http_and_reports_pac_for_link() {
        let sample = r#"<dictionary> {
  ProxyAutoConfigEnable : 1
  ProxyAutoConfigURLString : http://proxy.example/pac.js
}"#;
        let system = parse_macos_scutil_proxy(sample);
        let env = ProxyEnvSnapshot::default();
        assert_eq!(
            resolve_link_proxy_detailed_from_inputs(&env, &system),
            LinkProxyResolution::PacDetectedNotEvaluated {
                url: "http://proxy.example/pac.js".to_owned(),
            }
        );
        let outbound = OutboundProxyConfig::from_inputs(&env, &system);
        assert!(outbound.is_direct_only());
    }

    #[test]
    fn outbound_proxy_precedence_herdr_link_over_scheme_env_over_all_over_system() {
        let system = parse_windows_registry_proxy(&WindowsProxyRegistrySnapshot {
            proxy_enable: true,
            proxy_server: Some("http=127.0.0.1:8080;https=127.0.0.1:8443".to_owned()),
            proxy_override: None,
            auto_config_url: None,
        });
        let https_target = Url::parse("https://api.github.com/repos").unwrap();

        let with_herdr = OutboundProxyConfig::from_inputs(
            &ProxyEnvSnapshot {
                herdr_link_proxy: Some("socks5h://127.0.0.1:1080".to_owned()),
                https_proxy: Some("http://127.0.0.1:7890".to_owned()),
                all_proxy: Some("http://127.0.0.1:7891".to_owned()),
                ..Default::default()
            },
            &system,
        );
        assert_eq!(
            with_herdr
                .proxy_for_url(&https_target)
                .as_deref()
                .map(|s| s.trim_end_matches('/')),
            Some("socks5h://127.0.0.1:1080")
        );

        let with_https_env = OutboundProxyConfig::from_inputs(
            &ProxyEnvSnapshot {
                https_proxy: Some("http://127.0.0.1:7890".to_owned()),
                all_proxy: Some("http://127.0.0.1:7891".to_owned()),
                ..Default::default()
            },
            &system,
        );
        assert_eq!(
            with_https_env.proxy_for_url(&https_target).as_deref(),
            Some("http://127.0.0.1:7890/")
        );

        let with_all_env = OutboundProxyConfig::from_inputs(
            &ProxyEnvSnapshot {
                all_proxy: Some("http://127.0.0.1:7891".to_owned()),
                ..Default::default()
            },
            &system,
        );
        assert_eq!(
            with_all_env.proxy_for_url(&https_target).as_deref(),
            Some("http://127.0.0.1:7891/")
        );

        let with_system = OutboundProxyConfig::from_inputs(&ProxyEnvSnapshot::default(), &system);
        assert_eq!(
            with_system.proxy_for_url(&https_target).as_deref(),
            Some("http://127.0.0.1:8443/")
        );
    }

    #[test]
    fn outbound_proxy_keeps_http_and_https_scheme_separation() {
        let env = ProxyEnvSnapshot {
            http_proxy: Some("http://127.0.0.1:8080".to_owned()),
            ..Default::default()
        };
        let cfg = OutboundProxyConfig::from_inputs(&env, &SystemProxySnapshot::default());
        assert_eq!(
            cfg.proxy_for_url(&Url::parse("http://example.com/a").unwrap())
                .as_deref(),
            Some("http://127.0.0.1:8080/")
        );
        assert_eq!(
            cfg.proxy_for_url(&Url::parse("https://example.com/a").unwrap()),
            None
        );

        let system_socks = parse_windows_registry_proxy(&WindowsProxyRegistrySnapshot {
            proxy_enable: true,
            proxy_server: Some("socks=127.0.0.1:1080".to_owned()),
            proxy_override: None,
            auto_config_url: None,
        });
        let socks_cfg =
            OutboundProxyConfig::from_inputs(&ProxyEnvSnapshot::default(), &system_socks);
        assert_eq!(
            socks_cfg
                .proxy_for_url(&Url::parse("https://example.com/a").unwrap())
                .as_deref()
                .map(|s| s.trim_end_matches('/')),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(
            socks_cfg
                .proxy_for_url(&Url::parse("http://example.com/a").unwrap())
                .as_deref()
                .map(|s| s.trim_end_matches('/')),
            Some("socks5h://127.0.0.1:1080")
        );
    }

    #[test]
    fn mandatory_loopback_bypass_blocks_all_proxies_for_loopback_variants() {
        let env = ProxyEnvSnapshot {
            herdr_link_proxy: Some("http://127.0.0.1:7890".to_owned()),
            https_proxy: Some("http://127.0.0.1:7890".to_owned()),
            http_proxy: Some("http://127.0.0.1:7890".to_owned()),
            ..Default::default()
        };
        let cfg = OutboundProxyConfig::from_inputs(&env, &SystemProxySnapshot::default());
        for raw in [
            "http://localhost:8787/health",
            "https://LOCALHOST.:8443/mcp",
            "http://api.localhost/v1",
            "http://127.0.0.1:8787/health",
            "http://127.0.1.9:8080/test",
            "http://[::1]:8787/health",
            "http://[::ffff:127.0.0.1]:8787/health",
        ] {
            let url = Url::parse(raw).unwrap();
            assert!(is_loopback_url(&url), "expected loopback: {raw}");
            assert_eq!(cfg.proxy_for_url(&url), None, "must bypass loopback: {raw}");
        }
        assert!(!is_loopback_url(
            &Url::parse("https://api.github.com/").unwrap()
        ));
    }

    #[test]
    fn no_proxy_matches_exact_subdomain_leading_dot_port_ipv4_ipv6_cidr_and_star() {
        let env = ProxyEnvSnapshot {
            https_proxy: Some("http://127.0.0.1:7890".to_owned()),
            no_proxy: Some(
                "example.com,.corp.internal,port-only.test:8443,[fd00::1]:8443,fd00:abcd::/32,fd00:beef::*,10.20.0.0/16,192.168.*"
                    .to_owned(),
            ),
            ..Default::default()
        };
        let cfg = OutboundProxyConfig::from_inputs(&env, &SystemProxySnapshot::default());

        // Bypassed targets
        for bypassed in [
            "https://example.com/a",
            "https://sub.example.com/a",
            "https://corp.internal/a",
            "https://a.corp.internal/a",
            "https://port-only.test:8443/a",
            "https://[fd00::1]:8443/a",
            "https://[fd00:abcd::42]/a",
            "https://[fd00:beef::9]/a",
            "https://10.20.30.40/a",
            "https://[::ffff:192.168.1.5]/a",
        ] {
            assert_eq!(
                cfg.proxy_for_url(&Url::parse(bypassed).unwrap()),
                None,
                "expected NO_PROXY bypass for {bypassed}"
            );
        }

        // Non-bypassed targets (including lookalike suffix & wrong port)
        for proxied in [
            "https://notexample.com/a",
            "https://notcorp.internal/a",
            "https://port-only.test:9443/a",
            "https://[fd00::1]:9443/a",
            "https://api.github.com/a",
        ] {
            assert_eq!(
                cfg.proxy_for_url(&Url::parse(proxied).unwrap()).as_deref(),
                Some("http://127.0.0.1:7890/"),
                "expected proxy for {proxied}"
            );
        }

        // Wildcard * bypasses everything
        let star_cfg = OutboundProxyConfig::from_inputs(
            &ProxyEnvSnapshot {
                https_proxy: Some("http://127.0.0.1:7890".to_owned()),
                no_proxy: Some("*".to_owned()),
                ..Default::default()
            },
            &SystemProxySnapshot::default(),
        );
        assert_eq!(
            star_cfg.proxy_for_url(&Url::parse("https://api.github.com/").unwrap()),
            None
        );
    }

    #[test]
    fn windows_proxy_override_local_and_wildcards_apply_only_to_system_proxy() {
        let system = parse_windows_registry_proxy(&WindowsProxyRegistrySnapshot {
            proxy_enable: true,
            proxy_server: Some("127.0.0.1:7890".to_owned()),
            proxy_override: Some("*.corp.local;192.168.*;https://internal.corp;<local>".to_owned()),
            auto_config_url: None,
        });
        let sys_cfg = OutboundProxyConfig::from_inputs(&ProxyEnvSnapshot::default(), &system);

        for bypassed in [
            "http://intranet/status",
            "https://build.corp.local/api",
            "https://192.168.10.20/api",
            "https://internal.corp/api",
        ] {
            assert_eq!(
                sys_cfg.proxy_for_url(&Url::parse(bypassed).unwrap()),
                None,
                "expected ProxyOverride bypass for {bypassed}"
            );
        }
        // Scheme-qualified rule `https://internal.corp` does not bypass `http://internal.corp`.
        assert_eq!(
            sys_cfg
                .proxy_for_url(&Url::parse("http://internal.corp/api").unwrap())
                .as_deref(),
            Some("http://127.0.0.1:7890/")
        );
        assert_eq!(
            sys_cfg
                .proxy_for_url(&Url::parse("https://api.github.com/").unwrap())
                .as_deref(),
            Some("http://127.0.0.1:7890/")
        );

        // Explicit HTTPS_PROXY ignores Windows ProxyOverride unless NO_PROXY matches.
        let env_cfg = OutboundProxyConfig::from_inputs(
            &ProxyEnvSnapshot {
                https_proxy: Some("http://127.0.0.1:7899".to_owned()),
                ..Default::default()
            },
            &system,
        );
        assert_eq!(
            env_cfg
                .proxy_for_url(&Url::parse("https://build.corp.local/api").unwrap())
                .as_deref(),
            Some("http://127.0.0.1:7899/")
        );
    }

    #[test]
    fn macos_exceptions_shorthand_cidr_and_globs_bypass_system_proxy() {
        let sample = r#"<dictionary> {
  ExceptionsList : <array> {
    0 : *.local
    1 : 169.254/16
    2 : 10/8
    3 : qingxian.com
    4 : *.qingxian.com
  }
  ExcludeSimpleHostnames : 1
  HTTPSEnable : 1
  HTTPSPort : 7890
  HTTPSProxy : 127.0.0.1
}"#;
        let system = parse_macos_scutil_proxy(sample);
        let cfg = OutboundProxyConfig::from_inputs(&ProxyEnvSnapshot::default(), &system);

        for bypassed in [
            "https://printer.local/status",
            "https://169.254.10.20/meta",
            "https://10.0.0.5/api",
            "https://qingxian.com/",
            "https://sub.qingxian.com/",
            "https://devbox/health",
        ] {
            assert_eq!(
                cfg.proxy_for_url(&Url::parse(bypassed).unwrap()),
                None,
                "expected macOS exception bypass for {bypassed}"
            );
        }
        assert_eq!(
            cfg.proxy_for_url(&Url::parse("https://api.github.com/").unwrap())
                .as_deref(),
            Some("http://127.0.0.1:7890/")
        );
    }

    #[test]
    fn test_isolation_ignores_live_os_proxy_and_reads_env_only_under_test_env_lock() {
        let _lock = crate::test_env::lock();
        let _env = ScopedProxyEnv::clear_all();

        assert_eq!(resolve_link_proxy_detailed(), LinkProxyResolution::Direct);
        let direct = OutboundProxyConfig::discover();
        assert!(direct.is_direct_only());

        let _set = ScopedProxyEnv::apply(&[("HTTPS_PROXY", Some("http://127.0.0.1:7895"))]);
        let with_env = OutboundProxyConfig::discover();
        assert_eq!(
            with_env
                .proxy_for_url(&Url::parse("https://api.github.com/").unwrap())
                .as_deref(),
            Some("http://127.0.0.1:7895/")
        );
    }

    #[test]
    fn blocking_client_routes_external_url_through_mock_http_proxy_and_bypasses_loopback() {
        use std::io::{Read, Write};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_seen = Arc::new(AtomicBool::new(false));
        let proxy_seen_clone = Arc::clone(&proxy_seen);
        let proxy_server = std::thread::spawn(move || {
            let (mut sock, _) = proxy_listener.accept().unwrap();
            let mut buf = [0_u8; 2048];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req.starts_with("GET http://example.test/ok HTTP/1.1\r\n"),
                "unexpected proxy request: {req}"
            );
            proxy_seen_clone.store(true, Ordering::SeqCst);
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nvia-proxy",
            )
            .unwrap();
        });

        let direct_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let direct_server = std::thread::spawn(move || {
            let (mut sock, _) = direct_listener.accept().unwrap();
            let mut buf = [0_u8; 2048];
            let _ = sock.read(&mut buf).unwrap();
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect",
            )
            .unwrap();
        });

        let cfg = OutboundProxyConfig::from_inputs(
            &ProxyEnvSnapshot {
                http_proxy: Some(format!("http://{proxy_addr}")),
                ..Default::default()
            },
            &SystemProxySnapshot::default(),
        );
        let client =
            apply_blocking_outbound_proxy_with_config(reqwest::blocking::Client::builder(), cfg)
                .build()
                .unwrap();

        let direct_body = client
            .get(format!("http://{direct_addr}/direct"))
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(direct_body, "direct");
        assert!(
            !proxy_seen.load(Ordering::SeqCst),
            "loopback request must not hit proxy"
        );

        let proxied_body = client
            .get("http://example.test/ok")
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(proxied_body, "via-proxy");
        assert!(proxy_seen.load(Ordering::SeqCst));

        proxy_server.join().unwrap();
        direct_server.join().unwrap();
    }

    #[tokio::test]
    async fn async_client_routes_external_url_through_mock_http_proxy_and_honors_no_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_server = tokio::spawn(async move {
            let (mut sock, _) = proxy_listener.accept().await.unwrap();
            let mut buf = [0_u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req.starts_with("GET http://example.test/async HTTP/1.1\r\n"),
                "unexpected async proxy request: {req}"
            );
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nasync-ok!!",
            )
            .await
            .unwrap();
        });

        let direct_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let direct_server = tokio::spawn(async move {
            let (mut sock, _) = direct_listener.accept().await.unwrap();
            let mut buf = [0_u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nasync-local",
            )
            .await
            .unwrap();
        });

        let cfg = OutboundProxyConfig::from_inputs(
            &ProxyEnvSnapshot {
                http_proxy: Some(format!("http://{proxy_addr}")),
                no_proxy: Some("bypass.test".to_owned()),
                ..Default::default()
            },
            &SystemProxySnapshot::default(),
        );
        assert_eq!(
            cfg.proxy_for_url(&Url::parse("http://bypass.test/x").unwrap()),
            None
        );

        let client = apply_async_outbound_proxy_with_config(reqwest::Client::builder(), cfg)
            .build()
            .unwrap();

        let local_body = client
            .get(format!("http://{direct_addr}/local"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(local_body, "async-local");

        let proxied_body = client
            .get("http://example.test/async")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(proxied_body, "async-ok!!");

        proxy_server.await.unwrap();
        direct_server.await.unwrap();
    }

    #[test]
    fn blocking_client_routes_external_url_through_mock_socks5h_proxy() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut greeting = [0_u8; 3];
            sock.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            sock.write_all(&[0x05, 0x00]).unwrap();

            let mut header = [0_u8; 4];
            sock.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 0x05);
            assert_eq!(header[1], 0x01);
            assert_eq!(header[3], 0x03);
            let mut len = [0_u8; 1];
            sock.read_exact(&mut len).unwrap();
            let mut host = vec![0_u8; usize::from(len[0])];
            sock.read_exact(&mut host).unwrap();
            let mut port = [0_u8; 2];
            sock.read_exact(&mut port).unwrap();
            assert_eq!(host, b"example.test");
            assert_eq!(u16::from_be_bytes(port), 80);

            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .unwrap();

            let mut req_buf = [0_u8; 1024];
            let n = sock.read(&mut req_buf).unwrap();
            let req = String::from_utf8_lossy(&req_buf[..n]).to_string();
            assert!(req.starts_with("GET /socks HTTP/1.1\r\n"));
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nsocks-ok",
            )
            .unwrap();
        });

        let cfg = OutboundProxyConfig::from_inputs(
            &ProxyEnvSnapshot {
                http_proxy: Some(format!("socks5h://{addr}")),
                ..Default::default()
            },
            &SystemProxySnapshot::default(),
        );
        let client =
            apply_blocking_outbound_proxy_with_config(reqwest::blocking::Client::builder(), cfg)
                .build()
                .unwrap();
        let body = client
            .get("http://example.test/socks")
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(body, "socks-ok");
        server.join().unwrap();
    }
}
