//! An operator can pin a private HTTPS service to one ingress address. This
//! applies only to deployment settings, never to URLs supplied by a member,
//! a provisioner response, a policy bundle, or another HTTP request.
use org_core::{validate_outbound_url, PinnedOutboundTarget};
use std::net::{IpAddr, SocketAddr};

pub(crate) fn valid(url: &reqwest::Url, ip: IpAddr) -> bool {
    // DNS overrides on a literal URL have no effect.
    url.scheme() == "https"
        && url.domain().is_some()
        && url.port() != Some(0)
        && url.query().is_none()
        && url.fragment().is_none()
        && match ip {
            // Internal ingress may use RFC 6598 shared space (100.64.0.0/10).
            IpAddr::V4(ip) => ip.is_private() || matches!(ip.octets(), [100, 64..=127, _, _]),
            IpAddr::V6(ip) => ip.is_unique_local(),
        }
}

pub(crate) fn pinned(raw: &str, ip: IpAddr) -> Option<PinnedOutboundTarget> {
    let url = validate_outbound_url(raw, false).ok()?;
    if !valid(&url, ip) {
        return None;
    }
    let address = SocketAddr::new(ip, url.port_or_known_default()?);
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .retry(reqwest::retry::never())
        .resolve(url.host_str()?, address)
        .build()
        .ok()?;
    Some(PinnedOutboundTarget { url, client })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_ingress_requires_an_explicit_pin() {
        let url = "https://gateway.example.test";
        for ip in ["100.64.0.0", "100.100.0.204", "100.127.255.255"] {
            assert!(pinned(url, ip.parse().unwrap()).is_some(), "{ip}");
            assert!(validate_outbound_url(&format!("https://{ip}"), false).is_err());
        }
        for ip in [
            "100.63.255.255",
            "100.128.0.0",
            "100.128.0.1",
            "169.254.169.254",
            "8.8.8.8",
        ] {
            assert!(pinned(url, ip.parse().unwrap()).is_none(), "{ip}");
        }
    }

    #[test]
    fn keep_private_transport_scoped_to_explicit_tls_names() {
        let url = "https://provision.example.test:444/v1/stop";
        for ip in ["10.2.3.4", "192.168.1.1", "172.31.0.1", "fd00::3"] {
            let target = pinned(url, ip.parse().unwrap()).unwrap();
            assert_eq!(target.url.as_str(), url);
        }
        for ip in [
            "127.0.0.1",
            "192.0.2.1",
            "169.254.1.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "::ffff:10.2.3.4",
        ] {
            assert!(pinned(url, ip.parse().unwrap()).is_none());
        }
        for bad in [
            "http://provision.example.test",
            "https://192.0.2.2/",
            "https://[2001:db8::1]",
            "https://user@provision.example.test",
            "https://provision.example.test/#fragment",
            "https://provision.example.test/?next=other",
            "https://provision.example.test:0",
        ] {
            assert!(pinned(bad, "10.2.3.4".parse().unwrap()).is_none());
        }
    }
}
