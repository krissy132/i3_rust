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
        Self::discover_with_patterns(DEFAULT_SYSFG_PATTERNS)
    }

    /// Expand the given glob patterns into concrete files that exist.
    ///
    /// This is factored out of [`discover`] so it can be tested with
    /// temporary directories instead of real sysfs paths.
    fn discover_with_patterns(patterns: &[&str]) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for pattern in patterns {
            if let Ok(matches) = glob::glob(pattern) {
                for entry in matches.flatten() {
                    if entry.is_file() && seen.insert(entry.clone()) {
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
    fn gpu_discovers_matching_files() {
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-discover-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("class/drm/card0/device")).unwrap();
        fs::create_dir_all(dir.join("class/drm/card1/device")).unwrap();
        fs::write(dir.join("class/drm/card0/device/gpu_busy_percent"), "42\n").unwrap();
        fs::write(dir.join("class/drm/card1/device/gpu_busy_percent"), "17\n").unwrap();

        let pattern = format!("{}/class/drm/card*/device/gpu_busy_percent", dir.display());
        let paths = GpuModule::discover_with_patterns(&[&pattern]);

        assert_eq!(paths.len(), 2, "expected two matching GPU sysfs files");
        for path in &paths {
            assert!(
                path.is_file(),
                "discovered path must be an existing file: {path:?}"
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gpu_ignores_non_matching_files() {
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-ignore-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("class/drm/card0/device")).unwrap();
        fs::write(dir.join("class/drm/card0/device/gpu_busy_percent"), "42\n").unwrap();
        fs::write(
            dir.join("class/drm/card0/device/other_file"),
            "not a gpu file\n",
        )
        .unwrap();
        fs::write(dir.join("unrelated.txt"), "ignore me\n").unwrap();

        let pattern = format!("{}/class/drm/card*/device/gpu_busy_percent", dir.display());
        let paths = GpuModule::discover_with_patterns(&[&pattern]);

        assert_eq!(paths.len(), 1, "only the matching file should be found");
        assert_eq!(paths[0].file_name().unwrap(), "gpu_busy_percent");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gpu_handles_nonexistent_directories() {
        let pattern = "/definitely/does/not/exist/class/drm/card*/device/gpu_busy_percent";
        let paths = GpuModule::discover_with_patterns(&[pattern]);
        assert!(
            paths.is_empty(),
            "non-existent directories must yield no results"
        );
    }

    #[test]
    fn gpu_handles_empty_directories() {
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-empty-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("class/drm/card0/device")).unwrap();

        let pattern = format!("{}/class/drm/card*/device/gpu_busy_percent", dir.display());
        let paths = GpuModule::discover_with_patterns(&[&pattern]);
        assert!(paths.is_empty(), "empty directories must yield no results");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gpu_invalid_glob_does_not_panic() {
        // An invalid glob pattern must not cause a panic; glob::glob returns
        // an error which is ignored, yielding an empty result.
        let paths = GpuModule::discover_with_patterns(&["[invalid"]);
        assert!(paths.is_empty());
    }

    #[test]
    fn gpu_only_returns_existing_files() {
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-existing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("class/drm/card0/device")).unwrap();
        fs::write(dir.join("class/drm/card0/device/gpu_busy_percent"), "99\n").unwrap();

        let pattern = format!("{}/class/drm/card*/device/gpu_busy_percent", dir.display());
        let paths = GpuModule::discover_with_patterns(&[&pattern]);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].is_file());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gpu_discovers_only_existing_files() {
        // Discovery is best-effort: on a system without matching sysfs files it
        // returns an empty list and must not fail. On systems with GPU sysfs
        // attributes it returns concrete paths; every returned path must point
        // to an existing file.
        let paths = GpuModule::discover();
        for path in &paths {
            assert!(
                path.is_file(),
                "discovered GPU sysfs path must be an existing file: {path:?}"
            );
        }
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

    #[test]
    fn gpu_deduplicates_same_file_found_by_two_patterns() {
        // The same file must be returned exactly once even when two
        // different glob patterns match it.
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-dedup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("class/drm/card0/device")).unwrap();
        fs::write(dir.join("class/drm/card0/device/gpu_busy_percent"), "42\n").unwrap();

        let base = dir.display();
        let pattern1 = format!("{base}/class/drm/card*/device/gpu_busy_percent");
        let pattern2 = format!("{base}/class/drm/card0/device/*");
        let paths = GpuModule::discover_with_patterns(&[&pattern1, &pattern2]);

        assert_eq!(
            paths.len(),
            1,
            "the same file found by two patterns must be returned once"
        );
        assert_eq!(paths[0].file_name().unwrap(), "gpu_busy_percent");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gpu_deduplicates_overlapping_patterns() {
        // Multiple overlapping patterns must not produce duplicate paths.
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-overlap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("class/drm/card0/device")).unwrap();
        fs::create_dir_all(dir.join("class/drm/card1/device")).unwrap();
        fs::write(dir.join("class/drm/card0/device/gpu_busy_percent"), "42\n").unwrap();
        fs::write(dir.join("class/drm/card1/device/gpu_busy_percent"), "17\n").unwrap();
        fs::write(
            dir.join("class/drm/card0/device/pp_gpu_busy_percent"),
            "99\n",
        )
        .unwrap();

        let base = dir.display();
        let pattern1 = format!("{base}/class/drm/card*/device/gpu_busy_percent");
        let pattern2 = format!("{base}/class/drm/card*/device/pp_gpu_busy_percent");
        let pattern3 = format!("{base}/class/drm/card0/device/*");
        let paths = GpuModule::discover_with_patterns(&[&pattern1, &pattern2, &pattern3]);

        // Expected unique files: card0/gpu_busy_percent, card1/gpu_busy_percent,
        // card0/pp_gpu_busy_percent — card0/gpu_busy_percent is matched by all
        // three patterns but must appear only once.
        assert_eq!(paths.len(), 3);
        let card0_gpu = dir.join("class/drm/card0/device/gpu_busy_percent");
        let card1_gpu = dir.join("class/drm/card1/device/gpu_busy_percent");
        let card0_pp = dir.join("class/drm/card0/device/pp_gpu_busy_percent");
        assert!(paths.contains(&card0_gpu), "card0/gpu_busy_percent missing");
        assert!(paths.contains(&card1_gpu), "card1/gpu_busy_percent missing");
        assert!(
            paths.contains(&card0_pp),
            "card0/pp_gpu_busy_percent missing"
        );
        // card0/gpu_busy_percent is matched by all three patterns but must
        // appear only once.
        let card0_gpu_count = paths.iter().filter(|p| **p == card0_gpu).count();
        assert_eq!(
            card0_gpu_count, 1,
            "card0/gpu_busy_percent must appear exactly once"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gpu_keeps_stable_order_after_deduplication() {
        // Results must keep the order of first discovery, not an unstable
        // HashSet iteration order.
        let dir = std::env::temp_dir().join(format!(
            "i3neu-gpu-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("class/drm/card0/device")).unwrap();
        fs::create_dir_all(dir.join("class/drm/card1/device")).unwrap();
        fs::write(dir.join("class/drm/card0/device/gpu_busy_percent"), "42\n").unwrap();
        fs::write(dir.join("class/drm/card1/device/gpu_busy_percent"), "17\n").unwrap();

        let base = dir.display();
        // Pattern 1 matches card0 first, then card1. Pattern 2 overlaps but
        // returns the same files, so order comes from pattern 1.
        let pattern1 = format!("{base}/class/drm/card*/device/gpu_busy_percent");
        let pattern2 = format!("{base}/class/drm/card*/device/gpu_busy_percent");
        let paths = GpuModule::discover_with_patterns(&[&pattern1, &pattern2]);

        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0].file_name().unwrap(), "gpu_busy_percent");
        assert_eq!(paths[1].file_name().unwrap(), "gpu_busy_percent");
        // card0 must come before card1 because pattern 1 enumerates card0 first.
        assert!(paths[0].to_string_lossy().contains("card0"));
        assert!(paths[1].to_string_lossy().contains("card1"));
        let _ = fs::remove_dir_all(dir);
    }
}
