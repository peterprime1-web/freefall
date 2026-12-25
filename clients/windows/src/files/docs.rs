//! Reading documents as labelled sections, so answers can say which page,
//! slide or sheet they came from.
use super::access::secret;
use std::{
    fs,
    io::{Cursor, Read},
    path::Path,
};

const MAX_FILE: u64 = 25 * 1024 * 1024;
/// The most one part of an Office file may expand to.
const MAX_PART: u64 = 20 * 1024 * 1024;
const LINES_PER_SECTION: usize = 40;
/// The most text taken from one document.
const MAX_TEXT: usize = 4 * 1024 * 1024;
const TOO_MUCH: &str = "The document holds too much text to read safely.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub label: String,
    pub text: String,
}

const PLAIN: &[&str] = &[
    "txt", "md", "markdown", "csv", "tsv", "json", "xml", "html", "css", "js", "ts", "jsx", "tsx", "py", "rs", "java",
    "c", "cpp", "h", "cs", "go", "php", "rb", "sql", "toml", "yaml", "yml", "ini", "log", "tex", "kt", "swift",
];

const PICTURES: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif", "tif", "tiff"];

pub fn picture(path: &Path) -> bool {
    PICTURES.contains(&super::search::extension(path).as_str())
}

/// Pictures count only on Windows, which can recognise the text in them.
pub fn supported(path: &Path) -> bool {
    let ext = super::search::extension(path);
    !secret(path)
        && (PLAIN.contains(&ext.as_str())
            || ["pdf", "docx", "pptx", "xlsx"].contains(&ext.as_str())
            || (cfg!(windows) && picture(path)))
}

/// Text recognised in a picture, or in each page of a scanned PDF.
#[cfg(windows)]
fn recognise(path: &Path) -> Result<Vec<Section>, String> {
    let (pages, what) = if picture(path) {
        (vec![crate::win::ocr::image(path)?], "picture")
    } else {
        (crate::win::ocr::pdf(path)?, "page")
    };
    Ok(pages
        .into_iter()
        .enumerate()
        .map(|(i, text)| Section {
            label: format!("{what} {} (text recognition)", i + 1),
            text,
        })
        .collect())
}

#[cfg(not(windows))]
fn recognise(_: &Path) -> Result<Vec<Section>, String> {
    Ok(Vec::new())
}

/// The text a file holds as text; pictures and scans give none. Content
/// search uses this, as recognising every file would be far too slow.
pub fn extract(path: &Path) -> Result<Vec<Section>, String> {
    read_sections(path, false)
}

/// Like [`extract`], but also recognises pictures and scanned PDFs.
pub fn extract_with_ocr(path: &Path) -> Result<Vec<Section>, String> {
    read_sections(path, true)
}

fn read_sections(path: &Path, ocr: bool) -> Result<Vec<Section>, String> {
    if secret(path) {
        return Err("Primus does not read files that hold passwords or keys.".into());
    }
    if !supported(path) {
        return Err("Primus cannot read this type of file yet.".into());
    }
    let size = fs::metadata(path).map_err(|_| "The file could not be opened.")?.len();
    if size > MAX_FILE {
        return Err("The file is larger than 25 MB.".into());
    }
    let bytes = fs::read(path).map_err(|_| "The file could not be read.")?;
    let mut sections = match super::search::extension(path).as_str() {
        _ if picture(path) => Vec::new(),
        "pdf" => pdf(&bytes)?,
        "docx" => docx(&bytes)?,
        "pptx" => pptx(&bytes)?,
        "xlsx" => xlsx(&bytes)?,
        _ => plain(&text(&bytes)),
    };
    if ocr
        && (picture(path) || super::search::extension(path) == "pdf")
        && sections.iter().all(|s| s.text.trim().is_empty())
    {
        sections = recognise(path)?;
    }
    let mut total = 0;
    for section in &sections {
        total += section.text.len();
        if total > MAX_TEXT {
            return Err(TOO_MUCH.into());
        }
    }
    let sections: Vec<Section> = sections
        .into_iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| Section {
            text: redact(&s.text),
            label: s.label,
        })
        .collect();
    if sections.is_empty() {
        return Err("No readable text was found in it.".into());
    }
    Ok(sections)
}

/// Takes out keys and passwords written inside ordinary documents, so they
/// are not sent to the model.
fn redact(text: &str) -> String {
    const PREFIXES: &[&str] = &["AIza", "AKIA", "ghp_", "gho_", "github_pat_", "sk-", "xoxb-", "xoxp-"];
    const REMOVED: &str = "[removed: looks like a key or password]";
    let mut in_key = false;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
            in_key = true;
            out.push(REMOVED.to_string());
        }
        if in_key {
            in_key = !(line.contains("-----END") && line.contains("PRIVATE KEY"));
            continue;
        }
        let lower = line.to_ascii_lowercase();
        let labelled = [
            "password",
            "passwd",
            "api_key",
            "apikey",
            "api key",
            "client_secret",
            "secret_key",
        ]
        .iter()
        .find_map(|word| lower.find(word).map(|at| at + word.len()))
        .filter(|after| {
            lower[*after..]
                .trim_start_matches(['"', '\'', ' '])
                .starts_with([':', '='])
        });
        if let Some(after) = labelled {
            out.push(format!("{} {REMOVED}", &line[..after]));
            continue;
        }
        let mut clean = line.to_string();
        for word in line.split(|c: char| !(c.is_ascii_alphanumeric() || "-_".contains(c))) {
            if word.len() >= 20 && PREFIXES.iter().any(|p| word.starts_with(p)) {
                clean = clean.replace(word, REMOVED);
            }
        }
        out.push(clean);
    }
    out.join("\n")
}

fn text(bytes: &[u8]) -> String {
    // UTF-16 with a byte order mark, as Windows Notepad can save.
    if let [0xFF, 0xFE, rest @ ..] = bytes {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes)
        .trim_start_matches('\u{feff}')
        .to_string()
}

fn plain(text: &str) -> Vec<Section> {
    let lines: Vec<&str> = text.lines().collect();
    lines
        .chunks(LINES_PER_SECTION)
        .enumerate()
        .map(|(i, chunk)| Section {
            label: format!(
                "lines {}-{}",
                i * LINES_PER_SECTION + 1,
                i * LINES_PER_SECTION + chunk.len()
            ),
            text: chunk.join("\n"),
        })
        .collect()
}

fn pdf(bytes: &[u8]) -> Result<Vec<Section>, String> {
    // The PDF reader can panic on damaged files.
    let pages = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem_by_pages(bytes))
        .map_err(|_| "This PDF could not be read.")?
        .map_err(|_| "This PDF could not be read. It may be encrypted or damaged.")?;
    Ok(pages
        .into_iter()
        .enumerate()
        .map(|(i, text)| Section {
            label: format!("page {}", i + 1),
            text,
        })
        .collect())
}

type Zip<'a> = zip::ZipArchive<Cursor<&'a [u8]>>;

fn archive(bytes: &[u8]) -> Result<Zip<'_>, String> {
    zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| "This Office file is damaged or protected.".into())
}

fn part(zip: &mut Zip<'_>, name: &str) -> Option<String> {
    let file = zip.by_name(name).ok()?;
    let mut out = String::new();
    file.take(MAX_PART).read_to_string(&mut out).ok()?;
    Some(out)
}

/// One piece of XML: enough for the Office formats, which are machine-written.
enum Token<'a> {
    /// Name, attributes and whether it closes itself.
    Open(&'a str, &'a str, bool),
    Close(&'a str),
    Text(&'a str),
}

fn tokens(xml: &str) -> impl Iterator<Item = Token<'_>> {
    let mut rest = xml;
    std::iter::from_fn(move || {
        loop {
            if rest.is_empty() {
                return None;
            }
            if let Some(after) = rest.strip_prefix('<') {
                let end = after.find('>')?;
                let tag = &after[..end];
                rest = &after[end + 1..];
                if tag.starts_with(['?', '!']) {
                    continue;
                }
                if let Some(name) = tag.strip_prefix('/') {
                    return Some(Token::Close(name.trim()));
                }
                let (body, empty) = match tag.strip_suffix('/') {
                    Some(body) => (body, true),
                    None => (tag, false),
                };
                let (name, attributes) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
                return Some(Token::Open(name, attributes, empty));
            }
            let end = rest.find('<').unwrap_or(rest.len());
            let text = &rest[..end];
            rest = &rest[end..];
            return Some(Token::Text(text));
        }
    })
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest.find(';').filter(|end| *end <= 10).and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                n => n
                    .strip_prefix("#x")
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| n.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = attributes;
    while let Some((key, after)) = rest.split_once("=\"") {
        let (value, tail) = after.split_once('"')?;
        if key.trim() == name {
            return Some(value);
        }
        rest = tail;
    }
    None
}

fn docx(bytes: &[u8]) -> Result<Vec<Section>, String> {
    let xml = part(&mut archive(bytes)?, "word/document.xml").ok_or("This is not a Word document.")?;
    let mut sections = vec![Section {
        label: "start".into(),
        text: String::new(),
    }];
    let (mut paragraph, mut heading, mut in_text, mut in_cell) = (String::new(), false, false, false);
    for token in tokens(&xml) {
        match token {
            Token::Open("w:t", _, empty) => in_text = !empty,
            Token::Close("w:t") => in_text = false,
            Token::Text(t) if in_text => paragraph.push_str(&unescape(t)),
            Token::Open("w:tab", _, _) => paragraph.push(' '),
            Token::Open("w:br", _, _) => paragraph.push('\n'),
            Token::Open("w:pStyle", a, _) => {
                heading = attribute(a, "w:val").is_some_and(|v| v.starts_with("Heading") || v == "Title");
            }
            Token::Open("w:tc", _, _) => in_cell = true,
            Token::Close("w:tc") => {
                in_cell = false;
                paragraph.push_str(" | ");
            }
            Token::Close("w:p") if !in_cell => {
                if heading && !paragraph.trim().is_empty() {
                    sections.push(Section {
                        label: format!("section \"{}\"", paragraph.trim()),
                        text: String::new(),
                    });
                }
                if let Some(section) = sections.last_mut() {
                    section.text.push_str(&paragraph);
                    section.text.push('\n');
                }
                paragraph.clear();
                heading = false;
            }
            Token::Close("w:tr") => paragraph.push('\n'),
            Token::Close("w:tbl") => {
                if let Some(section) = sections.last_mut() {
                    section.text.push_str(&paragraph);
                }
                paragraph.clear();
            }
            _ => {}
        }
    }
    Ok(sections)
}

fn pptx(bytes: &[u8]) -> Result<Vec<Section>, String> {
    let mut zip = archive(bytes)?;
    let mut sections = Vec::new();
    for n in 1..=500 {
        let Some(xml) = part(&mut zip, &format!("ppt/slides/slide{n}.xml")) else {
            break;
        };
        let (mut text, mut in_text) = (String::new(), false);
        for token in tokens(&xml) {
            match token {
                Token::Open("a:t", _, empty) => in_text = !empty,
                Token::Close("a:t") => in_text = false,
                Token::Text(t) if in_text => text.push_str(&unescape(t)),
                Token::Close("a:p") => text.push('\n'),
                _ => {}
            }
        }
        sections.push(Section {
            label: format!("slide {n}"),
            text,
        });
        if sections.iter().map(|s| s.text.len()).sum::<usize>() > MAX_TEXT {
            return Err(TOO_MUCH.into());
        }
    }
    Ok(sections)
}

fn xlsx(bytes: &[u8]) -> Result<Vec<Section>, String> {
    let mut zip = archive(bytes)?;
    let mut shared = Vec::new();
    if let Some(xml) = part(&mut zip, "xl/sharedStrings.xml") {
        let (mut current, mut in_text) = (String::new(), false);
        for token in tokens(&xml) {
            match token {
                Token::Open("t", _, empty) => in_text = !empty,
                Token::Close("t") => in_text = false,
                Token::Text(t) if in_text => current.push_str(&unescape(t)),
                Token::Close("si") => shared.push(std::mem::take(&mut current)),
                _ => {}
            }
        }
    }
    let workbook = part(&mut zip, "xl/workbook.xml").ok_or("This is not a spreadsheet.")?;
    let names: Vec<String> = tokens(&workbook)
        .filter_map(|t| match t {
            Token::Open("sheet", a, _) => attribute(a, "name").map(unescape),
            _ => None,
        })
        .collect();
    let mut sections = Vec::new();
    // A shared string can be referenced by any number of cells.
    let mut total = 0;
    for (i, name) in names.iter().enumerate() {
        let Some(xml) = part(&mut zip, &format!("xl/worksheets/sheet{}.xml", i + 1)) else {
            continue;
        };
        let mut rows = Vec::new();
        let (mut row, mut cell, mut kind, mut in_value) = (Vec::new(), String::new(), "", false);
        for token in tokens(&xml) {
            match token {
                Token::Open("c", a, empty) => {
                    kind = attribute(a, "t").unwrap_or("");
                    let reference = attribute(a, "r").unwrap_or("");
                    cell = format!("{reference}=");
                    if empty {
                        cell.clear();
                    }
                }
                Token::Open("v" | "t", _, empty) => in_value = !empty,
                Token::Close("v" | "t") => in_value = false,
                Token::Text(t) if in_value => match (kind, t.parse::<usize>()) {
                    ("s", Ok(n)) => {
                        let value = shared.get(n).map_or("", String::as_str);
                        total += value.len();
                        if total > MAX_TEXT {
                            return Err(TOO_MUCH.into());
                        }
                        cell.push_str(value);
                    }
                    _ => cell.push_str(&unescape(t)),
                },
                Token::Close("c") => {
                    if !cell.ends_with('=') {
                        row.push(std::mem::take(&mut cell));
                    }
                }
                Token::Close("row") => {
                    if !row.is_empty() {
                        rows.push(std::mem::take(&mut row).join(" | "));
                    }
                }
                _ => {}
            }
        }
        for (part_no, chunk) in rows.chunks(LINES_PER_SECTION).enumerate() {
            sections.push(Section {
                label: format!("sheet \"{name}\" part {}", part_no + 1),
                text: chunk.join("\n"),
            });
        }
    }
    Ok(sections)
}

/// The parts of the documents that answer `question`, within `budget`
/// characters. Each is headed with its file and place. The flag says whether
/// anything was left out.
pub fn relevant(documents: &[(String, Vec<Section>)], question: &str, budget: usize) -> (String, bool) {
    let words: Vec<String> = question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 3)
        .map(String::from)
        .collect();
    let mut blocks = Vec::new();
    for (d, (name, sections)) in documents.iter().enumerate() {
        for (s, section) in sections.iter().enumerate() {
            let lower = section.text.to_lowercase();
            let score: usize = words.iter().map(|w| lower.matches(w.as_str()).count().min(5)).sum();
            // Every document's opening goes in first: titles and dates.
            let rank = if s == 0 { usize::MAX } else { score };
            let block = format!("[{name} | {}]\n{}\n\n", section.label, section.text.trim());
            blocks.push((rank, s, d, block));
        }
    }
    blocks.sort_by_key(|b| (std::cmp::Reverse(b.0), b.1, b.2));
    let mut used = 0;
    let mut left_out = false;
    let mut chosen = Vec::new();
    for (_, s, d, mut block) in blocks {
        let room = budget.saturating_sub(used);
        let length = block.chars().count();
        if length > room {
            left_out = true;
            if room < 500 {
                continue;
            }
            block = block.chars().take(room).collect();
        }
        used += block.chars().count();
        chosen.push((d, s, block));
    }
    chosen.sort_by_key(|c| (c.0, c.1));
    (chosen.into_iter().map(|c| c.2).collect(), left_out)
}

#[cfg(test)]
mod tests {
    use super::super::access::tests::Temp;
    use super::*;

    #[test]
    fn text_is_labelled_by_line_and_secrets_are_not_read() {
        let t = Temp::new();
        let long: String = (1..=90).map(|n| format!("line {n}\n")).collect();
        let sections = extract(&t.file("a.txt", &long)).expect("read");
        assert_eq!(sections.len(), 3);
        assert_eq!(sections[2].label, "lines 81-90");
        assert!(extract(&t.file(".env", "KEY=1")).is_err());
        assert!(extract(&t.file("empty.txt", "  ")).is_err());
        assert!(extract(&t.file("damaged.pdf", "%PDF-1.4 nonsense")).is_err());
        assert!(extract(&t.file("damaged.docx", "no")).is_err());
    }

    #[test]
    fn keys_inside_documents_are_removed() {
        let t = Temp::new();
        let body = "notes\nPassword: hunter22\nkey AIzaSyA1234567890abcdefghij ok\n-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----\nend";
        let read = extract(&t.file("n.txt", body)).expect("read")[0].text.clone();
        for gone in ["hunter22", "AIzaSy", "MIIB"] {
            assert!(!read.contains(gone), "{read}");
        }
        assert!(
            read.contains("notes") && read.contains("ok") && read.ends_with("end"),
            "{read}"
        );
    }

    #[test]
    fn only_relevant_sections_fit_the_budget() {
        let section = |label: &str, text: String| Section {
            label: label.into(),
            text,
        };
        let docs = vec![(
            "report.pdf".to_string(),
            vec![
                section("page 1", "title".into()),
                section("page 2", "filler ".repeat(200)),
                section("page 3", "the deadline is Friday".into()),
            ],
        )];
        let (context, left_out) = relevant(&docs, "when is the deadline", 200);
        assert!(left_out);
        assert!(context.contains("[report.pdf | page 3]") && context.contains("[report.pdf | page 1]"));
        assert!(!context.contains("filler"));
    }
}
