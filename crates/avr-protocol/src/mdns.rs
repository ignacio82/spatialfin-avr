use mdns_sd::{ServiceDaemon, ServiceInfo};
use std::collections::HashMap;
use tracing::{info, warn};

pub const MDNS_SERVICE_TYPE: &str = "_spatialfin-avr._tcp.local.";

pub struct MdnsAdvertiser {
    daemon: Option<ServiceDaemon>,
    fullname: Option<String>,
}

impl MdnsAdvertiser {
    /// Registers `_spatialfin-avr._tcp.local.` with mandatory Spec 0 TXT keys
    /// (`v=1`, `id`, `name`, `layout`, `auth=bearer`, `pair=pin|static`, `sw`, `tls`).
    /// When `advertised_host` is a concrete LAN IP (e.g. `192.168.1.90`), pins the mDNS
    /// A/AAAA record to that exact IP instead of flooding Docker bridge/veth addresses.
    /// Logs a non-fatal warning if UDP `5353` cannot be bound (e.g., restricted container).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        server_id: &str,
        room_name: &str,
        layout: &str,
        port: u16,
        static_auth: bool,
        software_version: &str,
        advertised_host: Option<&str>,
        use_tls: bool,
    ) -> Self {
        let daemon = match ServiceDaemon::new() {
            Ok(d) => d,
            Err(e) => {
                warn!("mDNS daemon unavailable (non-fatal; manual host:port/QR still works): {e}");
                return Self {
                    daemon: None,
                    fullname: None,
                };
            }
        };

        let mut props = HashMap::new();
        props.insert("v".to_string(), "1".to_string());
        props.insert("id".to_string(), server_id.to_string());
        props.insert("name".to_string(), room_name.to_string());
        props.insert("layout".to_string(), layout.to_string());
        props.insert("auth".to_string(), "bearer".to_string());
        props.insert(
            "pair".to_string(),
            if static_auth { "static" } else { "pin" }.to_string(),
        );
        props.insert("sw".to_string(), software_version.to_string());
        props.insert("tls".to_string(), if use_tls { "1" } else { "0" }.to_string());

        let host_label = format!("{}.local.", server_id.replace(':', "-"));
        let instance_name = if room_name.trim().is_empty() {
            server_id
        } else {
            room_name
        };

        let pinned_ip = advertised_host
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .and_then(|h| h.parse::<std::net::IpAddr>().ok());
        let ip_str = pinned_ip.map(|ip| ip.to_string()).unwrap_or_default();

        match ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            instance_name,
            &host_label,
            ip_str.as_str(),
            port,
            Some(props),
        ) {
            Ok(mut info_rec) => {
                if pinned_ip.is_none() {
                    info_rec = info_rec.enable_addr_auto();
                }
                let fullname = info_rec.get_fullname().to_string();
                match daemon.register(info_rec) {
                    Ok(()) => {
                        info!(
                            "Registered mDNS service {} on {}:{} (id={})",
                            fullname,
                            if ip_str.is_empty() { "auto" } else { ip_str.as_str() },
                            port,
                            server_id
                        );
                        Self {
                            daemon: Some(daemon),
                            fullname: Some(fullname),
                        }
                    }
                    Err(e) => {
                        warn!("mDNS register failed (non-fatal): {e}");
                        Self {
                            daemon: Some(daemon),
                            fullname: None,
                        }
                    }
                }
            }
            Err(e) => {
                warn!("mDNS ServiceInfo build failed (non-fatal): {e}");
                Self {
                    daemon: Some(daemon),
                    fullname: None,
                }
            }
        }
    }

    pub fn shutdown(&mut self) {
        if let (Some(daemon), Some(fullname)) = (self.daemon.take(), self.fullname.take()) {
            let _ = daemon.unregister(&fullname);
            let _ = daemon.shutdown();
        }
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        self.shutdown();
    }
}
