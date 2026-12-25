use oaktree_api::egress::EgressRules;
use std::net::SocketAddr;
use url::Host;

pub async fn outside_addresses(
    host: Host<&str>,
    port: u16,
    rules: EgressRules,
) -> Result<Vec<SocketAddr>, String> {
    let found: Vec<SocketAddr> = match host {
        Host::Ipv4(ip) => vec![(ip, port).into()],
        Host::Ipv6(ip) => vec![(ip, port).into()],
        Host::Domain(name) => tokio::net::lookup_host((name, port))
            .await
            .map_err(|e| format!("could not look up {name}: {e}"))?
            .collect(),
    };
    if found.iter().any(|address| !rules.allows(address.ip())) {
        return Err("the address is on a private network".to_string());
    }
    Ok(found)
}
