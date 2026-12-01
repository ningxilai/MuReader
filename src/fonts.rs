// SPDX-License-Identifier: AGPL-3.0-only
//! Shared font discovery for the outline panel and MuPDF.
//!
//! One `fontdb::Database` serves both the native-HarfBuzz UI text stack and the
//! [`mupdf::FontLoader`] implementation used for EPUB/reflowable text. Bundled
//! Noto/Droid fonts are added as a last-resort fallback so Unicode coverage does
//! not depend on what happens to be installed on the host.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ab_glyph::{Font as _, FontRef, GlyphId};
use fontdb::{Database, FaceInfo, Family, Language, Query, Source, Stretch, Style, Weight, ID};
use harfbuzz_rs::Face;
use mupdf::{CjkFontOrdering, Font as MuPdfFont, FontHints, FontLoader};
use ttf_parser::{name::name_id, RawFace, Tag};

const FALLBACK_FAMILIES: &[&str] = &[
    "Noto Sans CJK SC",
    "Noto Sans CJK TC",
    "Noto Sans SC",
    "Noto Sans TC",
    "Source Han Sans SC",
    "Source Han Sans TC",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
];

pub struct FontCatalog {
    db: Database,
    ui_regular: ID,
    ui_bold: ID,
    ui_regular_chain: Vec<ID>,
    ui_bold_chain: Vec<ID>,
    epub: Option<EpubFaces>,
    epub_family: Option<String>,
    epub_emoji: Option<ID>,
    /// Character -> chosen face and normalized advance (font units / upem).
    measure_cache: Mutex<HashMap<char, Option<(ID, f32)>>>,
}

struct EpubFaces {
    regular: ID,
    bold: ID,
    italic: ID,
    bold_italic: ID,
}

impl FontCatalog {
    pub fn new(family: Option<&str>) -> Result<Self, String> {
        Self::build(family, true)
    }

    /// A catalog that contains only the bundled fallbacks.
    ///
    /// Scanning the system font directories costs most of the startup time on
    /// a desktop with many fonts. This catalog is cheap enough to build before
    /// the first frame, so the loading card can appear immediately while the
    /// full catalog is discovered on a background thread.
    pub fn bundled() -> Result<Self, String> {
        Self::build(None, false)
    }

    fn build(family: Option<&str>, system_fonts: bool) -> Result<Self, String> {
        let mut db = Database::new();
        if system_fonts {
            db.load_system_fonts();
        }

        let bundled_sans = load_bundled(
            &mut db,
            mupdf_fonts_noto::find_by_name("Noto Sans", false, false),
        );
        let bundled_serif = load_bundled(
            &mut db,
            mupdf_fonts_noto::find_by_name("Noto Serif", false, false),
        );
        let bundled_emoji = load_bundled(
            &mut db,
            mupdf_fonts_noto::find_by_name("Noto Emoji", false, false),
        );
        let bundled_cjk = load_bundled(
            &mut db,
            mupdf_fonts_droid::find_by_name("Droid Sans Fallback Full", false, false),
        );

        // The CSS-selected family is the primary face. Emoji uses that face
        // when it has outline emoji glyphs, otherwise the same shared
        // Symbola/Noto/bundled fallback as before.
        let requested =
            family.and_then(|spec| query_named(&db, spec, Weight::NORMAL, Style::Normal));
        let requested_emoji = family.and_then(|spec| {
            let id = query_named(&db, spec, Weight::NORMAL, Style::Normal)?;
            face_has_outline(&db, id, '🥳').then_some(id)
        });
        let ui_emoji = requested_emoji
            .or_else(|| find_outline_emoji(&db))
            .or_else(|| bundled_emoji.first().copied());
        let epub_emoji = ui_emoji;

        let system_regular = query_face(&db, Family::SansSerif, Weight::NORMAL, Style::Normal)
            .or_else(|| bundled_sans.first().copied())
            .ok_or_else(|| "no usable sans-serif font found".to_string())?;

        let (ui_regular, ui_bold) = if let Some(regular) = requested {
            let bold = family
                .and_then(|spec| query_named(&db, spec, Weight::BOLD, Style::Normal))
                .unwrap_or(regular);
            (regular, bold)
        } else {
            let bold = query_face(&db, Family::SansSerif, Weight::BOLD, Style::Normal)
                .unwrap_or(system_regular);
            (system_regular, bold)
        };

        let mut bundled = Vec::new();
        bundled.extend(bundled_cjk.iter().copied());
        bundled.extend(ui_emoji);
        bundled.extend(bundled_emoji.iter().copied());
        bundled.extend(bundled_sans.iter().copied());
        bundled.extend(bundled_serif.iter().copied());

        let ui_regular_chain = build_chain(&db, ui_regular, Weight::NORMAL, &bundled);
        let ui_bold_chain = build_chain(&db, ui_bold, Weight::BOLD, &bundled);

        let (epub, epub_family) = resolve_epub_faces(&mut db, family).unzip();

        Ok(Self {
            db,
            ui_regular,
            ui_bold,
            ui_regular_chain,
            ui_bold_chain,
            epub,
            epub_family,
            epub_emoji,
            measure_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    pub fn ui_regular(&self) -> ID {
        self.ui_regular
    }

    pub fn ui_bold(&self) -> ID {
        self.ui_bold
    }

    pub fn ui_regular_chain(&self) -> &[ID] {
        &self.ui_regular_chain
    }

    pub fn ui_bold_chain(&self) -> &[ID] {
        &self.ui_bold_chain
    }

    fn epub_font(&self, name: &str, hints: FontHints) -> Option<MuPdfFont> {
        if name.to_ascii_lowercase().contains("emoji") {
            if let Some(emoji) = self.epub_emoji {
                return self.mupdf_font(emoji, name);
            }
        }

        let faces = self.epub.as_ref()?;
        if !should_override_epub_font(name, self.epub_family.as_deref()) {
            return None;
        }
        let id = match (hints.bold, hints.italic) {
            (false, false) => faces.regular,
            (true, false) => faces.bold,
            (false, true) => faces.italic,
            (true, true) => faces.bold_italic,
        };
        self.mupdf_font(id, name)
    }

    fn epub_cjk_font(&self, _ordering: CjkFontOrdering, _serif: bool) -> Option<MuPdfFont> {
        let faces = self.epub.as_ref()?;
        if self.face_has_char(faces.regular, '中') {
            self.mupdf_font(faces.regular, "epub-cjk")
        } else {
            None
        }
    }

    fn mupdf_font(&self, id: ID, name: &str) -> Option<MuPdfFont> {
        self.db
            .with_face_data(id, |data, index| {
                MuPdfFont::from_bytes_with_index(name, index as i32, data).ok()
            })
            .flatten()
    }

    /// Approximate advance width of `text` at `size` points, using the
    /// configured reflowable body face and the shared fallback chain.
    ///
    /// This is deliberately a nominal-advance sum: it is used for line
    /// breaking a plain-text subset before MuPDF lays the generated HTML
    /// out, not for painting glyphs. Complex-script shaping differences are
    /// left to MuPDF's real layout.
    pub fn measure_text(&self, text: &str, size: f32) -> f32 {
        if !size.is_finite() || size <= 0.0 {
            return 0.0;
        }
        let primary = self
            .epub
            .as_ref()
            .map_or(self.ui_regular, |faces| faces.regular);
        let mut total = 0.0;
        for ch in text.chars() {
            let cached = {
                let cache = self
                    .measure_cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.get(&ch).copied()
            };
            let measured = cached.unwrap_or_else(|| {
                let face = std::iter::once(primary)
                    .chain(self.ui_regular_chain.iter().copied())
                    .find(|face| self.face_has_char(*face, ch))
                    .unwrap_or(primary);
                let advance = self
                    .db
                    .with_face_data(face, |data, index| {
                        let face = Face::from_bytes(data, index);
                        let upem = face.upem().max(1) as f32;
                        let font = harfbuzz_rs::Font::new(face);
                        // Fall back to glyph 0 (.notdef) when the character
                        // is missing everywhere. A zero-width fallback makes
                        // the line breaker underestimate the line and lets
                        // MuPDF wrap it again.
                        let glyph = font.get_nominal_glyph(ch).unwrap_or(0);
                        Some(font.get_glyph_h_advance(glyph) as f32 / upem)
                    })
                    .flatten();
                let value = advance.map(|advance| (face, advance));
                let mut cache = self
                    .measure_cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.insert(ch, value);
                value
            });
            if let Some((_, advance)) = measured {
                total += advance * size;
            }
        }
        total
    }

    pub(crate) fn face_has_char(&self, id: ID, ch: char) -> bool {
        self.db
            .with_face_data(id, |data, index| {
                let face = Face::from_bytes(data, index);
                let font = harfbuzz_rs::Font::new(face);
                font.get_nominal_glyph(ch).is_some()
            })
            .unwrap_or(false)
    }
}

/// MuPDF font loader backed by the same font database as the UI.
pub struct EpubFontLoader {
    catalog: Arc<FontCatalog>,
}

impl EpubFontLoader {
    pub fn new(catalog: Arc<FontCatalog>) -> Self {
        Self { catalog }
    }
}

impl FontLoader for EpubFontLoader {
    fn load_font(&self, name: &str, hints: FontHints) -> Option<MuPdfFont> {
        self.catalog.epub_font(name, hints)
    }

    fn load_cjk_font(
        &self,
        _name: &str,
        ordering: CjkFontOrdering,
        serif: bool,
    ) -> Option<MuPdfFont> {
        self.catalog.epub_cjk_font(ordering, serif)
    }
}

const DEFAULT_EPUB_FAMILIES: &[&str] = &[
    "Noto Serif CJK SC",
    "Noto Serif",
    "Droid Sans Fallback Full",
];

fn resolve_epub_faces(db: &mut Database, spec: Option<&str>) -> Option<(EpubFaces, String)> {
    if let Some(spec) = spec {
        if is_font_path(spec) {
            if let Some(id) = load_font_path(db, spec) {
                return Some((
                    EpubFaces {
                        regular: id,
                        bold: id,
                        italic: id,
                        bold_italic: id,
                    },
                    spec.to_string(),
                ));
            }
            eprintln!("MuReader: cannot load EPUB font {spec:?}");
        } else if let Some(faces) = epub_faces_for_family(db, spec) {
            return Some((faces, spec.to_string()));
        } else {
            eprintln!("MuReader: EPUB font family {spec:?} not found");
        }
    }

    DEFAULT_EPUB_FAMILIES.iter().find_map(|family| {
        epub_faces_for_family(db, family).map(|faces| (faces, family.to_string()))
    })
}

fn epub_faces_for_family(db: &Database, family: &str) -> Option<EpubFaces> {
    let regular = query_named(db, family, Weight::NORMAL, Style::Normal)?;
    Some(EpubFaces {
        regular,
        bold: query_named(db, family, Weight::BOLD, Style::Normal).unwrap_or(regular),
        italic: query_named(db, family, Weight::NORMAL, Style::Italic).unwrap_or(regular),
        bold_italic: query_named(db, family, Weight::BOLD, Style::Italic).unwrap_or(regular),
    })
}

fn should_override_epub_font(name: &str, family: Option<&str>) -> bool {
    if name.is_empty() {
        return true;
    }

    let lower = name.to_ascii_lowercase();
    if family.is_some_and(|family| lower == family.to_ascii_lowercase()) {
        return true;
    }
    if matches!(
        lower.as_str(),
        "serif" | "sans" | "sans-serif" | "mono" | "monospace" | "cursive" | "fantasy"
    ) {
        return true;
    }

    // MuPDF asks for these by name while filling missing glyphs. Let the
    // bundled/system loaders answer those requests instead of replacing the
    // emoji/math/music/symbol fonts with the body font.
    !(lower.starts_with("noto ")
        || lower.starts_with("droid ")
        || lower.contains("emoji")
        || lower.contains("symbol")
        || lower.contains("math")
        || lower.contains("music"))
}

fn find_outline_emoji(db: &Database) -> Option<ID> {
    [
        "Symbola",
        "Noto Emoji",
        "Noto Sans Symbols 2",
        "DejaVu Sans",
    ]
    .into_iter()
    .filter_map(|name| query_named(db, name, Weight::NORMAL, Style::Normal))
    .find(|id| face_has_outline(db, *id, '🥳'))
}

fn face_has_outline(db: &Database, id: ID, ch: char) -> bool {
    db.with_face_data(id, |data, index| {
        let Some(font) = FontRef::try_from_slice_and_index(data, index).ok() else {
            return false;
        };
        let glyph = font.glyph_id(ch);
        font.outline_glyph(GlyphId(glyph.0).with_scale(14.0))
            .is_some()
    })
    .unwrap_or(false)
}

fn query_face(db: &Database, family: Family<'_>, weight: Weight, style: Style) -> Option<ID> {
    let families = [family];
    db.query(&Query {
        families: &families,
        weight,
        stretch: Stretch::Normal,
        style,
    })
}

fn query_named(db: &Database, spec: &str, weight: Weight, style: Style) -> Option<ID> {
    let lower = spec.to_ascii_lowercase();
    let family = match lower.as_str() {
        "serif" => Family::Serif,
        "sans" | "sans-serif" => Family::SansSerif,
        "mono" | "monospace" => Family::Monospace,
        "cursive" => Family::Cursive,
        "fantasy" => Family::Fantasy,
        _ => Family::Name(spec),
    };
    query_face(db, family, weight, style)
}

fn build_chain(db: &Database, primary: ID, weight: Weight, bundled: &[ID]) -> Vec<ID> {
    let mut chain = Vec::new();
    push_unique(&mut chain, primary);

    for name in FALLBACK_FAMILIES {
        if let Some(face) = query_named(db, name, weight, Style::Normal) {
            push_unique(&mut chain, face);
        }
    }
    for face in bundled {
        push_unique(&mut chain, *face);
    }
    for face in db.faces() {
        if face.style == Style::Normal && face.stretch == Stretch::Normal {
            push_unique(&mut chain, face.id);
        }
    }

    chain
}

fn push_unique(chain: &mut Vec<ID>, face: ID) {
    if !chain.contains(&face) {
        chain.push(face);
    }
}

fn is_font_path(spec: &str) -> bool {
    let path = Path::new(spec);
    path.is_file()
        || path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "ttf" | "otf" | "ttc" | "otc"
                )
            })
}

fn load_font_path(db: &mut Database, spec: &str) -> Option<ID> {
    let data = Arc::new(std::fs::read(spec).ok()?);
    let source = Source::Binary(data.clone());
    let fallback_name = Path::new(spec)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("MuReader Font");
    load_font_bytes(db, data.as_slice(), source, fallback_name)
        .first()
        .copied()
}

fn load_bundled(db: &mut Database, font: Option<impl BundledFont>) -> Vec<ID> {
    let Some(font) = font else {
        return Vec::new();
    };
    let data = font.data();
    let source = Source::Binary(Arc::new(data));
    load_font_bytes(db, data, source, font.name())
}

/// Load every face in `source`, recovering faces fontdb rejects for
/// incomplete naming metadata.
///
/// fontdb rejects a face when its PostScript name is missing, even when every
/// other naming record is present. Fontconfig, and therefore Emacs, treats
/// these fields as optional and still indexes the file. Recover any face
/// fontdb dropped, using the metadata the font actually has and `fallback_name`
/// only for fields that are absent.
fn load_font_bytes(db: &mut Database, data: &[u8], source: Source, fallback_name: &str) -> Vec<ID> {
    let mut ids: Vec<ID> = db.load_font_source(source.clone()).into_iter().collect();
    let total_faces = ttf_parser::fonts_in_collection(data).unwrap_or(1);
    let loaded_indices: Vec<u32> = ids
        .iter()
        .filter_map(|id| db.face(*id).map(|face| face.index))
        .collect();
    for index in 0..total_faces {
        if loaded_indices.contains(&index) {
            continue;
        }
        if let Some(info) = fallback_face_info(data, index, fallback_name, source.clone()) {
            ids.push(db.push_face_info(info));
        }
    }
    ids
}

/// Build a `FaceInfo` for a face fontdb rejected because of missing or
/// unreadable naming data.
///
/// `fallback_name` comes from the embedding crate or the file stem and is used
/// only when the font has no usable family name of its own.
fn fallback_face_info(
    data: &[u8],
    index: u32,
    fallback_name: &str,
    source: Source,
) -> Option<FaceInfo> {
    let raw = RawFace::parse(data, index).ok()?;
    let names = raw
        .table(Tag::from_bytes(b"name"))
        .and_then(ttf_parser::name::Table::parse);

    let mut families = Vec::new();
    let mut post_script_name = None;
    if let Some(names) = names {
        for name in names.names {
            // MacRoman-only names are left to the fallback name below;
            // Unicode records cover the fonts bundled with MuReader and the
            // overwhelming majority of system fonts.
            if !name.is_unicode() {
                continue;
            }
            let Some(value) = name.to_string() else {
                continue;
            };
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            match name.name_id {
                name_id::TYPOGRAPHIC_FAMILY | name_id::FAMILY => {
                    if !families.iter().any(|family: &String| family == value) {
                        families.push(value.to_string());
                    }
                }
                name_id::POST_SCRIPT_NAME if post_script_name.is_none() => {
                    post_script_name = Some(value.to_string());
                }
                _ => {}
            }
        }
    }

    if families.is_empty() {
        families.push(fallback_name.to_string());
    }
    let post_script_name = post_script_name
        .unwrap_or_else(|| families[0].split_whitespace().collect::<Vec<_>>().join("-"));

    let (mut style, weight, stretch) = raw
        .table(Tag::from_bytes(b"OS/2"))
        .and_then(ttf_parser::os2::Table::parse)
        .map_or((Style::Normal, Weight::NORMAL, Stretch::Normal), |table| {
            let style = match table.style() {
                ttf_parser::Style::Normal => Style::Normal,
                ttf_parser::Style::Italic => Style::Italic,
                ttf_parser::Style::Oblique => Style::Oblique,
            };
            (
                style,
                Weight(table.weight().to_number()),
                stretch_from(table.width()),
            )
        });

    let (monospaced, italic) = post_metrics(&raw);
    if style == Style::Normal && italic {
        style = Style::Italic;
    }

    Some(FaceInfo {
        id: ID::dummy(),
        source,
        index,
        post_script_name,
        families: families
            .into_iter()
            // fontdb matches on the family string alone; the language tag is
            // not consulted, and ttf-parser's Language is a distinct type.
            .map(|family| (family, Language::English_UnitedStates))
            .collect(),
        style,
        weight,
        stretch,
        monospaced,
    })
}

fn stretch_from(width: ttf_parser::Width) -> Stretch {
    match width {
        ttf_parser::Width::UltraCondensed => Stretch::UltraCondensed,
        ttf_parser::Width::ExtraCondensed => Stretch::ExtraCondensed,
        ttf_parser::Width::Condensed => Stretch::Condensed,
        ttf_parser::Width::SemiCondensed => Stretch::SemiCondensed,
        ttf_parser::Width::Normal => Stretch::Normal,
        ttf_parser::Width::SemiExpanded => Stretch::SemiExpanded,
        ttf_parser::Width::Expanded => Stretch::Expanded,
        ttf_parser::Width::ExtraExpanded => Stretch::ExtraExpanded,
        ttf_parser::Width::UltraExpanded => Stretch::UltraExpanded,
    }
}

fn post_metrics(raw: &RawFace<'_>) -> (bool, bool) {
    let Some(data) = raw.table(Tag::from_bytes(b"post")) else {
        return (false, false);
    };
    let nonzero = |range: std::ops::Range<usize>| {
        data.get(range)
            .is_some_and(|bytes| bytes.iter().any(|b| *b != 0))
    };
    (nonzero(12..16), nonzero(4..8))
}

trait BundledFont {
    fn data(&self) -> &'static [u8];
    fn name(&self) -> &'static str;
}

impl BundledFont for mupdf_fonts_noto::Font {
    fn data(&self) -> &'static [u8] {
        self.data
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

impl BundledFont for mupdf_fonts_droid::Font {
    fn data(&self) -> &'static [u8] {
        self.data
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fontdb::{Database, Source, Stretch, Style, Weight};

    use super::{fallback_face_info, should_override_epub_font, FontCatalog};

    #[test]
    fn fallback_metadata_matches_fontdb_for_normal_font() {
        // The recovery path must not invent metadata for fonts fontdb already
        // understands. Compare it against fontdb's own parse of an ordinary
        // (non-CJK) bundled face.
        let font = mupdf_fonts_noto::find_by_name("Noto Sans", false, false).unwrap();
        let source = Source::Binary(Arc::new(font.data));
        let mut db = Database::new();
        let id = db
            .load_font_source(source.clone())
            .into_iter()
            .next()
            .expect("fontdb should load Noto Sans");
        let expected = db.face(id).unwrap();

        let info = fallback_face_info(font.data, 0, font.name, source).unwrap();
        assert_eq!(info.post_script_name, expected.post_script_name);
        assert_eq!(info.style, expected.style);
        assert_eq!(info.weight, expected.weight);
        assert_eq!(info.stretch, expected.stretch);
        assert_eq!(info.monospaced, expected.monospaced);
        for (family, _) in &expected.families {
            assert!(
                info.families
                    .iter()
                    .any(|(candidate, _)| candidate == family),
                "recovered metadata lost family {family:?}"
            );
        }
    }

    #[test]
    fn fallback_metadata_keeps_font_without_postscript_name() {
        let font =
            mupdf_fonts_droid::find_by_name("Droid Sans Fallback Full", false, false).unwrap();
        let source = Source::Binary(Arc::new(font.data));
        let mut db = Database::new();
        assert!(db.load_font_source(source.clone()).is_empty());

        let info = fallback_face_info(font.data, 0, font.name, source).unwrap();
        assert!(info
            .families
            .iter()
            .any(|(family, _)| family.as_str() == font.name));
        assert!(!info.post_script_name.is_empty());
        assert_eq!(info.style, Style::Normal);
        assert_eq!(info.weight, Weight::NORMAL);
        assert_eq!(info.stretch, Stretch::Normal);
        assert!(!info.monospaced);
    }

    #[test]
    fn bundled_catalog_covers_cjk_ui_text() {
        // The bundled Droid face has no PostScript name, which fontdb rejects.
        // It still has to reach the UI chain so the loading card can draw a
        // CJK file name before system fonts are scanned.
        let catalog = FontCatalog::bundled().unwrap();
        for chain in [catalog.ui_regular_chain(), catalog.ui_bold_chain()] {
            for ch in "鼠疫.epub…".chars() {
                let covered = chain.iter().any(|id| catalog.face_has_char(*id, ch));
                assert!(covered, "bundled catalog has no face for {ch:?}");
            }
        }
    }

    #[test]
    fn epub_body_font_does_not_replace_fallback_special_fonts() {
        assert!(should_override_epub_font("serif", Some("Noto Serif")));
        assert!(should_override_epub_font("Noto Serif", Some("Noto Serif")));
        assert!(!should_override_epub_font("Noto Emoji", Some("Noto Serif")));
        assert!(!should_override_epub_font(
            "Noto Sans Symbols 2",
            Some("Noto Serif")
        ));
        assert!(!should_override_epub_font(
            "Droid Sans Fallback",
            Some("Noto Serif")
        ));
    }
}
