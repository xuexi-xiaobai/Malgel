//! A sealed Typst environment shared by math rendering and PDF export.
//!
//! The compiler sees one source file, the fonts bundled with Typst, and any
//! files the caller hands over in memory (images, icons). It cannot read the
//! file system or reach the network.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, OnceLock},
};

use typst::{
    Library, LibraryExt as _, World,
    diag::{FileError, FileResult},
    foundations::{Bytes, Datetime, Duration},
    syntax::{FileId, Source},
    text::{Font, FontBook, FontInfo},
    utils::LazyHash,
};
use typst_layout::PagedDocument;

static LIBRARY: LazyLock<LazyHash<Library>> = LazyLock::new(|| LazyHash::new(Library::default()));

fn mem_log_path() -> Option<&'static PathBuf> {
    static LOG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    LOG_PATH
        .get_or_init(|| {
            let value = std::env::var_os("MALGEL_DEBUG_MEM")?;
            if value.is_empty() || value == "0" {
                return None;
            }
            if value == "1" || value.eq_ignore_ascii_case("true") {
                Some(std::env::temp_dir().join("malgel-mem-debug.log"))
            } else {
                Some(PathBuf::from(value))
            }
        })
        .as_ref()
}

/// Write memory diagnostics when `MALGEL_DEBUG_MEM` is set.
/// Writes to the path given in the env var, or `%TEMP%/malgel-mem-debug.log`
/// when set to `1`/`true`, so logs survive Windows `windows_subsystem`.
pub fn mem_log(args: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    let Some(path) = mem_log_path() else {
        return;
    };
    let line = format!("{args}\n");
    eprint!("{line}");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Evict all cached Typst/comemo memoization entries.
pub fn evict_all() {
    comemo::evict(0);
    mem_log(format_args!(
        "[mem] typst_world::evict_all: comemo::evict(0)"
    ));
}

#[cfg(target_os = "windows")]
const PREVIEW_FONT_FAMILIES: &[&str] = &[
    "microsoft yahei",
    "microsoft yahei ui",
    "simsun",
    "cambria math",
    "cambria",
    "segoe ui symbol",
    "segoe ui emoji",
    "kaiti",
];

#[cfg(target_os = "macos")]
const PREVIEW_FONT_FAMILIES: &[&str] = &[
    "pingfang sc",
    "hiragino sans gb",
    "stsong",
    "apple symbols",
    "apple color emoji",
    "menlo",
];

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const PREVIEW_FONT_FAMILIES: &[&str] = &[
    "noto sans cjk sc",
    "noto serif cjk sc",
    "noto color emoji",
    "dejavu sans",
    "dejavu serif",
];

/// A font the compiler can use, loaded on first use.
enum FontSlot {
    Bundled(Font),
    System {
        path: PathBuf,
        index: u32,
        data: Arc<OnceLock<Option<Bytes>>>,
        font: OnceLock<Option<Font>>,
    },
}

impl FontSlot {
    fn get(&self) -> Option<Font> {
        match self {
            FontSlot::Bundled(font) => Some(font.clone()),
            FontSlot::System {
                path,
                index,
                data,
                font,
            } => font
                .get_or_init(|| {
                    let bytes = data
                        .get_or_init(|| {
                            let loaded = std::fs::read(path).ok().map(Bytes::new);
                            if let Some(ref b) = loaded {
                                mem_log(format_args!(
                                    "[mem] font lazy-load: {} ({} bytes)",
                                    path.display(),
                                    b.len()
                                ));
                            } else {
                                mem_log(format_args!(
                                    "[mem] font lazy-load failed: {}",
                                    path.display()
                                ));
                            }
                            loaded
                        })
                        .as_ref()?
                        .clone();
                    Font::new(bytes, *index)
                })
                .clone(),
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FontSetStats {
    file_count: usize,
    face_count: usize,
    bytes_read: usize,
    preloaded_count: usize,
}

/// The fonts a world offers, with the book the compiler selects them from.
pub struct FontSet {
    book: LazyHash<FontBook>,
    slots: Vec<FontSlot>,
    #[cfg(test)]
    stats: FontSetStats,
}

#[cfg(test)]
impl FontSet {
    fn stats(&self) -> FontSetStats {
        self.stats
    }

    fn preloaded_file_count(&self) -> usize {
        let mut seen = std::collections::HashSet::new();
        for slot in &self.slots {
            if let FontSlot::System { path, data, .. } = slot
                && data.get().is_some()
            {
                seen.insert(path);
            }
        }
        seen.len()
    }
}

fn bundled_fonts() -> (FontBook, Vec<FontSlot>) {
    let fonts: Vec<Font> = typst_assets::fonts()
        .flat_map(|data| Font::iter(Bytes::new(data)))
        .collect();
    let book = FontBook::from_fonts(&fonts);
    (book, fonts.into_iter().map(FontSlot::Bundled).collect())
}

/// Only the fonts bundled with Typst: fast to set up, identical everywhere.
pub static BUNDLED_FONTS: LazyLock<FontSet> = LazyLock::new(|| {
    let (book, slots) = bundled_fonts();
    FontSet {
        book: LazyHash::new(book),
        slots,
        #[cfg(test)]
        stats: FontSetStats::default(),
    }
});

/// The bundled fonts plus a small, prioritized subset of system fallback
/// fonts (CJK, math symbols, emoji) for fast live preview rendering without
/// scanning every installed font file. Each matched file is read once and
/// cached in its slot's `OnceLock`.
pub static PREVIEW_FONTS: LazyLock<FontSet> = LazyLock::new(|| {
    let (mut book, mut slots) = bundled_fonts();
    let mut database = fontdb::Database::new();
    database.load_system_fonts();
    let mut files: Vec<PathBuf> = database
        .faces()
        .filter(|face| {
            face.families.iter().any(|(name, _)| {
                PREVIEW_FONT_FAMILIES
                    .iter()
                    .any(|want| name.eq_ignore_ascii_case(want))
            })
        })
        .filter_map(|face| match &face.source {
            fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => Some(path.clone()),
            _ => None,
        })
        .collect();
    files.sort();
    files.dedup();
    let mut file_count = 0usize;
    let mut face_count = 0usize;
    let mut bytes_read = 0usize;
    let mut preloaded_count = 0usize;
    let log_names = mem_log_path().is_some();
    let mut matched_names = Vec::new();
    for path in files {
        let Ok(data) = std::fs::read(&path) else {
            continue;
        };
        let len = data.len();
        bytes_read += len;
        let bytes = Bytes::new(data);
        let shared = Arc::new(OnceLock::new());
        let _ = shared.set(Some(bytes.clone()));
        let mut added = 0usize;
        for (index, info) in FontInfo::iter(&bytes).enumerate() {
            book.push(info);
            slots.push(FontSlot::System {
                path: path.clone(),
                index: index as u32,
                data: Arc::clone(&shared),
                font: OnceLock::new(),
            });
            added += 1;
        }
        if added > 0 {
            file_count += 1;
            face_count += added;
            preloaded_count += 1;
            if log_names {
                matched_names.push(
                    path.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string()),
                );
            }
        }
    }
    if log_names {
        mem_log(format_args!(
            "[mem] PREVIEW_FONTS init: files={file_count} faces={face_count} bytes={bytes_read} preloaded={preloaded_count} matched=[{}]",
            matched_names.join(", ")
        ));
    }
    FontSet {
        book: LazyHash::new(book),
        slots,
        #[cfg(test)]
        stats: FontSetStats {
            file_count,
            face_count,
            bytes_read,
            preloaded_count,
        },
    }
});

/// The bundled fonts first, then the system's, so documents keep their
/// designed look while scripts and symbols the bundled fonts lack (CJK,
/// emoji, …) fall back to installed fonts. Scanning happens once, on first
/// use, and font data is dropped after indexing so only fonts that are
/// actually selected are read into memory lazily.
pub static DOCUMENT_FONTS: LazyLock<FontSet> = LazyLock::new(|| {
    let (mut book, mut slots) = bundled_fonts();
    let mut database = fontdb::Database::new();
    database.load_system_fonts();
    let mut files: Vec<PathBuf> = database
        .faces()
        .filter_map(|face| match &face.source {
            fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => Some(path.clone()),
            _ => None,
        })
        .collect();
    files.sort();
    files.dedup();
    let mut file_count = 0usize;
    let mut face_count = 0usize;
    let mut bytes_read = 0usize;
    for path in files {
        let Ok(data) = std::fs::read(&path) else {
            continue;
        };
        bytes_read += data.len();
        let shared = Arc::new(OnceLock::new());
        let mut added = 0usize;
        for (index, info) in FontInfo::iter(&data).enumerate() {
            book.push(info);
            slots.push(FontSlot::System {
                path: path.clone(),
                index: index as u32,
                data: Arc::clone(&shared),
                font: OnceLock::new(),
            });
            added += 1;
        }
        if added > 0 {
            file_count += 1;
            face_count += added;
        }
    }
    mem_log(format_args!(
        "[mem] DOCUMENT_FONTS init: files={file_count} faces={face_count} scanned_bytes={bytes_read} preloaded=0"
    ));
    FontSet {
        book: LazyHash::new(book),
        slots,
        #[cfg(test)]
        stats: FontSetStats {
            file_count,
            face_count,
            bytes_read,
            preloaded_count: 0,
        },
    }
});

/// Files available to the document, keyed by their path from the project
/// root without a leading slash (`image("/img-1.png")` → `img-1.png`).
pub type VirtualFiles = HashMap<String, Bytes>;

struct SandboxWorld {
    source: Source,
    files: VirtualFiles,
    fonts: &'static FontSet,
}

impl World for SandboxWorld {
    fn library(&self) -> &LazyHash<Library> {
        &LIBRARY
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.fonts.book
    }

    fn main(&self) -> FileId {
        self.source.id()
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.source.id() {
            Ok(self.source.clone())
        } else {
            Err(FileError::AccessDenied)
        }
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        let path = id.vpath().get_without_slash();
        self.files.get(path).cloned().ok_or(FileError::AccessDenied)
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.slots.get(index)?.get()
    }

    fn today(&self, _: Option<Duration>) -> Option<Datetime> {
        None
    }
}

/// Compile Typst `source` into pages. The error is the first diagnostic,
/// worded for the user.
pub fn compile(
    source: String,
    files: VirtualFiles,
    fonts: &'static FontSet,
) -> Result<PagedDocument, String> {
    let world = SandboxWorld {
        source: Source::detached(source),
        files,
        fonts,
    };
    let result = typst::compile::<PagedDocument>(&world).output;
    // Typst memoizes layout across compilations; keep only recent entries so
    // many distinct inputs don't accumulate.
    comemo::evict(30);
    result.map_err(|errors| {
        errors
            .first()
            .map(|error| error.message.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    })
}

/// Rasterize a laid-out page as PNG.
pub fn rasterize(page: &typst_layout::Page, pixels_per_point: f32) -> Result<Vec<u8>, String> {
    let pixmap = typst_render::render(
        page,
        &typst_render::RenderOptions {
            pixel_per_pt: (pixels_per_point as f64).into(),
            render_bleed: false,
        },
    );
    pixmap
        .encode_png()
        .map_err(|error| format!("Couldn’t encode the image: {error}."))
}

/// Rasterize an SVG image (for formats that only take bitmaps), returning
/// the PNG and the image's size in points. Text in the SVG may use any
/// installed font.
pub fn svg_to_png(svg: Vec<u8>, pixels_per_point: f32) -> Result<(Vec<u8>, f32, f32), String> {
    let mut files = VirtualFiles::new();
    files.insert("image.svg".into(), Bytes::new(svg));
    let document = compile(
        "#set page(width: auto, height: auto, margin: 0pt, fill: none)\n#image(\"/image.svg\")\n"
            .into(),
        files,
        &DOCUMENT_FONTS,
    )?;
    let page = document
        .pages()
        .first()
        .ok_or_else(|| "The image is empty.".to_string())?;
    let size = page.frame.size();
    Ok((
        rasterize(page, pixels_per_point)?,
        size.x.to_pt() as f32,
        size.y.to_pt() as f32,
    ))
}

/// Escape `text` for use inside a Typst string literal.
pub fn string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Escape `text` so Typst markup shows it literally.
pub fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' | '#' | '*' | '_' | '`' | '$' | '<' | '>' | '@' | '[' | ']' | '~' | '=' | '-'
            | '+' | '/' | '"' | '\'' => {
                out.push('\\');
                out.push(ch);
            }
            // Line starts are structural in markup; text never starts one.
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_virtual_files_only() {
        let mut files = VirtualFiles::new();
        files.insert(
            "dot.svg".into(),
            Bytes::new(
                br#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4"/></svg>"#
                    .to_vec(),
            ),
        );
        assert!(compile("#image(\"/dot.svg\")".into(), files, &BUNDLED_FONTS).is_ok());
        assert!(
            compile(
                "#image(\"/etc/passwd\")".into(),
                VirtualFiles::new(),
                &BUNDLED_FONTS
            )
            .is_err()
        );
    }

    #[test]
    fn escapes_markup_and_strings() {
        let doc = compile(
            format!(
                "{} {}",
                escape_markup("*not bold* #x $y$ // no comment <l> @r [c] 'q' \"q\""),
                "#raw(".to_string() + &string_literal("a \"b\" \\ c") + ")"
            ),
            VirtualFiles::new(),
            &BUNDLED_FONTS,
        );
        assert!(doc.is_ok(), "{doc:?}");
    }

    #[test]
    fn preview_fonts_stay_small_and_preloaded() {
        let preview = &*PREVIEW_FONTS;
        let doc = &*DOCUMENT_FONTS;
        let preview_stats = preview.stats();
        let doc_stats = doc.stats();
        assert!(
            preview_stats.file_count <= 16,
            "PREVIEW_FONTS matched too many files: {preview_stats:?}"
        );
        assert!(
            preview_stats.file_count < doc_stats.file_count,
            "PREVIEW_FONTS ({preview_stats:?}) should match fewer files than DOCUMENT_FONTS ({doc_stats:?})"
        );
        assert_eq!(preview_stats.preloaded_count, preview_stats.file_count);
        assert_eq!(preview.preloaded_file_count(), preview_stats.file_count);
        assert!(preview_stats.face_count >= preview_stats.file_count);
        assert_eq!(doc_stats.preloaded_count, 0);
    }

    #[test]
    fn evict_all_runs_cleanly() {
        assert!(compile("$x^2$".into(), VirtualFiles::new(), &BUNDLED_FONTS).is_ok());
        evict_all();
        assert!(compile("$y^2$".into(), VirtualFiles::new(), &BUNDLED_FONTS).is_ok());
    }
}
