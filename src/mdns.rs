//! The mDNS daemon umfula uses (HomeKit records, camera discovery), on the
//! network's interfaces only.
//!
//! With host networking on a Docker host, every bridge and every container's
//! veth is an interface too. Left on, the HomeKit records list an IPv6
//! address for each of them (45 on .5), and a phone may try those first and
//! wait for them to time out. Interfaces named like virtual ones are left
//! out; `UMFULA_MDNS_INTERFACES=eno1,wlan0` names the ones to use instead.
//! The interfaces in use are logged once, and so are the ones mDNS could not
//! open (go2rtc 1.10.0 does the same, #2304).

use mdns_sd::{IfKind, ServiceDaemon};
use tracing::{info, warn};

/// Name prefixes of interfaces that are not the network: Docker, libvirt,
/// container networking, VPN tunnels.
const VIRTUAL: &[&str] = &["veth", "docker", "br-", "virbr", "cni", "flannel", "cali", "vxlan", "tun", "tap", "wg", "zt"];

pub fn is_virtual(name: &str) -> bool {
    VIRTUAL.iter().any(|p| name.starts_with(p))
}

/// The interface names to use, from the machine's interface list (loopback
/// left out) and `only` (the names to use, when set).
fn chosen<'a>(names: impl Iterator<Item = &'a str>, only: Option<&[String]>) -> Vec<String> {
    let mut out: Vec<String> = names
        .filter(|n| match only {
            Some(keep) => keep.iter().any(|k| k == n),
            None => !is_virtual(n),
        })
        .map(str::to_string)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A new mDNS daemon on the network's interfaces. `what` names its user in
/// the log. Everything is turned off first and the chosen interfaces back
/// on, so a container started later (a new veth) stays out too.
pub fn daemon(what: &str) -> mdns_sd::Result<ServiceDaemon> {
    let d = ServiceDaemon::new()?;
    let only: Option<Vec<String>> = std::env::var("UMFULA_MDNS_INTERFACES")
        .ok()
        .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .filter(|v: &Vec<String>| !v.is_empty());
    let addrs = if_addrs::get_if_addrs().unwrap_or_default();
    let all: Vec<&str> = addrs.iter().filter(|a| !a.is_loopback()).map(|a| a.name.as_str()).collect();
    let used = chosen(all.iter().copied(), only.as_deref());
    if used.is_empty() {
        warn!("mDNS ({what}): no network interface found, using all of them");
    } else if let Err(e) = d
        .disable_interface(IfKind::All)
        .and_then(|()| d.enable_interface(used.iter().map(|n| IfKind::Name(n.clone())).collect::<Vec<_>>()))
    {
        warn!("mDNS ({what}): could not choose the interfaces: {e}");
    } else {
        let mut left: Vec<&str> = all.iter().copied().filter(|n| !used.iter().any(|u| u == n)).collect();
        left.sort();
        left.dedup();
        info!("mDNS ({what}) on {}; {} other interfaces left out", used.join(", "), left.len());
    }
    // Interfaces mDNS could not open (bind or join failed) come back as events.
    if let Ok(rx) = d.monitor() {
        let what = what.to_string();
        std::thread::Builder::new()
            .name("mdns-monitor".into())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    if let mdns_sd::DaemonEvent::Error(e) = ev {
                        warn!("mDNS ({what}): {e}");
                    }
                }
            })
            .ok();
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_out_virtual_interfaces() {
        let names = ["eno1", "docker0", "br-43a20ef87490", "veth1a2b3c", "wlan0", "veth1a2b3c", "eno1"];
        assert_eq!(chosen(names.into_iter(), None), ["eno1", "wlan0"]);
        let only = vec!["wlan0".to_string(), "missing0".to_string()];
        assert_eq!(chosen(names.into_iter(), Some(&only)), ["wlan0"]);
    }
}
