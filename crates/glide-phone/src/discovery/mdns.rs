//! Announces this computer as a `_kdeconnect._udp` service (KDE Connect's `MdnsDiscovery`), so
//! phones find it on networks that drop UDP broadcasts. A phone that resolves it sends its
//! identity to our UDP port, and the link then opens exactly as after a broadcast.

use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};

use crate::protocol::identity::IdentityBody;

pub const SERVICE_TYPE: &str = "_kdeconnect._udp.local.";

/// Keeps the announcement up while it lives; dropping it withdraws it.
pub struct Announcement(ServiceDaemon);

impl Drop for Announcement {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

#[must_use]
pub fn announce(identity: &IdentityBody, port: u16) -> Option<Announcement> {
    let started = ServiceDaemon::new().and_then(|daemon| {
        daemon.set_ip_check_interval(60)?;
        daemon.disable_interface(IfKind::IPv6)?;
        daemon.set_multicast_loop_v4(false)?;
        daemon.register(service_info(identity, port)?)?;
        Ok(daemon)
    });
    match started {
        Ok(daemon) => Some(Announcement(daemon)),
        Err(err) => {
            tracing::warn!(%err, "this computer is not announced over mDNS");
            None
        }
    }
}

/// Instance name = device id; TXT id, name, type, protocol (as the phones announce themselves).
fn service_info(identity: &IdentityBody, port: u16) -> Result<ServiceInfo, mdns_sd::Error> {
    let kind = serde_json::to_value(identity.device_type).ok().and_then(|v| v.as_str().map(str::to_string));
    let properties = [
        ("id", identity.device_id.clone()),
        ("name", identity.device_name.chars().take(60).collect()),
        ("type", kind.unwrap_or_else(|| "desktop".into())),
        ("protocol", identity.protocol_version.to_string()),
    ];
    let host = format!("{}.local.", identity.device_id);
    Ok(ServiceInfo::new(SERVICE_TYPE, &identity.device_id, &host, "", port, &properties[..])?.enable_addr_auto())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_announcement_carries_what_kde_connect_peers_read() {
        let identity = IdentityBody {
            device_id: "0123456789abcdef0123456789abcdef".into(),
            device_name: "artem-laptop".into(),
            device_type: crate::protocol::identity::DeviceType::Desktop,
            protocol_version: 8,
            tcp_port: Some(1716),
            target_device_id: None,
            target_protocol_version: None,
            glide_protocol: None,
            incoming_capabilities: Vec::new(),
            outgoing_capabilities: Vec::new(),
        };
        let info = service_info(&identity, 1716).expect("valid service");
        assert_eq!(info.get_fullname(), "0123456789abcdef0123456789abcdef._kdeconnect._udp.local.");
        assert_eq!(info.get_port(), 1716);
        assert_eq!(info.get_property_val_str("id"), Some("0123456789abcdef0123456789abcdef"));
        assert_eq!(info.get_property_val_str("name"), Some("artem-laptop"));
        assert_eq!(info.get_property_val_str("type"), Some("desktop"));
        assert_eq!(info.get_property_val_str("protocol"), Some("8"));
    }
}
