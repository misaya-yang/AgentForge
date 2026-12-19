//! Shared outbound URL validation, DNS resolution, public IP filtering, and
//! pinned `reqwest::ClientBuilder` construction for LLM provider transports.
//!
//! Reuses `mcp_http::mcp_public_address` (which rejects loopback, RFC1918,
//! link-local, CGNAT `100.64.0.0/10`, IPv4-mapped IPv6, and reserved ranges)
//! and `ai_platform_service_primitives::dns_policy::ConnectorDnsResolver`.
//! All error variants are fixed, redacted values that never format raw URLs,
//! IP addresses, headers, or credentials.

use crate::mcp_http::mcp_public_address;
use ai_platform_service_primitives::dns_policy::ConnectorDnsResolver;
use reqwest::{Client, ClientBuilder, Url};
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutboundUrlError {
    InvalidUrl,
    UserinfoNotAllowed,
    BlockedAddress,
    DnsUnavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedOutboundTarget {
    pub url: Url,
    pub host: String,
    pub port: u16,
    pub pinned_addrs: Vec<SocketAddr>,
}

fn authority_has_at(raw: &str) -> bool {
    raw.split_once("://")
        .map(|(_, rest)| {
            rest.split(['/', '?', '#'])
                .next()
                .unwrap_or("")
                .contains('@')
        })
        .unwrap_or(false)
}

fn literal_ip(url: &Url) -> Option<IpAddr> {
    url.host_str()?
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .ok()
}

/// Validates a provider destination URL syntactically and against literal
/// non-public IP addresses, userinfo, and unsupported schemes.
pub fn validate_provider_base_url(raw: &str) -> Result<Url, OutboundUrlError> {
    let url = Url::parse(raw).map_err(|_| OutboundUrlError::InvalidUrl)?;
    if !url.username().is_empty() || url.password().is_some() || authority_has_at(raw) {
        return Err(OutboundUrlError::UserinfoNotAllowed);
    }
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none_or(str::is_empty)
        || url.port_or_known_default().is_none()
    {
        return Err(OutboundUrlError::InvalidUrl);
    }
    if let Some(ip) = literal_ip(&url)
        && !mcp_public_address(ip)
    {
        return Err(OutboundUrlError::BlockedAddress);
    }
    Ok(url)
}

/// Resolves and validates an already-parsed URL using `resolver`, failing
/// closed if any returned IP is non-public, and pins the selected public
/// socket address for `reqwest::ClientBuilder::resolve_to_addrs`.
pub async fn resolve_outbound_url(
    url: Url,
    resolver: &dyn ConnectorDnsResolver,
) -> Result<ResolvedOutboundTarget, OutboundUrlError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(OutboundUrlError::UserinfoNotAllowed);
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(OutboundUrlError::InvalidUrl);
    }
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or(OutboundUrlError::InvalidUrl)?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = url
        .port_or_known_default()
        .ok_or(OutboundUrlError::InvalidUrl)?;

    let pinned_ip = if let Some(ip) = literal_ip(&url) {
        if !mcp_public_address(ip) {
            return Err(OutboundUrlError::BlockedAddress);
        }
        ip
    } else {
        let addresses = resolver
            .resolve(&host, port)
            .await
            .map_err(|_| OutboundUrlError::DnsUnavailable)?;
        if addresses.is_empty() {
            return Err(OutboundUrlError::DnsUnavailable);
        }
        if addresses.iter().any(|ip| !mcp_public_address(*ip)) {
            return Err(OutboundUrlError::BlockedAddress);
        }
        // IpAddr::Ord places IPv4 before IPv6, then numeric order.
        addresses
            .into_iter()
            .min()
            .ok_or(OutboundUrlError::DnsUnavailable)?
    };

    Ok(ResolvedOutboundTarget {
        url,
        host,
        port,
        pinned_addrs: vec![SocketAddr::new(pinned_ip, port)],
    })
}

/// Validates `raw`, resolves DNS if needed, checks every IP with
/// `mcp_public_address`, and returns the pinned target.
pub async fn resolve_outbound_target(
    raw: &str,
    resolver: &dyn ConnectorDnsResolver,
) -> Result<ResolvedOutboundTarget, OutboundUrlError> {
    let url = validate_provider_base_url(raw)?;
    resolve_outbound_url(url, resolver).await
}

/// Builds a `reqwest::ClientBuilder` pinned to the validated socket address
/// with proxies, redirects, retries, and verbose connection logging disabled.
pub fn pinned_client_builder(target: &ResolvedOutboundTarget, timeout: Duration) -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .connection_verbose(false)
        .resolve_to_addrs(&target.host, &target.pinned_addrs)
}
