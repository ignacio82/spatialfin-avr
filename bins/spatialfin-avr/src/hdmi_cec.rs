//! Optional Linux HDMI-CEC Audio System relative volume/mute bridge (`<linux/cec.h>`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeControlMode {
    Software,
    Cec,
    HardwareFixed,
}

impl VolumeControlMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Cec => "cec",
            Self::HardwareFixed => "hardware_fixed",
        }
    }
}

pub const CEC_LOG_ADDR_AUDIOSYSTEM: u8 = 5;
pub const CEC_LOG_ADDR_INVALID: u8 = 0xFF;
pub const CEC_MSG_USER_CONTROL_PRESSED: u8 = 0x44;
pub const CEC_MSG_USER_CONTROL_RELEASED: u8 = 0x45;
pub const CEC_UI_CMD_VOLUME_UP: u8 = 0x41;
pub const CEC_UI_CMD_VOLUME_DOWN: u8 = 0x42;
pub const CEC_UI_CMD_MUTE: u8 = 0x43;

pub fn cec_ui_cmd_for_step(step: &str) -> Option<u8> {
    match step.trim().to_ascii_lowercase().as_str() {
        "volume_up" => Some(CEC_UI_CMD_VOLUME_UP),
        "volume_down" => Some(CEC_UI_CMD_VOLUME_DOWN),
        "mute_toggle" => Some(CEC_UI_CMD_MUTE),
        _ => None,
    }
}

pub fn encode_cec_user_control_pressed(initiator: u8, dst: u8, ui_cmd: u8) -> [u8; 3] {
    [
        ((initiator & 0x0F) << 4) | (dst & 0x0F),
        CEC_MSG_USER_CONTROL_PRESSED,
        ui_cmd,
    ]
}

pub fn encode_cec_user_control_released(initiator: u8, dst: u8) -> [u8; 2] {
    [
        ((initiator & 0x0F) << 4) | (dst & 0x0F),
        CEC_MSG_USER_CONTROL_RELEASED,
    ]
}

/// Validates an already-claimed or kernel-returned logical address before using it as Playback initiator.
pub fn is_valid_playback_logical_address(la: u8) -> bool {
    la < 15 && la != CEC_LOG_ADDR_AUDIOSYSTEM
}

const CEC_MIN_STEP_INTERVAL: Duration = Duration::from_millis(100); // 10 Hz cap

#[derive(Debug, Default)]
struct CecRateLimiter {
    last_sent: Option<Instant>,
}

impl CecRateLimiter {
    fn try_acquire(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_sent {
            if now.duration_since(prev) < CEC_MIN_STEP_INTERVAL {
                return false;
            }
        }
        self.last_sent = Some(now);
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CecStepOutcome {
    Sent,
    RateLimited,
}

#[cfg(target_os = "linux")]
mod linux_cec {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use tracing::{info, warn};

    const CEC_MAX_LOG_ADDRS: usize = 4;
    const CEC_OP_CEC_VERSION_1_4: u8 = 5;
    const CEC_OP_PRIM_DEVTYPE_PLAYBACK: u8 = 4;
    const CEC_LOG_ADDR_TYPE_PLAYBACK: u8 = 3;
    const CEC_OP_ALL_DEVTYPE_PLAYBACK: u8 = 0x10;
    const CEC_TX_STATUS_OK: u8 = 1 << 0;

    // Exact ABI values from <linux/cec.h> on Linux x86_64/arm64.
    const CEC_ADAP_G_PHYS_ADDR: libc::c_ulong = 0x8002_6101;
    const CEC_ADAP_G_LOG_ADDRS: libc::c_ulong = 0x805c_6103;
    const CEC_ADAP_S_LOG_ADDRS: libc::c_ulong = 0xc05c_6104;
    const CEC_TRANSMIT: libc::c_ulong = 0xc038_6105;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CecMsg {
        pub tx_ts: u64,
        pub rx_ts: u64,
        pub len: u32,
        pub timeout: u32,
        pub sequence: u32,
        pub flags: u32,
        pub msg: [u8; 16],
        pub reply: u8,
        pub rx_status: u8,
        pub tx_status: u8,
        pub tx_arb_lost_cnt: u8,
        pub tx_nack_cnt: u8,
        pub tx_low_drive_cnt: u8,
        pub tx_error_cnt: u8,
    }

    impl Default for CecMsg {
        fn default() -> Self {
            Self {
                tx_ts: 0,
                rx_ts: 0,
                len: 0,
                timeout: 0,
                sequence: 0,
                flags: 0,
                msg: [0u8; 16],
                reply: 0,
                rx_status: 0,
                tx_status: 0,
                tx_arb_lost_cnt: 0,
                tx_nack_cnt: 0,
                tx_low_drive_cnt: 0,
                tx_error_cnt: 0,
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CecLogAddrs {
        pub log_addr: [u8; CEC_MAX_LOG_ADDRS],
        pub log_addr_mask: u16,
        pub cec_version: u8,
        pub num_log_addrs: u8,
        pub vendor_id: u32,
        pub flags: u32,
        pub osd_name: [u8; 15],
        pub primary_device_type: [u8; CEC_MAX_LOG_ADDRS],
        pub log_addr_type: [u8; CEC_MAX_LOG_ADDRS],
        pub all_device_types: [u8; CEC_MAX_LOG_ADDRS],
        pub features: [[u8; 12]; CEC_MAX_LOG_ADDRS],
    }

    impl Default for CecLogAddrs {
        fn default() -> Self {
            Self {
                log_addr: [CEC_LOG_ADDR_INVALID; CEC_MAX_LOG_ADDRS],
                log_addr_mask: 0,
                cec_version: CEC_OP_CEC_VERSION_1_4,
                num_log_addrs: 0,
                vendor_id: 0,
                flags: 0,
                osd_name: [0u8; 15],
                primary_device_type: [0u8; CEC_MAX_LOG_ADDRS],
                log_addr_type: [0u8; CEC_MAX_LOG_ADDRS],
                all_device_types: [0u8; CEC_MAX_LOG_ADDRS],
                features: [[0u8; 12]; CEC_MAX_LOG_ADDRS],
            }
        }
    }

    pub struct LinuxCecAdapter {
        file: File,
        initiator_la: u8,
    }

    impl LinuxCecAdapter {
        pub fn open(path: &Path) -> Option<Self> {
            let file = match OpenOptions::new().read(true).write(true).open(path) {
                Ok(f) => f,
                Err(e) => {
                    warn!("Failed opening HDMI-CEC device '{}': {}", path.display(), e);
                    return None;
                }
            };
            let fd = file.as_raw_fd();

            let mut phys_addr: u16 = 0xFFFF;
            let rc_phys =
                unsafe { libc::ioctl(fd, CEC_ADAP_G_PHYS_ADDR as _, &mut phys_addr as *mut u16) };
            if rc_phys < 0 || phys_addr == 0xFFFF {
                warn!(
                    "HDMI-CEC device '{}' has no active physical address (rc={}, phys=0x{:04x})",
                    path.display(),
                    rc_phys,
                    phys_addr
                );
                return None;
            }

            let mut las = CecLogAddrs::default();
            let rc_get =
                unsafe { libc::ioctl(fd, CEC_ADAP_G_LOG_ADDRS as _, &mut las as *mut CecLogAddrs) };
            if rc_get == 0 && las.num_log_addrs > 0 {
                let count = (las.num_log_addrs as usize).min(CEC_MAX_LOG_ADDRS);
                if let Some(&existing) = las.log_addr[..count]
                    .iter()
                    .find(|&&a| is_valid_playback_logical_address(a))
                {
                    info!(
                        "HDMI-CEC '{}' reusing existing logical address {}",
                        path.display(),
                        existing
                    );
                    return Some(Self {
                        file,
                        initiator_la: existing,
                    });
                }
            }

            // Strictly claim Playback logical address without unregistered 0x0F fallback.
            let mut req = CecLogAddrs::default();
            req.cec_version = CEC_OP_CEC_VERSION_1_4;
            req.num_log_addrs = 1;
            req.flags = 0;
            let name = b"SpatialFin";
            req.osd_name[..name.len()].copy_from_slice(name);
            req.primary_device_type[0] = CEC_OP_PRIM_DEVTYPE_PLAYBACK;
            req.log_addr_type[0] = CEC_LOG_ADDR_TYPE_PLAYBACK;
            req.all_device_types[0] = CEC_OP_ALL_DEVTYPE_PLAYBACK;

            let rc_set =
                unsafe { libc::ioctl(fd, CEC_ADAP_S_LOG_ADDRS as _, &mut req as *mut CecLogAddrs) };
            if rc_set < 0 {
                warn!(
                    "HDMI-CEC '{}' rejected Playback logical address registration (errno={})",
                    path.display(),
                    std::io::Error::last_os_error()
                );
                return None;
            }

            let la = if req.num_log_addrs >= 1 {
                req.log_addr[0]
            } else {
                CEC_LOG_ADDR_INVALID
            };
            if !is_valid_playback_logical_address(la) {
                warn!(
                    "HDMI-CEC '{}' did not obtain a valid Playback logical address (got 0x{:02x})",
                    path.display(),
                    la
                );
                return None;
            }

            info!(
                "HDMI-CEC '{}' initialized with Playback logical address {} (phys=0x{:04x})",
                path.display(),
                la,
                phys_addr
            );
            Some(Self {
                file,
                initiator_la: la,
            })
        }

        pub fn send_step_blocking(&self, ui_cmd: u8) -> Result<(), String> {
            let fd = self.file.as_raw_fd();
            let pressed = encode_cec_user_control_pressed(
                self.initiator_la,
                CEC_LOG_ADDR_AUDIOSYSTEM,
                ui_cmd,
            );
            let mut tx_press = CecMsg::default();
            tx_press.len = pressed.len() as u32;
            tx_press.timeout = 200;
            tx_press.msg[..pressed.len()].copy_from_slice(&pressed);
            let rc1 =
                unsafe { libc::ioctl(fd, CEC_TRANSMIT as _, &mut tx_press as *mut CecMsg) };
            if rc1 < 0 {
                return Err(format!(
                    "CEC_TRANSMIT(pressed) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            if (tx_press.tx_status & CEC_TX_STATUS_OK) == 0 {
                return Err(format!(
                    "CEC_TRANSMIT(pressed) NACK/error (tx_status=0x{:02x})",
                    tx_press.tx_status
                ));
            }

            let released =
                encode_cec_user_control_released(self.initiator_la, CEC_LOG_ADDR_AUDIOSYSTEM);
            let mut tx_rel = CecMsg::default();
            tx_rel.len = released.len() as u32;
            tx_rel.timeout = 200;
            tx_rel.msg[..released.len()].copy_from_slice(&released);
            let rc2 =
                unsafe { libc::ioctl(fd, CEC_TRANSMIT as _, &mut tx_rel as *mut CecMsg) };
            if rc2 < 0 {
                return Err(format!(
                    "CEC_TRANSMIT(released) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }

    #[cfg(test)]
    pub fn abi_sizes() -> (usize, usize) {
        (
            std::mem::size_of::<CecMsg>(),
            std::mem::size_of::<CecLogAddrs>(),
        )
    }
}

/// Asynchronous Linux HDMI-CEC volume step bridge (`tokio::task::spawn_blocking`, `<= 250 ms`).
#[derive(Clone)]
pub struct HdmiCecVolumeBridge {
    device_path: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    adapter: Option<Arc<linux_cec::LinuxCecAdapter>>,
    rate_limiter: Arc<Mutex<CecRateLimiter>>,
}

impl std::fmt::Debug for HdmiCecVolumeBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HdmiCecVolumeBridge")
            .field("device_path", &self.device_path)
            .field("cec_available", &self.cec_available())
            .finish()
    }
}

impl HdmiCecVolumeBridge {
    pub fn disabled() -> Self {
        Self {
            device_path: None,
            #[cfg(target_os = "linux")]
            adapter: None,
            rate_limiter: Arc::new(Mutex::new(CecRateLimiter::default())),
        }
    }

    pub fn open(device: Option<&Path>) -> Self {
        let Some(path) = device else {
            return Self::disabled();
        };
        #[cfg(target_os = "linux")]
        {
            let adapter = linux_cec::LinuxCecAdapter::open(path).map(Arc::new);
            Self {
                device_path: Some(path.to_path_buf()),
                adapter,
                rate_limiter: Arc::new(Mutex::new(CecRateLimiter::default())),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                device_path: Some(path.to_path_buf()),
                rate_limiter: Arc::new(Mutex::new(CecRateLimiter::default())),
            }
        }
    }

    pub fn device_path(&self) -> Option<&Path> {
        self.device_path.as_deref()
    }

    pub fn cec_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.adapter.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Sends a relative CEC step (`"volume_up" | "volume_down" | "mute_toggle"`) to Audio System `0x05`.
    pub async fn send_step(&self, step: &str) -> Result<CecStepOutcome, String> {
        let ui_cmd = cec_ui_cmd_for_step(step)
            .ok_or_else(|| format!("Unsupported CEC step '{}'", step))?;
        #[cfg(target_os = "linux")]
        {
            let Some(adapter) = self.adapter.clone() else {
                return Err("HDMI-CEC bridge is not available for this room".to_string());
            };
            {
                let mut guard = self
                    .rate_limiter
                    .lock()
                    .map_err(|_| "CEC rate limiter lock poisoned".to_string())?;
                if !guard.try_acquire(Instant::now()) {
                    return Ok(CecStepOutcome::RateLimited);
                }
            }
            let join = tokio::task::spawn_blocking(move || adapter.send_step_blocking(ui_cmd));
            match tokio::time::timeout(Duration::from_millis(250), join).await {
                Ok(Ok(Ok(()))) => Ok(CecStepOutcome::Sent),
                Ok(Ok(Err(e))) => Err(e),
                Ok(Err(e)) => Err(format!("CEC transmit task failed: {e}")),
                Err(_) => Err("CEC transmit timed out after 250 ms".to_string()),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (ui_cmd, &self.rate_limiter);
            Err("HDMI-CEC is only supported on Linux hosts".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_user_control_pressed_and_released_frames() {
        assert_eq!(
            encode_cec_user_control_pressed(4, CEC_LOG_ADDR_AUDIOSYSTEM, CEC_UI_CMD_VOLUME_UP),
            [0x45, 0x44, 0x41]
        );
        assert_eq!(
            encode_cec_user_control_pressed(8, CEC_LOG_ADDR_AUDIOSYSTEM, CEC_UI_CMD_MUTE),
            [0x85, 0x44, 0x43]
        );
        assert_eq!(
            encode_cec_user_control_released(4, CEC_LOG_ADDR_AUDIOSYSTEM),
            [0x45, 0x45]
        );
    }

    #[test]
    fn rejects_audiosystem_and_unregistered_initiator_addresses() {
        assert!(is_valid_playback_logical_address(4));
        assert!(is_valid_playback_logical_address(8));
        assert!(is_valid_playback_logical_address(11));
        assert!(!is_valid_playback_logical_address(5));
        assert!(!is_valid_playback_logical_address(0x0F));
        assert!(!is_valid_playback_logical_address(0xFF));
    }

    #[test]
    fn rate_limiter_caps_at_10hz() {
        let mut rl = CecRateLimiter::default();
        let t0 = Instant::now();
        assert!(rl.try_acquire(t0));
        assert!(!rl.try_acquire(t0 + Duration::from_millis(50)));
        assert!(rl.try_acquire(t0 + Duration::from_millis(100)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_cec_structs_match_kernel_abi_sizes() {
        assert_eq!(linux_cec::abi_sizes(), (56, 92));
    }
}
