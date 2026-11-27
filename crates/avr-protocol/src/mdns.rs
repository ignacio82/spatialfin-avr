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
    /// (`v=1`, `id`, `name`, `layout`, `auth=bearer`, `pair=pin|static`, `sw`).
    /// Logs a non-fatal warning if UDP `5353` cannot be bound (e.g., restricted container).
    pub fn start(
        server_id: &str,
        room_name: &str,
        layout: &str,
        port: u16,
        static_auth: bool,
        software_version: &str,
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

        let host_label = format!("{}.local.", server_id.replace(':', "-"));
        let instance_name = if room_name.trim().is_empty() {
            server_id
        } else {
            room_name
        };

        match ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            instance_name,
            &host_label,
            "",
            port,
            Some(props),
        ) {
            Ok(info_rec) => {
                let info_rec = info_rec.enable_addr_auto();
                let fullname = info_rec.get_fullname().to_string();
                match daemon.register(info_rec) {
                    Ok(()) => {
                        info!(
                            "Registered mDNS service {} on port {} (id={})",
                            fullname, port, server_id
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
