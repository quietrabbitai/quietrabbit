// items.id=1051: the .docx holds the document's text.
use super::*;
use docx_rust::document::{BodyContent, Paragraph, ParagraphContent, RunContent, TableCellContent};
use docx_rust::DocxFile;

fn paragraph_text(p: &Paragraph<'_>) -> String {
    let mut out = String::new();
    for c in &p.content {
        if let ParagraphContent::Run(run) = c {
            for r in &run.content {
                match r {
                    RunContent::Text(t) => out.push_str(&t.text),
                    RunContent::Tab(_) => out.push('\t'),
                    _ => panic!("unexpected run content"),
                }
            }
        }
    }
    out
}

struct Read {
    /// One entry per body paragraph; a table is one entry per row, cells joined by '|'.
    lines: Vec<String>,
    /// (paragraph text, style id)
    styles: Vec<(String, String)>,
    /// (paragraph text, numId, level)
    listed: Vec<(String, isize, isize)>,
    bold: Vec<String>,
    italic: Vec<String>,
    /// numId -> start value of each level's override
    starts: std::collections::BTreeMap<isize, isize>,
}

fn read(bytes: &[u8]) -> Read {
    let file = DocxFile::from_reader(std::io::Cursor::new(bytes.to_vec())).expect("opens");
    let docx = file.parse().expect("parses");
    let mut out = Read {
        lines: vec![],
        styles: vec![],
        listed: vec![],
        bold: vec![],
        italic: vec![],
        starts: Default::default(),
    };
    for content in &docx.document.body.content {
        match content {
            BodyContent::Paragraph(p) => {
                let text = paragraph_text(p);
                if let Some(prop) = &p.property {
                    if let Some(style) = &prop.style_id {
                        out.styles.push((text.clone(), style.value.to_string()));
                    }
                    if let Some(n) = &prop.numbering {
                        out.listed.push((
                            text.clone(),
                            n.id.as_ref().unwrap().value,
                            n.level.as_ref().unwrap().value,
                        ));
                    }
                }
                for c in &p.content {
                    if let ParagraphContent::Run(run) = c {
                        let piece: String = run
                            .content
                            .iter()
                            .filter_map(|r| match r {
                                RunContent::Text(t) => Some(t.text.to_string()),
                                _ => None,
                            })
                            .collect();
                        if let Some(prop) = &run.property {
                            if prop.bold.is_some() {
                                out.bold.push(piece.clone());
                            }
                            if prop.italics.is_some() {
                                out.italic.push(piece.clone());
                            }
                        }
                    }
                }
                out.lines.push(text);
            }
            BodyContent::Table(table) => {
                for row in &table.rows {
                    let cells: Vec<String> = row
                        .cells
                        .iter()
                        .map(|cell| match cell {
                            docx_rust::document::TableRowContent::TableCell(c) => c
                                .content
                                .iter()
                                .map(|TableCellContent::Paragraph(p)| paragraph_text(p))
                                .collect(),
                            _ => panic!("unexpected row content"),
                        })
                        .collect();
                    out.lines.push(cells.join("|"));
                }
            }
            _ => {}
        }
    }
    for num in docx.numbering.iter().flat_map(|n| &n.numberings) {
        if let Some(start) = num
            .level_overrides
            .first()
            .and_then(|o| o.start_override.as_ref())
        {
            out.starts.insert(num.num_id.unwrap(), start.value.unwrap());
        }
    }
    out
}

fn lines(text: &str) -> Vec<String> {
    read(&to_docx(text).expect("renders")).lines
}

#[test]
fn plain_text_is_copied_exactly() {
    let text = "Dr Example,\n\nDiagnosis: asthma <mild> & \"stable\" since 2019.\n  Two leading spaces, a\ttab, 5 * 3 = 15, snake_case, [Your Name], a_b_c.\nhttps://example.org/a?x=1&y=2\nemoji \u{1F600} and e\u{301}\n\n";
    assert_eq!(lines(text).join("\n"), text);
}

#[test]
fn a_long_document_is_whole() {
    let text = "A line of an invented medical letter.\n".repeat(6000);
    assert!(text.len() > 200_000);
    assert_eq!(lines(&text).join("\n"), text);
}

#[test]
fn headings_take_heading_styles_and_lose_only_the_marker() {
    let r = read(&to_docx("# One\n## Two\n### Three\n#### Four\n#nospace").unwrap());
    assert_eq!(r.lines, ["One", "Two", "Three", "#### Four", "#nospace"]);
    let styled: Vec<_> = r
        .styles
        .iter()
        .map(|(t, s)| (t.as_str(), s.as_str()))
        .collect();
    assert_eq!(
        styled,
        [
            ("One", "Heading1"),
            ("Two", "Heading2"),
            ("Three", "Heading3")
        ]
    );
}

#[test]
fn bold_and_italic_are_formatting_and_other_stars_stay() {
    let r = read(
        &to_docx(
            "A **bold** and *slanted* word. 2 * 3 * 4, 2*3*4, ** spaced **, ***x***, `**code**`",
        )
        .unwrap(),
    );
    assert_eq!(
        r.lines,
        ["A bold and slanted word. 2 * 3 * 4, 2*3*4, ** spaced **, ***x***, `**code**`"]
    );
    assert_eq!(r.bold, ["bold"]);
    assert_eq!(r.italic, ["slanted"]);
}

#[test]
fn lists_keep_their_numbers() {
    let r = read(&to_docx("- a\n  - b\n\n3. c\n4. d\n\ntext\n\n1. e\n1. f\n7) g").unwrap());
    assert_eq!(
        r.lines,
        ["a", "b", "", "c", "d", "", "text", "", "e", "f", "7) g"]
    );
    let shown: Vec<(&str, isize)> = r.listed.iter().map(|(t, _, l)| (t.as_str(), *l)).collect();
    assert_eq!(
        shown,
        [("a", 0), ("b", 1), ("c", 0), ("d", 0), ("e", 0), ("f", 0)]
    );
    let id = |text: &str| r.listed.iter().find(|x| x.0 == text).unwrap().1;
    assert_eq!(r.starts.get(&id("c")), Some(&3));
    assert_eq!(id("c"), id("d"));
    // A number that does not follow on starts a list of its own, so it is kept.
    assert_ne!(id("e"), id("f"));
    assert_eq!(r.starts.get(&id("e")), Some(&1));
    assert_eq!(r.starts.get(&id("f")), Some(&1));
}

#[test]
fn a_table_is_a_table_and_a_bad_one_stays_as_typed() {
    let r = read(&to_docx("| Item | Cost |\n|---|:--:|\n| Pen | 2 |\nafter").unwrap());
    assert_eq!(r.lines, ["Item|Cost", "Pen|2", "after"]);
    let bad = "| a | b |\n|---|---|\n| only one |";
    assert_eq!(lines(bad).join("\n"), bad);
}

#[test]
fn code_fences_are_left_as_typed() {
    let text = "```\n# not a heading\n- not a list\n**x**\n```";
    assert_eq!(lines(text).join("\n"), text);
}

#[test]
fn control_characters_are_dropped_and_the_file_still_opens() {
    assert_eq!(
        lines("a\u{0}b\u{8}c\u{b}d\u{1f}e\r\nf\u{fffe}"),
        ["abcde", "f"]
    );
}

#[test]
fn the_package_carries_no_properties_and_declares_only_what_it_holds() {
    let bytes = to_docx("1. x").unwrap();
    for part in [b"docProps".as_slice(), b"fontTable"] {
        assert!(!bytes.windows(part.len()).any(|w| w == part));
    }
    // DOS date 1980-01-01 in the first local file header.
    assert_eq!(&bytes[10..14], &[0, 0, 0x21, 0]);
    let file = DocxFile::from_reader(std::io::Cursor::new(bytes)).unwrap();
    let docx = file.parse().unwrap();
    let mut parts: Vec<_> = docx
        .content_types
        .overrides
        .iter()
        .map(|o| o.part.to_string())
        .collect();
    parts.sort();
    assert_eq!(
        parts,
        [
            "/word/document.xml",
            "/word/numbering.xml",
            "/word/styles.xml"
        ]
    );
}
