//! Network policy shared by operator-configured model probes.
use crate::favicon;
use anyhow::{Result, ensure};
use reqwest::Url;
use std::net::IpAddr;

fn strict() -> bool {
    let enabled = |s: &str| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        )
    };
    !std::env::var("OMNIROUTE_ALLOW_PRIVATE_PROVIDER_URLS").is_ok_and(|s| enabled(&s))
        && std::env::var("OMNIROUTE_ALLOW_LOCAL_PROVIDER_URLS")
            .is_ok_and(|s| !s.is_empty() && !enabled(&s))
}
fn allowed(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if strict() {
        return favicon::public(ip);
    }
    non_metadata(ip)
}
pub(crate) fn non_metadata(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            !v.is_link_local()
                && !matches!(
                    v.octets(),
                    [100, 100, 100, 200] | [168, 63, 129, 16] | [192, 0, 0, 192]
                )
        }
        IpAddr::V6(v) => {
            !v.is_unicast_link_local() && v.segments() != [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254]
        }
    }
}
pub(crate) fn endpoint(s: &str) -> Option<Url> {
    let url = Url::parse(s.trim()).ok()?;
    let host = url
        .host_str()?
        .trim_end_matches('.')
        .trim_matches(['[', ']']);
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || matches!(host, "metadata.google.internal" | "metadata.goog")
        || host.parse::<IpAddr>().is_ok_and(|ip| !allowed(ip))
        || strict() && (host == "localhost" || host.ends_with(".localhost"))
    {
        return None;
    }
    Some(url)
}

// Resolve once and pin every accepted address for the entire request.
pub(crate) async fn client(url: &Url) -> Result<reqwest::Client> {
    let host = url.host_str().unwrap().trim_matches(['[', ']']);
    let addresses: Vec<_> = tokio::net::lookup_host((host, url.port_or_known_default().unwrap()))
        .await?
        .collect();
    ensure!(
        !addresses.is_empty() && addresses.iter().all(|a| allowed(a.ip())),
        "Blocked destination"
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addresses)
        .build()?;
    Ok(client)
}
