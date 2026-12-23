//! RAM usage module for the status bar.
//!
//! Reads `/proc/meminfo` and reports the fraction of memory in use as a
//! percentage. If `/proc/meminfo` is unavailable the module reports `RAM N/A`
//! instead of inventing a number.

use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;
use toml::Value;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// Default path to the kernel's memory information.
const DEFAULT_MEMINFO_PATH: &str = "/proc/meminfo";

/// RAM module showing overall memory load as a percentage.
pub struct RamModule {
    meminfo_path: String,
}

impl RamModule {
    pub fn new(config: &crate::config::ModuleConfig) -> Self {
        let meminfo_path = config
            .config
            .get("meminfo_path")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_MEMINFO_PATH)
            .to_string();
        Self { meminfo_path }
    }

    /// Read `MemTotal` and `MemAvailable` from `/proc/meminfo` and compute the
    /// used percentage. Falls back to `MemFree + Buffers + Cached` if
    /// `MemAvailable` is missing (older kernels).
    fn read_usage(&self) -> Option<u8> {
        let text = fs::read_to_string(Path::new(&self.meminfo_path)).ok()?;
        let mut total: Option<u64> = None;
        let mut available: Option<u64> = None;
        let mut free: Option<u64> = None;
        let mut buffers: Option<u64> = None;
        let mut cached: Option<u64> = None;

        for line in text.lines() {
            let Some((key, rest)) = line.split_once(':') else {
                continue;
            };
            let value: u64 = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())?;
            match key.trim() {
                "MemTotal" => total = Some(value),
                "MemAvailable" => available = Some(value),
                "MemFree" => free = Some(value),
                "Buffers" => buffers = Some(value),
                "Cached" => cached = Some(value),
                _ => {}
            }
        }

        let total = total?;
        if total == 0 {
            return None;
        }
        let used = if let Some(available) = available {
            total.saturating_sub(available)
        } else {
            let free = free.or(Some(0)).unwrap_or(0);
            let buffers = buffers.or(Some(0)).unwrap_or(0);
            let cached = cached.or(Some(0)).unwrap_or(0);
            total.saturating_sub(free.saturating_add(buffers).saturating_add(cached))
        };

        Some((used as f64 / total as f64 * 100.0).round() as u8)
    }
}

impl Module for RamModule {
    fn name(&self) -> &str {
        "ram"
    }

    fn update(&mut self, _ctx: &ModuleContext) -> Result<ModuleOutput> {
        let text = match self.read_usage() {
            Some(usage) => format!("RAM {usage}%"),
            None => "RAM N/A".to_string(),
        };
        Ok(ModuleOutput {
            text,
            ..Default::default()
        })
    }

    fn config(&self) -> &HashMap<String, Value> {
        static EMPTY: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(HashMap::new)
    }

    /// Available memory changes slowly. A ten-second cadence is plenty for a
    /// status-bar label and avoids waking the system on every global tick.
    fn refresh_interval(&self) -> Option<Duration> {
        Some(Duration::from_secs(10))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn module_with_meminfo(content: &str) -> (RamModule, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "i3neu-ram-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::write(&path, content).unwrap();
        let mut module = RamModule::new(&crate::config::ModuleConfig {
            name: "ram".to_string(),
            enabled: true,
            config: HashMap::new(),
        });
        module.meminfo_path = path.to_string_lossy().into_owned();
        (module, path)
    }

    #[test]
    fn ram_usage_is_computed_from_mem_available() {
        let content = "MemTotal:       8192000 kB\nMemAvailable:   4096000 kB\n";
        let (module, path) = module_with_meminfo(content);
        assert_eq!(module.read_usage(), Some(50));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn ram_usage_falls_back_to_free_buffers_cached() {
        // Older kernel without MemAvailable.
        let content = "MemTotal:       8192000 kB\nMemFree:        2048000 kB\nBuffers:         512000 kB\nCached:         2048000 kB\n";
        let (module, path) = module_with_meminfo(content);
        // used = 8192000 - (2048000 + 512000 + 2048000) = 3584000 → 43.75 % → 44 %
        assert_eq!(module.read_usage(), Some(44));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn ram_missing_meminfo_reports_none() {
        let (mut module, _path) = module_with_meminfo("");
        module.meminfo_path = "/definitely/does/not/exist/meminfo".to_string();
        assert!(module.read_usage().is_none());
    }
}
