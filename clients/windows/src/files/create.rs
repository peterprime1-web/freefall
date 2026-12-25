//! Building new documents. Each builder returns the whole file as bytes; the
//! caller writes it to a new path, never over an existing one.
use std::io::{Cursor, Write};
use zip::write::SimpleFileOptions;

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Heading(u8, String),
    Text(String),
    Bullet(String),
    Table(Vec<Vec<String>>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sheet {
    pub name: String,
    pub rows: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Slide {
    pub title: String,
    pub bullets: Vec<String>,
}

/// Markdown headings, bullets, tables and paragraphs.
pub fn markdown(source: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut table: Vec<Vec<String>> = Vec::new();
    let mut paragraph = String::new();
    let plain = |s: &str| s.replace("**", "").replace('`', "");
    for line in source.lines().chain([""]) {
        let line = line.trim();
        let row = line.starts_with('|') && line.ends_with('|') && line.len() > 1;
        if !row && !table.is_empty() {
            blocks.push(Block::Table(std::mem::take(&mut table)));
        }
        let heading = line.chars().take_while(|c| *c == '#').count();
        let bullet = line.strip_prefix("- ").or_else(|| line.strip_prefix("* "));
        let special = row || line.is_empty() || bullet.is_some() || (1..=6).contains(&heading);
        if special && !paragraph.is_empty() {
            blocks.push(Block::Text(std::mem::take(&mut paragraph)));
        }
        if row {
            let cells: Vec<String> = line[1..line.len() - 1].split('|').map(|c| plain(c.trim())).collect();
            // The dashes under a table's header are not a row.
            if !cells.iter().all(|c| c.chars().all(|c| "-: ".contains(c))) {
                table.push(cells);
            }
        } else if let Some(item) = bullet {
            blocks.push(Block::Bullet(plain(item)));
        } else if (1..=6).contains(&heading) {
            blocks.push(Block::Heading(heading as u8, plain(line[heading..].trim())));
        } else if !line.is_empty() {
            if !paragraph.is_empty() {
                paragraph.push(' ');
            }
            paragraph.push_str(&plain(line));
        }
    }
    blocks
}

pub fn to_markdown(blocks: &[Block]) -> String {
    let mut out = String::new();
    for block in blocks {
        match block {
            Block::Heading(level, t) => out.push_str(&format!("{} {t}\n\n", "#".repeat(usize::from(*level)))),
            Block::Text(t) => out.push_str(&format!("{t}\n\n")),
            Block::Bullet(t) => out.push_str(&format!("- {t}\n")),
            Block::Table(rows) => {
                for (i, row) in rows.iter().enumerate() {
                    out.push_str(&format!("| {} |\n", row.join(" | ")));
                    if i == 0 {
                        out.push_str(&format!("|{}\n", " --- |".repeat(row.len())));
                    }
                }
                out.push('\n');
            }
        }
    }
    out
}

pub fn to_text(blocks: &[Block]) -> String {
    blocks
        .iter()
        .map(|b| match b {
            Block::Heading(_, t) => format!("{t}\n\n"),
            Block::Text(t) => format!("{t}\n\n"),
            Block::Bullet(t) => format!("- {t}\n"),
            Block::Table(rows) => rows.iter().map(|r| r.join("\t") + "\n").collect(),
        })
        .collect()
}

fn number(cell: &str) -> bool {
    !cell.is_empty()
        && cell.parse::<f64>().is_ok_and(f64::is_finite)
        && cell.chars().all(|c| c.is_ascii_digit() || "-.".contains(c))
        // Keep codes such as 007 as text.
        && !(cell.trim_start_matches('-').starts_with('0') && !cell.contains('.') && cell.trim_start_matches('-').len() > 1)
}

pub fn csv(rows: &[Vec<String>]) -> Vec<u8> {
    let field = |cell: &String| {
        let mut value = cell.clone();
        // A spreadsheet would run these as formulas.
        if value.starts_with(['=', '+', '-', '@', '\t', '\r']) && !number(&value) {
            value.insert(0, '\'');
        }
        if value.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", value.replace('"', "\"\""))
        } else {
            value
        }
    };
    // The byte order mark makes Excel read UTF-8.
    let mut out = String::from("\u{feff}");
    for row in rows {
        out.push_str(&row.iter().map(field).collect::<Vec<_>>().join(","));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

fn escape(s: &str) -> String {
    s.chars()
        // Characters XML cannot hold at all.
        .filter(|c| matches!(c, '\t' | '\n' | '\r') || (*c >= ' ' && !matches!(c, '\u{fffe}' | '\u{ffff}')))
        .map(|c| match c {
            '&' => "&amp;".into(),
            '<' => "&lt;".into(),
            '>' => "&gt;".into(),
            '"' => "&quot;".into(),
            c => c.to_string(),
        })
        .collect()
}

fn package(parts: &[(String, String)]) -> Result<Vec<u8>, String> {
    let fail = |_| "Could not build the document.".to_string();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, body) in parts {
        zip.start_file(name.as_str(), options).map_err(fail)?;
        zip.write_all(body.as_bytes())
            .map_err(|_| "Could not build the document.".to_string())?;
    }
    Ok(zip.finish().map_err(fail)?.into_inner())
}

const HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
const RELS_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const OFFICE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn relationships(items: &[(&str, String)]) -> String {
    let rows: String = items
        .iter()
        .enumerate()
        .map(|(i, (kind, target))| {
            format!(
                r#"<Relationship Id="rId{}" Type="{OFFICE}/{kind}" Target="{target}"/>"#,
                i + 1
            )
        })
        .collect();
    format!(r#"{HEAD}<Relationships xmlns="{RELS_NS}">{rows}</Relationships>"#)
}

fn content_types(overrides: &[(String, &str)]) -> String {
    let rows: String = overrides
        .iter()
        .map(|(name, kind)| {
            format!(r#"<Override PartName="/{name}" ContentType="application/vnd.openxmlformats-officedocument.{kind}+xml"/>"#)
        })
        .collect();
    format!(
        r#"{HEAD}<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/>{rows}</Types>"#
    )
}

pub fn docx(blocks: &[Block]) -> Result<Vec<u8>, String> {
    const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
    let paragraph = |style: &str, text: &str| {
        let style = if style.is_empty() {
            String::new()
        } else {
            format!(r#"<w:pPr><w:pStyle w:val="{style}"/></w:pPr>"#)
        };
        format!(
            r#"<w:p>{style}<w:r><w:t xml:space="preserve">{}</w:t></w:r></w:p>"#,
            escape(text)
        )
    };
    let mut body = String::new();
    for block in blocks {
        match block {
            Block::Heading(level, t) => body.push_str(&paragraph(&format!("Heading{}", level.clamp(&1, &3)), t)),
            Block::Text(t) => body.push_str(&paragraph("", t)),
            Block::Bullet(t) => body.push_str(&paragraph("ListBullet", &format!("• {t}"))),
            Block::Table(rows) => {
                let columns = rows.iter().map(Vec::len).max().unwrap_or(1).max(1);
                let edge = |n: &str| format!(r#"<w:{n} w:val="single" w:sz="4" w:color="808080"/>"#);
                let borders: String = ["top", "left", "bottom", "right", "insideH", "insideV"]
                    .into_iter()
                    .map(edge)
                    .collect();
                body.push_str(&format!(
                    r#"<w:tbl><w:tblPr><w:tblW w:w="5000" w:type="pct"/><w:tblBorders>{borders}</w:tblBorders></w:tblPr><w:tblGrid>{}</w:tblGrid>"#,
                    format!(r#"<w:gridCol w:w="{}"/>"#, 9000 / columns).repeat(columns)
                ));
                for row in rows {
                    body.push_str("<w:tr>");
                    for i in 0..columns {
                        let cell = row.get(i).map_or("", String::as_str);
                        body.push_str(&format!("<w:tc>{}</w:tc>", paragraph("", cell)));
                    }
                    body.push_str("</w:tr>");
                }
                body.push_str("</w:tbl>");
                body.push_str("<w:p/>");
            }
        }
    }
    let style = |id: &str, name: &str, size: u8, bold: bool| {
        let bold = if bold { "<w:b/>" } else { "" };
        format!(
            r#"<w:style w:type="paragraph" w:styleId="{id}"><w:name w:val="{name}"/><w:pPr><w:spacing w:before="160" w:after="80"/></w:pPr><w:rPr>{bold}<w:sz w:val="{size}"/></w:rPr></w:style>"#
        )
    };
    let styles = format!(
        r#"{HEAD}<w:styles xmlns:w="{W}"><w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri"/><w:sz w:val="22"/></w:rPr></w:rPrDefault><w:pPrDefault><w:pPr><w:spacing w:after="120"/></w:pPr></w:pPrDefault></w:docDefaults>{}{}{}<w:style w:type="paragraph" w:styleId="ListBullet"><w:name w:val="List Bullet"/><w:pPr><w:ind w:left="720" w:hanging="360"/></w:pPr></w:style></w:styles>"#,
        style("Heading1", "heading 1", 32, true),
        style("Heading2", "heading 2", 28, true),
        style("Heading3", "heading 3", 24, true),
    );
    package(&[
        (
            "[Content_Types].xml".into(),
            content_types(&[
                ("word/document.xml".into(), "wordprocessingml.document.main"),
                ("word/styles.xml".into(), "wordprocessingml.styles"),
            ]),
        ),
        (
            "_rels/.rels".into(),
            relationships(&[("officeDocument", "word/document.xml".into())]),
        ),
        (
            "word/_rels/document.xml.rels".into(),
            relationships(&[("styles", "styles.xml".into())]),
        ),
        ("word/styles.xml".into(), styles),
        (
            "word/document.xml".into(),
            format!(
                r#"{HEAD}<w:document xmlns:w="{W}"><w:body>{body}<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/></w:sectPr></w:body></w:document>"#
            ),
        ),
    ])
}

fn column(mut n: usize) -> String {
    let mut name = String::new();
    loop {
        name.insert(0, (b'A' + (n % 26) as u8) as char);
        if n < 26 {
            return name;
        }
        n = n / 26 - 1;
    }
}

/// A workbook. Text cells are stored as text, so none runs as a formula.
pub fn xlsx(sheets: &[Sheet]) -> Result<Vec<u8>, String> {
    const S: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    if sheets.is_empty() {
        return Err("The spreadsheet has no sheets.".into());
    }
    let mut parts = Vec::new();
    let mut listed = String::new();
    let mut links = Vec::new();
    let mut overrides = vec![("xl/workbook.xml".to_string(), "spreadsheetml.sheet.main")];
    let mut names: Vec<String> = Vec::new();
    for (i, sheet) in sheets.iter().enumerate() {
        let n = i + 1;
        let mut name: String = sheet
            .name
            .chars()
            .filter(|c| !r"[]:*?/\'".contains(*c))
            .take(28)
            .collect();
        if name.trim().is_empty() || names.contains(&name.to_lowercase()) {
            name = format!("Sheet{n}");
        }
        names.push(name.to_lowercase());
        let mut data = String::new();
        for (r, row) in sheet.rows.iter().enumerate() {
            data.push_str(&format!(r#"<row r="{}">"#, r + 1));
            for (c, cell) in row.iter().enumerate() {
                let at = format!("{}{}", column(c), r + 1);
                if number(cell) {
                    data.push_str(&format!(r#"<c r="{at}"><v>{cell}</v></c>"#));
                } else {
                    data.push_str(&format!(
                        r#"<c r="{at}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
                        escape(cell)
                    ));
                }
            }
            data.push_str("</row>");
        }
        parts.push((
            format!("xl/worksheets/sheet{n}.xml"),
            format!(r#"{HEAD}<worksheet xmlns="{S}"><sheetFormatPr defaultRowHeight="15"/><cols><col min="1" max="26" width="18" customWidth="1"/></cols><sheetData>{data}</sheetData></worksheet>"#),
        ));
        listed.push_str(&format!(
            r#"<sheet name="{}" sheetId="{n}" r:id="rId{n}"/>"#,
            escape(&name)
        ));
        links.push(("worksheet", format!("worksheets/sheet{n}.xml")));
        overrides.push((format!("xl/worksheets/sheet{n}.xml"), "spreadsheetml.worksheet"));
    }
    parts.push((
        "xl/workbook.xml".into(),
        format!(r#"{HEAD}<workbook xmlns="{S}" xmlns:r="{OFFICE}"><sheets>{listed}</sheets></workbook>"#),
    ));
    parts.push(("xl/_rels/workbook.xml.rels".into(), relationships(&links)));
    parts.push((
        "_rels/.rels".into(),
        relationships(&[("officeDocument", "xl/workbook.xml".into())]),
    ));
    parts.insert(0, ("[Content_Types].xml".into(), content_types(&overrides)));
    package(&parts)
}

pub fn pptx(slides: &[Slide]) -> Result<Vec<u8>, String> {
    const NS: &str = r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main""#;
    const TREE: &str = r#"<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>"#;
    if slides.is_empty() {
        return Err("The presentation has no slides.".into());
    }
    let shape = |id: u32, name: &str, y: u64, height: u64, size: u32, lines: &[String]| {
        let text: String = lines
            .iter()
            .map(|l| {
                format!(
                    r#"<a:p><a:r><a:rPr lang="en-US" sz="{size}"/><a:t>{}</a:t></a:r></a:p>"#,
                    escape(l)
                )
            })
            .collect();
        let text = if text.is_empty() { "<a:p/>".into() } else { text };
        format!(
            r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="{name}"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="838200" y="{y}"/><a:ext cx="10515600" cy="{height}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr><p:txBody><a:bodyPr wrap="square"><a:normAutofit/></a:bodyPr><a:lstStyle/>{text}</p:txBody></p:sp>"#
        )
    };
    let color = |n: &str, v: &str| format!(r#"<a:{n}><a:srgbClr val="{v}"/></a:{n}>"#);
    let colors: String = [
        ("dk1", "000000"),
        ("lt1", "FFFFFF"),
        ("dk2", "1F2937"),
        ("lt2", "F3F4F6"),
        ("accent1", "2563EB"),
        ("accent2", "DC2626"),
        ("accent3", "16A34A"),
        ("accent4", "9333EA"),
        ("accent5", "0891B2"),
        ("accent6", "EA580C"),
        ("hlink", "2563EB"),
        ("folHlink", "7C3AED"),
    ]
    .iter()
    .map(|(n, v)| color(n, v))
    .collect();
    let fill = r#"<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>"#.repeat(3);
    let line = r#"<a:ln w="9525"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>"#.repeat(3);
    let effect = "<a:effectStyle><a:effectLst/></a:effectStyle>".repeat(3);
    let font = r#"<a:latin typeface="Calibri"/><a:ea typeface=""/><a:cs typeface=""/>"#;
    let theme = format!(
        r#"{HEAD}<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Primus"><a:themeElements><a:clrScheme name="Primus">{colors}</a:clrScheme><a:fontScheme name="Primus"><a:majorFont>{font}</a:majorFont><a:minorFont>{font}</a:minorFont></a:fontScheme><a:fmtScheme name="Primus"><a:fillStyleLst>{fill}</a:fillStyleLst><a:lnStyleLst>{line}</a:lnStyleLst><a:effectStyleLst>{effect}</a:effectStyleLst><a:bgFillStyleLst>{fill}</a:bgFillStyleLst></a:fmtScheme></a:themeElements></a:theme>"#
    );
    let mut parts = vec![
        ("ppt/theme/theme1.xml".to_string(), theme),
        (
            "ppt/slideMasters/slideMaster1.xml".into(),
            format!(
                r#"{HEAD}<p:sldMaster {NS}><p:cSld><p:spTree>{TREE}</p:spTree></p:cSld><p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/><p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst></p:sldMaster>"#
            ),
        ),
        (
            "ppt/slideMasters/_rels/slideMaster1.xml.rels".into(),
            relationships(&[
                ("slideLayout", "../slideLayouts/slideLayout1.xml".into()),
                ("theme", "../theme/theme1.xml".into()),
            ]),
        ),
        (
            "ppt/slideLayouts/slideLayout1.xml".into(),
            format!(
                r#"{HEAD}<p:sldLayout {NS} type="blank"><p:cSld name="Blank"><p:spTree>{TREE}</p:spTree></p:cSld></p:sldLayout>"#
            ),
        ),
        (
            "ppt/slideLayouts/_rels/slideLayout1.xml.rels".into(),
            relationships(&[("slideMaster", "../slideMasters/slideMaster1.xml".into())]),
        ),
    ];
    let mut overrides = vec![
        ("ppt/presentation.xml".to_string(), "presentationml.presentation.main"),
        ("ppt/theme/theme1.xml".into(), "theme"),
        ("ppt/slideMasters/slideMaster1.xml".into(), "presentationml.slideMaster"),
        ("ppt/slideLayouts/slideLayout1.xml".into(), "presentationml.slideLayout"),
    ];
    let mut links = vec![("slideMaster", "slideMasters/slideMaster1.xml".to_string())];
    let mut ids = String::new();
    for (i, slide) in slides.iter().enumerate() {
        let n = i + 1;
        let bullets: Vec<String> = slide.bullets.iter().map(|b| format!("• {b}")).collect();
        let shapes = shape(2, "Title", 457200, 1143000, 3600, std::slice::from_ref(&slide.title))
            + &shape(3, "Content", 1828800, 4572000, 2000, &bullets);
        parts.push((
            format!("ppt/slides/slide{n}.xml"),
            format!(r#"{HEAD}<p:sld {NS}><p:cSld><p:spTree>{TREE}{shapes}</p:spTree></p:cSld></p:sld>"#),
        ));
        parts.push((
            format!("ppt/slides/_rels/slide{n}.xml.rels"),
            relationships(&[("slideLayout", "../slideLayouts/slideLayout1.xml".into())]),
        ));
        overrides.push((format!("ppt/slides/slide{n}.xml"), "presentationml.slide"));
        links.push(("slide", format!("slides/slide{n}.xml")));
        ids.push_str(&format!(r#"<p:sldId id="{}" r:id="rId{}"/>"#, 255 + n, n + 1));
    }
    links.push(("theme", "theme/theme1.xml".into()));
    parts.push((
        "ppt/presentation.xml".into(),
        format!(r#"{HEAD}<p:presentation {NS}><p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst><p:sldIdLst>{ids}</p:sldIdLst><p:sldSz cx="12192000" cy="6858000"/><p:notesSz cx="6858000" cy="9144000"/></p:presentation>"#),
    ));
    parts.push(("ppt/_rels/presentation.xml.rels".into(), relationships(&links)));
    parts.push((
        "_rels/.rels".into(),
        relationships(&[("officeDocument", "ppt/presentation.xml".into())]),
    ));
    parts.insert(0, ("[Content_Types].xml".into(), content_types(&overrides)));
    package(&parts)
}

/// A character in the PDF's standard Windows Latin encoding.
fn latin(c: char) -> Option<u8> {
    Some(match c {
        ' '..='~' => c as u8,
        '\u{a0}'..='\u{ff}' => c as u32 as u8,
        '€' => 0x80,
        '‘' => 0x91,
        '’' => 0x92,
        '“' => 0x93,
        '”' => 0x94,
        '•' => 0x95,
        '–' => 0x96,
        '—' => 0x97,
        '…' => 0x85,
        _ => return None,
    })
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        while !word.is_empty() {
            let line = lines.last_mut().map(|l| l.chars().count()).unwrap_or(0);
            let take = word.len().min(width);
            if line > 0 && line + 1 + take > width {
                lines.push(String::new());
                continue;
            }
            if let Some(last) = lines.last_mut() {
                if !last.is_empty() {
                    last.push(' ');
                }
                last.extend(word.drain(..take));
            }
        }
    }
    lines
}

/// An A4 report in Helvetica. The flag says that some characters are not in
/// the standard font and were replaced.
pub fn pdf(blocks: &[Block]) -> (Vec<u8>, bool) {
    // (size, bold, indent, text)
    let mut lines: Vec<(u32, bool, u32, String)> = Vec::new();
    let mut add = |size: u32, bold: bool, indent: u32, text: &str| {
        // A generous average glyph width, so lines never cross the margin.
        let width = ((495 - indent) * 100 / (size * 56)) as usize;
        for line in wrap(&text.replace('₦', "NGN "), width.max(10)) {
            lines.push((size, bold, indent, line));
        }
    };
    for block in blocks {
        match block {
            Block::Heading(level, t) => {
                add(11, false, 0, "");
                add(if *level <= 1 { 18 } else { 14 }, true, 0, t);
            }
            Block::Text(t) => {
                add(11, false, 0, t);
                add(6, false, 0, "");
            }
            Block::Bullet(t) => add(11, false, 14, &format!("• {t}")),
            Block::Table(rows) => {
                for (i, row) in rows.iter().enumerate() {
                    add(10, i == 0, 0, &row.join("  |  "));
                }
                add(6, false, 0, "");
            }
        }
    }
    let mut replaced = false;
    let mut pages = vec![Vec::new()];
    let mut y = 792;
    for (size, bold, indent, line) in lines {
        let height = size * 3 / 2;
        if y < 50 + height {
            pages.push(Vec::new());
            y = 792;
        }
        y -= height;
        let mut text = Vec::new();
        for c in line.chars() {
            let byte = latin(c).unwrap_or_else(|| {
                replaced = true;
                b'?'
            });
            if b"()\\".contains(&byte) {
                text.push(b'\\');
            }
            text.push(byte);
        }
        if let Some(page) = pages.last_mut() {
            let font = if bold { "F2" } else { "F1" };
            page.extend(format!("BT /{font} {size} Tf {} {y} Td (", 50 + indent).bytes());
            page.extend(text);
            page.extend(b") Tj ET\n");
        }
    }
    let font = |name: &str| format!("<< /Type /Font /Subtype /Type1 /BaseFont /{name} /Encoding /WinAnsiEncoding >>");
    let kids: Vec<String> = (0..pages.len()).map(|i| format!("{} 0 R", 5 + i * 2)).collect();
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), pages.len()).into_bytes(),
        font("Helvetica").into_bytes(),
        font("Helvetica-Bold").into_bytes(),
    ];
    for (i, content) in pages.iter().enumerate() {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents {} 0 R >>",
                6 + i * 2
            )
            .into_bytes(),
        );
        let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        stream.extend(content);
        stream.extend(b"endstream");
        objects.push(stream);
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).bytes());
        out.extend(object);
        out.extend(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .bytes(),
    );
    (out, replaced)
}

#[cfg(test)]
mod tests {
    use super::super::{access::tests::Temp, docs};
    use super::*;

    fn read(name: &str, bytes: &[u8]) -> String {
        let t = Temp::new();
        let path = t.0.join(name);
        std::fs::write(&path, bytes).expect("write");
        docs::extract(&path)
            .expect("read back")
            .into_iter()
            .map(|s| format!("[{}] {}", s.label, s.text))
            .collect()
    }

    fn sample() -> Vec<Block> {
        markdown("# Report\n\nCosts for R&D <2026> (draft).\n\n- first\n\n| Item | Cost |\n|---|---|\n| Pens | 250 |\n")
    }

    #[test]
    fn markdown_becomes_blocks() {
        assert_eq!(
            sample(),
            [
                Block::Heading(1, "Report".into()),
                Block::Text("Costs for R&D <2026> (draft).".into()),
                Block::Bullet("first".into()),
                Block::Table(vec![
                    vec!["Item".into(), "Cost".into()],
                    vec!["Pens".into(), "250".into()]
                ]),
            ]
        );
    }

    #[test]
    fn documents_read_back_with_their_content() {
        let word = read("a.docx", &docx(&sample()).expect("docx"));
        assert!(word.contains("section \"Report\""), "{word}");
        assert!(word.contains("R&D <2026>") && word.contains("Pens | 250"), "{word}");
        let (bytes, replaced) = pdf(&sample());
        assert!(!replaced);
        let printed = read("a.pdf", &bytes);
        assert!(
            printed.contains("page 1") && printed.contains("Pens") && printed.contains("(draft)"),
            "{printed}"
        );
        assert!(pdf(&[Block::Text("日本".into())]).1);
        let sheet = Sheet {
            name: "Costs".into(),
            rows: vec![vec!["Item".into(), "Cost".into()], vec!["=1+1".into(), "250".into()]],
        };
        let book = read("a.xlsx", &xlsx(&[sheet]).expect("xlsx"));
        assert!(
            book.contains("sheet \"Costs\"") && book.contains("A2==1+1 | B2=250"),
            "{book}"
        );
        let slide = Slide {
            title: "Findings".into(),
            bullets: vec!["a & b".into()],
        };
        let deck = read("a.pptx", &pptx(&[slide]).expect("pptx"));
        assert!(deck.contains("[slide 1] Findings") && deck.contains("a & b"), "{deck}");
    }

    #[test]
    fn csv_cells_cannot_become_formulas() {
        let out = String::from_utf8(csv(&[vec!["=cmd()".into(), "-5".into(), "a,b".into()]])).expect("utf8");
        assert!(out.contains("'=cmd(),-5,\"a,b\""), "{out}");
    }

    /// Writes one of each format for checking with other readers.
    #[test]
    #[ignore]
    fn write_samples() {
        let dir = std::env::var("PRIMUS_SAMPLES").expect("PRIMUS_SAMPLES");
        let write = |n: &str, b: Vec<u8>| std::fs::write(format!("{dir}/{n}"), b).expect("write");
        write("s.docx", docx(&sample()).expect("docx"));
        write("s.pdf", pdf(&sample()).0);
        write(
            "s.xlsx",
            xlsx(&[Sheet {
                name: "Costs".into(),
                rows: vec![vec!["Pens".into(), "250".into()]],
            }])
            .expect("xlsx"),
        );
        write(
            "s.pptx",
            pptx(&[Slide {
                title: "Findings".into(),
                bullets: vec!["a & b".into()],
            }])
            .expect("pptx"),
        );
    }
}
