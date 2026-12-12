//! Every hop, including advertised metadata and revocation endpoints, gets
//! its own pinned transport. No cookies, ambient proxy, redirect or request retry.
use super::*;
use reqwest::{Client, Response};
use std::{net::IpAddr, time::Duration};
use url::{Host, Url};

#[derive(Clone, Copy)]
pub(crate) struct Network(pub bool);

fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !matches!(a, 0 | 10 | 127 | 224..=255)
                && !matches!(
                    (a, b),
                    (100, 64..=127) | (169, 254) | (172, 16..=31) | (192, 168) | (198, 18..=19)
                )
                && !matches!(
                    (a, b, c),
                    (192, 0, 0 | 2) | (192, 88, 99) | (198, 51, 100) | (203, 0, 113)
                )
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            (0x2000..0x4000).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, _)
                )
        }
    }
}

impl Network {
    pub fn url(self, raw: &str) -> Result<Url> {
        let url = Url::parse(raw).map_err(|_| Error::Invalid)?;
        let local = self.0 && matches!(url.host(),Some(Host::Ipv4(ip)) if ip.is_loopback());
        if !(url.scheme() == "https" || (local && url.scheme() == "http"))
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || raw.len() > 4096
            || raw.chars().any(|x| x.is_control() || x == '\\')
        {
            return Err(Error::Invalid);
        }
        Ok(url)
    }
    pub async fn client(self, raw: &str) -> Result<Client> {
        let url = self.url(raw)?;
        let name = url.host_str().ok_or(Error::Invalid)?;
        let port = url.port_or_known_default().ok_or(Error::Invalid)?;
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(25));
        match url.host() {
            Some(Host::Domain(_)) => {
                let ips = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::net::lookup_host((name, port)),
                )
                .await
                .map_err(|_| Error::Upstream)?
                .map_err(|_| Error::Upstream)?
                .collect::<Vec<_>>();
                if ips.is_empty() || ips.iter().any(|a| !public(a.ip())) {
                    return Err(Error::Invalid);
                }
                builder = builder.resolve_to_addrs(name, &ips);
            }
            Some(Host::Ipv4(ip)) if public(ip.into()) || (self.0 && ip.is_loopback()) => (),
            Some(Host::Ipv6(ip)) if public(ip.into()) => (),
            _ => return Err(Error::Invalid),
        }
        builder.build().map_err(|_| Error::Upstream)
    }
    pub async fn document(self, raw: &str) -> Result<Value> {
        let r = self.client(raw).await?.get(raw).send().await?;
        json_response(r).await
    }
}
pub async fn bytes(mut r: Response) -> Result<Vec<u8>> {
    if !r.status().is_success() {
        return Err(Error::Upstream);
    }
    let mut buf = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        if buf.len() + chunk.len() > 1_048_576 {
            return Err(Error::Upstream);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}
pub async fn json_response(r: Response) -> Result<Value> {
    serde_json::from_slice(&bytes(r).await?).map_err(|_| Error::Upstream)
}
