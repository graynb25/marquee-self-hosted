//! Every HTTP client in the server is built here, so one rule covers all of
//! them: public addresses are open, and a private address is reachable only
//! when the person hosting Marquee listed it. See docs/OUTBOUND-ACCESS.md.
//!
//! Names are checked after DNS resolution, on the addresses the connection
//! will use. `clippy.toml` rejects clients built anywhere else.

use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Certificate, ClientBuilder};
use url::{Host, Url};

use crate::error::{AppError, AppResult};

pub const PRIVATE_SERVERS_ENV: &str = "MARQUEE_PRIVATE_SERVERS";
pub const CA_FILE_ENV: &str = "MARQUEE_MEDIA_SERVER_CA_FILE";
const REFUSED_MESSAGE: &str = "This Marquee server may not contact that private address. Ask the person who hosts it to add the address to MARQUEE_PRIVATE_SERVERS.";

static POLICY: OnceLock<OutboundPolicy> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrivateServer {
    host: String,
    port: u16,
}

#[derive(Debug, Clone, Default)]
pub struct OutboundPolicy {
    private_servers: Vec<PrivateServer>,
    /// Hosts from the standard proxy variables. The operator chose them, and
    /// with a proxy they are the only names resolved here.
    proxy_hosts: HashSet<String>,
    media_server_ca: Vec<Certificate>,
    allow_all_private: bool,
}

impl OutboundPolicy {
    pub fn from_env() -> Result<Self, String> {
        let servers = std::env::var(PRIVATE_SERVERS_ENV).unwrap_or_default();
        let media_server_ca = match std::env::var(CA_FILE_ENV) {
            Ok(path) if !path.trim().is_empty() => read_certificates(path.trim())?,
            _ => Vec::new(),
        };
        Ok(Self {
            private_servers: parse_private_servers(&servers)?,
            proxy_hosts: proxy_hosts(),
            media_server_ca,
            allow_all_private: false,
        })
    }

    fn resolver(&self, port: Option<u16>) -> PolicyResolver {
        let mut names = self.proxy_hosts.clone();
        let mut addresses = HashSet::new();
        for server in &self.private_servers {
            if Some(server.port) != port {
                continue;
            }
            match server.host.parse() {
                Ok(address) => addresses.insert(address),
                Err(_) => names.insert(server.host.clone()),
            };
        }
        PolicyResolver {
            names,
            addresses,
            allow_all_private: self.allow_all_private,
        }
    }
}

/// Install the policy at startup. Without it, no private address is reachable.
pub fn init(policy: OutboundPolicy) {
    let _ = POLICY.set(policy);
}

fn policy() -> &'static OutboundPolicy {
    POLICY.get_or_init(|| OutboundPolicy {
        // Offline tests use loopback mock servers.
        allow_all_private: cfg!(test),
        ..OutboundPolicy::default()
    })
}

/// A client for the internet: TMDB, artwork, addons and extension packs. The
/// private server list never applies here, so a pack cannot use it.
#[allow(clippy::disallowed_methods)]
pub fn public() -> ClientBuilder {
    reqwest::Client::builder().dns_resolver(Arc::new(policy().resolver(None)))
}

#[allow(clippy::disallowed_methods)]
pub fn public_blocking() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder().dns_resolver(Arc::new(policy().resolver(None)))
}

/// A client for one media server address.
pub fn media_server(base: &Url) -> AppResult<ClientBuilder> {
    media_server_with(policy(), base)
}

#[allow(clippy::disallowed_methods)]
fn media_server_with(policy: &OutboundPolicy, base: &Url) -> AppResult<ClientBuilder> {
    let resolver = policy.resolver(base.port_or_known_default());
    // A literal address never reaches the resolver.
    let literal = match base.host() {
        Some(Host::Ipv4(address)) => Some(IpAddr::V4(address)),
        Some(Host::Ipv6(address)) => Some(IpAddr::V6(address)),
        _ => None,
    };
    if literal.is_some_and(|address| !resolver.allows(address)) {
        return Err(AppError::media_server_denied(REFUSED_MESSAGE));
    }
    let mut builder = reqwest::Client::builder().dns_resolver(Arc::new(resolver));
    for certificate in &policy.media_server_ca {
        builder = builder.add_root_certificate(certificate.clone());
    }
    Ok(builder)
}

/// The typed error for a request this policy refused, if that is why it failed.
pub fn refusal(error: &reqwest::Error) -> Option<AppError> {
    let mut source = std::error::Error::source(error);
    while let Some(current) = source {
        if current.is::<PrivateAddressRefused>() {
            return Some(AppError::media_server_denied(REFUSED_MESSAGE));
        }
        source = current.source();
    }
    None
}

#[derive(Debug)]
struct PrivateAddressRefused;

impl fmt::Display for PrivateAddressRefused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the name resolves to a private address that is not allowed")
    }
}

impl std::error::Error for PrivateAddressRefused {}

#[derive(Debug, Clone)]
struct PolicyResolver {
    names: HashSet<String>,
    addresses: HashSet<IpAddr>,
    allow_all_private: bool,
}

impl PolicyResolver {
    fn allows(&self, address: IpAddr) -> bool {
        self.allow_all_private || !is_private_ip(address) || self.addresses.contains(&address)
    }
}

impl Resolve for PolicyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = self.clone();
        Box::pin(async move {
            let host = normalize_host(name.as_str());
            let addresses: Vec<_> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let refused = !resolver.names.contains(&host)
                && addresses
                    .iter()
                    .any(|address| !resolver.allows(address.ip()));
            if refused {
                return Err(PrivateAddressRefused.into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn parse_private_servers(value: &str) -> Result<Vec<PrivateServer>, String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let invalid = || {
                format!("{PRIVATE_SERVERS_ENV} entry \"{entry}\" must be host:port, for example 192.168.1.50:8096")
            };
            let (host, port) = entry.rsplit_once(':').ok_or_else(invalid)?;
            let host = normalize_host(host);
            let port = port.parse().ok().filter(|port| *port != 0).ok_or_else(invalid)?;
            let ipv6 = host.parse::<std::net::Ipv6Addr>().is_ok();
            if host.is_empty() || host.contains(['/', '*', '@']) || (host.contains(':') && !ipv6) {
                return Err(invalid());
            }
            Ok(PrivateServer { host, port })
        })
        .collect()
}

fn read_certificates(path: &str) -> Result<Vec<Certificate>, String> {
    let pem = std::fs::read(path).map_err(|error| format!("{CA_FILE_ENV}: {error}"))?;
    match Certificate::from_pem_bundle(&pem) {
        Ok(certificates) if !certificates.is_empty() => Ok(certificates),
        _ => Err(format!("{CA_FILE_ENV} has no readable PEM certificate")),
    }
}

fn proxy_hosts() -> HashSet<String> {
    ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"]
        .into_iter()
        .flat_map(|name| [name.to_string(), name.to_ascii_lowercase()])
        .filter_map(|name| std::env::var(name).ok())
        .filter_map(|value| proxy_host(&value))
        .collect()
}

fn proxy_host(value: &str) -> Option<String> {
    let value = value.trim();
    let url = if value.contains("://") {
        Url::parse(value)
    } else {
        Url::parse(&format!("http://{value}"))
    };
    url.ok()?.host_str().map(normalize_host)
}

/// True for a private literal or a name that only makes sense on a local
/// network. This early check gives a clear message; the resolver is the guard.
pub fn is_private_host(host: &str) -> bool {
    let host = normalize_host(host);
    if let Ok(address) = host.parse::<IpAddr>() {
        return is_private_ip(address);
    }
    !host.contains('.')
        || [
            ".localhost",
            ".local",
            ".lan",
            ".internal",
            ".localdomain",
            ".home.arpa",
            ".home",
            ".intranet",
            ".plex.direct",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix))
}

/// True for every address that is not on the public internet, including
/// carrier-grade NAT, which Tailscale uses, and IPv4 embedded in IPv6.
pub fn is_private_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_documentation()
                || octets[0] == 0
                || octets[0] >= 224
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                || (octets[0] == 198 && matches!(octets[1], 18 | 19))
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_private_ip(IpAddr::V4(mapped));
            }
            let segments = ip.segments();
            if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [.., a, b, c, d] = ip.octets();
                return is_private_ip(IpAddr::from([a, b, c, d]));
            }
            // Deprecated IPv4-compatible form (::/96). It is never routed on
            // the public internet, so every address in it counts as private.
            if segments[..6] == [0; 6] {
                return true;
            }
            // 6to4 (2002::/16) carries its IPv4 address in segments 1 and 2.
            if segments[0] == 0x2002 {
                let [_, _, a, b, c, d, ..] = ip.octets();
                return is_private_ip(IpAddr::from([a, b, c, d]));
            }
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                // Deprecated site-local range (fec0::/10).
                || (segments[0] & 0xffc0) == 0xfec0
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::jellyfin::mock::{MockJellyfin, Reply};

    fn hosting(servers: &str) -> OutboundPolicy {
        OutboundPolicy {
            private_servers: parse_private_servers(servers).expect("servers"),
            ..OutboundPolicy::default()
        }
    }

    fn denied(policy: &OutboundPolicy, url: &str) -> bool {
        let url = Url::parse(url).expect("url");
        match media_server_with(policy, &url) {
            Ok(_) => false,
            Err(error) => error.code == ErrorCode::MediaServerDenied,
        }
    }

    async fn get(builder: ClientBuilder, url: &str) -> Result<u16, reqwest::Error> {
        let client = builder.no_proxy().build().expect("client");
        Ok(client.get(url).send().await?.status().as_u16())
    }

    #[test]
    fn private_literals_need_a_listed_address_and_port() {
        let policy = hosting("192.168.1.50:8096, [fd00::5]:8096");
        for url in [
            "http://192.168.1.50:5432",
            "http://192.168.1.51:8096",
            "http://100.64.0.9:8096",
            "http://[::ffff:192.168.1.51]:8096",
            "http://[::1]:8096",
            "http://2130706433:8096",
        ] {
            assert!(denied(&policy, url), "{url}");
        }
        for url in [
            "http://192.168.1.50:8096/jellyfin",
            "http://[fd00::5]:8096",
            "https://8.8.8.8",
        ] {
            assert!(!denied(&policy, url), "{url}");
        }
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_a_private_address_is_refused_before_connecting() {
        let server = MockJellyfin::start(|_| Reply::status(204));
        let port = server.base_url().port().expect("port");
        let url = format!("http://localhost:{port}/");
        let base = Url::parse(&url).expect("url");

        let closed = hosting("");
        let builder = media_server_with(&closed, &base).expect("builder");
        let error = get(builder, &url).await.expect_err("refused");
        assert_eq!(
            refusal(&error).expect("typed refusal").code,
            ErrorCode::MediaServerDenied
        );
        assert!(server.requests().is_empty());

        let listed = hosting(&format!("localhost:{port}"));
        let builder = media_server_with(&listed, &base).expect("builder");
        assert_eq!(get(builder, &url).await.expect("listed"), 204);

        // The list is for media servers. Packs use the public client.
        let public = reqwest::Client::builder().dns_resolver(Arc::new(listed.resolver(None)));
        assert!(refusal(&get(public, &url).await.expect_err("refused")).is_some());
    }

    #[test]
    fn list_entries_must_name_one_host_and_port() {
        for value in [
            "192.168.1.50",
            "nas:0",
            ":8096",
            "http://nas:8096/x",
            "*.lan:8096",
            "fd00::5",
        ] {
            assert!(parse_private_servers(value).is_err(), "{value}");
        }
        assert!(parse_private_servers(" , ").expect("empty").is_empty());
    }

    #[test]
    fn proxy_values_name_the_proxy_host() {
        assert_eq!(proxy_host("http://egress:3128").as_deref(), Some("egress"));
        assert_eq!(proxy_host("Egress:3128").as_deref(), Some("egress"));
    }

    #[test]
    fn private_hosts_cover_literals_and_local_names() {
        for host in [
            "10.50.2.3",
            "127.0.0.1",
            "169.254.169.254",
            "100.100.100.100",
            "[::1]",
            "[::ffff:10.0.0.1]",
            "64:ff9b::a00:1",
            "jellyfin.lan",
            "nas",
            "LOCALHOST.",
        ] {
            assert!(is_private_host(host), "{host}");
        }
        for host in ["media.example.com", "8.8.8.8", "2001:4860:4860::8888"] {
            assert!(!is_private_host(host), "{host}");
        }
    }

    #[test]
    fn ipv6_forms_that_carry_ipv4_follow_the_private_rules() {
        for address in [
            "::127.0.0.1",
            "::10.0.0.1",
            "2002:c0a8:0101::1",
            "2002:7f00:0001::1",
            "fec0::1",
        ] {
            let address: IpAddr = address.parse().expect(address);
            assert!(is_private_ip(address), "{address}");
        }
        for address in ["2002:0808:0808::1", "2606:4700:4700::1111"] {
            let address: IpAddr = address.parse().expect(address);
            assert!(!is_private_ip(address), "{address}");
        }
    }
}
