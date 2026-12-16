use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

const MAX_PLAIN_TEXT_SIZE: u64 = 512 * 1024;
const MAX_PDF_SIZE: u64 = 20 * 1024 * 1024;
const MAX_ARCHIVE_SIZE: u64 = 50 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 1_000;
const MAX_ARCHIVE_UNCOMPRESSED_SIZE: u64 = 32 * 1024 * 1024;
const MAX_XML_SIZE: u64 = 16 * 1024 * 1024;
const MAX_EXTRACTED_TEXT_SIZE: usize = 256 * 1024;

#[derive(Debug, Clone, Copy)]
struct ExtractionLimits {
    plain_text_bytes: u64,
    pdf_bytes: u64,
    archive_bytes: u64,
    archive_entries: usize,
    archive_expanded_bytes: u64,
    xml_bytes: u64,
    extracted_text_bytes: usize,
}

fn parse_limit(value: Option<String>, default: u64, maximum: u64) -> u64 {
    value.and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
        .clamp(1, maximum)
}

fn extraction_limits() -> &'static ExtractionLimits {
    use std::sync::OnceLock;
    static LIMITS: OnceLock<ExtractionLimits> = OnceLock::new();
    LIMITS.get_or_init(|| {
        let read = |name: &str, default: u64, maximum: u64| {
            parse_limit(std::env::var(name).ok(), default, maximum)
        };
        ExtractionLimits {
            plain_text_bytes: read("DEEP_SEARCH_MAX_TEXT_FILE_BYTES", MAX_PLAIN_TEXT_SIZE, 16 * 1024 * 1024),
            pdf_bytes: read("DEEP_SEARCH_MAX_PDF_BYTES", MAX_PDF_SIZE, 100 * 1024 * 1024),
            archive_bytes: read("DEEP_SEARCH_MAX_ARCHIVE_BYTES", MAX_ARCHIVE_SIZE, 500 * 1024 * 1024),
            archive_entries: read("DEEP_SEARCH_MAX_ARCHIVE_ENTRIES", MAX_ARCHIVE_ENTRIES as u64, 10_000) as usize,
            archive_expanded_bytes: read("DEEP_SEARCH_MAX_ARCHIVE_EXPANDED_BYTES", MAX_ARCHIVE_UNCOMPRESSED_SIZE, 512 * 1024 * 1024),
            xml_bytes: read("DEEP_SEARCH_MAX_XML_BYTES", MAX_XML_SIZE, 64 * 1024 * 1024),
            extracted_text_bytes: read("DEEP_SEARCH_MAX_EXTRACTED_TEXT_BYTES", MAX_EXTRACTED_TEXT_SIZE as u64, 5 * 1024 * 1024) as usize,
        }
    })
}

/// PDF parsers may panic on malformed font/CMap data. Keep a single bad document
/// from unwinding through Rayon and poisoning the service indexing mutex.
fn safe_pdf_extract<F, E>(extract: F) -> Option<String>
where
    F: FnOnce() -> Result<String, E>,
{
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(extract))
        .ok()?
        .ok()
        .and_then(limit_text)
}

fn read_limited_text_file(path: &Path, max_bytes: u64) -> Option<String> {
    let mut content = String::new();
    File::open(path).ok()?
        .take(max_bytes.saturating_add(1))
        .read_to_string(&mut content)
        .ok()?;
    if content.len() as u64 > max_bytes {
        return None;
    }
    Some(content)
}

fn limit_text(mut text: String) -> Option<String> {
    if text.len() > extraction_limits().extracted_text_bytes {
        let mut end = extraction_limits().extracted_text_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }

    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Extract readable text from RTF while ignoring formatting controls and
/// non-document destinations such as font tables, metadata, and embedded images.
fn extract_rtf_text(rtf: &str) -> Option<String> {
    #[derive(Clone, Copy)]
    struct GroupState {
        skip: bool,
        unicode_fallback: usize,
    }

    fn skip_fallback(bytes: &[u8], mut index: usize, count: usize) -> usize {
        for _ in 0..count {
            if index >= bytes.len() {
                break;
            }
            if bytes[index] == b'\\' {
                index += 1;
                if index >= bytes.len() {
                    break;
                }
                if bytes[index] == b'\'' {
                    index = (index + 3).min(bytes.len());
                } else if bytes[index].is_ascii_alphabetic() {
                    while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
                        index += 1;
                    }
                    if index < bytes.len() && (bytes[index] == b'-' || bytes[index].is_ascii_digit()) {
                        index += 1;
                        while index < bytes.len() && bytes[index].is_ascii_digit() {
                            index += 1;
                        }
                    }
                    if index < bytes.len() && bytes[index] == b' ' {
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            } else {
                index += 1;
            }
        }
        index
    }

    const SKIPPED_DESTINATIONS: &[&str] = &[
        "fonttbl", "colortbl", "stylesheet", "info", "pict", "object",
        "header", "headerl", "headerr", "footer", "footerl", "footerr",
        "generator", "datastore", "themedata", "xmlnstbl", "listtable",
        "listoverridetable",
    ];

    let bytes = rtf.as_bytes();
    let mut output = String::new();
    let mut state = GroupState { skip: false, unicode_fallback: 1 };
    let mut stack = Vec::new();
    let mut index = 0;

    while index < bytes.len() && output.len() < extraction_limits().extracted_text_bytes {
        match bytes[index] {
            b'{' => {
                stack.push(state);
                index += 1;
            }
            b'}' => {
                if let Some(previous) = stack.pop() {
                    state = previous;
                }
                index += 1;
            }
            b'\\' => {
                index += 1;
                if index >= bytes.len() {
                    break;
                }

                let symbol = bytes[index];
                if symbol == b'\\' || symbol == b'{' || symbol == b'}' {
                    if !state.skip {
                        output.push(symbol as char);
                    }
                    index += 1;
                    continue;
                }
                if symbol == b'\'' && index + 2 < bytes.len() {
                    if !state.skip {
                        if let Ok(value) = u8::from_str_radix(
                            std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or(""),
                            16,
                        ) {
                            output.push(char::from(value));
                        }
                    }
                    index += 3;
                    continue;
                }
                if symbol == b'*' {
                    state.skip = true;
                    index += 1;
                    continue;
                }
                if symbol == b'~' {
                    if !state.skip { output.push(' '); }
                    index += 1;
                    continue;
                }
                if symbol == b'_' {
                    if !state.skip { output.push('-'); }
                    index += 1;
                    continue;
                }
                if symbol == b'-' {
                    index += 1;
                    continue;
                }
                if !symbol.is_ascii_alphabetic() {
                    index += 1;
                    continue;
                }

                let word_start = index;
                while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
                    index += 1;
                }
                let word = std::str::from_utf8(&bytes[word_start..index]).ok()?;
                let number_start = index;
                if index < bytes.len() && bytes[index] == b'-' {
                    index += 1;
                }
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                }
                let number = if index > number_start {
                    std::str::from_utf8(&bytes[number_start..index]).ok()?.parse::<i32>().ok()
                } else {
                    None
                };
                if index < bytes.len() && bytes[index] == b' ' {
                    index += 1;
                }

                if SKIPPED_DESTINATIONS.contains(&word) {
                    state.skip = true;
                } else if word == "uc" {
                    if let Some(value) = number {
                        state.unicode_fallback = value.max(0) as usize;
                    }
                } else if word == "u" {
                    if !state.skip {
                        if let Some(value) = number {
                            let code_unit = value as i16 as u16;
                            if let Some(character) = char::from_u32(code_unit as u32) {
                                output.push(character);
                            }
                        }
                    }
                    index = skip_fallback(bytes, index, state.unicode_fallback);
                } else if word == "bin" {
                    if let Some(length) = number {
                        index = index.saturating_add(length.max(0) as usize).min(bytes.len());
                    }
                } else if !state.skip {
                    match word {
                        "par" | "line" => output.push('\n'),
                        "tab" => output.push('\t'),
                        "emdash" => output.push('—'),
                        "endash" => output.push('–'),
                        "bullet" => output.push('•'),
                        "lquote" => output.push('‘'),
                        "rquote" => output.push('’'),
                        "ldblquote" => output.push('“'),
                        "rdblquote" => output.push('”'),
                        _ => {}
                    }
                }
            }
            _byte if !state.skip => {
                let remaining = std::str::from_utf8(&bytes[index..]).ok()?;
                let character = remaining.chars().next()?;
                output.push(character);
                index += character.len_utf8();
                if output.len() >= extraction_limits().extracted_text_bytes {
                    break;
                }
                continue;
            }
            _ => {
                index += 1;
                continue;
            }
        }
    }

    limit_text(output)
}

/// Extract dialogue from SubRip (.srt) and WebVTT (.vtt) subtitle files,
/// ignoring cue numbers, timestamps, and WebVTT metadata blocks.
fn extract_subtitle_text(content: &str) -> Option<String> {
    let mut output = String::new();
    let mut skip_metadata_block = false;

    for raw_line in content.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            skip_metadata_block = false;
            continue;
        }

        let upper = line.to_ascii_uppercase();
        if upper == "WEBVTT" || upper.starts_with("WEBVTT ") {
            continue;
        }
        if upper == "NOTE" || upper.starts_with("NOTE ")
            || upper == "STYLE" || upper == "REGION"
        {
            skip_metadata_block = true;
            continue;
        }
        if skip_metadata_block || line.contains("-->") {
            continue;
        }
        if line.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }

        // Remove inline WebVTT/HTML cue markup while preserving its text.
        let mut plain = String::with_capacity(line.len());
        let mut in_tag = false;
        for ch in line.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => plain.push(ch),
                _ => {}
            }
        }
        let plain = plain.trim();
        if plain.is_empty() {
            continue;
        }
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(plain);
        if output.len() >= extraction_limits().extracted_text_bytes {
            break;
        }
    }

    limit_text(output)
}

fn extract_xml_text(xml: &str) -> Option<String> {
    let document = roxmltree::Document::parse(xml).ok()?;
    let mut output = String::new();

    for node in document.descendants().filter(|node| node.is_text()) {
        let value = node.text().unwrap_or_default().trim();
        if value.is_empty() {
            continue;
        }
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(value);
        if output.len() >= extraction_limits().extracted_text_bytes {
            break;
        }
    }

    limit_text(output)
}

fn read_archive_xml(path: &Path, entry_name: &str) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;

    if archive.len() > extraction_limits().archive_entries {
        return None;
    }

    let mut total_uncompressed = 0_u64;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).ok()?;
        total_uncompressed = total_uncompressed.checked_add(entry.size())?;
        if total_uncompressed > extraction_limits().archive_expanded_bytes {
            return None;
        }
    }

    let entry = archive.by_name(entry_name).ok()?;
    if entry.size() > extraction_limits().xml_bytes {
        return None;
    }

    let mut xml = String::with_capacity(entry.size() as usize);
    entry
        .take(extraction_limits().xml_bytes + 1)
        .read_to_string(&mut xml)
        .ok()?;
    if xml.len() as u64 > extraction_limits().xml_bytes {
        return None;
    }

    Some(xml)
}

fn extract_office_text(path: &Path, entry_name: &str) -> Option<String> {
    let xml = read_archive_xml(path, entry_name)?;
    extract_xml_text(&xml)
}

/// Extract text from multiple XML parts in presentation and spreadsheet archives.
/// The archive is validated as a whole before any XML part is read.
fn extract_archive_xml_parts<F>(path: &Path, mut matches: F) -> Option<String>
where
    F: FnMut(&str) -> bool,
{
    let file = File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;

    if archive.len() > extraction_limits().archive_entries {
        return None;
    }

    let mut total_uncompressed = 0_u64;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).ok()?;
        total_uncompressed = total_uncompressed.checked_add(entry.size())?;
        if total_uncompressed > extraction_limits().archive_expanded_bytes {
            return None;
        }
    }

    let mut output = String::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).ok()?;
        let name = entry.name().to_string();
        if !matches(&name) || entry.size() > extraction_limits().xml_bytes {
            continue;
        }

        let mut xml = String::with_capacity(entry.size() as usize);
        entry
            .by_ref()
            .take(extraction_limits().xml_bytes + 1)
            .read_to_string(&mut xml)
            .ok()?;
        if xml.len() as u64 > extraction_limits().xml_bytes {
            return None;
        }

        if let Some(part_text) = extract_xml_text(&xml) {
            if !output.is_empty() {
                output.push(' ');
            }
            output.push_str(&part_text);
            if output.len() >= extraction_limits().extracted_text_bytes {
                break;
            }
        }
    }

    limit_text(output)
}

fn extract_powerpoint_text(path: &Path) -> Option<String> {
    extract_archive_xml_parts(path, |name| {
        name.starts_with("ppt/slides/slide") && name.ends_with(".xml")
    })
}

fn extract_spreadsheet_text(path: &Path) -> Option<String> {
    extract_archive_xml_parts(path, |name| {
        name == "xl/sharedStrings.xml"
            || (name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml"))
    })
}

#[derive(Default)]
struct ArchiveBudget {
    entries: usize,
    uncompressed_bytes: u64,
}

impl ArchiveBudget {
    fn consume(&mut self, size: u64) -> Option<()> {
        self.entries = self.entries.checked_add(1)?;
        self.uncompressed_bytes = self.uncompressed_bytes.checked_add(size)?;
        if self.entries > extraction_limits().archive_entries || self.uncompressed_bytes > extraction_limits().archive_expanded_bytes {
            return None;
        }
        Some(())
    }
}

fn append_archive_text(output: &mut String, value: &str) {
    if output.len() >= extraction_limits().extracted_text_bytes {
        return;
    }
    let remaining = extraction_limits().extracted_text_bytes - output.len();
    let mut end = value.len().min(remaining);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    output.push_str(&value[..end]);
}

fn is_plain_text_extension(extension: &str) -> bool {
    matches!(
        extension,
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" |
        "json" | "jsonl" | "xml" | "html" | "htm" | "css" |
        "js" | "jsx" | "ts" | "tsx" | "rs" | "toml" |
        "yaml" | "yml" | "ini" | "conf" | "cfg" | "sql" |
        "py" | "sh" | "bash" | "c" | "h" | "cpp" | "hpp" |
        "java" | "go" | "php" | "rb" | "swift" | "kt" |
        "env" | "rst" | "tex" | "svg" | "xhtml"
    )
}

fn extract_office_archive_bytes(
    bytes: &[u8],
    extension: &str,
    budget: &mut ArchiveBudget,
) -> Option<String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let mut output = String::new();

    for index in 0..archive.len() {
        let mut entry = match archive.by_index(index) {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        if entry.is_dir() {
            continue;
        }
        let size = entry.size();
        budget.consume(size)?;
        let name = entry.name().to_owned();
        let matches = match extension {
            "docx" => name == "word/document.xml",
            "odt" => name == "content.xml",
            "pptx" => name.starts_with("ppt/slides/slide") && name.ends_with(".xml"),
            "xlsx" => name == "xl/sharedStrings.xml"
                || (name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml")),
            _ => false,
        };
        if !matches || size > extraction_limits().xml_bytes {
            continue;
        }

        let mut xml = String::with_capacity(size as usize);
        if entry.by_ref().take(extraction_limits().xml_bytes + 1).read_to_string(&mut xml).is_err()
            || xml.len() as u64 > extraction_limits().xml_bytes
        {
            continue;
        }
        if let Some(text) = extract_xml_text(&xml) {
            if !output.is_empty() {
                output.push(' ');
            }
            append_archive_text(&mut output, &text);
        }
        if output.len() >= extraction_limits().extracted_text_bytes {
            break;
        }
    }

    limit_text(output)
}

/// Searchable extraction from ZIP-family containers. Nested archives are handled
/// iteratively, so there is no nesting-depth limit; total entries, expanded bytes,
/// and returned text remain bounded to protect the indexer from archive bombs.
fn extract_zip_archive_text(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(extraction_limits().archive_bytes + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > extraction_limits().archive_bytes {
        return None;
    }

    let mut pending = vec![(bytes, String::new())];
    let mut budget = ArchiveBudget::default();
    let mut output = String::new();

    while let Some((archive_bytes, archive_name)) = pending.pop() {
        if !archive_name.is_empty() {
            append_archive_text(&mut output, &archive_name);
            append_archive_text(&mut output, " ");
        }

        let mut archive = match zip::ZipArchive::new(Cursor::new(archive_bytes)) {
            Ok(archive) => archive,
            Err(_) if archive_name.is_empty() => return None,
            Err(_) => continue,
        };
        for index in 0..archive.len() {
            let mut entry = match archive.by_index(index) {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            if entry.is_dir() {
                continue;
            }

            let size = entry.size();
            budget.consume(size)?;
            let name = entry.name().to_owned();
            let extension = Path::new(&name)
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();

            let mut data = Vec::with_capacity(size.min(extraction_limits().archive_expanded_bytes) as usize);
            if entry.by_ref().take(size.saturating_add(1)).read_to_end(&mut data).is_err()
                || data.len() as u64 > size
            {
                continue;
            }

            if matches!(extension.as_str(), "zip" | "jar" | "epub" | "cbz" | "apk") {
                pending.push((data, name));
                continue;
            }

            let extracted = match extension.as_str() {
                "docx" | "odt" | "pptx" | "xlsx" => {
                    extract_office_archive_bytes(&data, &extension, &mut budget)
                }
                "pdf" => safe_pdf_extract(|| pdf_extract::extract_text_from_mem(&data)),
                "rtf" => String::from_utf8(data).ok().and_then(|text| extract_rtf_text(&text)),
                "xml" | "svg" | "xhtml" => String::from_utf8(data)
                    .ok()
                    .and_then(|text| extract_xml_text(&text)),
                "html" | "htm" => String::from_utf8(data).ok().and_then(limit_text),
                value if is_plain_text_extension(value) => {
                    String::from_utf8(data).ok().filter(|text| !text.contains('\0')).and_then(limit_text)
                }
                _ => None,
            };

            if let Some(text) = extracted {
                if !output.is_empty() {
                    append_archive_text(&mut output, " ");
                }
                append_archive_text(&mut output, &name);
                append_archive_text(&mut output, " ");
                append_archive_text(&mut output, &text);
            }

            if output.len() >= extraction_limits().extracted_text_bytes {
                break;
            }
        }

        if output.len() >= extraction_limits().extracted_text_bytes {
            break;
        }
    }

    limit_text(output)
}

/// Extract searchable text from supported document formats.
/// Text input and extracted output have independent configurable limits.
/// PDF and archive formats also enforce input, entry-count, and expansion budgets.
pub fn extract_text(path: &Path, size_bytes: u64) -> Option<String> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();

    match extension.as_str() {
        "srt" | "vtt" => {
            if size_bytes > extraction_limits().plain_text_bytes {
                return None;
            }
            let content = read_limited_text_file(path, extraction_limits().plain_text_bytes)?;
            extract_subtitle_text(&content)
        }
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" |
        "json" | "jsonl" | "xml" | "html" | "htm" | "css" |
        "js" | "jsx" | "ts" | "tsx" | "rs" | "toml" |
        "yaml" | "yml" | "ini" | "conf" | "cfg" | "sql" |
        "py" | "sh" | "bash" | "c" | "h" | "cpp" | "hpp" |
        "java" | "go" | "php" | "rb" | "swift" | "kt" |
        "cs" | "ps1" | "psm1" | "psd1" | "bat" | "cmd" |
        "vue" | "svelte" | "gradle" | "properties" | "proto" |
        "graphql" | "json5" | "m" | "mm" | "scala" | "lua" |
        "pl" | "r" | "dart" | "ex" | "exs" | "erl" | "hs" |
        "clj" | "asm" | "s" | "svg" | "xhtml" |
        "env" | "rst" | "tex" => {
            if size_bytes > extraction_limits().plain_text_bytes {
                return None;
            }
            let content = read_limited_text_file(path, extraction_limits().plain_text_bytes)?;
            if content.contains('\0') {
                return None;
            }
            limit_text(content)
        }
        "zip" | "jar" | "epub" | "cbz" | "apk" => {
            if size_bytes > extraction_limits().archive_bytes {
                return None;
            }
            extract_zip_archive_text(path)
        }
        "pdf" => {
            if size_bytes > extraction_limits().pdf_bytes {
                return None;
            }
            let mut bytes = Vec::with_capacity(size_bytes.min(extraction_limits().pdf_bytes) as usize);
            File::open(path).ok()?
                .take(extraction_limits().pdf_bytes.saturating_add(1))
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() as u64 > extraction_limits().pdf_bytes {
                return None;
            }
            safe_pdf_extract(|| pdf_extract::extract_text_from_mem(&bytes))
        }
        "rtf" => {
            if size_bytes > extraction_limits().plain_text_bytes {
                return None;
            }
            let content = read_limited_text_file(path, extraction_limits().plain_text_bytes)?;
            extract_rtf_text(&content)
        }
        "docx" => {
            if size_bytes > extraction_limits().archive_bytes {
                return None;
            }
            extract_office_text(path, "word/document.xml")
        }
        "odt" => {
            if size_bytes > extraction_limits().archive_bytes {
                return None;
            }
            extract_office_text(path, "content.xml")
        }
        "pptx" => {
            if size_bytes > extraction_limits().archive_bytes {
                return None;
            }
            extract_powerpoint_text(path)
        }
        "xlsx" => {
            if size_bytes > extraction_limits().archive_bytes {
                return None;
            }
            extract_spreadsheet_text(path)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn text_reader_enforces_the_limit_even_if_a_file_grows_after_metadata_scan() {
        let path = std::env::temp_dir().join(format!(
            "deep-search-bounded-read-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::write(&path, "x".repeat(1024)).unwrap();
        assert!(read_limited_text_file(&path, 100).is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn configurable_extraction_limits_reject_zero_and_clamp_unsafe_values() {
        assert_eq!(parse_limit(Some("0".to_owned()), 100, 1_000), 1);
        assert_eq!(parse_limit(Some("250".to_owned()), 100, 1_000), 250);
        assert_eq!(parse_limit(Some("999999".to_owned()), 100, 1_000), 1_000);
        assert_eq!(parse_limit(Some("invalid".to_owned()), 100, 1_000), 100);
        assert_eq!(parse_limit(None, 100, 1_000), 100);
    }

    #[test]
    fn pdf_parser_panics_are_contained_and_skipped() {
        let extracted = safe_pdf_extract(|| -> Result<String, ()> {
            panic!("simulated malformed PDF CMap parser panic");
        });
        assert!(extracted.is_none());
    }

    #[test]
    fn extracts_dialogue_from_srt_and_webvtt_subtitles() {
        let srt = "\u{feff}1\r\n00:00:01,000 --> 00:00:03,000\r\nHello <i>world</i>\r\n\r\n2\r\n00:00:04,000 --> 00:00:05,000\r\nمرحبا بالعالم\r\n";
        let text = extract_subtitle_text(srt).unwrap();
        assert!(text.contains("Hello world"));
        assert!(text.contains("مرحبا بالعالم"));
        assert!(!text.contains("00:00:01"));

        let vtt = "WEBVTT\n\nNOTE generated metadata\nnot dialogue\n\n00:00:01.000 --> 00:00:02.000 align:start\n<v Speaker>Searchable subtitle</v>\n";
        let text = extract_subtitle_text(vtt).unwrap();
        assert_eq!(text, "Searchable subtitle");
    }

    #[test]
    fn extracts_text_from_xml_document_nodes() {
        let xml = r#"<document><p>Project roadmap</p><p>Second section</p></document>"#;
        let text = extract_xml_text(xml).unwrap();
        assert!(text.contains("Project roadmap"));
        assert!(text.contains("Second section"));
    }

    #[test]
    fn reads_docx_and_odt_xml_from_archives() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-office-{}-{unique}",
            std::process::id()
        ));

        for (extension, entry_name) in [
            ("docx", "word/document.xml"),
            ("odt", "content.xml"),
        ] {
            let path = base.with_extension(extension);
            let file = File::create(&path).unwrap();
            let mut archive = zip::ZipWriter::new(file);
            archive
                .start_file(entry_name, SimpleFileOptions::default())
                .unwrap();
            archive
                .write_all(b"<document><p>Indexed office document</p></document>")
                .unwrap();
            archive.finish().unwrap();

            let text = extract_office_text(&path, entry_name).unwrap();
            assert!(text.contains("Indexed office document"));
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn searches_nested_zip_archives_without_a_nesting_depth_limit() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
            let cursor = Cursor::new(Vec::new());
            let mut writer = zip::ZipWriter::new(cursor);
            for (name, bytes) in entries {
                writer.start_file(*name, SimpleFileOptions::default()).unwrap();
                writer.write_all(bytes).unwrap();
            }
            writer.finish().unwrap().into_inner()
        }

        let mut nested = make_zip(&[("deep.txt", b"needle from deeply nested archive")]);
        for level in 0..12 {
            let name = format!("level-{level}.zip");
            nested = make_zip(&[(name.as_str(), nested.as_slice())]);
        }
        let outer = make_zip(&[
            ("top-level.txt", b"outer archive searchable text"),
            ("nested-level-12.zip", nested.as_slice()),
        ]);

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "deep-search-nested-archive-{}-{unique}.zip",
            std::process::id()
        ));
        fs::write(&path, &outer).unwrap();

        let text = extract_text(&path, outer.len() as u64).unwrap();
        assert!(text.contains("outer archive searchable text"));
        assert!(text.contains("needle from deeply nested archive"));
        assert!(text.contains("deep.txt"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn malformed_nested_archives_do_not_hide_other_archive_contents() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let cursor = Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        writer.start_file("broken.zip", SimpleFileOptions::default()).unwrap();
        writer.write_all(b"not a zip archive").unwrap();
        writer.start_file("valid.txt", SimpleFileOptions::default()).unwrap();
        writer.write_all(b"valid sibling archive content").unwrap();
        let bytes = writer.finish().unwrap().into_inner();

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "deep-search-broken-nested-archive-{}-{unique}.zip",
            std::process::id()
        ));
        fs::write(&path, &bytes).unwrap();
        let text = extract_text(&path, bytes.len() as u64).unwrap();
        assert!(text.contains("valid sibling archive content"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn extracts_text_from_powerpoint_slides_and_excel_workbooks() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-office-collections-{}-{unique}",
            std::process::id()
        ));

        let cases: [(&str, &[(&str, &str)], &[&str]); 2] = [
            (
                "pptx",
                &[
                    ("ppt/slides/slide1.xml", "<slide><p>First presentation slide</p></slide>"),
                    ("ppt/slides/slide2.xml", "<slide><p>Second presentation slide</p></slide>"),
                ],
                &["First presentation slide", "Second presentation slide"],
            ),
            (
                "xlsx",
                &[
                    ("xl/sharedStrings.xml", "<sst><si><t>Quarterly revenue</t></si></sst>"),
                    ("xl/worksheets/sheet1.xml", "<worksheet><sheetData><row><c t=\"inlineStr\"><is><t>North region</t></is></c></row></sheetData></worksheet>"),
                ],
                &["Quarterly revenue", "North region"],
            ),
        ];

        for (extension, entries, expected_text) in cases {
            let path = base.with_extension(extension);
            let file = File::create(&path).unwrap();
            let mut archive = zip::ZipWriter::new(file);
            for (name, xml) in entries {
                archive
                    .start_file(*name, SimpleFileOptions::default())
                    .unwrap();
                archive.write_all(xml.as_bytes()).unwrap();
            }
            archive.finish().unwrap();

            let size = fs::metadata(&path).unwrap().len();
            let text = extract_text(&path, size).unwrap();
            for expected in expected_text {
                assert!(text.contains(expected), "missing {expected} in {extension}");
            }
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn extracts_rtf_text_and_ignores_formatting_destinations() {
        let rtf = r#"{\rtf1\ansi This is \b bold\b0  text.\par
{\fonttbl{\f0 Arial;}}{\*\generator HiddenGenerator;}
Arabic: \u1605?\u1585?\u1581?\u1576?\u1575?\par
Escaped: \{literal\} and \~ space.}"#;
        let text = extract_rtf_text(rtf).unwrap();

        assert!(text.contains("This is bold text."));
        assert!(text.contains("Arabic: مرحبا"));
        assert!(text.contains("{literal}"));
        assert!(text.contains("HiddenGenerator") == false);
        assert!(text.contains("Arial") == false);
    }

    #[test]
    fn indexes_subtitle_files_as_searchable_content() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "deep-search-subtitle-{}-{unique}.srt",
            std::process::id()
        ));
        fs::write(&path, "1\n00:00:01,000 --> 00:00:02,000\nQuarterly planning meeting\n").unwrap();
        let size = fs::metadata(&path).unwrap().len();
        let text = extract_text(&path, size).unwrap();
        assert!(text.contains("Quarterly planning meeting"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_empty_rtf_output() {
        assert!(extract_rtf_text(r#"{\rtf1{\fonttbl{\f0 Arial;}}}"#).is_none());
    }

    #[test]
    fn rejects_invalid_xml() {
        assert!(extract_xml_text("<document>").is_none());
    }

    #[test]
    fn archive_budget_enforces_entry_and_expanded_byte_limits() {
        let mut budget = ArchiveBudget::default();
        for _ in 0..MAX_ARCHIVE_ENTRIES {
            budget.consume(0).expect("entry within the configured limit");
        }
        assert!(budget.consume(0).is_none());

        let mut byte_budget = ArchiveBudget::default();
        byte_budget.consume(MAX_ARCHIVE_UNCOMPRESSED_SIZE).unwrap();
        assert!(byte_budget.consume(1).is_none());
    }

    #[test]
    fn archive_budget_rejects_integer_overflow() {
        let mut budget = ArchiveBudget {
            entries: 0,
            uncompressed_bytes: u64::MAX,
        };
        assert!(budget.consume(1).is_none());
        assert_eq!(budget.entries, 1);
        assert_eq!(budget.uncompressed_bytes, u64::MAX);
    }

    #[test]
    fn archive_text_append_respects_utf8_boundaries_and_output_cap() {
        let mut output = "x".repeat(MAX_EXTRACTED_TEXT_SIZE - 1);
        append_archive_text(&mut output, "مرحبا");
        assert_eq!(output.len(), MAX_EXTRACTED_TEXT_SIZE - 1);
        assert!(output.is_char_boundary(output.len()));
        assert!(output.ends_with('x'));
    }

    #[test]
    fn limits_extracted_text_without_splitting_utf8() {
        let text = "أ".repeat(MAX_EXTRACTED_TEXT_SIZE / 2 + 10);
        let limited = limit_text(text).unwrap();
        assert!(limited.len() <= MAX_EXTRACTED_TEXT_SIZE);
        assert!(limited.is_char_boundary(limited.len()));
    }
}
