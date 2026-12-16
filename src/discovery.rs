use std::collections::BTreeMap;
use std::net::{SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent};

const AIRPLAY: &str = "_airplay._tcp.local.";

#[derive(Clone, Debug)]
pub struct Device {
    pub name: String,
    pub id: String,
    pub address: SocketAddr,
    pub model: String,
    pub flags: u64,
    pub features: u64,
    pub access: Option<String>,
    pub password: bool,
}

pub fn scan(timeout: Duration) -> Result<Vec<Device>> {
    let daemon = ServiceDaemon::new().context("start mDNS discovery")?;
    let events = daemon.browse(AIRPLAY).context("browse AirPlay services")?;
    let mut devices = BTreeMap::new();
    let deadline = Instant::now() + timeout;
    while let Ok(event) = events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if let ServiceEvent::ServiceResolved(info) = event {
            // The initial transport binds an IPv4 timing socket on the route to the speaker.
            let Some(ip) = info.get_addresses_v4().into_iter().min() else {
                continue;
            };
            let Some(id) = info
                .get_property_val_str("deviceid")
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let instance = info.get_fullname();
            let name = instance
                .strip_suffix(&format!(".{AIRPLAY}"))
                .unwrap_or(instance);
            devices.insert(
                id.to_ascii_lowercase(),
                Device {
                    name: name.to_string(),
                    id: id.to_ascii_lowercase(),
                    address: SocketAddr::V4(SocketAddrV4::new(ip, info.get_port())),
                    model: info.get_property_val_str("model").unwrap_or("").to_string(),
                    flags: parse_bits(
                        info.get_property_val_str("flags")
                            .or_else(|| info.get_property_val_str("sf")),
                    ),
                    features: parse_bits(info.get_property_val_str("features")),
                    access: info.get_property_val_str("act").map(str::to_owned),
                    password: info
                        .get_property_val_str("pw")
                        .is_some_and(|value| value.eq_ignore_ascii_case("true")),
                },
            );
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    let _ = daemon.shutdown();
    Ok(devices.into_values().collect())
}

fn parse_bits(value: Option<&str>) -> u64 {
    value
        .unwrap_or("")
        .split(',')
        .take(2)
        .enumerate()
        .fold(0, |bits, (index, part)| {
            bits | (u64::from(
                u32::from_str_radix(part.trim().trim_start_matches("0x"), 16).unwrap_or(0),
            ) << (32 * index))
        })
}
