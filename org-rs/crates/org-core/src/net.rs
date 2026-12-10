use crate::error::ApiError;
use http::header::{HeaderName, HeaderValue};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

const FORBIDDEN_UPSTREAM_HEADERS: &[&str] = &[
    "host",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
];

pub fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 0.0.0.0/8 (unspecified / "this network")
    if o[0] == 0 {
        return true;
    }
    // 10.0.0.0/8 (RFC 1918)
    if o[0] == 10 {
        return true;
    }
    // 100.64.0.0/10 (RFC 6598 CGNAT / Tailscale)
    if o[0] == 100 && (o[1] & 0b1100_0000) == 64 {
        return true;
    }
    // 127.0.0.0/8 (loopback)
    if o[0] == 127 {
        return true;
    }
    // 169.254.0.0/16 (link-local & cloud metadata 169.254.169.254)
    if o[0] == 169 && o[1] == 254 {
        return true;
    }
    // 172.16.0.0/12 (RFC 1918)
    if o[0] == 172 && (o[1] & 0b1111_0000) == 16 {
        return true;
    }
    // 192.0.0.0/24 (IETF protocol assignments) & 192.0.2.0/24 (TEST-NET-1)
    if o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2) {
        return true;
    }
    // 192.168.0.0/16 (RFC 1918)
    if o[0] == 192 && o[1] == 168 {
        return true;
    }
    // 198.18.0.0/15 (benchmarking)
    if o[0] == 198 && (o[1] & 0b1111_1110) == 18 {
        return true;
    }
    // 198.51.100.0/24 (TEST-NET-2)
    if o[0] == 198 && o[1] == 51 && o[2] == 100 {
        return true;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if o[0] == 203 && o[1] == 0 && o[2] == 113 {
        return true;
    }
    // 224.0.0.0/4 (multicast) and 240.0.0.0/4 (reserved + 255.255.255.255 broadcast)
    if o[0] >= 224 {
        return true;
    }
    false
}

pub fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return true;
    }
    // IPv4-mapped (::ffff:a.b.c.d)
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    // Deprecated IPv4-compatible (::a.b.c.d)
    if let Some(v4) = ip.to_ipv4() {
        return is_blocked_ipv4(v4);
    }
    let s = ip.segments();
    // NAT64 well-known prefix 64:ff9b::/96
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        let v4 = Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        );
        return is_blocked_ipv4(v4);
    }
    // Discard-only prefix 0100::/64
    if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
        return true;
    }
    // Documentation prefix 2001:db8::/32
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return true;
    }
    // Unique Local Addresses fc00::/7
    if (s[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-local unicast fe80::/10
    if (s[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // Deprecated site-local fec0::/10
    if (s[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    false
}

pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_ip_allowed(ip: IpAddr, allow_loopback: bool) -> bool {
    if allow_loopback && ip.is_loopback() {
        return true;
    }
    !is_blocked_ip(ip)
}

fn bare_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

fn is_loopback_host_str(host: &str) -> bool {
    let bare = bare_host(host);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    bare.trim_end_matches('.').eq_ignore_ascii_case("localhost")
}

/// Validates an outbound URL syntax, scheme, authority, and literal IP / restricted hostname.
/// In production (`allow_loopback == false`), only `https://` URLs targeting non-private,
/// non-loopback, non-metadata hosts are permitted.
pub fn validate_outbound_url(raw: &str, allow_loopback: bool) -> Result<reqwest::Url, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_url",
            "outbound URL must not be empty",
        ));
    }

    let url = reqwest::Url::parse(trimmed)
        .map_err(|_| ApiError::bad_request("invalid_url", "malformed outbound URL"))?;

    if !url.username().is_empty() || url.password().is_some() {
        return Err(ApiError::bad_request(
            "invalid_url",
            "outbound URL must not contain userinfo",
        ));
    }

    let host_str = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ApiError::bad_request("invalid_url", "outbound URL is missing a host"))?;

    match url.scheme() {
        "https" => {}
        "http" if allow_loopback && is_loopback_host_str(host_str) => {}
        _ => {
            return Err(ApiError::bad_request(
                "invalid_url_scheme",
                "outbound URL must use https",
            ));
        }
    }

    let bare = bare_host(host_str);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if !is_ip_allowed(ip, allow_loopback) {
            return Err(ApiError::bad_request(
                "blocked_url_target",
                "outbound URL targets a blocked or private IP address",
            ));
        }
        return Ok(url);
    }

    let lower = bare.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() || lower.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err(ApiError::bad_request(
            "invalid_url",
            "outbound URL has an invalid host",
        ));
    }
    if lower == "localhost" {
        if !allow_loopback {
            return Err(ApiError::bad_request(
                "blocked_url_target",
                "outbound URL cannot target localhost",
            ));
        }
        return Ok(url);
    }
    if lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".localdomain")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
        || lower == "metadata.goog"
    {
        return Err(ApiError::bad_request(
            "blocked_url_target",
            "outbound URL targets a blocked internal hostname",
        ));
    }

    Ok(url)
}

pub struct PinnedOutboundTarget {
    pub url: reqwest::Url,
    pub client: reqwest::Client,
}

/// Validates an outbound URL, resolves its DNS records, ensures every resolved IP is allowed,
/// and returns a pinned `reqwest::Client` with redirects disabled and proxy disabled so DNS
/// rebinding and redirect-based SSRF are prevented at connect time.
pub async fn resolve_and_pin_outbound_url(
    raw: &str,
    allow_loopback: bool,
) -> Result<PinnedOutboundTarget, ApiError> {
    let url = validate_outbound_url(raw, allow_loopback)?;
    let host_str = url
        .host_str()
        .ok_or_else(|| ApiError::bad_request("invalid_url", "outbound URL is missing a host"))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ApiError::bad_request("invalid_url", "outbound URL has no valid port"))?;

    let bare = bare_host(host_str);
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();

    if let Ok(ip) = bare.parse::<IpAddr>() {
        if !is_ip_allowed(ip, allow_loopback) {
            return Err(ApiError::bad_request(
                "blocked_url_target",
                "outbound URL targets a blocked or private IP address",
            ));
        }
    } else {
        let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host_str, port))
            .await
            .map_err(|_| {
                ApiError::new(
                    http::StatusCode::BAD_GATEWAY,
                    "upstream_dns_failed",
                    "failed to resolve upstream host",
                )
            })?
            .collect();

        if resolved.is_empty() {
            return Err(ApiError::new(
                http::StatusCode::BAD_GATEWAY,
                "upstream_dns_failed",
                "upstream host resolved to no addresses",
            ));
        }

        for addr in &resolved {
            if !is_ip_allowed(addr.ip(), allow_loopback) {
                return Err(ApiError::bad_request(
                    "blocked_url_target",
                    "outbound URL resolved to a blocked or private IP address",
                ));
            }
        }

        builder = builder.resolve_to_addrs(host_str, &resolved);
    }

    let client = builder
        .build()
        .map_err(|_| ApiError::internal("failed to initialize outbound HTTP client"))?;

    Ok(PinnedOutboundTarget { url, client })
}

pub fn validate_upstream_headers(headers: &BTreeMap<String, String>) -> Result<(), ApiError> {
    for (name, value) in headers {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_upstream_header",
                "upstream header name must not be empty",
            ));
        }
        let lower = trimmed_name.to_ascii_lowercase();
        if FORBIDDEN_UPSTREAM_HEADERS.contains(&lower.as_str()) {
            return Err(ApiError::bad_request(
                "forbidden_upstream_header",
                format!("upstream header '{trimmed_name}' is not allowed"),
            ));
        }
        HeaderName::from_bytes(trimmed_name.as_bytes()).map_err(|_| {
            ApiError::bad_request("invalid_upstream_header", "invalid upstream header name")
        })?;
        HeaderValue::from_str(value).map_err(|_| {
            ApiError::bad_request("invalid_upstream_header", "invalid upstream header value")
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_loopback_link_local_cgnat_and_ipv6_mapped_addresses() {
        let blocked = [
            "https://127.0.0.1/mcp",
            "http://127.0.0.1:8080/mcp",
            "https://127.1.2.3/mcp",
            "https://localhost/mcp",
            "https://foo.localhost/mcp",
            "https://169.254.169.254/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/internal",
            "https://172.16.5.1/internal",
            "https://192.168.1.1/router",
            "https://100.64.0.1/tailnet",
            "https://0.0.0.0/zero",
            "https://[::1]/loopback",
            "https://[::ffff:127.0.0.1]/mapped-loopback",
            "https://[::ffff:169.254.169.254]/mapped-metadata",
            "https://[fc00::1]/ula",
            "https://[fe80::1]/link-local",
            "https://[64:ff9b::169.254.169.254]/nat64-metadata",
            "https://2130706433/decimal-loopback",
            "https://0x7f000001/hex-loopback",
            "http://example.com/cleartext",
            "https://user:pass@example.com/userinfo",
            "file:///etc/passwd",
            "https://service.internal/api",
            "https://printer.local/api",
            "https://metadata.google.internal/computeMetadata/v1/",
        ];
        for raw in blocked {
            assert!(
                validate_outbound_url(raw, false).is_err(),
                "expected URL to be blocked: {raw}"
            );
        }

        // Public HTTPS URLs pass syntax validation.
        assert!(validate_outbound_url("https://api.example.com/mcp", false).is_ok());
        assert!(validate_outbound_url("https://93.184.216.34/mcp", false).is_ok());
    }

    #[test]
    fn test_loopback_override_only_permits_loopback_not_metadata_or_rfc1918() {
        assert!(validate_outbound_url("http://127.0.0.1:9999/mcp", true).is_ok());
        assert!(validate_outbound_url("http://localhost:9999/mcp", true).is_ok());
        assert!(validate_outbound_url("http://[::1]:9999/mcp", true).is_ok());

        // Even with test loopback override, metadata, private IPs, and cleartext public URLs stay blocked!
        assert!(validate_outbound_url("http://169.254.169.254/latest/meta-data/", true).is_err());
        assert!(validate_outbound_url("https://169.254.169.254/latest/meta-data/", true).is_err());
        assert!(validate_outbound_url("https://10.0.0.1/internal", true).is_err());
        assert!(validate_outbound_url("http://example.com/cleartext", true).is_err());
    }

    #[test]
    fn rejects_forbidden_upstream_headers() {
        let mut bad = BTreeMap::new();
        bad.insert("Host".to_string(), "internal.corp".to_string());
        assert!(validate_upstream_headers(&bad).is_err());

        let mut bad2 = BTreeMap::new();
        bad2.insert("X-Forwarded-For".to_string(), "127.0.0.1".to_string());
        assert!(validate_upstream_headers(&bad2).is_err());

        let mut bad3 = BTreeMap::new();
        bad3.insert(
            "Authorization".to_string(),
            "Bearer tok\r\nX-Injected: 1".to_string(),
        );
        assert!(validate_upstream_headers(&bad3).is_err());

        let mut ok = BTreeMap::new();
        ok.insert(
            "Authorization".to_string(),
            "Bearer valid-secret".to_string(),
        );
        ok.insert("X-Api-Version".to_string(), "2025-01".to_string());
        assert!(validate_upstream_headers(&ok).is_ok());
    }
}
