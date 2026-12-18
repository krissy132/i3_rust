//! Window Registry — zentrale Verwaltung aller Fensterzustände pro Workspace.
//!
//! Dieser Modul definiert die Single Source of Truth für verwaltete Fenster:
//! - WindowBaseState: Tiled | Floating
//! - WindowState: Base-State + Fullscreen-Overlay-Flag
//! - WindowEntry: Vollständiger Registry-Eintrag
//! - WindowRegistry: HashMap<WindowId, WindowEntry> + Fokus
//! - WorkspaceSnapshot: Persistenz-Format (Tree + Registry)

use std::collections::HashMap;

use i3neu_wm_core::{ContainerTreeSnapshot, CoreError, Orientation, Rect, TreeSnapshot, WindowId};
use serde::{Deserialize, Serialize};

/// Der fundamentale Basis-Zustand eines verwalteten Fensters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowBaseState {
    /// Fenster liegt im Tiling-Tree und nimmt am Layout teil.
    Tiled,
    /// Fenster ist frei positioniert, nicht im Tree.
    Floating,
}

impl WindowBaseState {
    pub fn flip(self) -> Self {
        match self {
            WindowBaseState::Tiled => WindowBaseState::Floating,
            WindowBaseState::Floating => WindowBaseState::Tiled,
        }
    }
}

/// Vollständiger Fensterzustand inklusive Fullscreen-Overlay-Flag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    /// Basis-Zustand (Tiled | Floating)
    pub base: WindowBaseState,
    /// True: Fenster füllt den gesamten Screen (Overlay).
    /// Base-State bleibt erhalten (Tiled oder Floating).
    pub fullscreen: bool,
}

impl WindowState {
    pub fn tiled() -> Self {
        Self {
            base: WindowBaseState::Tiled,
            fullscreen: false,
        }
    }
    pub fn floating() -> Self {
        Self {
            base: WindowBaseState::Floating,
            fullscreen: false,
        }
    }
    pub fn tiled_fullscreen() -> Self {
        Self {
            base: WindowBaseState::Tiled,
            fullscreen: true,
        }
    }
    pub fn floating_fullscreen() -> Self {
        Self {
            base: WindowBaseState::Floating,
            fullscreen: true,
        }
    }

    pub fn is_tiled(&self) -> bool {
        matches!(self.base, WindowBaseState::Tiled) && !self.fullscreen
    }
    pub fn is_floating(&self) -> bool {
        matches!(self.base, WindowBaseState::Floating) && !self.fullscreen
    }
    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }
    pub fn base_state(&self) -> WindowBaseState {
        self.base
    }
}

/// Ein Eintrag in der WindowRegistry — alle Informationen zu einem Fenster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowEntry {
    /// Fenster-ID (X11 Window)
    pub id: u32,
    /// Zugehöriger Workspace (1–99)
    pub workspace: u32,
    /// Aktueller Zustand
    pub state: WindowState,
    /// Geometrie bei Floating (Position + Größe in Screen-Koordinaten).
    /// Gesetzt, wenn `state.base == Floating`; ein Fullscreen-Overlay behält
    /// diese Geometrie für die Rückkehr in den normalen Floating-Zustand.
    pub floating_geometry: Option<Rect>,
    /// Gespeicherte Geometrie vor Fullscreen (für Restoration).
    /// Nur gesetzt, wenn `state.fullscreen == true`.
    pub fullscreen_saved_geometry: Option<Rect>,
    /// Fenster-Titel (für EWMH / Status)
    pub title: String,
}

impl WindowEntry {
    pub fn new_tiled(id: u32, workspace: u32, title: String) -> Self {
        Self {
            id,
            workspace,
            state: WindowState::tiled(),
            floating_geometry: None,
            fullscreen_saved_geometry: None,
            title,
        }
    }

    pub fn new_floating(id: u32, workspace: u32, title: String, geometry: Rect) -> Self {
        Self {
            id,
            workspace,
            state: WindowState::floating(),
            floating_geometry: Some(geometry),
            fullscreen_saved_geometry: None,
            title,
        }
    }
}

/// Zentrale Registry aller verwalteten Fenster eines Workspaces.
/// **Single Source of Truth** für Fensterzustände.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowRegistry {
    /// window_id → WindowEntry
    /// Invariante: keys() == alle verwalteten Fenster dieses Workspaces.
    pub windows: HashMap<u32, WindowEntry>,
    /// Aktuell fokussiertes Fenster auf diesem Workspace (falls vorhanden).
    /// Invariante: `focused.map(|id| windows.contains_key(&id)).unwrap_or(true)`
    pub focused: Option<u32>,
}

impl WindowRegistry {
    /// Erstellt eine leere Registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Gibt true zurück, falls das Fenster in diesem Workspace verwaltet wird.
    pub fn contains(&self, id: u32) -> bool {
        self.windows.contains_key(&id)
    }

    /// Liefert einen unveränderlichen Verweis auf den Eintrag.
    pub fn get(&self, id: u32) -> Option<&WindowEntry> {
        self.windows.get(&id)
    }

    /// Liefert einen veränderlichen Verweis auf den Eintrag.
    pub fn get_mut(&mut self, id: u32) -> Option<&mut WindowEntry> {
        self.windows.get_mut(&id)
    }

    /// Fügt ein neues Fenster ein (oder aktualisiert Titel bei vorhandenem).
    /// Gibt `true` zurück, wenn neu eingefügt wurde.
    pub fn insert(&mut self, entry: WindowEntry) -> bool {
        let is_new = !self.windows.contains_key(&entry.id);
        self.windows.insert(entry.id, entry);
        is_new
    }

    /// Entfernt ein Fenster. Liefert den Eintrag zurück.
    pub fn remove(&mut self, id: u32) -> Option<WindowEntry> {
        let entry = self.windows.remove(&id);
        if self.focused == Some(id) {
            self.focused = None;
        }
        entry
    }

    /// Setzt den Fokus. Prüft, dass das Fenster existiert.
    pub fn set_focused(&mut self, id: u32) -> Result<(), CoreError> {
        if !self.windows.contains_key(&id) {
            return Err(CoreError::WindowNotFound(WindowId(id)));
        }
        self.focused = Some(id);
        Ok(())
    }

    /// Liefert das fokussierte Fenster, falls es noch existiert.
    pub fn focused(&self) -> Option<u32> {
        self.focused.filter(|id| self.windows.contains_key(id))
    }

    /// Alle verwalteten Fenster-IDs (in deterministischer Reihenfolge).
    pub fn all_ids(&self) -> Vec<u32> {
        let mut ids: Vec<_> = self.windows.keys().copied().collect();
        ids.sort(); // deterministisch für Tests/Snapshots
        ids
    }

    /// IDs aller Tiled-Fenster (für Tree-Sync).
    ///
    /// Fullscreen is only an overlay, so a tiled fullscreen window still
    /// belongs to the tiling tree and is included here.
    pub fn tiled_ids(&self) -> Vec<u32> {
        let mut ids: Vec<_> = self
            .windows
            .iter()
            .filter(|(_, e)| e.state.base_state() == WindowBaseState::Tiled)
            .map(|(id, _)| *id)
            .collect();
        ids.sort();
        ids
    }

    /// IDs aller Floating-Fenster.
    ///
    /// As with [`Self::tiled_ids`], the fullscreen overlay does not change the
    /// window's base state.
    pub fn floating_ids(&self) -> Vec<u32> {
        let mut ids: Vec<_> = self
            .windows
            .iter()
            .filter(|(_, e)| e.state.base_state() == WindowBaseState::Floating)
            .map(|(id, _)| *id)
            .collect();
        ids.sort();
        ids
    }

    /// IDs aller Fullscreen-Fenster.
    pub fn fullscreen_ids(&self) -> Vec<u32> {
        let mut ids: Vec<_> = self
            .windows
            .iter()
            .filter(|(_, e)| e.state.is_fullscreen())
            .map(|(id, _)| *id)
            .collect();
        ids.sort();
        ids
    }
}

/// Snapshot eines Workspaces für Persistence (Version 4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    /// N-äre Container-Struktur (nur Tiled-Fenster)
    pub tree: ContainerTreeSnapshot,
    /// Vollständige Registry-Einträge (alle Fenster mit State)
    pub registry: Vec<WindowEntry>,
    /// Nächste Split-Orientierung
    pub next_orientation: Orientation,
    /// Fokussiertes Fenster
    pub focused: Option<u32>,
}

/// Legacy-Snapshot eines Workspaces aus State-Version 3.
///
/// Dieses Schema bleibt ausschließlich für die Migration v3 → v4 erhalten.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyWorkspaceSnapshot {
    /// Binäre Tree-Struktur (nur Tiled-Fenster)
    pub tree: TreeSnapshot,
    /// Vollständige Registry-Einträge (alle Fenster mit State)
    pub registry: Vec<WindowEntry>,
    /// Nächste Split-Orientierung
    pub next_orientation: Orientation,
    /// Fokussiertes Fenster
    pub focused: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use i3neu_wm_core::Rect;

    #[test]
    fn registry_insert_remove() {
        let mut reg = WindowRegistry::new();
        let entry = WindowEntry::new_tiled(1, 1, "test".into());
        assert!(reg.insert(entry));
        assert!(reg.contains(1));
        assert_eq!(reg.all_ids(), vec![1]);

        let removed = reg.remove(1).unwrap();
        assert_eq!(removed.id, 1);
        assert!(!reg.contains(1));
        assert!(reg.all_ids().is_empty());
    }

    #[test]
    fn registry_tiled_floating_disjoint() {
        let mut reg = WindowRegistry::new();
        reg.insert(WindowEntry::new_tiled(1, 1, "tiled".into()));
        reg.insert(WindowEntry::new_floating(
            2,
            1,
            "float".into(),
            Rect::new(0, 0, 100, 100),
        ));

        let tiled = reg.tiled_ids();
        let floating = reg.floating_ids();
        assert_eq!(tiled, vec![1]);
        assert_eq!(floating, vec![2]);

        // Disjunkt
        let intersection: Vec<_> = tiled.iter().filter(|id| floating.contains(id)).collect();
        assert!(intersection.is_empty());
    }

    #[test]
    fn registry_base_state_ids_include_fullscreen_overlays() {
        let mut reg = WindowRegistry::new();
        reg.insert(WindowEntry::new_tiled(1, 1, "tiled".into()));
        reg.insert(WindowEntry::new_floating(
            2,
            1,
            "floating".into(),
            Rect::new(0, 0, 100, 100),
        ));
        reg.get_mut(1).expect("tiled entry").state.fullscreen = true;
        reg.get_mut(2).expect("floating entry").state.fullscreen = true;

        assert_eq!(reg.tiled_ids(), vec![1]);
        assert_eq!(reg.floating_ids(), vec![2]);
        assert_eq!(reg.fullscreen_ids(), vec![1, 2]);
    }

    #[test]
    fn registry_focus_validation() {
        let mut reg = WindowRegistry::new();
        reg.insert(WindowEntry::new_tiled(1, 1, "a".into()));

        // Fokus auf existierendes Fenster -> OK
        reg.set_focused(1).unwrap();
        assert_eq!(reg.focused(), Some(1));

        // Fokus auf nicht-existierendes Fenster -> Error
        let err = reg.set_focused(999).unwrap_err();
        assert!(matches!(err, CoreError::WindowNotFound(_)));

        // Fenster entfernen -> Fokus wird zurückgesetzt
        reg.remove(1);
        assert_eq!(reg.focused(), None);
    }

    #[test]
    fn window_state_transitions() {
        let mut state = WindowState::tiled();
        assert!(state.is_tiled());
        assert!(!state.is_floating());
        assert!(!state.is_fullscreen());

        state.fullscreen = true;
        assert!(state.is_fullscreen());
        assert!(!state.is_tiled()); // fullscreen überlagert
        assert_eq!(state.base_state(), WindowBaseState::Tiled);

        state.fullscreen = false;
        assert!(state.is_tiled());
        assert!(!state.is_fullscreen());
    }

    #[test]
    fn window_entry_serialization() {
        let entry =
            WindowEntry::new_floating(42, 2, "floating".into(), Rect::new(10, 20, 300, 200));
        let json = serde_json::to_string(&entry).unwrap();
        let decoded: WindowEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(entry, decoded);
    }

    #[test]
    fn workspace_snapshot_serialization() {
        use i3neu_wm_core::{ContainerSnapshotNode, ContainerTreeSnapshot, Orientation};
        let snapshot = WorkspaceSnapshot {
            tree: ContainerTreeSnapshot {
                version: i3neu_wm_core::CONTAINER_SNAPSHOT_VERSION,
                nodes: vec![ContainerSnapshotNode::Leaf {
                    window: WindowId(1),
                    percent: 1.0,
                }],
                root: Some(0),
                focused: Some(0),
            },
            registry: vec![WindowEntry::new_tiled(1, 1, "test".into())],
            next_orientation: Orientation::Horizontal,
            focused: Some(1),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let decoded: WorkspaceSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(snapshot, decoded);
    }
}
