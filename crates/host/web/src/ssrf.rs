use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;

use url::Host;
use url::Url;

use crate::config::WebFetchConfigSpec;
use crate::error::WebError;

/// Returns `true` when `ip` falls within loopback, private, link-local, metadata, CGNAT,
/// unspecified, multicast, documentation, or IPv4-mapped non-public address ranges.
#[must_use]
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_ipv4(v4),
        IpAddr::V6(v6) => is_non_public_ipv6(v6),
    }
}

const fn is_non_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_documentation()
        // 0.0.0.0/8 ("this network")
        || o[0] == 0
        // 100.64.0.0/10 (Carrier-Grade NAT RFC 6598)
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // 192.0.0.0/24 (IETF protocol assignments)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        // 198.18.0.0/15 (benchmarking)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // 240.0.0.0/4 (reserved future use)
        || o[0] >= 240
}

const fn is_non_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_non_public_ipv4(v4);
    }
    let segs = ip.segments();
    // IPv4-compatible IPv6 ::w.x.y.z
    if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0
    {
        if segs[6] == 0 && (segs[7] == 0 || segs[7] == 1) {
            return true;
        }
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xFF) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xFF) as u8,
        );
        return is_non_public_ipv4(v4);
    }

    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // fc00::/7 Unique Local Addresses
        || (segs[0] & 0xfe00) == 0xfc00
        // fe80::/10 Link-Local Unicast
        || (segs[0] & 0xffc0) == 0xfe80
        // fec0::/10 Deprecated Site-Local
        || (segs[0] & 0xffc0) == 0xfec0
        // 2001:db8::/32 Documentation
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
        // ff00::/8 Multicast (redundant with is_multicast, kept explicit)
        || (segs[0] & 0xff00) == 0xff00
}

/// Validates a parsed [`Url`] against scheme, credentials, domain allow/deny rules, and literal IP
/// SSRF restrictions specified in `spec`.
///
/// # Errors
/// Returns [`WebError`] if the URL violates scheme, credential, domain policy, or SSRF checks.
pub fn validate_url_policy(url: &Url, spec: &WebFetchConfigSpec) -> Result<(), WebError> {
    let scheme = url.scheme().to_ascii_lowercase();
    if !spec.allowed_schemes.iter().any(|s| s == &scheme) {
        return Err(WebError::PolicyDenied(format!(
            "URL scheme `{scheme}` is not allowed"
        )));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(WebError::PolicyDenied(
            "URLs with embedded username/password credentials are not allowed".to_owned(),
        ));
    }

    let Some(host) = url.host() else {
        return Err(WebError::InvalidUrl("URL is missing a host".to_owned()));
    };

    match host {
        Host::Ipv4(v4) => {
            if spec.block_private_networks && is_non_public_ip(IpAddr::V4(v4)) {
                return Err(WebError::SsrfBlocked(format!(
                    "IPv4 target `{v4}` is in a blocked non-public range"
                )));
            }
        }
        Host::Ipv6(v6) => {
            if spec.block_private_networks && is_non_public_ip(IpAddr::V6(v6)) {
                return Err(WebError::SsrfBlocked(format!(
                    "IPv6 target `{v6}` is in a blocked non-public range"
                )));
            }
        }
        Host::Domain(domain) => {
            let norm = domain.trim_end_matches('.').to_ascii_lowercase();
            if norm.is_empty() {
                return Err(WebError::InvalidUrl(
                    "URL host must not be empty".to_owned(),
                ));
            }
            if spec.block_private_networks
                && (norm == "localhost"
                    || norm.ends_with(".localhost")
                    || norm.ends_with(".local")
                    || norm.ends_with(".internal"))
            {
                return Err(WebError::SsrfBlocked(format!(
                    "local/internal domain `{norm}` is blocked"
                )));
            }
        }
    }

    let host_str = url
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();

    if spec
        .blocked_domains
        .iter()
        .any(|pat| domain_matches(&host_str, pat))
    {
        return Err(WebError::PolicyDenied(format!(
            "host `{host_str}` matches blocked_domains policy"
        )));
    }

    if !spec.allowed_domains.is_empty()
        && !spec
            .allowed_domains
            .iter()
            .any(|pat| domain_matches(&host_str, pat))
    {
        return Err(WebError::PolicyDenied(format!(
            "host `{host_str}` is not listed in allowed_domains"
        )));
    }

    Ok(())
}

fn domain_matches(host: &str, pattern: &str) -> bool {
    if let Some(suffix) = pattern.strip_prefix("*.") {
        host.len() > suffix.len()
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
    } else {
        host == pattern
    }
}
