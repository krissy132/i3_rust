//! Font discovery, metadata matching, and per-character fallback.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use fontdue::{Font, FontSettings};
use ttf_parser::Face;

/// Name-table IDs used for font metadata.
const NAME_FAMILY: u16 = 1;
const NAME_SUBFAMILY: u16 = 2;
const NAME_FULL_NAME: u16 = 4;
const NAME_POSTSCRIPT_NAME: u16 = 6;
const NAME_TYPOGRAPHIC_FAMILY: u16 = 16;
const NAME_TYPOGRAPHIC_SUBFAMILY: u16 = 17;

/// Font directories in precedence order. User-local directories come first.
const FONT_DIRECTORIES: [&str; 5] = [
    "~/.local/share/fonts",
    "~/.fonts",
    "/usr/local/share/fonts",
    "/run/current-system/sw/share/fonts",
    "/usr/share/fonts",
];

/// Preferred concrete families for the generic CSS-like aliases.
const GENERIC_FAMILIES: [(&str, &[&str]); 3] = [
    (
        "monospace",
        &[
            "DejaVu Sans Mono",
            "Noto Sans Mono",
            "Liberation Mono",
            "Nimbus Mono PS",
            "FreeMono",
        ],
    ),
    (
        "sans-serif",
        &[
            "DejaVu Sans",
            "Noto Sans",
            "Liberation Sans",
            "Nimbus Sans",
            "FreeSans",
        ],
    ),
    (
        "serif",
        &[
            "DejaVu Serif",
            "Noto Serif",
            "Liberation Serif",
            "Nimbus Roman",
            "FreeSerif",
        ],
    ),
];

/// Preferred fallback families. The complete installed set remains available
/// after these entries so uncommon scripts can still be covered.
const FALLBACK_FAMILY_PRIORITY: &[&str] = &[
    "Droid Sans Fallback",
    "Noto Sans CJK SC",
    "Noto Sans CJK JP",
    "Noto Sans Symbols 2",
    "Noto Sans Symbols",
    "Noto Color Emoji",
    "DejaVu Math TeX Gyre",
    "DejaVu Sans",
    "DejaVu Serif",
    "DejaVu Sans Mono",
    "FreeSerif",
    "FreeSans",
    "FreeMono",
    "Symbola",
    "Standard Symbols PS",
];

/// Metadata read from a font's OpenType name table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FontMetadata {
    path: PathBuf,
    family: String,
    aliases: Vec<String>,
    style: String,
    monospaced: bool,
    directory_rank: usize,
}

/// A resolved primary font and the ordered candidates used for fallback.
#[derive(Clone, Debug)]
pub(crate) struct FontSelection {
    primary: FontMetadata,
    fallbacks: Vec<FontMetadata>,
}

/// A font that can render a character, together with its source path.
#[derive(Clone)]
pub(crate) struct FontMatch {
    pub(crate) font: Arc<Font>,
    pub(crate) path: PathBuf,
}

/// Runtime font chain used by the renderer.
///
/// The primary font is loaded eagerly. Fallback fonts are loaded lazily when a
/// character is missing and are cached by path afterwards.
pub(crate) struct FontChain {
    primary: FontMatch,
    fallback_candidates: Vec<FontMetadata>,
    loaded_fallbacks: HashMap<PathBuf, Arc<Font>>,
}

impl FontChain {
    pub(crate) fn new(selection: FontSelection) -> Result<Self> {
        let primary_font = load_font(&selection.primary)?;
        Ok(Self {
            primary: FontMatch {
                font: Arc::new(primary_font),
                path: selection.primary.path.clone(),
            },
            fallback_candidates: selection.fallbacks,
            loaded_fallbacks: HashMap::new(),
        })
    }

    /// Return the first font in the chain that actually has a glyph for `ch`.
    ///
    /// Glyph index zero is `.notdef` and is never accepted as a match.
    pub(crate) fn font_for_char(&mut self, ch: char) -> Option<FontMatch> {
        if self.primary.font.lookup_glyph_index(ch) != 0 {
            return Some(self.primary.clone());
        }

        for candidate in &self.fallback_candidates {
            if candidate.path == self.primary.path {
                continue;
            }
            let font = if let Some(font) = self.loaded_fallbacks.get(&candidate.path) {
                font.clone()
            } else {
                match load_font(candidate) {
                    Ok(font) => {
                        let font = Arc::new(font);
                        self.loaded_fallbacks
                            .insert(candidate.path.clone(), font.clone());
                        font
                    }
                    Err(error) => {
                        tracing::warn!(
                            path = %candidate.path.display(),
                            %error,
                            "could not load fallback font"
                        );
                        continue;
                    }
                }
            };

            if font.lookup_glyph_index(ch) != 0 {
                return Some(FontMatch {
                    font,
                    path: candidate.path.clone(),
                });
            }
        }

        None
    }

    pub(crate) fn primary_font(&self) -> &Font {
        &self.primary.font
    }

    #[cfg(test)]
    fn loaded_fallback_count(&self) -> usize {
        self.loaded_fallbacks.len()
    }
}

/// Resolve a configured family name against the installed fonts.
pub(crate) fn resolve(family: &str) -> Result<FontSelection> {
    let directories = default_font_directories();
    resolve_in_directories(family, &directories)
}

/// Resolve a family using an explicit directory list.
fn resolve_in_directories(family: &str, directories: &[PathBuf]) -> Result<FontSelection> {
    let requested = family.trim();
    if requested.is_empty() {
        anyhow::bail!("font family must not be empty");
    }

    let fonts = scan_directories(directories);
    if fonts.is_empty() {
        anyhow::bail!("no usable OpenType fonts found");
    }

    // Exact metadata matches always win over generic aliases and fallbacks.
    // All directories participate in this pass, so a file name in an earlier
    // directory cannot shadow an exact family found later.
    let primary = exact_match(&fonts, requested)
        .or_else(|| generic_match(&fonts, requested))
        .or_else(|| deterministic_fallback(&fonts, requested))
        .with_context(|| format!("no suitable font found for family: {requested}"))?;

    let mut fallbacks: Vec<_> = fonts
        .into_iter()
        .filter(|font| font.path != primary.path)
        .collect();
    fallbacks.sort_by(|left, right| fallback_sort_key(left).cmp(&fallback_sort_key(right)));

    Ok(FontSelection { primary, fallbacks })
}

fn default_font_directories() -> Vec<PathBuf> {
    FONT_DIRECTORIES
        .iter()
        .map(|directory| PathBuf::from(shellexpand::tilde(directory).to_string()))
        .collect()
}

fn scan_directories(directories: &[PathBuf]) -> Vec<FontMetadata> {
    let mut paths = BTreeSet::new();
    for directory in directories {
        for extension in ["ttf", "TTF", "otf", "OTF"] {
            let pattern = directory.join(format!("**/*.{extension}"));
            let Ok(entries) = glob::glob(&pattern.to_string_lossy()) else {
                continue;
            };
            paths.extend(entries.flatten().filter(|path| path.is_file()));
        }
    }

    let mut fonts = Vec::new();
    for path in paths {
        let Ok(data) = std::fs::read(&path) else {
            continue;
        };
        let Ok(face) = Face::from_slice(&data, 0) else {
            continue;
        };
        let Some(metadata) = metadata_from_face(path, &face, directories) else {
            continue;
        };
        fonts.push(metadata);
    }
    fonts
}

fn metadata_from_face(
    path: PathBuf,
    face: &Face<'_>,
    directories: &[PathBuf],
) -> Option<FontMetadata> {
    let typographic_families = names_for(face, NAME_TYPOGRAPHIC_FAMILY);
    let legacy_families = names_for(face, NAME_FAMILY);
    let full_names = names_for(face, NAME_FULL_NAME);
    let postscript_names = names_for(face, NAME_POSTSCRIPT_NAME);

    let family = typographic_families
        .first()
        .or_else(|| legacy_families.first())
        .or_else(|| full_names.first())
        .or_else(|| postscript_names.first())?
        .clone();

    let mut aliases = Vec::new();
    for name in typographic_families
        .iter()
        .chain(legacy_families.iter())
        .chain(full_names.iter())
        .chain(postscript_names.iter())
    {
        if !aliases
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(name))
        {
            aliases.push(name.clone());
        }
    }

    let typographic_styles = names_for(face, NAME_TYPOGRAPHIC_SUBFAMILY);
    let legacy_styles = names_for(face, NAME_SUBFAMILY);
    let style = typographic_styles
        .first()
        .or_else(|| legacy_styles.first())
        .cloned()
        .unwrap_or_else(|| "Regular".to_string());

    let directory_rank = directories
        .iter()
        .position(|directory| path.starts_with(directory))
        .unwrap_or(usize::MAX);

    Some(FontMetadata {
        path,
        family,
        aliases,
        style,
        monospaced: face.is_monospaced(),
        directory_rank,
    })
}

fn names_for(face: &Face<'_>, name_id: u16) -> Vec<String> {
    let mut names = Vec::new();
    for name in face.names() {
        if name.name_id != name_id || !name.is_unicode() {
            continue;
        }
        let Some(value) = name.to_string() else {
            continue;
        };
        for part in value.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if !names
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(part))
            {
                names.push(part.to_string());
            }
        }
    }
    names
}

fn exact_match(fonts: &[FontMetadata], requested: &str) -> Option<FontMetadata> {
    fonts
        .iter()
        .filter(|font| {
            font.aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(requested))
        })
        .min_by_key(|font| selection_sort_key(font))
        .cloned()
}

fn generic_match(fonts: &[FontMetadata], requested: &str) -> Option<FontMetadata> {
    let requested = requested.to_ascii_lowercase();
    let (_, preferences) = GENERIC_FAMILIES
        .iter()
        .find(|(alias, _)| *alias == requested)?;

    for preferred in preferences.iter() {
        if let Some(font) = exact_match(fonts, preferred) {
            return Some(font);
        }
    }

    let classified = fonts.iter().filter(|font| match requested.as_str() {
        "monospace" => font.monospaced,
        "sans-serif" => !font.monospaced && font.family.to_ascii_lowercase().contains("sans"),
        "serif" => font.family.to_ascii_lowercase().contains("serif"),
        _ => false,
    });
    classified
        .min_by_key(|font| selection_sort_key(font))
        .cloned()
}

fn deterministic_fallback(fonts: &[FontMetadata], requested: &str) -> Option<FontMetadata> {
    // Prefer well-known text faces for an unknown family instead of selecting
    // an icon or symbol font solely because of its path.
    let default_preferences = [
        "DejaVu Sans",
        "Noto Sans",
        "Liberation Sans",
        "Nimbus Sans",
        "FreeSans",
    ];
    for preferred in default_preferences {
        if let Some(font) = exact_match(fonts, preferred) {
            return Some(font);
        }
    }

    fonts
        .iter()
        .filter(|font| {
            !requested.is_empty()
                && (font.family.to_ascii_lowercase().contains("sans")
                    || font.family.to_ascii_lowercase().contains("serif")
                    || font.monospaced)
        })
        .min_by_key(|font| selection_sort_key(font))
        .cloned()
        .or_else(|| {
            fonts
                .iter()
                .min_by_key(|font| selection_sort_key(font))
                .cloned()
        })
}

fn selection_sort_key(font: &FontMetadata) -> (u8, usize, &Path) {
    (
        style_rank(&font.style),
        font.directory_rank,
        font.path.as_path(),
    )
}

fn fallback_sort_key(font: &FontMetadata) -> (u8, usize, usize, &Path) {
    let family_lower = font.family.to_ascii_lowercase();
    let priority = FALLBACK_FAMILY_PRIORITY
        .iter()
        .position(|preferred| family_lower == preferred.to_ascii_lowercase())
        .unwrap_or(FALLBACK_FAMILY_PRIORITY.len());
    (
        style_rank(&font.style),
        priority,
        font.directory_rank,
        font.path.as_path(),
    )
}

fn style_rank(style: &str) -> u8 {
    let style = style.to_ascii_lowercase();
    if matches!(style.as_str(), "regular" | "book" | "normal" | "medium") {
        0
    } else if style.contains("italic") || style.contains("oblique") {
        2
    } else if style.contains("bold") {
        1
    } else {
        3
    }
}

fn load_font(metadata: &FontMetadata) -> Result<Font> {
    let data = std::fs::read(&metadata.path)
        .with_context(|| format!("failed to read font file: {}", metadata.path.display()))?;
    Font::from_bytes(data, FontSettings::default()).map_err(|error| {
        anyhow::anyhow!("failed to load font {}: {error}", metadata.path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_TEMP_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let sequence = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "i3neu-bar-font-{}-{tag}-{sequence}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("must create the temporary font directory");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn installed_fonts() -> Vec<FontMetadata> {
        scan_directories(&default_font_directories())
    }

    fn find_family(fonts: &[FontMetadata], family: &str) -> FontMetadata {
        fonts
            .iter()
            .find(|font| font.family.eq_ignore_ascii_case(family))
            .cloned()
            .unwrap_or_else(|| panic!("the test system must provide {family}"))
    }

    #[test]
    fn monospace_alias_resolves_to_a_monospaced_face() {
        let selection = resolve("monospace").expect("monospace must resolve");
        assert!(
            selection.primary.monospaced,
            "the primary font must actually be monospaced"
        );
        assert!(
            selection
                .primary
                .family
                .to_ascii_lowercase()
                .contains("mono"),
            "unexpected monospace family: {}",
            selection.primary.family
        );
    }

    #[test]
    fn exact_family_uses_metadata_and_prefers_a_regular_style() {
        let selection = resolve("DejaVu Sans").expect("DejaVu Sans must resolve");
        assert_eq!(selection.primary.family, "DejaVu Sans");
        assert_eq!(style_rank(&selection.primary.style), 0);
    }

    #[test]
    fn exact_family_is_searched_in_every_directory_before_filename_fallbacks() {
        let fonts = installed_fonts();
        let mono = find_family(&fonts, "DejaVu Sans Mono");
        let sans = find_family(&fonts, "DejaVu Sans");
        let first = TempDir::new("first");
        let second = TempDir::new("second");
        std::fs::copy(&mono.path, first.0.join("DejaVu Sans.ttf"))
            .expect("must copy the misleading font");
        std::fs::copy(&sans.path, second.0.join("actual.ttf")).expect("must copy the exact font");

        let selection = resolve_in_directories("DejaVu Sans", &[first.0.clone(), second.0.clone()])
            .expect("the exact family must resolve");
        assert_eq!(selection.primary.family, "DejaVu Sans");
        assert_eq!(selection.primary.path, second.0.join("actual.ttf"));
    }

    #[test]
    fn regular_style_wins_over_bold_for_the_same_family() {
        let fonts = installed_fonts();
        let regular = fonts
            .iter()
            .find(|font| font.family == "DejaVu Sans" && style_rank(&font.style) == 0)
            .cloned()
            .expect("DejaVu Sans Regular must be installed");
        let bold = fonts
            .iter()
            .find(|font| {
                font.family == "DejaVu Sans" && font.style.to_ascii_lowercase().contains("bold")
            })
            .cloned()
            .expect("DejaVu Sans Bold must be installed");
        let directory = TempDir::new("styles");
        std::fs::copy(&bold.path, directory.0.join("Bold.ttf")).expect("must copy the bold font");
        std::fs::copy(&regular.path, directory.0.join("Regular.ttf"))
            .expect("must copy the regular font");

        let selection = resolve_in_directories("DejaVu Sans", std::slice::from_ref(&directory.0))
            .expect("the family must resolve");
        assert_eq!(style_rank(&selection.primary.style), 0);
        assert_eq!(selection.primary.path, directory.0.join("Regular.ttf"));
    }

    #[test]
    fn fallback_chain_finds_a_real_glyph_and_never_returns_notdef() {
        let selection = resolve("DejaVu Sans Mono").expect("the primary font must resolve");
        let mut chain = FontChain::new(selection).expect("the font chain must load");
        assert!(chain.font_for_char('A').is_some());
        assert_eq!(chain.loaded_fallback_count(), 0);

        let fallback = chain
            .font_for_char('界')
            .expect("an installed CJK fallback must cover the character");
        assert_ne!(fallback.path, chain.primary.path);
        assert_ne!(fallback.font.lookup_glyph_index('界'), 0);
        assert!(chain.loaded_fallback_count() > 0);

        assert!(
            chain.font_for_char('\u{10ffff}').is_none(),
            "an unsupported character must not resolve to .notdef"
        );
    }
}
