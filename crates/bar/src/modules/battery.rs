//! Battery module for the status bar.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use toml::Value;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// Battery module displaying charge level and status.
pub struct BatteryModule {
    show_percentage: bool,
    show_icon: bool,
    low_threshold: u8,
    critical_threshold: u8,
    bat_path: Option<String>,
    last_update: std::time::Instant,
    cached_output: Option<ModuleOutput>,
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
            last_update: std::time::Instant::now(),
            cached_output: None,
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

    /// Get battery info aggregated across all batteries.
    fn get_battery_info(&self) -> Option<BatteryInfo> {
        let batteries = self.find_batteries();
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

        for bat in &batteries {
            // Try energy values first (preferred)
            if let (Some(energy_now), Some(energy_full)) = (
                self.read_battery_file(bat, "energy_now"),
                self.read_battery_file(bat, "energy_full"),
            ) {
                if let (Ok(now), Ok(full)) = (energy_now.parse::<u64>(), energy_full.parse::<u64>())
                {
                    total_energy_now += now;
                    total_energy_full += full;
                    has_energy = true;
                }
            }
            // Fallback to charge values
            else if let (Some(charge_now), Some(charge_full)) = (
                self.read_battery_file(bat, "charge_now"),
                self.read_battery_file(bat, "charge_full"),
            ) {
                if let (Ok(now), Ok(full)) = (charge_now.parse::<u64>(), charge_full.parse::<u64>())
                {
                    total_charge_now += now;
                    total_charge_full += full;
                    has_charge = true;
                }
            }

            // Read status
            if let Some(s) = self.read_battery_file(bat, "status") {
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
            for bat in &batteries {
                if let Some(cap) = self.read_battery_file(bat, "capacity") {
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

    fn update(&mut self, _ctx: &ModuleContext) -> Result<ModuleOutput> {
        // Cache for 10 seconds to avoid excessive sysfs reads
        if let Some(cached) = &self.cached_output {
            if self.last_update.elapsed().as_secs() < 10 {
                return Ok(cached.clone());
            }
        }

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

        self.cached_output = Some(output.clone());
        self.last_update = std::time::Instant::now();
        Ok(output)
    }
}
