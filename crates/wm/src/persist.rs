//! Crash-recovery state file: format, hermetic path resolution, atomic writes.
//!
//! The file holds everything the WM needs to rebuild its session on the same
//! X server: versioned [`WorkspaceSnapshot`]s for all workspaces plus the session
//! policy state (per-workspace next split orientations, current workspace) and
//! the X-session token (see [`crate::x11`]).
//!
//! Design rules:
//!
//! - **Never blocks the event loop**: [`Persister`] owns a dedicated writer
//!   thread and a *latest wins* slot. The event loop hands over a new state and
//!   returns immediately; a burst of changes coalesces into one write.
//! - **Never visible half-written**: the new content goes to a temp file in
//!   the target directory, is `fsync`ed, then `rename`d over the target.
//! - **Never fatal**: every load error yields `None` (empty session, warning in
//!   the log) and moves the unusable file aside as `*.corrupt`; every write
//!   error is logged once and the WM keeps running.
//! - **Only this user can read it**: files are created with mode `0600` on
//!   Unix. Window ids and titles are not sensitive, but a state file is still
//!   private session data.
//!
//! ## Format versions
//!
//! - **Version 1** (pre-workspaces): single `tree` + `next_orientation` fields.
//! - **Version 2** (workspaces): `workspaces: HashMap<u32, TreeSnapshot>`,
//!   `current_workspace`, `workspace_policies: HashMap<u32, WorkspacePolicyState>`,
//!   plus separate `workspace_floating` and `workspace_fullscreen` maps.
//! - **Version 3** (unified registry): `workspaces: HashMap<u32, WorkspaceSnapshot>`,
//!   where each `WorkspaceSnapshot` contains both the tree and the complete
//!   window registry (all windows with their state, geometry, title).
//! - **Version 4** (n-ary container tree): the same unified workspace schema,
//!   with the legacy binary tree replaced by `ContainerTreeSnapshot`.
//!
//! Migration from version 1 to 2 wraps the single tree into workspace 1, sets
//! `current_workspace = 1`, and copies `next_orientation` as the policy for
//! workspace 1.
//!
//! Migration from version 2 to 3 reconstructs the unified registry from the
//! separate tree + floating + fullscreen maps. Version 3 is then converted to
//! the n-ary container schema used by version 4.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::registry::{LegacyWorkspaceSnapshot, WindowBaseState, WindowEntry, WorkspaceSnapshot};
use i3neu_wm_core::{
    ContainerSnapshotError, ContainerSnapshotNode, ContainerTreeSnapshot, Orientation, Rect,
    SnapshotError, SnapshotNode, TreeSnapshot, container_snapshot_from_legacy,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Environment variable that overrides the state file path (tests and users
/// with a non-standard XDG layout). The CLI flag takes precedence.
pub const STATE_PATH_ENV_VAR: &str = "I3NEU_STATE_PATH";

/// The state-file format version this build writes.
///
/// Version 4 stores the n-ary `ContainerTreeSnapshot` per workspace. Versions
/// 1–3 remain readable through the migration chain below.
pub const STATE_VERSION: u32 = 4;

/// Upper bound on the state file size that is read at startup.
///
/// A legitimate snapshot has at most [`i3neu_wm_core::MAX_SNAPSHOT_NODES`]
/// nodes; even with very long window titles (which are *not* stored) and JSON
/// overhead this stays far below the limit. Refusing larger files protects
/// startup from forged inputs.
pub const MAX_STATE_BYTES: u64 = 1024 * 1024;

// ──────────────────────────────────────────────────────────────
// Version 1 (pre-workspaces)
// ──────────────────────────────────────────────────────────────

/// Version 1 state format (pre-workspaces).
#[derive(Debug, Deserialize)]
struct PersistedStateV1 {
    version: u32,
    session_token: String,
    next_orientation: Orientation,
    tree: TreeSnapshot,
}

// ──────────────────────────────────────────────────────────────
// Version 2 (workspaces with separate floating/fullscreen maps)
// ──────────────────────────────────────────────────────────────

/// Per-workspace policy state that is persisted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspacePolicyState {
    /// Orientation for the next window insertion (session policy state).
    pub next_orientation: Orientation,
}

/// Floating window state for a workspace (v2 format).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceFloatingState {
    /// Floating window IDs and their geometries.
    pub windows: HashMap<u32, Rect>,
}

/// Fullscreen window state for a workspace (v2 format).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceFullscreenState {
    /// Fullscreen window IDs and their saved geometries (before fullscreen).
    pub windows: HashMap<u32, Rect>,
}

/// Version 2 state format (workspaces with separate maps).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedStateV2 {
    /// Format version; see [`STATE_VERSION`].
    pub version: u32,
    /// Random token identifying the X server session that owns the window ids.
    pub session_token: String,
    /// The currently visible workspace number (1-99).
    pub current_workspace: u32,
    /// Per-workspace tree snapshots.
    pub workspaces: HashMap<u32, TreeSnapshot>,
    /// Per-workspace policy state (next_orientation).
    pub workspace_policies: HashMap<u32, WorkspacePolicyState>,
    /// Per-workspace floating window state (window IDs and geometries).
    #[serde(default)]
    pub workspace_floating: HashMap<u32, WorkspaceFloatingState>,
    /// Per-workspace fullscreen window state (window IDs and saved geometries).
    #[serde(default)]
    pub workspace_fullscreen: HashMap<u32, WorkspaceFullscreenState>,
}

// ──────────────────────────────────────────────────────────────
// Version 3 (unified registry per workspace)
// ──────────────────────────────────────────────────────────────

/// Version 3 state format (legacy binary tree per workspace).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedStateV3 {
    /// Format version (= 3).
    pub version: u32,
    /// Random token identifying the X server session that owns the window ids.
    pub session_token: String,
    /// The currently visible workspace number (1-99).
    pub current_workspace: u32,
    /// Per-workspace legacy snapshots (binary tree + registry).
    pub workspaces: HashMap<u32, LegacyWorkspaceSnapshot>,
}

// ──────────────────────────────────────────────────────────────
// Version 4 (n-ary container tree per workspace)
// ──────────────────────────────────────────────────────────────

/// Version 4 state format (n-ary container snapshot per workspace).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedStateV4 {
    /// Format version (= 4).
    pub version: u32,
    /// Random token identifying the X server session that owns the window ids.
    pub session_token: String,
    /// The currently visible workspace number (1-99).
    pub current_workspace: u32,
    /// Per-workspace unified snapshots (container tree + registry).
    pub workspaces: HashMap<u32, WorkspaceSnapshot>,
}

/// Current persisted state format (version 4).
pub type PersistedState = PersistedStateV4;

// ──────────────────────────────────────────────────────────────
// Migration implementations
// ──────────────────────────────────────────────────────────────

impl PersistedStateV2 {
    /// Migrate a version 1 state to version 2.
    fn migrate_from_v1(v1: PersistedStateV1) -> Self {
        let mut workspaces = HashMap::new();
        workspaces.insert(1, v1.tree);
        let mut workspace_policies = HashMap::new();
        workspace_policies.insert(
            1,
            WorkspacePolicyState {
                next_orientation: v1.next_orientation,
            },
        );
        Self {
            version: 2,
            session_token: v1.session_token,
            current_workspace: 1,
            workspaces,
            workspace_policies,
            workspace_floating: HashMap::new(),
            workspace_fullscreen: HashMap::new(),
        }
    }
}

impl PersistedStateV3 {
    /// Migrate a version 2 state to version 3 (unified registry).
    fn migrate_from_v2(v2: PersistedStateV2) -> Result<Self, MigrationError> {
        let mut workspaces = HashMap::new();

        for (ws_num, tree_snapshot) in v2.workspaces {
            // Version 2 did not have a separate per-workspace focus field, but
            // its tree snapshot already records the focused tiled window.
            // Preserve that focus instead of dropping it during migration.
            let tree_focus = tree_snapshot.focused.map(|window| window.0);

            // Extract tiled window IDs from tree snapshot
            let tiled_ids: HashSet<u32> = tree_snapshot
                .nodes
                .iter()
                .filter_map(|n| match n {
                    SnapshotNode::Leaf { window, .. } => Some(window.0),
                    _ => None,
                })
                .collect();

            // Floating windows from v2
            let floating_map = v2
                .workspace_floating
                .get(&ws_num)
                .map(|fs| fs.windows.clone())
                .unwrap_or_default();

            // Fullscreen windows from v2
            let fullscreen_map = v2
                .workspace_fullscreen
                .get(&ws_num)
                .map(|fs| fs.windows.clone())
                .unwrap_or_default();

            // Build registry entries
            let mut registry = Vec::new();

            // Tiled windows from tree
            for id in tiled_ids {
                let mut entry = WindowEntry::new_tiled(id, ws_num, String::new());
                if fullscreen_map.contains_key(&id) {
                    entry.state.fullscreen = true;
                    entry.fullscreen_saved_geometry = fullscreen_map.get(&id).copied();
                }
                registry.push(entry);
            }

            // Floating windows
            for (id, geom) in floating_map {
                let mut entry = WindowEntry::new_floating(id, ws_num, String::new(), geom);
                if fullscreen_map.contains_key(&id) {
                    entry.state.fullscreen = true;
                    entry.fullscreen_saved_geometry = fullscreen_map.get(&id).copied();
                }
                registry.push(entry);
            }

            // Next orientation from policy
            let next_orient = v2
                .workspace_policies
                .get(&ws_num)
                .map(|p| p.next_orientation)
                .unwrap_or(Orientation::Vertical);

            // Build the legacy v3 workspace snapshot. It is converted to v4
            // only after the complete v3 state has been assembled.
            workspaces.insert(
                ws_num,
                LegacyWorkspaceSnapshot {
                    tree: tree_snapshot,
                    registry,
                    next_orientation: next_orient,
                    focused: tree_focus,
                },
            );
        }

        Ok(Self {
            version: 3,
            session_token: v2.session_token,
            current_workspace: v2.current_workspace,
            workspaces,
        })
    }
}

impl PersistedStateV4 {
    /// Migrate a version 3 state to version 4 (n-ary container snapshots).
    fn migrate_from_v3(v3: PersistedStateV3) -> Result<Self, MigrationError> {
        let mut workspaces = HashMap::new();
        for (number, workspace) in v3.workspaces {
            let tree = container_snapshot_from_legacy(&workspace.tree).map_err(|err| {
                MigrationError::Other(format!(
                    "workspace {number} could not be migrated to the container format: {err}"
                ))
            })?;

            // Older formats did not always persist a per-workspace focus.
            // Keep an explicit focus, but synthesize one when it is absent so
            // the migrated workspace still has a usable, deterministic focus.
            // A tiled branch wins; a floating-only workspace uses its lowest
            // window id.
            let focused = workspace.focused.or_else(|| {
                container_focused_window(&tree).or_else(|| {
                    workspace
                        .registry
                        .iter()
                        .filter(|entry| entry.state.base_state() == WindowBaseState::Floating)
                        .map(|entry| entry.id)
                        .min()
                })
            });

            workspaces.insert(
                number,
                WorkspaceSnapshot {
                    tree,
                    registry: workspace.registry,
                    next_orientation: workspace.next_orientation,
                    focused,
                },
            );
        }
        Ok(Self {
            version: STATE_VERSION,
            session_token: v3.session_token,
            current_workspace: v3.current_workspace,
            workspaces,
        })
    }
}

// ──────────────────────────────────────────────────────────────
// Migration error
// ──────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("failed to migrate state: {0}")]
    Other(String),
}

// ──────────────────────────────────────────────────────────────
// StateError (unchanged)
// ──────────────────────────────────────────────────────────────

/// Everything that can go wrong while reading or writing the state file.
#[derive(Debug, Error)]
pub enum StateError {
    /// The state file does not exist yet (the normal first start).
    #[error("state file {} does not exist", .0.display())]
    NotFound(PathBuf),
    /// The state file is larger than [`MAX_STATE_BYTES`].
    #[error(
        "state file {} is too large ({size} bytes, limit {limit})",
        path.display()
    )]
    TooLarge {
        /// The file that was refused.
        path: PathBuf,
        /// Its size in bytes.
        size: u64,
        /// The configured limit.
        limit: u64,
    },
    /// Opening, reading or writing failed.
    #[error("state file {} could not be accessed: {source}", path.display())]
    Io {
        /// The path involved.
        path: PathBuf,
        /// The underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// The file is not valid JSON for the expected format.
    #[error("state file {} is not valid state JSON: {source}", path.display())]
    Json {
        /// The file that failed to parse.
        path: PathBuf,
        /// The serde error.
        #[source]
        source: serde_json::Error,
    },
    /// The file was written by another format version.
    #[error("unsupported state version {found} (this build supports {supported})")]
    UnsupportedVersion {
        /// Version found in the file.
        found: u32,
        /// Version this build writes and understands.
        supported: u32,
    },
    /// The session token is missing, which makes safe restoration impossible.
    #[error("state file has an empty session token")]
    EmptyToken,
    /// The embedded legacy tree snapshot is invalid.
    #[error("state tree is invalid: {0}")]
    InvalidTree(#[from] SnapshotError),
    /// The embedded n-ary container snapshot is invalid.
    #[error("state container tree is invalid: {0}")]
    InvalidContainerTree(#[from] ContainerSnapshotError),
    /// The state is structurally valid JSON but its cross-references are not.
    #[error("state snapshot is inconsistent: {0}")]
    InvalidState(String),
    /// The state path has no usable parent directory / file name.
    #[error("state path {} has no usable directory or file name", .0.display())]
    InvalidPath(PathBuf),
    /// Migration from older version failed.
    #[error("state migration failed: {0}")]
    Migration(#[from] MigrationError),
}

// ──────────────────────────────────────────────────────────────
// Path resolution (unchanged)
// ──────────────────────────────────────────────────────────────

/// Resolve the state file path: explicit CLI arg → [`STATE_PATH_ENV_VAR`] →
/// XDG state directory (`state_dir()`, falling back to `data_local_dir()`).
///
/// Returns `None` only if no XDG directory can be determined at all; the WM
/// then runs without persistence instead of refusing to start.
pub fn resolve_state_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Ok(from_env) = std::env::var(STATE_PATH_ENV_VAR)
        && !from_env.is_empty()
    {
        return Some(PathBuf::from(from_env));
    }
    directories::ProjectDirs::from("", "", "i3neu").map(|dirs| {
        let dir = dirs.state_dir().unwrap_or_else(|| dirs.data_local_dir());
        dir.join("state.json")
    })
}

// ──────────────────────────────────────────────────────────────
// Load & validation
// ──────────────────────────────────────────────────────────────

/// Read and fully validate the state file.
///
/// Every validation step happens before the caller can use the result:
/// version, size limit, JSON schema, session token presence and the embedded
/// tree snapshot (structure, ratios, focus, depth/count limits).
///
/// Supports migration from version 1 → 2 → 3 → 4.
pub fn load_state(path: &Path) -> Result<PersistedStateV4, StateError> {
    let bytes = read_state_bytes(path)?;
    decode_state_bytes(path, &bytes)
}

/// Read a state file once, enforcing the size limit before and while reading.
fn read_state_bytes(path: &Path) -> Result<Vec<u8>, StateError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(StateError::NotFound(path.to_path_buf()));
        }
        Err(source) => {
            return Err(StateError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let size = file
        .metadata()
        .map_err(|source| StateError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    if size > MAX_STATE_BYTES {
        return Err(StateError::TooLarge {
            path: path.to_path_buf(),
            size,
            limit: MAX_STATE_BYTES,
        });
    }

    // `take` is a second guard: even if the file grows between metadata and
    // read (or metadata lies), we never read more than one byte past the
    // limit and then reject it.
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| StateError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(StateError::TooLarge {
            path: path.to_path_buf(),
            size: bytes.len() as u64,
            limit: MAX_STATE_BYTES,
        });
    }
    Ok(bytes)
}

/// Decode and validate already-read state bytes, migrating older formats.
fn decode_state_bytes(path: &Path, bytes: &[u8]) -> Result<PersistedStateV4, StateError> {
    // Try the current format first. A syntactically valid v4 document with an
    // invalid or unsupported version is rejected immediately; it is never
    // reinterpreted as an older format. Keep the decode error around so the
    // final diagnostic never has to unwrap a successfully decoded value.
    let v4_error = match serde_json::from_slice::<PersistedStateV4>(bytes) {
        Ok(state) => {
            validate_state_v4(&state)?;
            return Ok(state);
        }
        Err(err) => err,
    };

    // Version 3: migrate the binary tree to the n-ary container schema.
    let v3_result = serde_json::from_slice::<PersistedStateV3>(bytes);
    if let Ok(v3) = v3_result {
        if v3.version != 3 {
            return Err(StateError::UnsupportedVersion {
                found: v3.version,
                supported: STATE_VERSION,
            });
        }
        validate_state_v3(&v3)?;
        let migrated = PersistedStateV4::migrate_from_v3(v3)?;
        validate_state_v4(&migrated)?;
        return Ok(migrated);
    }

    // Version 2: v2 -> v3 -> v4.
    let v2_result = serde_json::from_slice::<PersistedStateV2>(bytes);
    if let Ok(v2) = v2_result {
        if v2.version != 2 {
            return Err(StateError::UnsupportedVersion {
                found: v2.version,
                supported: STATE_VERSION,
            });
        }
        let v3 = PersistedStateV3::migrate_from_v2(v2)?;
        validate_state_v3(&v3)?;
        let migrated = PersistedStateV4::migrate_from_v3(v3)?;
        validate_state_v4(&migrated)?;
        return Ok(migrated);
    }

    // Version 1: v1 -> v2 -> v3 -> v4.
    let v1_result = serde_json::from_slice::<PersistedStateV1>(bytes);
    if let Ok(v1) = v1_result {
        if v1.version != 1 {
            return Err(StateError::UnsupportedVersion {
                found: v1.version,
                supported: STATE_VERSION,
            });
        }
        let v2 = PersistedStateV2::migrate_from_v1(v1);
        let v3 = PersistedStateV3::migrate_from_v2(v2)?;
        validate_state_v3(&v3)?;
        let migrated = PersistedStateV4::migrate_from_v3(v3)?;
        validate_state_v4(&migrated)?;
        return Ok(migrated);
    }

    // Neither version worked - use the current-format error for diagnostics.
    Err(StateError::Json {
        path: path.to_path_buf(),
        source: v4_error,
    })
}

/// Validate a version 4 decoded state independently of the file.
///
/// Besides validating each embedded tree, this checks the cross-references
/// between the tree and registry. A state that passes this function can be
/// restored without guessing which window is tiled, focused, or floating.
pub fn validate_state_v4(state: &PersistedStateV4) -> Result<(), StateError> {
    if state.version != STATE_VERSION {
        return Err(StateError::UnsupportedVersion {
            found: state.version,
            supported: STATE_VERSION,
        });
    }
    if state.session_token.trim().is_empty() {
        return Err(StateError::EmptyToken);
    }
    if !(1..=99).contains(&state.current_workspace) {
        return Err(StateError::InvalidState(format!(
            "current workspace {} is outside the supported range 1..=99",
            state.current_workspace
        )));
    }
    for &num in state.workspaces.keys() {
        if !(1..=99).contains(&num) {
            return Err(StateError::InvalidState(format!(
                "workspace number {num} is outside the supported range 1..=99"
            )));
        }
    }
    if !state.workspaces.contains_key(&state.current_workspace) {
        return Err(StateError::InvalidState(format!(
            "current workspace {} does not exist in the persisted workspaces",
            state.current_workspace
        )));
    }

    // A window may belong to exactly one workspace.
    let mut seen = HashSet::new();
    for (number, snapshot) in &state.workspaces {
        validate_workspace_snapshot(*number, snapshot)?;

        for entry in &snapshot.registry {
            if !seen.insert(entry.id) {
                return Err(StateError::InvalidState(format!(
                    "window {} occurs in more than one registry",
                    entry.id
                )));
            }
        }
    }
    Ok(())
}

/// Validate the tree/registry relationships of one workspace.
fn validate_workspace_snapshot(
    number: u32,
    snapshot: &WorkspaceSnapshot,
) -> Result<(), StateError> {
    snapshot.tree.validate()?;

    let tree_windows = container_leaf_windows(&snapshot.tree);
    let mut registry_windows = HashSet::new();
    let mut tiled_windows = HashSet::new();
    let mut floating_windows = HashSet::new();

    for entry in &snapshot.registry {
        if entry.id == 0 {
            return Err(StateError::InvalidState(format!(
                "workspace {number} contains invalid window id 0"
            )));
        }
        if entry.workspace != number {
            return Err(StateError::InvalidState(format!(
                "workspace {number} contains window {} whose registry workspace is {}",
                entry.id, entry.workspace
            )));
        }
        if !registry_windows.insert(entry.id) {
            return Err(StateError::InvalidState(format!(
                "workspace {number} contains window {} more than once",
                entry.id
            )));
        }

        match entry.state.base_state() {
            WindowBaseState::Tiled => {
                if entry.floating_geometry.is_some() {
                    return Err(StateError::InvalidState(format!(
                        "workspace {number} contains tiled window {} with floating geometry",
                        entry.id
                    )));
                }
                tiled_windows.insert(entry.id);
            }
            WindowBaseState::Floating => {
                let Some(geometry) = entry.floating_geometry else {
                    return Err(StateError::InvalidState(format!(
                        "workspace {number} contains floating window {} without geometry",
                        entry.id
                    )));
                };
                if geometry.is_degenerate() {
                    return Err(StateError::InvalidState(format!(
                        "workspace {number} contains floating window {} with degenerate geometry",
                        entry.id
                    )));
                }
                floating_windows.insert(entry.id);
            }
        }
        if entry
            .fullscreen_saved_geometry
            .is_some_and(|geometry| geometry.is_degenerate())
        {
            return Err(StateError::InvalidState(format!(
                "workspace {number} contains window {} with degenerate fullscreen geometry",
                entry.id
            )));
        }
    }

    if !floating_windows.is_disjoint(&tree_windows) {
        return Err(StateError::InvalidState(format!(
            "workspace {number} has floating windows in the tiling tree"
        )));
    }
    if tree_windows != tiled_windows {
        return Err(StateError::InvalidState(format!(
            "workspace {number} tree/registry tiled windows differ: tree={tree_windows:?}, registry={tiled_windows:?}"
        )));
    }
    if let Some(focused) = snapshot.focused
        && !registry_windows.contains(&focused)
    {
        return Err(StateError::InvalidState(format!(
            "workspace {number} focuses unregistered window {focused}"
        )));
    }
    if registry_windows.is_empty() && snapshot.focused.is_some() {
        return Err(StateError::InvalidState(format!(
            "workspace {number} has a focus but no managed windows"
        )));
    }
    if !registry_windows.is_empty() && snapshot.focused.is_none() {
        return Err(StateError::InvalidState(format!(
            "workspace {number} has managed windows but no focus"
        )));
    }

    let tree_focused_window = if tree_windows.is_empty() {
        if snapshot.tree.focused.is_some() {
            return Err(StateError::InvalidState(format!(
                "workspace {number} has an empty tree but a focused tree node"
            )));
        }
        None
    } else {
        let Some(focused) = container_focused_window(&snapshot.tree) else {
            return Err(StateError::InvalidState(format!(
                "workspace {number} has tiled windows but no focused tree leaf"
            )));
        };
        if !tree_windows.contains(&focused) {
            return Err(StateError::InvalidState(format!(
                "workspace {number} tree focus window {focused} is not a tree leaf"
            )));
        }
        Some(focused)
    };

    // A tiled focus is also the tree's effective focused leaf. A floating
    // focus is an overlay and may leave the last tiled leaf focused underneath
    // it. Fullscreen is only an overlay as well: the base state still decides
    // which branch owns the focus.
    if let Some(focused) = snapshot.focused
        && let Some(entry) = snapshot.registry.iter().find(|entry| entry.id == focused)
        && entry.state.base_state() == WindowBaseState::Tiled
        && tree_focused_window != Some(focused)
    {
        return Err(StateError::InvalidState(format!(
            "workspace {number} focuses tiled window {focused}, but the tree focus is {tree_focused_window:?}"
        )));
    }

    Ok(())
}

/// All client ids represented by leaves in a container snapshot.
fn container_leaf_windows(tree: &ContainerTreeSnapshot) -> HashSet<u32> {
    tree.nodes
        .iter()
        .filter_map(|node| match node {
            ContainerSnapshotNode::Leaf { window, .. } => Some(window.0),
            ContainerSnapshotNode::Container { .. } => None,
        })
        .collect()
}

/// The effective focused client below a container snapshot's focused node.
///
/// The snapshot schema permits a container to own the focus. Its MRU
/// `focus_order` then selects the effective descendant, exactly as the live
/// [`i3neu_wm_core::ContainerTree`] does. The snapshot has already been
/// structurally validated when this helper is called; the visited set is a
/// defensive guard for callers that use the helper independently.
fn container_focused_window(tree: &ContainerTreeSnapshot) -> Option<u32> {
    let mut current = tree.focused?;
    let mut visited = HashSet::new();

    loop {
        if !visited.insert(current) {
            return None;
        }
        match tree.nodes.get(current as usize)? {
            ContainerSnapshotNode::Leaf { window, .. } => return Some(window.0),
            ContainerSnapshotNode::Container { focus_order, .. } => {
                current = *focus_order.first()?;
            }
        }
    }
}

/// Validate a legacy version 3 decoded state before migrating it.
pub fn validate_state_v3(state: &PersistedStateV3) -> Result<(), StateError> {
    if state.version != 3 {
        return Err(StateError::UnsupportedVersion {
            found: state.version,
            supported: 3,
        });
    }
    if state.session_token.trim().is_empty() {
        return Err(StateError::EmptyToken);
    }
    if state.current_workspace == 0 || state.current_workspace > 99 {
        return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
    }
    for &num in state.workspaces.keys() {
        if num == 0 || num > 99 {
            return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
        }
    }
    for snapshot in state.workspaces.values() {
        snapshot.tree.validate()?;
    }
    let mut seen = std::collections::HashSet::new();
    for snapshot in state.workspaces.values() {
        for entry in &snapshot.registry {
            if !seen.insert(entry.id) {
                return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
            }
        }
    }
    Ok(())
}

/// Validate a version 2 decoded state (kept for backward compat in tests).
#[allow(dead_code)]
pub fn validate_state_v2(state: &PersistedStateV2) -> Result<(), StateError> {
    if state.version != 2 {
        return Err(StateError::UnsupportedVersion {
            found: state.version,
            supported: 2,
        });
    }
    if state.session_token.trim().is_empty() {
        return Err(StateError::EmptyToken);
    }
    if state.current_workspace == 0 || state.current_workspace > 99 {
        return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
    }
    for &num in state.workspaces.keys() {
        if num == 0 || num > 99 {
            return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
        }
    }
    for &num in state.workspace_policies.keys() {
        if num == 0 || num > 99 {
            return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
        }
        if !state.workspaces.contains_key(&num) {
            return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
        }
    }
    for &num in state.workspace_floating.keys() {
        if num == 0 || num > 99 {
            return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
        }
    }
    for &num in state.workspace_fullscreen.keys() {
        if num == 0 || num > 99 {
            return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
        }
    }
    for tree in state.workspaces.values() {
        tree.validate()?;
    }
    let mut seen = std::collections::HashSet::new();
    for tree in state.workspaces.values() {
        for node in &tree.nodes {
            if let SnapshotNode::Leaf { window, .. } = node
                && !seen.insert(window.0)
            {
                return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
            }
        }
    }
    for floating in state.workspace_floating.values() {
        for &window in floating.windows.keys() {
            if !seen.insert(window) {
                return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
            }
        }
    }
    for fullscreen in state.workspace_fullscreen.values() {
        for &window in fullscreen.windows.keys() {
            if !seen.insert(window) {
                return Err(StateError::InvalidTree(SnapshotError::InvalidTree));
            }
        }
    }
    Ok(())
}

/// Path of the rolling last-known-good backup.
pub fn backup_state_path(path: &Path) -> PathBuf {
    sibling_with_suffix(path, ".bak")
}

/// Path of the immutable pre-migration backup.
pub fn pre_migration_state_path(path: &Path) -> PathBuf {
    sibling_with_suffix(path, ".pre-v4")
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path
        .file_name()
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("state.json"));
    name.push(suffix);
    path.with_file_name(name)
}

/// Load the newest readable state from the main file, the rolling backup, or
/// finally the immutable pre-migration backup.
///
/// A damaged main file is quarantined only after one of the backups has been
/// tried. Backups are never modified by this function. A missing file and
/// missing backups simply produce an empty session; nothing panics.
pub fn load_or_quarantine(path: &Path) -> Option<PersistedStateV4> {
    match load_state(path) {
        Ok(state) => {
            log_loaded(path, &state, "main state file");
            return Some(state);
        }
        Err(StateError::NotFound(_)) => {
            tracing::debug!(path = %path.display(), "no main state file; trying backups");
        }
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "main state file is unusable; trying backups");
        }
    }

    let backup = backup_state_path(path);
    match load_state(&backup) {
        Ok(state) => {
            quarantine(path);
            log_loaded(&backup, &state, "rolling backup");
            return Some(state);
        }
        Err(err) => {
            tracing::debug!(path = %backup.display(), %err, "rolling backup is not usable");
        }
    }

    let pre_migration = pre_migration_state_path(path);
    match load_state(&pre_migration) {
        Ok(state) => {
            quarantine(path);
            log_loaded(&pre_migration, &state, "pre-migration backup");
            Some(state)
        }
        Err(err) => {
            if path.exists() {
                quarantine(path);
            }
            tracing::warn!(
                path = %path.display(),
                backup = %backup.display(),
                pre_migration = %pre_migration.display(),
                %err,
                "persisted state is unusable; no readable state or backup; starting with an empty session"
            );
            None
        }
    }
}

fn log_loaded(path: &Path, state: &PersistedStateV4, source: &str) {
    let total_windows: usize = state.workspaces.values().map(|s| s.registry.len()).sum();
    tracing::info!(
        path = %path.display(),
        source,
        windows = total_windows,
        workspaces = state.workspaces.len(),
        "persisted window state loaded"
    );
}

// ──────────────────────────────────────────────────────────────
// Quarantine, atomic write, persister (unchanged)
// ──────────────────────────────────────────────────────────────

/// Move an unusable state file aside as `<name>.corrupt`.
///
/// Failures (e.g. an unwritable directory) are logged, not fatal: the WM has
/// already decided to start with an empty session.
pub fn quarantine(path: &Path) {
    if !path.exists() {
        return;
    }
    let mut name: OsString = path
        .file_name()
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("state.json"));
    name.push(".corrupt");
    let target = path.with_file_name(name);
    // A previous corrupt copy is replaced; rename over an existing file is
    // not portable, so remove it first (the copy has no value).
    let _ = std::fs::remove_file(&target);
    match std::fs::rename(path, &target) {
        Ok(()) => tracing::warn!(
            from = %path.display(),
            to = %target.display(),
            "moved the unusable state file aside"
        ),
        Err(err) => tracing::warn!(
            path = %path.display(),
            %err,
            "could not move the unusable state file aside"
        ),
    }
}

/// Atomically write the state: temp file in the same directory, `fsync`,
/// `rename`.
///
/// The target is either the previous complete file or the new complete file —
/// never a truncated one. Temp files are removed on every error path.
pub fn write_state(path: &Path, state: &PersistedStateV4) -> Result<(), StateError> {
    // Never serialize a state that the loader would reject. This also keeps
    // invalid snapshots out of the backup chain.
    validate_state_v4(state)?;
    let bytes = serde_json::to_vec(state).map_err(|source| StateError::Json {
        path: path.to_path_buf(),
        source,
    })?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(StateError::TooLarge {
            path: path.to_path_buf(),
            size: bytes.len() as u64,
            limit: MAX_STATE_BYTES,
        });
    }

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| StateError::InvalidPath(path.to_path_buf()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| StateError::InvalidPath(path.to_path_buf()))?;

    std::fs::create_dir_all(parent).map_err(|source| StateError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let (temp_path, mut file) = create_temp(parent, file_name)?;
    let write_result = (|| -> std::io::Result<()> {
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_all()
    })();
    drop(file);
    if let Err(source) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(StateError::Io {
            path: temp_path,
            source,
        });
    }

    // Preserve the previous complete state before replacing it. A backup is
    // taken only from a file that passes the complete read/migration path.
    // If a required backup cannot be written, the main file is left alone.
    if let Err(err) = prepare_backups(path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    // Windows cannot replace an existing file with `rename`; the WM itself
    // only runs on Unix, but the module must compile and behave everywhere.
    #[cfg(windows)]
    {
        let _ = std::fs::remove_file(path);
    }
    if let Err(source) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(StateError::Io {
            path: path.to_path_buf(),
            source,
        });
    }

    // Make the rename durable too. Not every filesystem allows opening a
    // directory; a failure here only affects power-loss durability, not the
    // already-complete target file.
    #[cfg(unix)]
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Preserve the previous valid state before an atomic replacement.
///
/// The immutable `.pre-v4` copy is created exactly once, when the first v4
/// write encounters a valid older state. The rolling `.bak` is refreshed only
/// from a readable, fully validated previous main file. An unreadable main
/// file never overwrites a good backup.
fn prepare_backups(path: &Path) -> Result<(), StateError> {
    if !path.exists() {
        return Ok(());
    }
    // Read and validate the previous file once. Both its raw format version
    // and its decoded validity come from the same bytes, so refreshing the
    // backup does not parse the JSON twice per write.
    let bytes = match read_state_bytes(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "previous state is not valid; backups left untouched");
            return Ok(());
        }
    };
    if let Err(err) = decode_state_bytes(path, &bytes) {
        tracing::warn!(path = %path.display(), %err, "previous state is not valid; backups left untouched");
        return Ok(());
    }

    let pre_migration = pre_migration_state_path(path);
    if raw_state_version_from_bytes(&bytes) == Some(STATE_VERSION) {
        // The existing file is already v4: this is not the migration write.
    } else if !pre_migration.exists() {
        // Keep the immutable pre-migration backup as an independent copy: the
        // rolling backup is hard-linked to the old inode below, and an
        // in-place edit of either backup must not alter the other.
        copy_file_atomic(path, &pre_migration)?;
        tracing::info!(path = %pre_migration.display(), "created immutable pre-migration state backup");
    }

    let backup = backup_state_path(path);
    // Hard-link the previous main file into place. The main file is replaced
    // by rename, never edited in place, so this is a complete snapshot of the
    // old inode without copying data or an extra fsync. Filesystems without
    // hard links fall back to an atomic copy.
    link_or_copy_file_atomic(path, &backup)?;
    Ok(())
}

/// Read the format marker from already-loaded bytes without full decoding.
fn raw_state_version_from_bytes(bytes: &[u8]) -> Option<u32> {
    #[derive(Deserialize)]
    struct VersionMarker {
        version: u32,
    }
    serde_json::from_slice::<VersionMarker>(bytes)
        .ok()
        .map(|marker| marker.version)
}

/// Publish `source` at `destination` via a hard link when possible, falling
/// back to an atomic copy on filesystems that do not support hard links.
fn link_or_copy_file_atomic(source: &Path, destination: &Path) -> Result<(), StateError> {
    #[cfg(unix)]
    {
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| StateError::InvalidPath(destination.to_path_buf()))?;
        let file_name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| StateError::InvalidPath(destination.to_path_buf()))?;
        static LINK_COUNTER: AtomicU64 = AtomicU64::new(0);
        for _ in 0..16 {
            let n = LINK_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp = parent.join(format!(".{file_name}.link-{}-{n}", std::process::id()));
            match std::fs::hard_link(source, &temp) {
                Ok(()) => {
                    if let Err(source) = std::fs::rename(&temp, destination) {
                        let _ = std::fs::remove_file(&temp);
                        return Err(StateError::Io {
                            path: destination.to_path_buf(),
                            source,
                        });
                    }
                    return Ok(());
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => break,
            }
        }
    }
    copy_file_atomic(source, destination)
}

/// Copy a file through a private temporary file and an atomic rename.
fn copy_file_atomic(source: &Path, destination: &Path) -> Result<(), StateError> {
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| StateError::InvalidPath(destination.to_path_buf()))?;
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| StateError::InvalidPath(destination.to_path_buf()))?;
    let (temp_path, mut target) = create_temp(parent, file_name)?;
    let result = (|| -> std::io::Result<()> {
        let mut input = File::open(source)?;
        std::io::copy(&mut input, &mut target)?;
        target.flush()?;
        target.sync_all()
    })();
    drop(target);
    if let Err(source) = result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(StateError::Io {
            path: destination.to_path_buf(),
            source,
        });
    }
    #[cfg(windows)]
    {
        let _ = std::fs::remove_file(destination);
    }
    if let Err(source) = std::fs::rename(&temp_path, destination) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(StateError::Io {
            path: destination.to_path_buf(),
            source,
        });
    }
    Ok(())
}

/// Create a new private temp file, retrying on name collisions.
fn create_temp(parent: &Path, file_name: &str) -> Result<(PathBuf, File), StateError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut last_error = None;
    for _ in 0..16 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".{file_name}.tmp-{}-{n}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(err);
            }
            Err(source) => {
                return Err(StateError::Io { path: temp, source });
            }
        }
    }
    Err(StateError::Io {
        path: parent.join(file_name),
        source: last_error.unwrap_or_else(|| {
            std::io::Error::other("could not create a unique temporary state file")
        }),
    })
}

/// A latest-wins slot between the event loop and the writer thread.
struct Channel {
    latest: Option<PersistedStateV4>,
    stop: bool,
}

/// Background writer: the event loop calls [`Persister::request`] and returns
/// immediately; the writer persists the newest state, coalescing bursts.
pub struct Persister {
    shared: Arc<(Mutex<Channel>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    path: PathBuf,
}

impl Persister {
    /// Start the writer thread for `path`.
    ///
    /// A thread that cannot be started yields an error; the caller logs it and
    /// keeps running without persistence (correctness over a blocking write in
    /// the event loop).
    pub fn start(path: PathBuf) -> std::io::Result<Persister> {
        let shared = Arc::new((
            Mutex::new(Channel {
                latest: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        let thread_shared = Arc::clone(&shared);
        let thread_path = path.clone();
        let worker = std::thread::Builder::new()
            .name("i3neu-state-writer".to_owned())
            .spawn(move || writer_loop(thread_path, thread_shared))?;
        Ok(Persister {
            shared,
            worker: Some(worker),
            path,
        })
    }

    /// Hand over the newest state. Never blocks on disk I/O.
    pub fn request(&self, state: PersistedStateV4) {
        let (lock, cvar) = &*self.shared;
        let mut channel = match lock.lock() {
            Ok(channel) => channel,
            Err(poisoned) => poisoned.into_inner(),
        };
        channel.latest = Some(state);
        cvar.notify_one();
    }

    /// The file this writer targets.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Persister {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut channel = match lock.lock() {
                Ok(channel) => channel,
                Err(poisoned) => poisoned.into_inner(),
            };
            channel.stop = true;
            cvar.notify_all();
        }
        // The writer drains a pending "latest" state before observing `stop`,
        // so the final state is written on a controlled shutdown.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Short coalescing window for bursts of layout changes.
///
/// Moving or resizing a window emits several state changes within a few
/// milliseconds. Waiting briefly before writing lets the latest-wins slot
/// absorb the burst into one file write, while the Drop path flushes
/// immediately and tests only see a few tens of milliseconds of extra latency.
const WRITE_DEBOUNCE: Duration = Duration::from_millis(25);

fn writer_loop(path: PathBuf, shared: Arc<(Mutex<Channel>, Condvar)>) {
    let (lock, cvar) = &*shared;
    let mut reported_error = false;
    let mut last_written: Option<PersistedStateV4> = None;
    loop {
        let mut state = {
            let mut channel = match lock.lock() {
                Ok(channel) => channel,
                Err(poisoned) => poisoned.into_inner(),
            };
            loop {
                if let Some(state) = channel.latest.take() {
                    break state;
                }
                if channel.stop {
                    return;
                }
                channel = match cvar.wait(channel) {
                    Ok(channel) => channel,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        };

        // Coalesce a burst of requests into one write. The deadline is not
        // extended by newer requests, so continuous activity still writes at a
        // bounded rate; Drop sets `stop` to flush the newest state at once.
        let deadline = Instant::now() + WRITE_DEBOUNCE;
        {
            let mut channel = match lock.lock() {
                Ok(channel) => channel,
                Err(poisoned) => poisoned.into_inner(),
            };
            loop {
                if let Some(newer) = channel.latest.take() {
                    state = newer;
                }
                let now = Instant::now();
                if channel.stop || now >= deadline {
                    break;
                }
                channel = match cvar.wait_timeout(channel, deadline.saturating_duration_since(now))
                {
                    Ok((channel, _)) => channel,
                    Err(poisoned) => poisoned.into_inner().0,
                };
            }
        }

        // Identical consecutive states (for example a focus update that did
        // not alter the snapshot) do not need another temp file, fsync and
        // backup rotation.
        if last_written.as_ref() == Some(&state) {
            continue;
        }

        match write_state(&path, &state) {
            Ok(()) => {
                reported_error = false;
                last_written = Some(state);
                tracing::debug!(path = %path.display(), "window state persisted");
            }
            Err(err) => {
                // Log once per failure streak: a full disk must not flood the
                // log on every state change, but a later success re-arms it.
                if !reported_error {
                    reported_error = true;
                    tracing::warn!(
                        path = %path.display(),
                        %err,
                        "could not persist the window state; the WM keeps running"
                    );
                }
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{
        LegacyWorkspaceSnapshot, WindowBaseState, WindowEntry, WorkspaceSnapshot,
    };
    use i3neu_wm_core::{Orientation, Tree, WindowId};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("i3neu-persist-{tag}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sample_state(token: &str, orientation: Orientation) -> PersistedStateV4 {
        let mut tree = Tree::with_screen(i3neu_wm_core::Rect::new(0, 0, 800, 600));
        tree.insert_window(WindowId(11), Orientation::Horizontal)
            .unwrap();
        tree.insert_window(WindowId(22), Orientation::Vertical)
            .unwrap();
        tree.focus_window(WindowId(11)).unwrap();

        let registry = vec![
            WindowEntry::new_tiled(11, 1, "win11".into()),
            WindowEntry::new_tiled(22, 1, "win22".into()),
        ];

        let mut workspaces = HashMap::new();
        workspaces.insert(
            1,
            WorkspaceSnapshot {
                tree: container_snapshot_from_legacy(&tree.snapshot()).unwrap(),
                registry,
                next_orientation: orientation,
                focused: Some(11),
            },
        );

        PersistedStateV4 {
            version: STATE_VERSION,
            session_token: token.to_owned(),
            current_workspace: 1,
            workspaces,
        }
    }

    fn sample_legacy_v3_state(token: &str) -> PersistedStateV3 {
        let mut tree = Tree::with_screen(Rect::new(0, 0, 800, 600));
        tree.insert_window(WindowId(11), Orientation::Horizontal)
            .unwrap();
        tree.insert_window(WindowId(22), Orientation::Vertical)
            .unwrap();
        tree.focus_window(WindowId(11)).unwrap();
        let mut workspaces = HashMap::new();
        workspaces.insert(
            1,
            LegacyWorkspaceSnapshot {
                tree: tree.snapshot(),
                registry: vec![
                    WindowEntry::new_tiled(11, 1, "win11".into()),
                    WindowEntry::new_tiled(22, 1, "win22".into()),
                ],
                next_orientation: Orientation::Horizontal,
                focused: Some(11),
            },
        );
        PersistedStateV3 {
            version: 3,
            session_token: token.to_owned(),
            current_workspace: 1,
            workspaces,
        }
    }

    #[test]
    fn v4_validation_rejects_cross_inconsistent_workspaces() {
        fn assert_inconsistent(state: &PersistedStateV4) {
            assert!(matches!(
                validate_state_v4(state),
                Err(StateError::InvalidState(_))
            ));
        }

        let mut missing_current = sample_state("token", Orientation::Vertical);
        missing_current.current_workspace = 2;
        assert_inconsistent(&missing_current);

        let mut wrong_registry_workspace = sample_state("token", Orientation::Vertical);
        wrong_registry_workspace
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .registry[0]
            .workspace = 2;
        assert_inconsistent(&wrong_registry_workspace);

        let mut missing_registry_leaf = sample_state("token", Orientation::Vertical);
        missing_registry_leaf
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .registry
            .retain(|entry| entry.id != 11);
        assert_inconsistent(&missing_registry_leaf);

        let mut unknown_tree_leaf = sample_state("token", Orientation::Vertical);
        let tree = &mut unknown_tree_leaf
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .tree;
        for node in &mut tree.nodes {
            if let ContainerSnapshotNode::Leaf { window, .. } = node
                && window.0 == 11
            {
                *window = WindowId(33);
            }
        }
        assert_inconsistent(&unknown_tree_leaf);

        let mut floating_in_tree = sample_state("token", Orientation::Vertical);
        floating_in_tree
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .registry[0]
            .state
            .base = WindowBaseState::Floating;
        assert_inconsistent(&floating_in_tree);

        let mut unknown_registry_focus = sample_state("token", Orientation::Vertical);
        unknown_registry_focus
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .focused = Some(999);
        assert_inconsistent(&unknown_registry_focus);

        let mut mismatched_tree_focus = sample_state("token", Orientation::Vertical);
        mismatched_tree_focus
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .focused = Some(22);
        assert_inconsistent(&mismatched_tree_focus);

        let mut missing_registry_focus = sample_state("token", Orientation::Vertical);
        missing_registry_focus
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .focused = None;
        assert_inconsistent(&missing_registry_focus);

        let mut missing_tree_focus = sample_state("token", Orientation::Vertical);
        missing_tree_focus
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .tree
            .focused = None;
        assert_inconsistent(&missing_tree_focus);
    }

    #[test]
    fn v4_validation_accepts_floating_focus_and_fullscreen_tiled_windows() {
        let mut floating_focus = sample_state("token", Orientation::Vertical);
        floating_focus.workspaces.insert(
            1,
            WorkspaceSnapshot {
                tree: ContainerTreeSnapshot::empty(),
                registry: vec![WindowEntry::new_floating(
                    11,
                    1,
                    "floating".into(),
                    Rect::new(10, 20, 300, 200),
                )],
                next_orientation: Orientation::Vertical,
                focused: Some(11),
            },
        );
        validate_state_v4(&floating_focus).expect("a floating managed window may be focused");

        let mut fullscreen_tiled = sample_state("token", Orientation::Vertical);
        fullscreen_tiled
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .registry[0]
            .state
            .fullscreen = true;
        validate_state_v4(&fullscreen_tiled)
            .expect("fullscreen is an overlay on a still-tiled registry entry");
    }

    #[test]
    fn v4_validation_rejects_invalid_floating_geometry_and_duplicate_cross_workspace_ids() {
        let mut floating_without_geometry = sample_state("token", Orientation::Vertical);
        floating_without_geometry
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .registry[0]
            .state
            .base = WindowBaseState::Floating;
        assert!(matches!(
            validate_state_v4(&floating_without_geometry),
            Err(StateError::InvalidState(_))
        ));

        let mut floating_with_degenerate_geometry = sample_state("token", Orientation::Vertical);
        floating_with_degenerate_geometry.workspaces.insert(
            1,
            WorkspaceSnapshot {
                tree: ContainerTreeSnapshot::empty(),
                registry: vec![WindowEntry::new_floating(
                    11,
                    1,
                    "degenerate floating".into(),
                    Rect::new(10, 20, 0, 200),
                )],
                next_orientation: Orientation::Vertical,
                focused: Some(11),
            },
        );
        assert!(matches!(
            validate_state_v4(&floating_with_degenerate_geometry),
            Err(StateError::InvalidState(_))
        ));

        let mut tiled_with_geometry = sample_state("token", Orientation::Vertical);
        tiled_with_geometry
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .registry[0]
            .floating_geometry = Some(Rect::new(10, 20, 300, 200));
        assert!(matches!(
            validate_state_v4(&tiled_with_geometry),
            Err(StateError::InvalidState(_))
        ));

        let mut duplicate_across_workspaces = sample_state("token", Orientation::Vertical);
        let second = duplicate_across_workspaces
            .workspaces
            .get(&1)
            .expect("workspace 1")
            .clone();
        let mut second = second;
        for entry in &mut second.registry {
            entry.workspace = 2;
        }
        duplicate_across_workspaces.workspaces.insert(2, second);
        assert!(matches!(
            validate_state_v4(&duplicate_across_workspaces),
            Err(StateError::InvalidState(_))
        ));
    }

    #[test]
    fn v4_validation_accepts_container_focus_and_floating_overlay_focus() {
        let mut container_focus = sample_state("token", Orientation::Vertical);
        {
            let tree = &mut container_focus
                .workspaces
                .get_mut(&1)
                .expect("workspace 1")
                .tree;
            let container = tree
                .nodes
                .iter()
                .position(|node| matches!(node, ContainerSnapshotNode::Container { .. }))
                .expect("sample tree has a container");
            tree.focused = Some(container as u32);
            let effective = container_focused_window(tree).expect("container has a focused leaf");
            container_focus
                .workspaces
                .get_mut(&1)
                .expect("workspace 1")
                .focused = Some(effective);
        }
        validate_state_v4(&container_focus).expect("a container focus may own the registry focus");

        let mut floating_overlay_focus = sample_state("token", Orientation::Vertical);
        floating_overlay_focus
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .registry
            .push(WindowEntry::new_floating(
                33,
                1,
                "floating overlay".into(),
                Rect::new(10, 20, 300, 200),
            ));
        floating_overlay_focus
            .workspaces
            .get_mut(&1)
            .expect("workspace 1")
            .focused = Some(33);
        validate_state_v4(&floating_overlay_focus)
            .expect("a floating overlay may focus above the last tiled leaf");
    }

    #[test]
    fn invalid_v4_is_rejected_without_panicking_or_being_written() {
        let dir = TempDir::new("invalid-v4-cross-check");
        let path = dir.join("state.json");
        let mut state = sample_state("token", Orientation::Vertical);
        state.current_workspace = 2;

        let error = load_state(&path).expect_err("missing file must be an error");
        assert!(matches!(error, StateError::NotFound(_)));

        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        let error = load_state(&path).expect_err("inconsistent v4 must be rejected");
        assert!(
            matches!(error, StateError::InvalidState(_)),
            "unexpected error: {error}"
        );
        assert!(
            write_state(&path, &state).is_err(),
            "an inconsistent state must never be written"
        );

        assert!(load_or_quarantine(&path).is_none());
        assert!(dir.join("state.json.corrupt").exists());
    }

    #[test]
    fn write_then_load_roundtrip_v4() {
        let dir = TempDir::new("roundtrip-v3");
        let path = dir.join("state.json");
        let state = sample_state("token-a", Orientation::Vertical);
        write_state(&path, &state).unwrap();
        let loaded = load_state(&path).unwrap();
        assert_eq!(loaded, state);
    }

    #[cfg(unix)]
    #[test]
    fn state_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("mode");
        let path = dir.join("state.json");
        write_state(&path, &sample_state("token", Orientation::Horizontal)).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "state file must be user-only");
    }

    #[test]
    fn concurrent_readers_never_see_a_partial_file() {
        let dir = TempDir::new("atomic");
        let path = dir.join("state.json");
        let first = sample_state("token-a", Orientation::Vertical);
        let second = sample_state("token-b", Orientation::Horizontal);
        write_state(&path, &first).unwrap();

        use std::time::Duration;
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || {
            while !reader_path.exists() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut reads = 0u32;
            while !reader_stop.load(Ordering::Relaxed) {
                match load_state(&reader_path) {
                    Ok(state) => {
                        assert!(
                            state == sample_state("token-a", Orientation::Vertical)
                                || state == sample_state("token-b", Orientation::Horizontal),
                            "reader observed a state that was never written"
                        );
                        reads += 1;
                    }
                    Err(err) => panic!("reader observed an unreadable state file: {err}"),
                }
            }
            reads
        });

        for i in 0..100 {
            let state = if i % 2 == 0 { &second } else { &first };
            write_state(&path, state).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let reads = reader.join().expect("reader thread");
        assert!(reads > 0, "reader never observed the state file");
    }

    #[test]
    fn corruption_is_quarantined() {
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            (
                "truncated",
                br#"{"version":3,"session_token":"x"}"#.to_vec(),
            ),
            ("binary", vec![0xff, 0xfe, 0x00, 0x01, 0x42]),
            (
                "wrong_schema",
                br#"{"version":3,"session_token":"x","current_workspace":"not_a_number"}"#.to_vec(),
            ),
            ("huge", vec![b'x'; (MAX_STATE_BYTES + 10) as usize]),
        ];

        for (name, bytes) in cases {
            let dir = TempDir::new(name);
            let path = dir.join("state.json");
            std::fs::write(&path, &bytes).unwrap();
            assert!(
                load_or_quarantine(&path).is_none(),
                "{name}: corrupt state was accepted"
            );
            let corrupt = dir.join("state.json.corrupt");
            assert!(corrupt.exists(), "{name}: corrupt file was not quarantined");
            assert!(!path.exists(), "{name}: corrupt file was left in place");
        }
    }

    #[test]
    fn valid_json_with_invalid_tree_is_quarantined() {
        let dir = TempDir::new("invalid-tree");
        let path = dir.join("state.json");
        let mut state = sample_state("token", Orientation::Vertical);
        // Corrupt container tree: a cycle between two containers.
        let mut workspaces = HashMap::new();
        let nodes = vec![
            i3neu_wm_core::ContainerSnapshotNode::Container {
                layout: i3neu_wm_core::Layout::SplitHorizontal,
                children: vec![1],
                focus_order: vec![1],
                percent: 1.0,
            },
            i3neu_wm_core::ContainerSnapshotNode::Container {
                layout: i3neu_wm_core::Layout::SplitVertical,
                children: vec![0],
                focus_order: vec![0],
                percent: 1.0,
            },
        ];
        workspaces.insert(
            1,
            WorkspaceSnapshot {
                tree: i3neu_wm_core::ContainerTreeSnapshot {
                    version: i3neu_wm_core::CONTAINER_SNAPSHOT_VERSION,
                    nodes,
                    root: Some(0),
                    focused: None,
                },
                registry: vec![],
                next_orientation: Orientation::Vertical,
                focused: None,
            },
        );
        state.workspaces = workspaces;
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(load_or_quarantine(&path).is_none());
        assert!(dir.join("state.json.corrupt").exists());
    }

    #[test]
    fn wrong_version_is_quarantined() {
        let dir = TempDir::new("version");
        let path = dir.join("state.json");
        let mut state = sample_state("token", Orientation::Vertical);
        state.version = STATE_VERSION + 1;
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(load_or_quarantine(&path).is_none());
        assert!(dir.join("state.json.corrupt").exists());
    }

    #[test]
    fn version_1_state_is_migrated_to_version_4() {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/state_v1.json");
        if !fixture.exists() {
            return;
        }
        let loaded = load_state(&fixture).expect("v1 fixture should load and migrate to v4");
        assert_eq!(loaded.version, STATE_VERSION);
        assert_eq!(loaded.current_workspace, 1);
        assert_eq!(loaded.workspaces.len(), 1);
        assert!(loaded.workspaces.contains_key(&1));
        // Registry should have entries for the windows in the tree
        let ws = &loaded.workspaces[&1];
        assert!(!ws.registry.is_empty());
        validate_state_v4(&loaded).expect("migrated state should be valid");
    }

    #[test]
    fn version_2_state_is_migrated_to_version_4() {
        // Create a v2 state with tree + floating + fullscreen
        let mut tree = Tree::with_screen(i3neu_wm_core::Rect::new(0, 0, 800, 600));
        tree.insert_window(WindowId(1), Orientation::Horizontal)
            .unwrap();
        tree.insert_window(WindowId(2), Orientation::Vertical)
            .unwrap();
        tree.focus_window(WindowId(1)).unwrap();

        let v2 = PersistedStateV2 {
            version: 2,
            session_token: "test-token-v2".to_owned(),
            current_workspace: 1,
            workspaces: {
                let mut m = HashMap::new();
                m.insert(1, tree.snapshot());
                m
            },
            workspace_policies: {
                let mut m = HashMap::new();
                m.insert(
                    1,
                    WorkspacePolicyState {
                        next_orientation: Orientation::Vertical,
                    },
                );
                m
            },
            workspace_floating: {
                let mut m = HashMap::new();
                m.insert(
                    1,
                    WorkspaceFloatingState {
                        windows: {
                            let mut w = HashMap::new();
                            w.insert(3, Rect::new(100, 100, 200, 150)); // window 3 floating
                            w
                        },
                    },
                );
                m
            },
            workspace_fullscreen: {
                let mut m = HashMap::new();
                m.insert(
                    1,
                    WorkspaceFullscreenState {
                        windows: {
                            let mut w = HashMap::new();
                            w.insert(2, Rect::new(0, 0, 400, 300)); // window 2 was fullscreen
                            w
                        },
                    },
                );
                m
            },
        };

        let dir = TempDir::new("migrate-v2-to-v4");
        let path = dir.join("state.json");
        std::fs::write(&path, serde_json::to_vec(&v2).unwrap()).unwrap();

        let loaded = load_state(&path).expect("v2 state should migrate to v4");
        assert_eq!(loaded.version, STATE_VERSION);

        // Check registry has all three windows
        let ws = &loaded.workspaces[&1];
        assert_eq!(ws.focused, Some(1));
        assert_eq!(container_focused_window(&ws.tree), Some(1));
        let ids: std::collections::HashSet<_> = ws.registry.iter().map(|e| e.id).collect();
        assert_eq!(ids, [1, 2, 3].into_iter().collect());

        // Window 1: tiled
        let e1 = ws.registry.iter().find(|e| e.id == 1).unwrap();
        assert!(e1.state.is_tiled());
        assert!(!e1.state.is_fullscreen());

        // Window 2: tiled + was fullscreen
        let e2 = ws.registry.iter().find(|e| e.id == 2).unwrap();
        assert_eq!(e2.state.base_state(), WindowBaseState::Tiled);
        assert!(e2.state.is_fullscreen());
        assert_eq!(
            e2.fullscreen_saved_geometry,
            Some(Rect::new(0, 0, 400, 300))
        );

        // Window 3: floating
        let e3 = ws.registry.iter().find(|e| e.id == 3).unwrap();
        assert!(e3.state.is_floating());
        assert_eq!(e3.floating_geometry, Some(Rect::new(100, 100, 200, 150)));

        validate_state_v4(&loaded).expect("migrated state should be valid");
    }

    #[test]
    fn version_2_floating_only_workspace_gets_a_deterministic_focus() {
        let tree = Tree::with_screen(Rect::new(0, 0, 800, 600));
        let mut floating = HashMap::new();
        floating.insert(7, Rect::new(70, 70, 200, 150));
        floating.insert(4, Rect::new(40, 40, 200, 150));
        let mut workspace_floating = HashMap::new();
        workspace_floating.insert(1, WorkspaceFloatingState { windows: floating });

        let v2 = PersistedStateV2 {
            version: 2,
            session_token: "floating-only-v2".to_owned(),
            current_workspace: 1,
            workspaces: HashMap::from([(1, tree.snapshot())]),
            workspace_policies: HashMap::new(),
            workspace_floating,
            workspace_fullscreen: HashMap::new(),
        };

        let migrated = PersistedStateV3::migrate_from_v2(v2).expect("migrate v2");
        let v4 = PersistedStateV4::migrate_from_v3(migrated).expect("migrate v3");
        assert_eq!(v4.workspaces[&1].focused, Some(4));
        validate_state_v4(&v4).expect("the synthesized focus makes the state valid");
    }

    #[test]
    fn missing_file_is_not_an_error_and_not_quarantined() {
        let dir = TempDir::new("missing");
        let path = dir.join("state.json");
        assert!(load_or_quarantine(&path).is_none());
        assert!(!dir.join("state.json.corrupt").exists());
    }

    #[test]
    fn unwritable_directory_is_an_error_not_a_panic() {
        let dir = TempDir::new("unwritable");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let path = blocker.join("state.json");
        assert!(write_state(&path, &sample_state("token", Orientation::Horizontal)).is_err());
        assert!(load_or_quarantine(&path).is_none());
    }

    #[test]
    fn persister_writes_the_latest_state() {
        let dir = TempDir::new("persister");
        let path = dir.join("state.json");
        let persister = Persister::start(path.clone()).expect("start writer");
        for i in 0..20 {
            let state = sample_state(
                &format!("token-{i}"),
                if i % 2 == 0 {
                    Orientation::Horizontal
                } else {
                    Orientation::Vertical
                },
            );
            persister.request(state);
        }
        drop(persister); // flushes the newest pending state
        let loaded = load_state(&path).expect("state written by persister");
        assert_eq!(loaded.session_token, "token-19");
    }

    #[test]
    fn explicit_state_path_wins() {
        let explicit = Path::new("/tmp/explicit-state.json");
        assert_eq!(
            resolve_state_path(Some(explicit)),
            Some(explicit.to_path_buf())
        );
    }

    #[test]
    fn migration_write_preserves_pre_v4_and_rolls_the_backup() {
        let dir = TempDir::new("backup-migration");
        let path = dir.join("state.json");
        let legacy = sample_legacy_v3_state("legacy-token");
        let original = serde_json::to_vec(&legacy).unwrap();
        std::fs::write(&path, &original).unwrap();

        let migrated = load_state(&path).unwrap();
        assert_eq!(migrated.version, STATE_VERSION);
        write_state(&path, &migrated).unwrap();

        let pre = pre_migration_state_path(&path);
        let backup = backup_state_path(&path);
        assert_eq!(std::fs::read(&pre).unwrap(), original);
        assert_eq!(std::fs::read(&backup).unwrap(), original);

        let next = sample_state("next-token", Orientation::Vertical);
        write_state(&path, &next).unwrap();
        assert_eq!(
            std::fs::read(&pre).unwrap(),
            original,
            "pre-v4 is immutable"
        );
        assert_eq!(load_state(&backup).unwrap(), migrated);
        assert_eq!(load_state(&path).unwrap(), next);
    }

    #[test]
    fn corrupt_main_file_is_restored_from_the_rolling_backup() {
        let dir = TempDir::new("restore-bak");
        let path = dir.join("state.json");
        let first = sample_state("first", Orientation::Horizontal);
        let second = sample_state("second", Orientation::Vertical);
        write_state(&path, &first).unwrap();
        write_state(&path, &second).unwrap();
        let backup = backup_state_path(&path);
        let backup_bytes = std::fs::read(&backup).unwrap();

        std::fs::write(&path, b"not json").unwrap();
        let restored = load_or_quarantine(&path).expect("backup should restore the session");
        assert_eq!(restored, first);
        assert!(!path.exists());
        assert!(dir.join("state.json.corrupt").exists());
        assert_eq!(std::fs::read(&backup).unwrap(), backup_bytes);
    }

    #[test]
    fn pre_v4_backup_is_the_last_resort() {
        let dir = TempDir::new("restore-pre-v4");
        let path = dir.join("state.json");
        let legacy = sample_legacy_v3_state("pre-token");
        let original = serde_json::to_vec(&legacy).unwrap();
        std::fs::write(&path, &original).unwrap();
        let migrated = load_state(&path).unwrap();
        write_state(&path, &migrated).unwrap();

        let backup = backup_state_path(&path);
        let pre = pre_migration_state_path(&path);
        std::fs::write(&path, b"broken main").unwrap();
        std::fs::write(&backup, b"broken backup").unwrap();
        let restored = load_or_quarantine(&path).expect("pre-v4 should restore the session");
        assert_eq!(restored, migrated);
        assert_eq!(std::fs::read(&pre).unwrap(), original);
        assert!(!path.exists());
    }

    #[test]
    fn all_unreadable_sources_preserve_backups_and_start_empty() {
        let dir = TempDir::new("all-corrupt");
        let path = dir.join("state.json");
        let backup = backup_state_path(&path);
        let pre = pre_migration_state_path(&path);
        std::fs::write(&path, b"main").unwrap();
        std::fs::write(&backup, b"backup").unwrap();
        std::fs::write(&pre, b"pre").unwrap();

        assert!(load_or_quarantine(&path).is_none());
        assert!(!path.exists());
        assert!(dir.join("state.json.corrupt").exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"backup");
        assert_eq!(std::fs::read(&pre).unwrap(), b"pre");
    }

    #[test]
    fn an_invalid_main_file_never_replaces_a_good_backup_on_write() {
        let dir = TempDir::new("backup-not-clobbered");
        let path = dir.join("state.json");
        let first = sample_state("first", Orientation::Horizontal);
        let second = sample_state("second", Orientation::Vertical);
        write_state(&path, &first).unwrap();
        write_state(&path, &second).unwrap();
        let backup = backup_state_path(&path);
        let backup_bytes = std::fs::read(&backup).unwrap();

        std::fs::write(&path, b"tampered").unwrap();
        let third = sample_state("third", Orientation::Horizontal);
        write_state(&path, &third).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), backup_bytes);
        assert_eq!(load_state(&path).unwrap(), third);
    }

    #[test]
    fn a_future_version_falls_back_to_the_backup() {
        let dir = TempDir::new("future-version");
        let path = dir.join("state.json");
        let first = sample_state("first", Orientation::Horizontal);
        let second = sample_state("second", Orientation::Vertical);
        write_state(&path, &first).unwrap();
        write_state(&path, &second).unwrap();
        let mut future = second;
        future.version = STATE_VERSION + 100;
        std::fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();

        let restored = load_or_quarantine(&path).expect("valid backup should be used");
        assert_eq!(restored, first);
        assert!(dir.join("state.json.corrupt").exists());
    }

    #[test]
    fn v3_upgrade_preserves_the_restored_binary_geometry() {
        let legacy = sample_legacy_v3_state("geometry");
        let dir = TempDir::new("upgrade-geometry");
        let path = dir.join("state.json");
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let migrated = load_state(&path).unwrap();
        let original = legacy.workspaces.get(&1).unwrap();
        let upgraded = migrated.workspaces.get(&1).unwrap();
        let downgraded =
            i3neu_wm_core::tree_snapshot_from_container(&upgraded.tree, Rect::new(0, 0, 800, 600))
                .unwrap();
        assert_eq!(downgraded, original.tree);
        assert_eq!(upgraded.registry, original.registry);
        assert_eq!(upgraded.focused, original.focused);
    }

    /// Table-driven validation tests for version-3 state file.
    #[test]
    fn version3_state_validation_rejects_invalid_cases() {
        let token = "abcdef0123456789abcdef0123456789";
        let make_valid = || {
            let mut tree = Tree::with_screen(i3neu_wm_core::Rect::new(0, 0, 800, 600));
            tree.insert_window(WindowId(1), Orientation::Horizontal)
                .unwrap();
            serde_json::json!({
                "version": 3,
                "session_token": token,
                "current_workspace": 1,
                "workspaces": {
                    "1": {
                        "tree": {
                            "version": i3neu_wm_core::SNAPSHOT_VERSION,
                            "nodes": [
                                {"type": "leaf", "window": 1}
                            ],
                            "root": 0,
                            "focused": 1
                        },
                        "registry": [
                            {"id": 1, "workspace": 1, "state": {"base": "tiled", "fullscreen": false}, "floating_geometry": null, "fullscreen_saved_geometry": null, "title": "win1"}
                        ],
                        "next_orientation": "vertical",
                        "focused": 1
                    }
                }
            })
        };

        let cases: Vec<(&str, serde_json::Value)> = vec![
            ("duplicate_window_id_across_workspaces", {
                let mut v = make_valid();
                let mut tree2 = Tree::with_screen(i3neu_wm_core::Rect::new(0, 0, 800, 600));
                tree2
                    .insert_window(WindowId(1), Orientation::Horizontal)
                    .unwrap(); // duplicate window 1
                v["workspaces"]["2"] = serde_json::json!({
                    "tree": {
                        "version": i3neu_wm_core::SNAPSHOT_VERSION,
                        "nodes": [{"type": "leaf", "window": 1}],
                        "root": 0,
                        "focused": 1
                    },
                    "registry": [
                        {"id": 1, "workspace": 2, "state": {"base": "tiled", "fullscreen": false}, "floating_geometry": null, "fullscreen_saved_geometry": null, "title": "win1"}
                    ],
                    "next_orientation": "vertical",
                    "focused": 1
                });
                v
            }),
            ("workspace_number_zero", {
                let mut v = make_valid();
                v["workspaces"] = serde_json::json!({"0": v["workspaces"]["1"].clone()});
                v["current_workspace"] = serde_json::json!(1);
                v
            }),
            ("workspace_number_over_99", {
                let mut v = make_valid();
                v["workspaces"] = serde_json::json!({"100": v["workspaces"]["1"].clone()});
                v["current_workspace"] = serde_json::json!(1);
                v
            }),
            ("current_workspace_zero", {
                let mut v = make_valid();
                v["current_workspace"] = serde_json::json!(0);
                v
            }),
            ("current_workspace_over_99", {
                let mut v = make_valid();
                v["current_workspace"] = serde_json::json!(100);
                v
            }),
            ("tree_with_cycle", {
                let mut v = make_valid();
                v["workspaces"]["1"]["tree"]["nodes"] = serde_json::json!([
                    {"type": "split", "orientation": "horizontal", "percent": 0.5, "first": 1, "second": 1},
                    {"type": "split", "orientation": "vertical", "percent": 0.5, "first": 0, "second": 0}
                ]);
                v["workspaces"]["1"]["tree"]["root"] = serde_json::json!(0);
                v
            }),
            ("wrong_schema_missing_fields", {
                serde_json::json!({
                    "version": 3,
                    "session_token": token,
                    "current_workspace": 1
                })
            }),
            ("empty_object", { serde_json::json!({}) }),
        ];

        for (name, json) in cases {
            let dir = TempDir::new(name);
            let path = dir.join("state.json");
            std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
            let result = load_state(&path);
            assert!(
                result.is_err(),
                "{name}: expected error but got Ok: {result:?}"
            );
            match result {
                Err(StateError::InvalidTree(_))
                | Err(StateError::UnsupportedVersion { .. })
                | Err(StateError::EmptyToken)
                | Err(StateError::Json { .. }) => {}
                Ok(_) => panic!("{name}: expected error but got Ok"),
                Err(other) => panic!("{name}: unexpected error type: {other:?}"),
            }
        }
    }
}
