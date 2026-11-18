// SPDX-License-Identifier: AGPL-3.0-only
//! Persistent reading positions.
//!
//! The progress file lives at `$XDG_STATE_HOME/mureader/progress` (usually
//! `~/.local/state/mureader/progress`). `MUREADER_PROGRESS` overrides that
//! path. It follows the XDG Base Directory specification: a relative
//! `XDG_STATE_HOME` is ignored.
//!
//! The format is deliberately close to Vim's viminfo file marks: comment
//! lines start with `#`, and each mark starts with `'` followed by the page
//! number and the document path. Marks are stored newest first. Lines that
//! start with `+` belong to the file mark above them and remember a position
//! inside one outline section.
//!
//! ```text
//! # MuReader reading progress.
//! '42 /home/user/Documents/book.pdf
//! +40 377 0/2
//! '7 /home/user/Documents/notes.epub
//! ```
//!
//! Paths are the last field, so spaces need no quoting. Backslashes, tabs,
//! and line breaks are escaped as `\\`, `\t`, `\n`, and `\r`. Section keys are
//! outline index paths such as `0/2`, so they carry no spaces.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

const ENV_PROGRESS: &str = "MUREADER_PROGRESS";
/// Prefix for paths that are not valid UTF-8. The rest of the mark is the
/// path's bytes in lowercase hexadecimal.
const BYTES_PREFIX: &str = "@bytes:";
/// Bound the section marks kept per document. Only sections the reader
/// actually visited are stored, and the least recently read are dropped first.
const MAX_SECTIONS_PER_DOCUMENT: usize = 1024;

/// A position inside one outline section.
///
/// `pages` is the document length when the mark was written. A reflow changes
/// the page count, so the stored page is scaled against the current length
/// instead of being trusted as an absolute number.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Section {
    key: String,
    page: usize,
    pages: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    page: usize,
    /// Newest first, like the document marks themselves.
    sections: Vec<Section>,
}

#[derive(Debug, Clone)]
pub struct ProgressStore {
    file: Option<PathBuf>,
    entries: Vec<Entry>,
    max_entries: usize,
}

impl ProgressStore {
    pub fn load(max_entries: usize) -> Self {
        Self::from_file(progress_path(), max_entries)
    }

    fn from_file(file: Option<PathBuf>, max_entries: usize) -> Self {
        let entries = if max_entries == 0 {
            Vec::new()
        } else {
            file.as_ref()
                .and_then(|path| fs::read_to_string(path).ok())
                .map(|text| parse(&text, max_entries))
                .unwrap_or_default()
        };
        Self {
            file,
            entries,
            max_entries,
        }
    }

    /// The last recorded page for a document, if any.
    pub fn page_for(&self, document: &Path) -> Option<usize> {
        let key = canonicalize(document);
        self.entries
            .iter()
            .find(|entry| entry.path == key)
            .map(|entry| entry.page)
    }

    /// Last recorded page inside one outline section, if any.
    ///
    /// `page_count` is the document length the reader currently sees. When it
    /// differs from the length stored with the mark, the page is scaled
    /// proportionally so a reflow does not send the jump past the section.
    pub fn section_page(
        &self,
        document: &Path,
        key: &str,
        page_count: Option<usize>,
    ) -> Option<usize> {
        let path = canonicalize(document);
        let entry = self.entries.iter().find(|entry| entry.path == path)?;
        let section = entry.sections.iter().find(|section| section.key == key)?;
        Some(scale_section_page(section, page_count))
    }

    /// Record a document's current page and the outline sections that contain
    /// it. The mark is moved to the front and the file is rewritten
    /// immediately so an abrupt exit cannot lose it.
    ///
    /// `sections` is ordered from the deepest entry outwards; the caller
    /// resolves the ancestor chain because only it knows the outline.
    pub fn record_position(
        &mut self,
        document: &Path,
        page: usize,
        page_count: usize,
        sections: &[(String, usize)],
    ) {
        if page == 0 || self.max_entries == 0 {
            return;
        }
        let key = canonicalize(document);
        let mut entry = match self.entries.iter().position(|entry| entry.path == key) {
            Some(index) => self.entries.remove(index),
            None => Entry {
                path: key,
                page,
                sections: Vec::new(),
            },
        };
        entry.page = page;
        for (section_key, section_page) in sections {
            entry.sections.retain(|section| section.key != *section_key);
            entry.sections.insert(
                0,
                Section {
                    key: section_key.clone(),
                    page: *section_page,
                    pages: page_count,
                },
            );
        }
        entry.sections.truncate(MAX_SECTIONS_PER_DOCUMENT);
        self.entries.insert(0, entry);
        self.entries.truncate(self.max_entries);
        self.save();
    }

    fn save(&self) {
        let Some(path) = self.file.as_ref() else {
            return;
        };
        if let Err(error) = write_atomic(path, &render(&self.entries)) {
            eprintln!(
                "MuReader: cannot write progress {}: {error}",
                path.display()
            );
        }
    }
}

fn progress_path() -> Option<PathBuf> {
    if let Some(path) = env::var_os(ENV_PROGRESS) {
        return Some(PathBuf::from(path));
    }

    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".local").join("state"))
        })?;
    Some(base.join("mureader").join("progress"))
}

fn canonicalize(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Map a stored section page onto the document length the reader has now.
/// An unknown or unchanged length keeps the page untouched; a reflow scales
/// it proportionally, which is the same fallback the engine uses when a text
/// anchor no longer matches.
fn scale_section_page(section: &Section, page_count: Option<usize>) -> usize {
    let Some(current) = page_count.filter(|&count| count > 0) else {
        return section.page.max(1);
    };
    if section.pages == 0 || section.pages == current {
        return section.page.clamp(1, current);
    }
    let scaled = (section.page as f64 * current as f64 / section.pages as f64).round() as usize;
    scaled.clamp(1, current)
}

fn parse(text: &str, max_entries: usize) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    if max_entries == 0 {
        return entries;
    }
    // Sections belong to the file mark above them, so remember which entry a
    // `+` line extends. A duplicate document path merges into the earlier
    // entry instead of creating a second one.
    let mut current: Option<usize> = None;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(mark) = line.strip_prefix('\'') {
            // Stop at the next document once the limit is reached, so the
            // last kept document still gets its section lines parsed.
            if entries.len() == max_entries {
                break;
            }
            let Some((page, path)) = mark.split_once(' ') else {
                current = None;
                continue;
            };
            let Ok(page) = page.parse::<usize>() else {
                current = None;
                continue;
            };
            if page == 0 {
                current = None;
                continue;
            }
            let path = parse_path(path);
            if path.as_os_str().is_empty() {
                current = None;
                continue;
            }
            if let Some(index) = entries.iter().position(|entry| entry.path == path) {
                current = Some(index);
                continue;
            }
            entries.push(Entry {
                path,
                page,
                sections: Vec::new(),
            });
            current = Some(entries.len() - 1);
            continue;
        }
        let Some(mark) = line.strip_prefix('+') else {
            continue;
        };
        let Some(index) = current else {
            continue;
        };
        let mut fields = mark.split_whitespace();
        let (Some(page), Some(pages), Some(key)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(page), Ok(pages)) = (page.parse::<usize>(), pages.parse::<usize>()) else {
            continue;
        };
        if page == 0 || key.is_empty() {
            continue;
        }
        let entry = &mut entries[index];
        if entry.sections.iter().any(|section| section.key == key) {
            continue;
        }
        entry.sections.push(Section {
            key: key.to_string(),
            page,
            pages,
        });
        entry.sections.truncate(MAX_SECTIONS_PER_DOCUMENT);
    }
    entries
}

fn render(entries: &[Entry]) -> String {
    let mut text = String::from(
        "# MuReader reading progress.\n\
         # Written automatically; lines starting with ' are file marks stored\n\
         # newest first: '<page> <path>.\n\
         # Lines starting with + belong to the file mark above them and store\n\
         # an outline section: '+<page> <pages> <key>.\n",
    );
    for entry in entries {
        text.push('\'');
        text.push_str(&entry.page.to_string());
        text.push(' ');
        text.push_str(&format_path(&entry.path));
        text.push('\n');
        for section in &entry.sections {
            let _ = writeln!(text, "+{} {} {}", section.page, section.pages, section.key);
        }
    }
    text
}

fn format_path(path: &Path) -> String {
    if let Some(text) = path.to_str() {
        return escape_text(text);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut encoded = String::from(BYTES_PREFIX);
        for byte in path.as_os_str().as_bytes() {
            let _ = write!(encoded, "{byte:02x}");
        }
        encoded
    }
    #[cfg(not(unix))]
    {
        escape_text(&path.to_string_lossy())
    }
}

fn parse_path(value: &str) -> PathBuf {
    #[cfg(unix)]
    if let Some(hex) = value.strip_prefix(BYTES_PREFIX) {
        use std::os::unix::ffi::OsStringExt;
        if let Some(bytes) = decode_hex(hex) {
            return PathBuf::from(std::ffi::OsString::from_vec(bytes));
        }
    }
    unescape_path(value)
}

#[cfg(unix)]
fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let pair = std::str::from_utf8(pair).ok()?;
        decoded.push(u8::from_str_radix(pair, 16).ok()?);
    }
    Some(decoded)
}

fn escape_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn unescape_path(value: &str) -> PathBuf {
    let mut path = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            path.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => path.push('\n'),
            Some('r') => path.push('\r'),
            Some('t') => path.push('\t'),
            Some('\\') => path.push('\\'),
            Some(other) => {
                path.push('\\');
                path.push(other);
            }
            None => path.push('\\'),
        }
    }
    PathBuf::from(path)
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    match fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn test_dir(name: &str) -> PathBuf {
        let serial = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mureader-{name}-{}-{serial}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_viminfo_style_file_marks() {
        let entries = parse(
            "# MuReader reading progress.\n\
             \n\
             '12 /home/user/books/one.pdf\n\
             '3 /home/user/books/two words.epub\n\
             'not-a-page /ignored\n\
             '0 /ignored\n\
             random noise\n\
             '4 /home/user/books/one.pdf\n",
            100,
        );
        assert_eq!(
            entries,
            vec![
                Entry {
                    path: PathBuf::from("/home/user/books/one.pdf"),
                    page: 12,
                    sections: Vec::new(),
                },
                Entry {
                    path: PathBuf::from("/home/user/books/two words.epub"),
                    page: 3,
                    sections: Vec::new(),
                },
            ]
        );
    }

    #[test]
    fn parses_section_marks_under_their_file_mark() {
        let entries = parse(
            "# MuReader reading progress.\n\
             +5 100 0\n\
             '12 /one.pdf\n\
             +10 400 0/1\n\
             +11 400 0/1/2\n\
             +11 400 0/1/2\n\
             +9 400\n\
             +0 400 0\n\
             +8 400 2\n\
             '3 /two words.epub\n\
             +2 100 0\n",
            100,
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].page, 12);
        assert_eq!(
            entries[0].sections,
            vec![
                Section {
                    key: "0/1".to_string(),
                    page: 10,
                    pages: 400,
                },
                Section {
                    key: "0/1/2".to_string(),
                    page: 11,
                    pages: 400,
                },
                Section {
                    key: "2".to_string(),
                    page: 8,
                    pages: 400,
                },
            ]
        );
        assert_eq!(entries[1].sections.len(), 1);
        assert_eq!(entries[1].sections[0].key, "0");
    }

    #[test]
    fn section_positions_round_trip_and_scale_with_the_page_count() {
        let dir = test_dir("progress-sections");
        let file = dir.join("progress");
        let document = dir.join("book.epub");
        fs::write(&document, b"x").unwrap();

        let mut store = ProgressStore::from_file(Some(file.clone()), 100);
        store.record_position(
            &document,
            120,
            400,
            &[
                ("0/1/2".to_string(), 120),
                ("0/1".to_string(), 120),
                ("0".to_string(), 120),
            ],
        );
        assert_eq!(store.section_page(&document, "0/1", Some(400)), Some(120));
        // A reflow that doubles the page count scales the remembered page.
        assert_eq!(store.section_page(&document, "0/1", Some(800)), Some(240));
        // An unknown length leaves the stored page alone.
        assert_eq!(store.section_page(&document, "0/1", None), Some(120));
        assert_eq!(store.section_page(&document, "missing", Some(400)), None);

        let mut loaded = ProgressStore::from_file(Some(file), 100);
        assert_eq!(loaded.page_for(&document), Some(120));
        assert_eq!(
            loaded.section_page(&document, "0/1/2", Some(400)),
            Some(120)
        );

        // A later position updates the document mark and the section it is
        // in, and leaves the sections it did not visit intact.
        loaded.record_position(&document, 300, 400, &[("0/2".to_string(), 300)]);
        assert_eq!(loaded.page_for(&document), Some(300));
        assert_eq!(loaded.section_page(&document, "0/2", Some(400)), Some(300));
        assert_eq!(loaded.section_page(&document, "0/1", Some(400)), Some(120));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn section_marks_are_bounded_per_document() {
        let dir = test_dir("progress-section-limit");
        let file = dir.join("progress");
        let document = dir.join("book.pdf");
        fs::write(&document, b"x").unwrap();

        let mut store = ProgressStore::from_file(Some(file.clone()), 100);
        let sections: Vec<(String, usize)> = (0..MAX_SECTIONS_PER_DOCUMENT + 2)
            .map(|index| (format!("0/{index}"), index + 1))
            .collect();
        store.record_position(&document, 5, 5000, &sections);

        let loaded = ProgressStore::from_file(Some(file), 100);
        // The oldest marks fall off first; the most recent ones remain.
        assert_eq!(loaded.section_page(&document, "0/0", Some(5000)), None);
        assert_eq!(
            loaded.section_page(
                &document,
                &format!("0/{}", MAX_SECTIONS_PER_DOCUMENT + 1),
                Some(5000)
            ),
            Some(MAX_SECTIONS_PER_DOCUMENT + 2)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_sections_of_the_last_document_within_the_limit() {
        let entries = parse(
            "'12 /one.pdf\n\
             +10 400 0/1\n\
             '3 /two.pdf\n\
             +2 100 0\n",
            1,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].page, 12);
        assert_eq!(entries[0].sections.len(), 1);
        assert_eq!(entries[0].sections[0].key, "0/1");
    }

    #[test]
    fn round_trips_paths_with_spaces_and_escapes() {
        let dir = test_dir("progress");
        let file = dir.join("progress");
        let mut store = ProgressStore::from_file(Some(file.clone()), 100);
        let title = "a book\\with\todd\nname.pdf";
        let document = dir.join(title);
        fs::write(&document, b"x").unwrap();

        store.record_position(&document, 42, 0, &[]);
        let loaded = ProgressStore::from_file(Some(file), 100);
        assert_eq!(loaded.page_for(&document), Some(42));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn round_trips_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = test_dir("progress-bytes");
        let file = dir.join("progress");
        let name = OsString::from_vec(b"book-\xff.pdf".to_vec());
        let document = dir.join(name);
        fs::write(&document, b"x").unwrap();

        let mut store = ProgressStore::from_file(Some(file.clone()), 100);
        store.record_position(&document, 5, 0, &[]);
        let loaded = ProgressStore::from_file(Some(file), 100);
        assert_eq!(loaded.page_for(&document), Some(5));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn newest_document_comes_first_and_repeats_move_to_front() {
        let entries = parse("'1 /a\n'2 /b\n", 100);
        assert_eq!(entries[0].path, PathBuf::from("/a"));
        assert_eq!(entries[1].path, PathBuf::from("/b"));

        let parsed = parse(
            &render(&[
                Entry {
                    path: PathBuf::from("/b"),
                    page: 9,
                    sections: Vec::new(),
                },
                Entry {
                    path: PathBuf::from("/a"),
                    page: 1,
                    sections: Vec::new(),
                },
            ]),
            100,
        );
        assert_eq!(parsed[0].path, PathBuf::from("/b"));
        assert_eq!(parsed[0].page, 9);
    }

    #[test]
    fn keeps_only_the_configured_number_of_documents() {
        let dir = test_dir("progress-limit");
        let file = dir.join("progress");
        let mut store = ProgressStore::from_file(Some(file.clone()), 2);

        for (name, page) in [("a.pdf", 1), ("b.pdf", 2), ("c.pdf", 3)] {
            let document = dir.join(name);
            fs::write(&document, b"x").unwrap();
            store.record_position(&document, page, 0, &[]);
        }

        let loaded = ProgressStore::from_file(Some(file), 2);
        assert_eq!(loaded.page_for(&dir.join("c.pdf")), Some(3));
        assert_eq!(loaded.page_for(&dir.join("b.pdf")), Some(2));
        assert_eq!(loaded.page_for(&dir.join("a.pdf")), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_limit_disables_progress() {
        let dir = test_dir("progress-off");
        let file = dir.join("progress");
        let document = dir.join("book.pdf");
        fs::write(&document, b"x").unwrap();

        let mut store = ProgressStore::from_file(Some(file.clone()), 0);
        store.record_position(&document, 9, 0, &[]);
        assert_eq!(store.page_for(&document), None);
        assert!(!file.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
