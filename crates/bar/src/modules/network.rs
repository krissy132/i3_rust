//! Network status module for the status bar.
//!
//! Reads `/sys/class/net/*/operstate` for every non-loopback network interface
//! and `/proc/net/wireless` for WLAN signal strength. Interfaces that exist
//! but are down are shown as such; interfaces that have vanished are omitted.
//! Nothing is invented: an interface the kernel does not report simply does
//! not appear.

use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;
use toml::Value;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// Default sysfs directory for network interfaces.
const DEFAULT_NET_DIR: &str = "/sys/class/net";
/// Default file for WLAN signal information.
const DEFAULT_WIRELESS_PATH: &str = "/proc/net/wireless";

/// Network module showing interface state and WLAN signal.
pub struct NetworkModule {
    net_dir: String,
    wireless_path: String,
}

impl NetworkModule {
    pub fn new(config: &crate::config::ModuleConfig) -> Self {
        let net_dir = config
            .config
            .get("net_dir")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_NET_DIR)
            .to_string();
        let wireless_path = config
            .config
            .get("wireless_path")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_WIRELESS_PATH)
            .to_string();
        Self {
            net_dir,
            wireless_path,
        }
    }

    /// Read the operational state of every non-loopback interface.
    fn interface_states(&self) -> Vec<(String, String)> {
        let mut result = Vec::new();
        let Ok(entries) = fs::read_dir(Path::new(&self.net_dir)) else {
            return result;
        };
        for entry in entries.flatten() {
            let name = match entry.file_name().to_str() {
                Some(n) if !n.is_empty() && n != "lo" => n.to_string(),
                _ => continue,
            };
            let state_path = Path::new(&self.net_dir).join(&name).join("operstate");
            let state = fs::read_to_string(&state_path).unwrap_or_else(|_| "unknown".to_string());
            result.push((name, state.trim().to_string()));
        }
        result.sort();
        result
    }

    /// Read the WLAN signal level (dBm) for an interface from
    /// `/proc/net/wireless`, if the interface is wireless.
    ///
    /// `/proc/net/wireless` has a two-line header, then one line per interface:
    ///   `wlan0: 0000   2.  -51.  -256.   ...`
    /// Fields are: interface, status, link quality, signal level, noise.
    /// Values carry a trailing dot (e.g. `-51.`).
    fn wireless_signal(&self, interface: &str) -> Option<i32> {
        let text = fs::read_to_string(Path::new(&self.wireless_path)).ok()?;
        for line in text.lines().skip(2) {
            let mut fields = line.split_whitespace();
            let iface = fields.next()?.strip_suffix(':')?;
            if iface != interface {
                continue;
            }
            let _status = fields.next()?;
            let _link = fields.next()?;
            let level = fields.next()?;
            let level = level.strip_suffix('.').unwrap_or(level);
            let level: i32 = level.parse().ok()?;
            return Some(level);
        }
        None
    }
}

impl Module for NetworkModule {
    fn name(&self) -> &str {
        "network"
    }

    fn update(&mut self, _ctx: &ModuleContext) -> Result<ModuleOutput> {
        let states = self.interface_states();
        if states.is_empty() {
            return Ok(ModuleOutput {
                text: "network N/A".to_string(),
                ..Default::default()
            });
        }

        let mut parts = Vec::new();
        for (name, state) in &states {
            let mut part = format!("{name}: {state}");
            if state == "up" {
                if let Some(signal) = self.wireless_signal(name) {
                    part.push_str(&format!(" {signal}dBm"));
                }
            }
            parts.push(part);
        }

        Ok(ModuleOutput {
            text: parts.join(" "),
            ..Default::default()
        })
    }

    fn config(&self) -> &HashMap<String, Value> {
        static EMPTY: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(HashMap::new)
    }

    /// Interface operational state changes rarely. Five seconds is a good
    /// trade-off between noticing a link up/down and not polling sysfs every
    /// global tick.
    fn refresh_interval(&self) -> Option<Duration> {
        Some(Duration::from_secs(5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn module_with_net_dir(dir: &std::path::Path) -> NetworkModule {
        NetworkModule::new(&crate::config::ModuleConfig {
            name: "network".to_string(),
            enabled: true,
            config: HashMap::new(),
        })
    }

    #[test]
    fn network_reads_interface_states() {
        let dir = std::env::temp_dir().join(format!(
            "i3neu-net-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("eth0")).unwrap();
        fs::create_dir_all(dir.join("wlan0")).unwrap();
        fs::create_dir_all(dir.join("lo")).unwrap(); // loopback must be ignored
        fs::write(dir.join("eth0/operstate"), "up\n").unwrap();
        fs::write(dir.join("wlan0/operstate"), "down\n").unwrap();

        let mut module = module_with_net_dir(&dir);
        module.net_dir = dir.to_string_lossy().into_owned();
        let states = module.interface_states();
        assert_eq!(
            states,
            vec![
                ("eth0".to_string(), "up".to_string()),
                ("wlan0".to_string(), "down".to_string()),
            ]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn network_no_interfaces_reports_na() {
        let dir = std::env::temp_dir().join(format!(
            "i3neu-net-empty-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        let mut module = module_with_net_dir(&dir);
        module.net_dir = dir.to_string_lossy().into_owned();
        assert!(module.interface_states().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn network_wireless_signal_is_parsed() {
        let content = "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE\n face | tu  | link | qual |  misc | ...
wlan0: 0000   2.  -51.  -256.   ...\n";
        let path = std::env::temp_dir().join(format!(
            "i3neu-net-wireless-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::write(&path, content).unwrap();

        let mut module = module_with_net_dir(&path.parent().unwrap());
        module.wireless_path = path.to_string_lossy().into_owned();
        assert_eq!(module.wireless_signal("wlan0"), Some(-51));
        assert_eq!(module.wireless_signal("eth0"), None);
        let _ = fs::remove_file(path);
    }
}
