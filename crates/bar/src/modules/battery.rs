//! Battery module for the status bar.

use anyhow::Result;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// Battery state is checked at most every 200 milliseconds.
///
/// This is deliberately independent of the bar's global interval: the clock
/// and workspace labels do not need quarter-second polling, while a charge or
/// charging-state transition does. The 50 ms margin below the 250 ms
/// detection bound leaves room for the bar loop's scheduling jitter.
pub const BATTERY_REFRESH_INTERVAL: Duration = Duration::from_millis(200);

/// Battery module displaying charge level and status.
pub struct BatteryModule {
    show_percentage: bool,
    show_icon: bool,
    low_threshold: u8,
    critical_threshold: u8,
    bat_path: Option<String>,
    /// Discovered batteries and their stable full-capacity values. Discovery
    /// happens once, not on every 200 ms dynamic-state refresh.
    batteries: OnceLock<Vec<CachedBattery>>,
}

struct CachedBattery {
    path: String,
    energy_full: Option<u64>,
    charge_full: Option<u64>,
}

impl BatteryModule {
    pub fn new(config: &crate::config::ModuleConfig) -> Self {
        let show_percentage = config
            .config
            .get("show_percentage")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let show_icon = config
            .config
            .get("show_icon")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let low_threshold = config
            .config
            .get("low_threshold")
            .and_then(|v| v.as_integer())
            .unwrap_or(20) as u8;
        let critical_threshold = config
            .config
            .get("critical_threshold")
            .and_then(|v| v.as_integer())
            .unwrap_or(10) as u8;
        let bat_path = config
            .config
            .get("bat_path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        Self {
            show_percentage,
            show_icon,
            low_threshold,
            critical_threshold,
            bat_path,
            batteries: OnceLock::new(),
        }
    }

    /// Find battery directories in /sys/class/power_supply/
    fn find_batteries(&self) -> Vec<String> {
        let base = Path::new("/sys/class/power_supply");
        let mut batteries = Vec::new();

        if let Some(ref path) = self.bat_path {
            // Use specific path if configured
            if Path::new(path).exists() {
                batteries.push(path.clone());
            }
            return batteries;
        }

        // Auto-detect batteries
        if let Ok(entries) = fs::read_dir(base) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(type_content) = fs::read_to_string(path.join("type")) {
                    if type_content.trim() == "Battery" {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            batteries.push(format!("/sys/class/power_supply/{}", name));
                        }
                    }
                }
            }
        }
        batteries
    }

    /// Read a value from a battery sysfs file.
    fn read_battery_file(&self, bat_path: &str, file: &str) -> Option<String> {
        fs::read_to_string(Path::new(bat_path).join(file))
            .ok()
            .map(|s| s.trim().to_string())
    }

    /// Discover batteries and read their full capacities once. Current charge,
    /// status, and the capacity-file fallback remain dynamic on every update.
    fn batteries(&self) -> &[CachedBattery] {
        self.batteries.get_or_init(|| {
            self.find_batteries()
                .into_iter()
                .map(|path| CachedBattery {
                    energy_full: self
                        .read_battery_file(&path, "energy_full")
                        .and_then(|value| value.parse().ok()),
                    charge_full: self
                        .read_battery_file(&path, "charge_full")
                        .and_then(|value| value.parse().ok()),
                    path,
                })
                .collect()
        })
    }

    /// Get battery info aggregated across all batteries.
    fn get_battery_info(&self) -> Option<BatteryInfo> {
        let batteries = self.batteries();
        if batteries.is_empty() {
            return None;
        }

        let mut total_energy_now = 0u64;
        let mut total_energy_full = 0u64;
        let mut total_charge_now = 0u64;
        let mut total_charge_full = 0u64;
        let mut has_energy = false;
        let mut has_charge = false;
        let mut status = "Unknown".to_string();
        let mut any_charging = false;
        let mut any_discharging = false;

        for bat in batteries {
            // Try energy values first (preferred). Only the current value is
            // dynamic; the full value belongs to the discovery-time snapshot.
            if let (Some(energy_now), Some(energy_full)) = (
                self.read_battery_file(&bat.path, "energy_now"),
                bat.energy_full,
            ) {
                if let Ok(now) = energy_now.parse::<u64>() {
                    total_energy_now += now;
                    total_energy_full += energy_full;
                    has_energy = true;
                }
            }
            // Fallback to charge values
            else if let (Some(charge_now), Some(charge_full)) = (
                self.read_battery_file(&bat.path, "charge_now"),
                bat.charge_full,
            ) {
                if let Ok(now) = charge_now.parse::<u64>() {
                    total_charge_now += now;
                    total_charge_full += charge_full;
                    has_charge = true;
                }
            }

            // Read status
            if let Some(s) = self.read_battery_file(&bat.path, "status") {
                match s.as_str() {
                    "Charging" => any_charging = true,
                    "Discharging" => any_discharging = true,
                    "Full" => status = "Full".to_string(),
                    _ => {}
                }
            }
        }

        // Determine overall status
        if any_charging {
            status = "Charging".to_string();
        } else if any_discharging {
            status = "Discharging".to_string();
        } else if status != "Full" {
            status = "Unknown".to_string();
        }

        // Calculate percentage
        let percentage = if has_energy && total_energy_full > 0 {
            ((total_energy_now as f64 / total_energy_full as f64) * 100.0).round() as u8
        } else if has_charge && total_charge_full > 0 {
            ((total_charge_now as f64 / total_charge_full as f64) * 100.0).round() as u8
        } else {
            // Fallback: try capacity file
            let mut total_capacity = 0u8;
            let mut count = 0;
            for bat in batteries {
                if let Some(cap) = self.read_battery_file(&bat.path, "capacity") {
                    if let Ok(c) = cap.parse::<u8>() {
                        total_capacity += c;
                        count += 1;
                    }
                }
            }
            if count > 0 {
                total_capacity / count
            } else {
                return None;
            }
        };

        Some(BatteryInfo {
            percentage: percentage.min(100),
            status,
            charging: any_charging,
        })
    }
}

struct BatteryInfo {
    percentage: u8,
    status: String,
    charging: bool,
}

impl Module for BatteryModule {
    fn name(&self) -> &str {
        "battery"
    }

    fn refresh_interval(&self) -> Option<Duration> {
        Some(BATTERY_REFRESH_INTERVAL)
    }

    fn update(&mut self, _ctx: &ModuleContext) -> Result<ModuleOutput> {
        let output = if let Some(info) = self.get_battery_info() {
            let mut parts = Vec::new();

            // Icon based on status and percentage
            if self.show_icon {
                let icon = if info.charging {
                    "⚡"
                } else if info.status == "Full" {
                    "🔋"
                } else if info.percentage <= self.critical_threshold {
                    "🪫"
                } else {
                    "🔋"
                };
                parts.push(icon.to_string());
            }

            if self.show_percentage {
                parts.push(format!("{}%", info.percentage));
            }

            let text = parts.join(" ");
            let urgent = info.percentage <= self.critical_threshold && !info.charging;
            // Warning state for low battery (between low_threshold and critical_threshold)
            let warning = info.percentage <= self.low_threshold
                && info.percentage > self.critical_threshold
                && !info.charging;

            // Set color based on battery state
            let fg = if urgent {
                Some("#ff0000".to_string()) // Red for critical
            } else if warning {
                Some("#ffff00".to_string()) // Yellow for warning
            } else {
                None // Use default foreground
            };

            ModuleOutput {
                text,
                fg,
                urgent,
                warning,
                ..Default::default()
            }
        } else {
            // No battery found (desktop PC)
            ModuleOutput {
                text: String::new(),
                ..Default::default()
            }
        };

        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use toml::Value;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn fixture() -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("i3neu-battery-test-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("create battery fixture directory");
        fs::write(path.join("capacity"), "42\n").expect("write battery capacity");
        path
    }

    fn module(path: &Path) -> BatteryModule {
        let mut config = HashMap::new();
        config.insert(
            "bat_path".to_string(),
            Value::String(path.to_string_lossy().into_owned()),
        );
        BatteryModule::new(&crate::config::ModuleConfig {
            name: "battery".to_string(),
            enabled: true,
            config,
        })
    }

    #[test]
    fn charging_state_is_re_read_without_a_long_cache() {
        let path = fixture();
        fs::write(path.join("status"), "Charging\n").expect("write charging status");

        let module = module(&path);
        let charging = module
            .get_battery_info()
            .expect("battery fixture must be readable");
        assert_eq!(charging.percentage, 42);
        assert_eq!(charging.status, "Charging");
        assert!(charging.charging);

        fs::write(path.join("status"), "Discharging\n").expect("write discharging status");
        let discharging = module
            .get_battery_info()
            .expect("battery fixture must remain readable");
        assert_eq!(discharging.status, "Discharging");
        assert!(!discharging.charging);

        fs::write(path.join("capacity"), "84\n").expect("update battery capacity");
        let updated = module
            .get_battery_info()
            .expect("battery capacity must remain readable");
        assert_eq!(updated.percentage, 84);

        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn full_energy_is_cached_while_current_energy_is_dynamic() {
        let path = fixture();
        fs::write(path.join("energy_now"), "50\n").expect("write current energy");
        fs::write(path.join("energy_full"), "100\n").expect("write full energy");

        let module = module(&path);
        let initial = module
            .get_battery_info()
            .expect("energy files must be readable");
        assert_eq!(initial.percentage, 50);

        // A later rewrite of the stable full value must not be observed on the
        // 200 ms path, while the current value still is.
        fs::write(path.join("energy_full"), "200\n").expect("rewrite full energy");
        fs::write(path.join("energy_now"), "75\n").expect("update current energy");
        let updated = module
            .get_battery_info()
            .expect("energy files must remain readable");
        assert_eq!(updated.percentage, 75);

        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn full_charge_is_cached_while_current_charge_is_dynamic() {
        let path = fixture();
        fs::write(path.join("charge_now"), "25\n").expect("write current charge");
        fs::write(path.join("charge_full"), "50\n").expect("write full charge");

        let module = module(&path);
        let initial = module
            .get_battery_info()
            .expect("charge files must be readable");
        assert_eq!(initial.percentage, 50);

        fs::write(path.join("charge_full"), "100\n").expect("rewrite full charge");
        fs::write(path.join("charge_now"), "40\n").expect("update current charge");
        let updated = module
            .get_battery_info()
            .expect("charge files must remain readable");
        assert_eq!(updated.percentage, 80);

        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn battery_uses_a_dedicated_cadence_within_the_detection_bound() {
        let path = fixture();
        fs::write(path.join("status"), "Full\n").expect("write battery status");
        let module = module(&path);
        assert_eq!(module.refresh_interval(), Some(BATTERY_REFRESH_INTERVAL));
        assert_eq!(BATTERY_REFRESH_INTERVAL, Duration::from_millis(200));
        assert!(BATTERY_REFRESH_INTERVAL <= Duration::from_millis(250));
        let _ = fs::remove_dir_all(path);
    }
}
