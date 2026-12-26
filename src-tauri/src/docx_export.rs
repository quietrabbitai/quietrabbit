// items.id=1051: a saved document's text as a Word file.
//
// The text is copied. A narrow reading of the markdown models write turns some
// markers into Word formatting and drops exactly those markers: '#' to '###'
// headings, bullet and numbered lists, **bold**, *italic* and simple pipe tables.
// Everything else stays as typed, code fences included. The only other characters
// dropped are the control characters XML cannot hold (and the CR of a CRLF).
// Each source line is its own paragraph. A list number is kept: a line that does
// not follow on from the one before starts a list of its own at that number.
//
// The package carries no author, application name, time or document property, and
// its entry dates are the zip default (1980-01-01). The vendored writer declares
// parts it does not write, so the content types are set here.

use std::borrow::Cow;
use std::io::Cursor;

use docx_rust::content_type::{ContentTypes, DefaultContentType, OverrideContentType};
use docx_rust::document::{
    GridColumn, Paragraph, Run, Tab, Table, TableCell, TableGrid, TableRow, Text, TextSpace,
};
use docx_rust::formatting::{
    BorderStyle, BottomBorder, CharacterProperty, Indent, InsideHorizonBorder,
    InsideVerticalBorder, LeftBorder, NumberingProperty, OutlineLvl, ParagraphProperty,
    RightBorder, TableBorders, TableCellProperty, TableCellWidth, TableProperty, TableWidthUnit,
    TopBorder,
};
use docx_rust::styles::{Style, StyleType};
use docx_rust::Docx;

const BULLET_LIST: isize = 1;
const DECIMAL_ABSTRACT: isize = 2;
/// Deepest list level; deeper indents are shown at it.
const MAX_LEVEL: usize = 2;
/// The text width of the page, in twentieths of a point.
const PAGE_WIDTH: isize = 9000;

/// The `.docx` bytes of `text`.
pub fn to_docx(text: &str) -> Result<Vec<u8>, String> {
    let mut docx = Docx {
        content_types: content_types(),
        ..Docx::default()
    };
    for (level, size) in [(1u8, 32isize), (2, 28), (3, 24)] {
        docx.styles.push(heading_style(level, size));
    }
    let lines: Vec<String> = text.split('\n').map(clean).collect();
    let mut lists = Lists::default();
    let mut fenced = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].as_str();
        let fence = line.trim_start().starts_with("```");
        if fenced || fence {
            fenced ^= fence;
            lists.end();
            docx.document.push(paragraph(vec![run(line, false, false)]));
            i += 1;
            continue;
        }
        if let Some((rows, used)) = table_at(&lines[i..]) {
            lists.end();
            docx.document.push(table(&rows));
            i += used;
            continue;
        }
        if let Some((level, rest)) = heading(line) {
            lists.end();
            docx.document.push(
                paragraph(inline(rest))
                    .property(ParagraphProperty::default().style_id(format!("Heading{level}"))),
            );
        } else if let Some((level, number, rest)) = list_item(line) {
            let id = lists.id(level, number);
            docx.document.push(
                paragraph(inline(rest)).property(
                    ParagraphProperty::default()
                        .numbering(NumberingProperty::from((id, level as isize))),
                ),
            );
        } else {
            lists.end();
            docx.document.push(paragraph(inline(line)));
        }
        i += 1;
    }
    docx.numbering = Some(lists.numbering()?);
    let out = docx
        .write(Cursor::new(Vec::new()))
        .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// The line without the characters XML 1.0 cannot hold, or a CR.
fn clean(line: &str) -> String {
    line.chars()
        .filter(|&c| c == '\t' || (c >= ' ' && c != '\u{fffe}' && c != '\u{ffff}'))
        .collect()
}

fn content_types() -> ContentTypes<'static> {
    const OFFICE: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml";
    let default = |ext: &'static str, ty: &'static str| DefaultContentType {
        ext: ext.into(),
        ty: ty.into(),
    };
    let part = |part: &'static str, kind: &str| OverrideContentType {
        part: part.into(),
        ty: format!("{OFFICE}.{kind}+xml").into(),
    };
    ContentTypes {
        defaults: vec![
            default(
                "rels",
                "application/vnd.openxmlformats-package.relationships+xml",
            ),
            default("xml", "application/xml"),
        ],
        overrides: vec![
            part("/word/document.xml", "document.main"),
            part("/word/styles.xml", "styles"),
            part("/word/numbering.xml", "numbering"),
        ],
    }
}

fn heading_style(level: u8, half_points: isize) -> Style<'static> {
    Style::new(StyleType::Paragraph, format!("Heading{level}"))
        .name(format!("heading {level}"))
        // The outline level is what makes it a heading to Word's navigation.
        .paragraph(ParagraphProperty {
            outline_lvl: Some(OutlineLvl {
                value: isize::from(level) - 1,
            }),
            ..Default::default()
        })
        .character(CharacterProperty::default().bold(true).size(half_points))
}

/// One run; a tab becomes a Word tab.
fn run(text: &str, bold: bool, italic: bool) -> Run<'static> {
    let mut property = CharacterProperty::default();
    if bold {
        property = property.bold(true);
    }
    if italic {
        property = property.italics(true);
    }
    let mut run = Run::default();
    if bold || italic {
        run = run.property(property);
    }
    for (n, piece) in text.split('\t').enumerate() {
        if n > 0 {
            run = run.push(Tab);
        }
        if !piece.is_empty() {
            run = run.push_text(Text {
                text: Cow::Owned(piece.to_owned()),
                space: Some(TextSpace::Preserve),
            });
        }
    }
    run
}

fn paragraph(runs: Vec<Run<'static>>) -> Paragraph<'static> {
    runs.into_iter()
        .fold(Paragraph::default(), |p, r| p.push(r))
}

/// (level 1..=3, the text) of a heading line.
fn heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.len() - line.trim_start_matches('#').len();
    if !(1..=3).contains(&hashes) {
        return None;
    }
    let rest = line[hashes..].strip_prefix(' ')?;
    Some((hashes as u8, rest))
}

/// (level, the number of a numbered item, the text) of a list line.
fn list_item(line: &str) -> Option<(usize, Option<u32>, &str)> {
    let body = line.trim_start_matches(' ');
    let level = ((line.len() - body.len()) / 2).min(MAX_LEVEL);
    if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|m| body.strip_prefix(m)) {
        return (!rest.trim().is_empty()).then_some((level, None, rest));
    }
    let digits = body.len() - body.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    // "07." and very long numbers would not be shown as typed.
    if digits == 0 || digits > 4 || (digits > 1 && body.starts_with('0')) {
        return None;
    }
    let rest = body[digits..].strip_prefix(". ")?;
    let number = body[..digits].parse().ok()?;
    (!rest.trim().is_empty()).then_some((level, Some(number), rest))
}

/// The numbered lists of one document. Every bullet shares one list; each run of
/// consecutive numbers gets its own, starting at its first number.
#[derive(Default)]
struct Lists {
    /// Per level: (numId, the number that would follow on).
    open: [Option<(isize, u32)>; MAX_LEVEL + 1],
    /// (numId, level, start)
    numbered: Vec<(isize, usize, u32)>,
}

impl Lists {
    fn end(&mut self) {
        self.open = Default::default();
    }

    fn id(&mut self, level: usize, number: Option<u32>) -> isize {
        self.open[level + 1..].fill(None);
        let Some(number) = number else {
            self.open[level] = None;
            return BULLET_LIST;
        };
        let id = match self.open[level] {
            Some((id, next)) if next == number => id,
            _ => {
                let id = BULLET_LIST + 1 + self.numbered.len() as isize;
                self.numbered.push((id, level, number));
                id
            }
        };
        self.open[level] = Some((id, number.saturating_add(1)));
        id
    }

    /// numbering.xml. The vendored writer's numbering types are built from XML.
    fn numbering(&self) -> Result<docx_rust::document::Numbering<'static>, String> {
        use docx_rust::document::{
            AbstractNum, AbstractNumId, Level, LevelOverride, LevelStart, LevelText, Num, NumFmt,
            Numbering, PPr, StartOverride,
        };
        let levels = |bullet: bool| -> Vec<Level<'static>> {
            (0..=MAX_LEVEL)
                .map(|i| Level {
                    i_level: Some(i as isize),
                    start: Some(LevelStart { value: Some(1) }),
                    number_format: Some(NumFmt {
                        value: if bullet { "bullet" } else { "decimal" }.into(),
                    }),
                    level_text: Some(LevelText {
                        value: Some(if bullet {
                            "\u{2022}".into()
                        } else {
                            format!("%{}.", i + 1).into()
                        }),
                    }),
                    p_pr: Some(PPr {
                        indent: Some(Indent {
                            left: Some(720 * (i as isize + 1)),
                            hanging: Some(360),
                            ..Default::default()
                        }),
                    }),
                    ..Default::default()
                })
                .collect()
        };
        let abstract_num = |id: isize, bullet: bool| AbstractNum {
            abstract_num_id: Some(id),
            levels: levels(bullet),
            ..Default::default()
        };
        let num = |id: isize, abstract_id: isize, start: Option<(usize, u32)>| Num {
            num_id: Some(id),
            abstract_num_id: Some(AbstractNumId {
                value: Some(abstract_id),
            }),
            level_overrides: start
                .into_iter()
                .map(|(level, start)| LevelOverride {
                    i_level: Some(level as isize),
                    start_override: Some(StartOverride {
                        value: Some(start as isize),
                    }),
                })
                .collect(),
        };
        let mut numberings = vec![num(BULLET_LIST, BULLET_LIST, None)];
        numberings.extend(
            self.numbered
                .iter()
                .map(|&(id, level, start)| num(id, DECIMAL_ABSTRACT, Some((level, start)))),
        );
        Ok(Numbering {
            abstract_numberings: vec![
                abstract_num(BULLET_LIST, true),
                abstract_num(DECIMAL_ABSTRACT, false),
            ],
            numberings,
        })
    }
}

/// The runs of one line: **bold** and *italic* become formatting.
fn inline(line: &str) -> Vec<Run<'static>> {
    let chars: Vec<char> = line.chars().collect();
    let mut runs = Vec::new();
    let mut plain = String::new();
    let mut code = false;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            code = !code;
        }
        if !code && chars[i] == '*' {
            if let Some((inner, width, next)) = emphasis(&chars, i) {
                if !plain.is_empty() {
                    runs.push(run(&std::mem::take(&mut plain), false, false));
                }
                runs.push(run(&inner, width == 2, width == 1));
                i = next;
                continue;
            }
            // Not a marker: the whole group of stars is text.
            while i < chars.len() && chars[i] == '*' {
                plain.push('*');
                i += 1;
            }
            continue;
        }
        plain.push(chars[i]);
        i += 1;
    }
    if !plain.is_empty() {
        runs.push(run(&plain, false, false));
    }
    runs
}

/// How far a closing marker is looked for, so a line of stars stays linear.
const MAX_SPAN: usize = 2000;

/// (inner text, marker width, index after it) when an emphasis opens at `at`. A
/// marker is one or two stars that do not stand inside a word or a number.
fn emphasis(chars: &[char], at: usize) -> Option<(String, usize, usize)> {
    let stars = |from: usize| chars[from..].iter().take_while(|&&c| c == '*').count();
    let inside_word = |c: Option<&char>| c.is_some_and(|c| c.is_alphanumeric() || *c == '*');
    let width = stars(at);
    if width > 2 || inside_word(at.checked_sub(1).and_then(|i| chars.get(i))) {
        return None;
    }
    let start = at + width;
    if chars.get(start).is_none_or(|c| c.is_whitespace()) {
        return None;
    }
    let mut i = start + 1;
    while i < chars.len() && i - start <= MAX_SPAN {
        if chars[i] == '`' {
            return None;
        }
        if chars[i] != '*' {
            i += 1;
            continue;
        }
        let found = stars(i);
        if found == width && !chars[i - 1].is_whitespace() && !inside_word(chars.get(i + width)) {
            return Some((chars[start..i].iter().collect(), width, i + width));
        }
        i += found;
    }
    None
}

/// The cells of a pipe-table row, when the line is one.
fn cells(line: &str) -> Option<Vec<&str>> {
    let inner = line.trim().strip_prefix('|')?.strip_suffix('|')?;
    // An escaped pipe is beyond this reader: the table stays as typed.
    if inner.contains("\\|") {
        return None;
    }
    Some(inner.split('|').map(str::trim).collect())
}

/// (rows, lines used) when a table starts at the first line: a header row, a
/// dashes row and rows of the same width. A row of another width leaves the whole
/// table as typed.
fn table_at(lines: &[String]) -> Option<(Vec<Vec<&str>>, usize)> {
    let header = cells(lines.first()?)?;
    let dashes = cells(lines.get(1)?)?;
    let is_dash = |c: &&str| c.contains('-') && c.chars().all(|c| c == '-' || c == ':');
    if dashes.len() != header.len() || !dashes.iter().all(is_dash) {
        return None;
    }
    let width = header.len();
    let mut rows = vec![header];
    let mut used = 2;
    while let Some(row) = lines.get(used).filter(|l| l.trim().starts_with('|')) {
        let row = cells(row)?;
        if row.len() != width {
            return None;
        }
        rows.push(row);
        used += 1;
    }
    Some((rows, used))
}

fn table(rows: &[Vec<&str>]) -> Table<'static> {
    let columns = rows[0].len().max(1) as isize;
    let width = PAGE_WIDTH / columns;
    let borders = TableBorders {
        top: Some(TopBorder::default().style(BorderStyle::Single).size(4isize)),
        left: Some(
            LeftBorder::default()
                .style(BorderStyle::Single)
                .size(4isize),
        ),
        bottom: Some(
            BottomBorder::default()
                .style(BorderStyle::Single)
                .size(4isize),
        ),
        right: Some(
            RightBorder::default()
                .style(BorderStyle::Single)
                .size(4isize),
        ),
        inside_horizon: Some(
            InsideHorizonBorder::default()
                .style(BorderStyle::Single)
                .size(4isize),
        ),
        inside_vertical: Some(
            InsideVerticalBorder::default()
                .style(BorderStyle::Single)
                .size(4isize),
        ),
    };
    let mut table = Table::default().property(TableProperty::default().borders(borders));
    table.grids = TableGrid {
        columns: (0..columns).map(|_| GridColumn::from(width)).collect(),
    };
    for row in rows {
        let mut out = TableRow::default();
        for cell in row {
            let mut c = TableCell::paragraph(paragraph(inline(cell)));
            c.property = TableCellProperty::default().wide(TableCellWidth {
                value: Some(width),
                unit: Some(TableWidthUnit::Dxa),
            });
            out = out.push_cell(c);
        }
        table = table.push_row(out);
    }
    table
}

#[cfg(test)]
#[path = "docx_export_tests.rs"]
mod tests;
