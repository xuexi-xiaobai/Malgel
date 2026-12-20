//! User preferences persisted between sessions.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const RECENT_LIMIT: usize = 10;
pub const DEFAULT_FONT_SIZE: f32 = 16.;
pub const MIN_FONT_SIZE: f32 = 12.;
pub const MAX_FONT_SIZE: f32 = 24.;
pub const DEFAULT_COLUMN_WIDTH_REMS: f32 = 46.;
pub const MIN_COLUMN_WIDTH_REMS: f32 = 20.;
pub const MAX_COLUMN_WIDTH_REMS: f32 = 160.;

/// Where a document opened from a link in the preview goes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkPlacement {
    /// A tab of its own, keeping the linking document open.
    #[default]
    NewTab,
    /// In place of the linking document, like a browser.
    SameTab,
}

/// Light or dark appearance, or follow the system.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

/// How wide display math formulas are laid out when wider than the column.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MathOverflow {
    /// Scale wide formulas down to fit the column width (default).
    #[default]
    Scale,
    /// Keep formulas at natural size with a horizontal scrollbar underneath.
    Scroll,
}

/// Which panes the workspace shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    Editor,
    #[default]
    Split,
    Preview,
    /// The formatted document, edited in place (see `live`).
    Live,
}

impl Layout {
    /// Whether the full Markdown editor is on screen.
    pub fn shows_editor(self) -> bool {
        matches!(self, Layout::Editor | Layout::Split)
    }
}

/// Custom Markdown syntax highlighting colors for the plain editor and
/// expanded formulas in Live Preview. Each color is stored as `#RRGGBB`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyntaxColors {
    pub enabled: bool,
    pub h1: String,
    pub h2: String,
    pub h3: String,
    pub h4: String,
    pub h5: String,
    pub h6: String,
    pub inline_math: String,
    pub block_math: String,
    pub bold: String,
    pub italic: String,
    pub inline_code: String,
    pub code_block: String,
}

impl Default for SyntaxColors {
    fn default() -> Self {
        Self {
            enabled: true,
            h1: "#C2410C".to_string(),
            h2: "#B45309".to_string(),
            h3: "#15803D".to_string(),
            h4: "#0F766E".to_string(),
            h5: "#1D4ED8".to_string(),
            h6: "#6D28D9".to_string(),
            inline_math: "#7C3AED".to_string(),
            block_math: "#0284C7".to_string(),
            bold: "#BE123C".to_string(),
            italic: "#0D9488".to_string(),
            inline_code: "#059669".to_string(),
            code_block: "#475569".to_string(),
        }
    }
}

/// Parse a `#RRGGBB` (or `RRGGBB`) hex string into `0xRRGGBB`.
pub fn parse_hex_color(value: &str) -> Option<u32> {
    let hex = value.trim().strip_prefix('#').unwrap_or(value.trim());
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

/// Normalize a hex string to `#RRGGBB` uppercase if valid.
pub fn normalize_hex_color(value: &str) -> Option<String> {
    parse_hex_color(value).map(|rgb| format!("#{rgb:06X}"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    /// Theme used in light appearance; `None` is the built-in default.
    pub light_theme: Option<String>,
    /// Theme used in dark appearance; `None` is the built-in default.
    pub dark_theme: Option<String>,
    /// Base interface size in pixels; everything scales from it.
    pub font_size: f32,
    pub layout: Layout,
    pub soft_wrap: bool,
    pub line_numbers: bool,
    /// Keep the preview scrolled to the part of the document being edited.
    pub scroll_sync: bool,
    pub recent_files: Vec<PathBuf>,

    // Optional features. Off, Malgel is a single-document editor; each one
    // turned on adds to the window.
    /// Open documents in tabs instead of replacing the current one.
    pub tabs: bool,
    /// Show a folder's Markdown files beside the editor.
    pub file_sidebar: bool,
    /// Show the document's headings beside the editor.
    pub outline_sidebar: bool,
    /// Underline unknown words.
    pub spell_check: bool,
    /// Dictionary to check against, like `en_US`; `None` follows the system.
    pub spell_language: Option<String>,
    /// Reopen the documents, folder and window of the last session.
    pub restore_session: bool,
    /// Folder, next to the document, that pasted and dropped images are
    /// saved into.
    pub image_folder: String,
    /// Where documents opened from links go.
    pub open_links_in: LinkPlacement,
    /// Ask before opening a web link in the browser.
    pub confirm_web_links: bool,
    /// Interface language, like `fr`; `None` follows the system.
    pub language: Option<String>,
    /// Ask GitHub for a newer release on startup.
    pub check_for_updates: bool,
    /// A release not to offer on startup again, like `0.1.4`.
    pub skipped_version: Option<String>,
    /// Markdown syntax coloring in the plain editor and math colors in Live Preview.
    pub syntax_colors: SyntaxColors,
    /// How wide display math formulas handle horizontal overflow.
    pub math_overflow: MathOverflow,
    /// Preferred readable column width in rems (dragged from the margins).
    pub readable_width_rems: f32,

    /// Hide everything but the text, dimming all but the current paragraph.
    /// Lasts until turned off or Malgel quits.
    #[serde(skip)]
    pub focus_mode: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            light_theme: None,
            dark_theme: None,
            font_size: DEFAULT_FONT_SIZE,
            layout: Layout::Split,
            soft_wrap: true,
            line_numbers: true,
            scroll_sync: true,
            recent_files: Vec::new(),
            tabs: false,
            file_sidebar: false,
            outline_sidebar: false,
            spell_check: false,
            spell_language: None,
            restore_session: true,
            image_folder: "assets".to_string(),
            open_links_in: LinkPlacement::NewTab,
            confirm_web_links: true,
            language: None,
            check_for_updates: true,
            skipped_version: None,
            syntax_colors: SyntaxColors::default(),
            math_overflow: MathOverflow::default(),
            readable_width_rems: DEFAULT_COLUMN_WIDTH_REMS,
            focus_mode: false,
        }
    }
}

impl Settings {
    /// Load settings, falling back to defaults when the file is missing or
    /// unreadable. Out-of-range values are clamped.
    pub fn load() -> Self {
        let Some(path) = settings_path() else {
            return Self::default();
        };
        let mut settings = std::fs::read_to_string(path)
            .ok()
            .and_then(|json| serde_json::from_str::<Settings>(&json).ok())
            .unwrap_or_default();
        settings.font_size = clamp_font_size(settings.font_size);
        settings.readable_width_rems = clamp_column_width_rems(settings.readable_width_rems);
        settings.recent_files.truncate(RECENT_LIMIT);
        let folder = settings.image_folder.trim().trim_matches(['/', '\\']);
        settings.image_folder = if folder.is_empty() || folder.contains("..") {
            "assets".to_string()
        } else {
            folder.to_string()
        };
        settings
    }

    /// Persist settings. Failures are not fatal: preferences simply are not
    /// remembered.
    pub fn save(&self) {
        let Some(path) = settings_path() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }

    /// Move `path` to the top of the recent files list.
    pub fn push_recent(&mut self, path: &Path) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.recent_files.retain(|recent| recent != &path);
        self.recent_files.insert(0, path);
        self.recent_files.truncate(RECENT_LIMIT);
    }
}

pub fn clamp_font_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    } else {
        DEFAULT_FONT_SIZE
    }
}

pub fn clamp_column_width_rems(width_rems: f32) -> f32 {
    if width_rems.is_finite() {
        width_rems.clamp(MIN_COLUMN_WIDTH_REMS, MAX_COLUMN_WIDTH_REMS)
    } else {
        DEFAULT_COLUMN_WIDTH_REMS
    }
}

fn settings_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("settings.json"))
}

/// Where Malgel keeps its settings, session and recovered documents.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MALGEL_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("Malgel"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join("Library/Application Support/Malgel"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .map(|dir| dir.join("malgel"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_use_defaults() {
        let settings: Settings = serde_json::from_str(r#"{ "layout": "preview" }"#).unwrap();
        assert_eq!(settings.layout, Layout::Preview);
        assert!(settings.soft_wrap);
        assert_eq!(settings.font_size, DEFAULT_FONT_SIZE);
        // Optional features start off; session restore starts on.
        assert!(!settings.tabs && !settings.file_sidebar && !settings.spell_check);
        assert!(settings.restore_session);
        assert_eq!(settings.open_links_in, LinkPlacement::NewTab);
        assert!(settings.confirm_web_links);
        assert_eq!(settings.math_overflow, MathOverflow::Scale);
        assert_eq!(settings.readable_width_rems, DEFAULT_COLUMN_WIDTH_REMS);
    }

    #[test]
    fn recent_files_are_unique_and_bounded() {
        let mut settings = Settings::default();
        for ix in 0..12 {
            settings.push_recent(Path::new(&format!("/tmp/{ix}.md")));
        }
        settings.push_recent(Path::new("/tmp/5.md"));
        assert_eq!(settings.recent_files.len(), RECENT_LIMIT);
        assert_eq!(settings.recent_files[0], PathBuf::from("/tmp/5.md"));
        assert_eq!(
            settings
                .recent_files
                .iter()
                .filter(|path| path.ends_with("5.md"))
                .count(),
            1
        );
    }

    #[test]
    fn font_size_is_clamped() {
        assert_eq!(clamp_font_size(100.), MAX_FONT_SIZE);
        assert_eq!(clamp_font_size(f32::NAN), DEFAULT_FONT_SIZE);
    }

    #[test]
    fn column_width_is_clamped() {
        assert_eq!(clamp_column_width_rems(5.), MIN_COLUMN_WIDTH_REMS);
        assert_eq!(clamp_column_width_rems(500.), MAX_COLUMN_WIDTH_REMS);
        assert_eq!(clamp_column_width_rems(f32::NAN), DEFAULT_COLUMN_WIDTH_REMS);
    }

    #[test]
    fn parses_hex_colors() {
        assert_eq!(parse_hex_color("#7c3aed"), Some(0x7C3AED));
        assert_eq!(parse_hex_color("0284C7"), Some(0x0284C7));
        assert_eq!(normalize_hex_color("  #abc123 "), Some("#ABC123".into()));
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(parse_hex_color("red"), None);
    }
}
