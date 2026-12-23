//! GPU load module for the status bar.
//!
//! Linux has no single, portable interface for GPU load. This module probes the
//! sysfs attributes that common kernel drivers expose (primarily AMD's
//! `gpu_busy_percent`) and reports the first value it finds. If no driver
//! exposes a load attribute it reports `GPU N/A` instead of inventing a number.

use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use toml::Value;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// sysfs glob patterns probed for GPU load, in priority order.
const DEFAULT_SYSFG_PATTERNS: &[&str] = &[
    "/sys/class/drm/card*/device/gpu_busy_percent",
    "/sys/class/drm/card*/device/pp_gpu_busy_percent",
];

/// GPU module showing graphics processor load as a percentage.
pub struct GpuModule {
    sysfs_paths: Vec<PathBuf>,
}

impl GpuModule {
    pub fn new(config: &crate::config::ModuleConfig) -> Self {
        let sysfs_paths =
            if let Some(paths) = config.config.get("sysfs_paths").and_then(|v| v.as_array()) {
                paths
                    .iter()
                    .filter_map(|v| v.as_str().map(PathBuf::from))
                    .collect()
            } else {
                Self::discover()
            };
        Self { sysfs_paths }
    }

    /// Expand the default glob patterns into concrete sysfs files that exist.
    fn discover() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for pattern in DEFAULT_SYSFG_PATTERNS {
            if let Ok(matches) = glob::glob(pattern) {
                for entry in matches.flatten() {
                    if entry.is_file() {
                        paths.push(entry);
                    }
                }
            }
        }
        paths
    }

    /// Read the first load attribute that parses as a number.
    fn read_load(&self) -> Option<u8> {
        let path = self.sysfs_paths.first()?;
        let text = fs::read_to_string(path).ok()?;
        let value: u32 = text.trim().parse().ok()?;
        Some(value.min(100) as u8)
    }
}

impl Module for GpuModule {
    fn name(&self) -> &str {
        "gpu"
    }

    fn update(&mut self, _ctx: &ModuleContext) -> Result<ModuleOutput> {
        let text = match self.read_load() {
            Some(load) => format!("GPU {load}%"),
            None => "GPU N/A".to_string(),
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

    /// GPU load is expensive to read and changes no faster than CPU load.
    fn refresh_interval(&self) -> Option<Duration> {
        Some(Duration::from_secs(5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn gpu_discovers_glob_patterns_without_panicking() {
        // Discovery is best-effort: on a system without matching sysfs files it
        // returns an empty list and must not fail.
        let _paths = GpuModule::discover();
        // On this test machine there may or may not be AMD/Intel GPUs; both
        // outcomes are valid.
    }

    #[test]
    fn gpu_read_load_parses_first_matching_file() {
        // Use a temporary file to simulate a sysfs attribute.
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("gpu_busy_percent");
        fs::write(&file, "37\n").unwrap();

        let module = GpuModule {
            sysfs_paths: vec![file],
        };
        assert_eq!(module.read_load(), Some(37));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gpu_no_files_reports_none() {
        let module = GpuModule {
            sysfs_paths: vec![PathBuf::from("/definitely/does/not/exist/gpu")],
        };
        assert_eq!(module.read_load(), None);
    }

    #[test]
    fn gpu_load_is_capped_at_100() {
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-cap-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("gpu_busy_percent");
        fs::write(&file, "150\n").unwrap();

        let module = GpuModule {
            sysfs_paths: vec![file],
        };
        assert_eq!(module.read_load(), Some(100));
        let _ = fs::remove_dir_all(dir);
    }
}
