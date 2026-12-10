//! A README catalogue's row counts, held to the objects its rows link to.
//!
//! A README that lists a lake's tables often states each one's size beside a link to
//! its readable copy. That figure is the first number a stranger meets about the data,
//! and nothing reads it back against the bytes. This module reads every Markdown table
//! whose header has a `rows` column, ties each body row to the `.parquet` it links, and
//! holds the stated figure to the counted rows at the precision it is written to:
//!
//! - a figure written in full (`10,415`, `207099`) must equal the count exactly;
//! - a figure written with a magnitude suffix (`3.38M`, `1.2K`, `4B`) must equal the
//!   count rounded half-up to the decimal places the figure itself carries.
//!
//! So `3.38M`, `3.4M` and `3M` are each right for 3,377,398 rows, and `3.36M` is wrong.
//! A figure in neither form cannot be read, which is a finding rather than a skip.
//!
//! [`rewrite`] puts the counted figure in place of a stale one, in the form the old one
//! was written, and leaves every other byte of the README as it was.

/// The header cell that marks a catalogue table, compared case-insensitively.
const ROWS_COLUMN: &str = "rows";

/// One body row of a catalogue table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    /// The 0-based index of its line in the README.
    pub line: usize,
    /// The `rows` cell as written, trimmed.
    pub stated: String,
    /// Which cell of the row that is.
    pub cell: usize,
    /// The first `.parquet` link in the row, as written.
    pub link: String,
}

/// Split a cell row on the pipes that delimit cells, leaving an escaped `\|` inside its
/// cell. A backslash is taken together with the character after it, so `\\|` is a
/// literal backslash and then a delimiter.
fn split_cells(text: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                current.push(c);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            '|' => cells.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    cells.push(current);
    cells
}

/// The raw cells of a pipe-table row, or none when the line is not one. A row must open
/// and close with a delimiter: refusing a row this cannot frame is the safe direction.
fn table_cells(line: &str) -> Option<Vec<String>> {
    let stripped = line.trim();
    if !stripped.starts_with('|') || stripped.len() < 2 {
        return None;
    }
    let cells = split_cells(stripped);
    if cells.len() < 2 || !cells[0].is_empty() || !cells[cells.len() - 1].is_empty() {
        return None;
    }
    Some(cells[1..cells.len() - 1].to_vec())
}

/// Whether `cell` is a delimiter row's cell: `---`, `:--`, `--:` or `:-:`.
fn is_delimiter(cell: &str) -> bool {
    let c = cell.trim();
    let inner = c.strip_prefix(':').unwrap_or(c);
    let inner = inner.strip_suffix(':').unwrap_or(inner);
    !inner.is_empty() && inner.bytes().all(|b| b == b'-')
}

/// The first Markdown link target ending `.parquet` in `cell`: `[text](<target>)`, the
/// target holding no space or `)`.
fn parquet_link(cell: &str) -> Option<String> {
    let mut rest = cell;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let close = after.find(']')?;
        let tail = &after[close + 1..];
        if let Some(target) = tail.strip_prefix('(')
            && let Some(end) = target.find(|c: char| c == ')' || c.is_whitespace())
            && target[end..].starts_with(')')
            && target[..end].ends_with(".parquet")
        {
            return Some(target[..end].to_string());
        }
        rest = after;
    }
    None
}

/// Every body row of every table in `text` with a `rows` column, or the reason the
/// catalogue cannot be read: no such table at all (a catalogue that cannot be found must
/// not read as a pass), a row whose cell count differs from its header's, or a row
/// linking no `.parquet`.
pub(crate) fn parse(text: &str) -> Result<Vec<Row>, String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut rows = Vec::new();
    let mut tables = 0;
    for (index, line) in lines.iter().enumerate() {
        let Some(header) = table_cells(line) else {
            continue;
        };
        let Some(delimiter) = lines.get(index + 1).and_then(|l| table_cells(l)) else {
            continue;
        };
        if delimiter.len() != header.len() || !delimiter.iter().all(|c| is_delimiter(c)) {
            continue;
        }
        let Some(cell) = header
            .iter()
            .position(|c| c.trim().eq_ignore_ascii_case(ROWS_COLUMN))
        else {
            continue;
        };
        tables += 1;
        for (body, text) in lines.iter().enumerate().skip(index + 2) {
            let Some(cells) = table_cells(text) else {
                break;
            };
            if cells.len() != header.len() {
                return Err(format!(
                    "line {} of the catalogue has {} cell(s) against a header of {}",
                    body + 1,
                    cells.len(),
                    header.len()
                ));
            }
            let link = cells.iter().find_map(|c| parquet_link(c)).ok_or_else(|| {
                format!(
                    "line {} of the catalogue links to no readable copy (a `.parquet`), so \
                     there is nothing to measure its row count against",
                    body + 1
                )
            })?;
            rows.push(Row {
                line: body,
                stated: cells[cell].trim().to_string(),
                cell,
                link,
            });
        }
    }
    if tables == 0 {
        return Err(format!(
            "no table with a `{ROWS_COLUMN}` column: the catalogue is missing or no longer \
             states row counts, and either way nothing would be checked"
        ));
    }
    Ok(rows)
}

/// `n` with a comma between each group of three digits.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Whether `like` is a figure written in full: digits, or digits grouped by commas in
/// threes (`2,125`, `207099`).
fn is_exact(like: &str) -> bool {
    let groups: Vec<&str> = like.split(',').collect();
    let digits = |g: &str| !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit());
    match groups.as_slice() {
        [one] => digits(one),
        [first, rest @ ..] => {
            digits(first) && first.len() <= 3 && rest.iter().all(|g| digits(g) && g.len() == 3)
        }
        [] => false,
    }
}

/// `count` written in the form and at the precision of the figure `like`, or `None` for a
/// figure in neither form this rule reads.
pub(crate) fn render(count: u64, like: &str) -> Option<String> {
    if is_exact(like) {
        return Some(if like.contains(',') {
            grouped(count)
        } else {
            count.to_string()
        });
    }
    // The last character, split on a character boundary: a figure may end in any.
    let suffix = like.chars().last()?;
    let number = &like[..like.len() - suffix.len_utf8()];
    let scale: u128 = match suffix {
        'K' => 1_000,
        'M' => 1_000_000,
        'B' => 1_000_000_000,
        _ => return None,
    };
    let (whole, places) = match number.split_once('.') {
        Some((w, f)) => (w, f),
        None => (number, ""),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() || !digits(whole) || !digits(places) || number.ends_with('.') {
        return None;
    }
    let places = u32::try_from(places.len()).ok().filter(|p| *p <= 18)?;
    let unit = 10u128.pow(places);
    // count / scale, rounded half-up to `places` decimals, as a whole number of units.
    let scaled = u128::from(count) * unit;
    let mut q = scaled / scale;
    if (scaled % scale) * 2 >= scale {
        q += 1;
    }
    Some(if places == 0 {
        format!("{q}{suffix}")
    } else {
        format!(
            "{}.{:0width$}{suffix}",
            q / unit,
            q % unit,
            width = places as usize
        )
    })
}

/// The byte range of the `n`th cell (0-based, after the opening pipe) of a table row,
/// read with escapes as [`split_cells`] reads them.
fn cell_span(line: &str, n: usize) -> Option<(usize, usize)> {
    let mut pipes = Vec::new();
    let mut chars = line.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '|' => pipes.push(at),
            _ => {}
        }
    }
    Some((pipes.get(n)? + 1, *pipes.get(n + 1)?))
}

/// `text` with `row`'s figure replaced by `figure` inside its cell, and every other byte
/// kept: indentation, spacing and line endings included.
pub(crate) fn rewrite(text: &str, row: &Row, figure: &str) -> String {
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    if let Some(line) = lines.get_mut(row.line)
        && let Some((start, end)) = cell_span(line, row.cell)
        && let Some(at) = line[start..end].find(&row.stated)
    {
        line.replace_range(start + at..start + at + row.stated.len(), figure);
    }
    lines.join("\n")
}

/// `url` without its fragment and query string, so a link and a read made past a cache
/// (`<path>?v=<hash>`) name the same object.
pub(crate) fn plain(url: &str) -> &str {
    let url = url.split('#').next().unwrap_or(url);
    url.split('?').next().unwrap_or(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    const README: &str = "# Data\n\nSome prose.\n\n\
| Dataset | Rows | Licence |\n\
|---|--:|:-:|\n\
| [FIPS](https://lake.example/census/fips.parquet) | 3,235 | CC0 |\n\
| NAICS \\| codes [file](https://lake.example/census/naics.parquet) | 3.38M | PD |\n\
\nAfter.\n";

    #[test]
    fn a_figure_is_read_at_the_precision_it_is_written_to() {
        assert_eq!(render(3_377_398, "3.38M").as_deref(), Some("3.38M"));
        assert_eq!(render(3_377_398, "3.36M").as_deref(), Some("3.38M"));
        assert_eq!(render(3_377_398, "3.4M").as_deref(), Some("3.4M"));
        assert_eq!(render(3_377_398, "3M").as_deref(), Some("3M"));
        assert_eq!(render(10_414, "10,415").as_deref(), Some("10,414"));
        assert_eq!(render(207_099, "6570").as_deref(), Some("207099"));
        assert_eq!(render(1_250, "1.2K").as_deref(), Some("1.3K"));
        assert_eq!(render(1_249, "1.2K").as_deref(), Some("1.2K"));
        assert_eq!(render(999, "1,000").as_deref(), Some("999"));
        assert_eq!(render(4_000_000_000, "4B").as_deref(), Some("4B"));
        assert_eq!(render(5, "0.01K").as_deref(), Some("0.01K"));
    }

    #[test]
    fn a_figure_in_no_form_this_reads_is_none() {
        for like in [
            "about 3M", "3.M", "3m", "", "1,00", "12,3456", ".5K", "-3", "—", "3M…", "é",
        ] {
            assert_eq!(render(3, like), None, "{like}");
        }
    }

    #[test]
    fn rows_are_read_with_their_line_cell_and_link() {
        let rows = parse(README).unwrap();
        assert_eq!(
            rows,
            vec![
                Row {
                    line: 6,
                    stated: "3,235".into(),
                    cell: 1,
                    link: "https://lake.example/census/fips.parquet".into(),
                },
                Row {
                    line: 7,
                    stated: "3.38M".into(),
                    cell: 1,
                    link: "https://lake.example/census/naics.parquet".into(),
                },
            ]
        );
    }

    #[test]
    fn a_readme_with_no_rows_table_is_refused() {
        let err = parse("| a | b |\n|---|---|\n| 1 | 2 |\n").unwrap_err();
        assert!(err.contains("no table with a `rows` column"), "{err}");
    }

    #[test]
    fn a_row_with_the_wrong_number_of_cells_is_refused() {
        let text = "| Dataset | Rows |\n|---|---|\n| [a](x.parquet) | 1 | extra |\n";
        let err = parse(text).unwrap_err();
        assert!(err.contains("line 3") && err.contains("3 cell(s)"), "{err}");
    }

    #[test]
    fn a_row_linking_no_parquet_is_refused() {
        let text = "| Dataset | Rows |\n|---|---|\n| [a](x.csv) | 1 |\n";
        let err = parse(text).unwrap_err();
        assert!(err.contains("links to no readable copy"), "{err}");
    }

    #[test]
    fn a_rewrite_changes_only_the_figure() {
        let rows = parse(README).unwrap();
        let out = rewrite(README, &rows[1], "3.40M");
        let expected = README.replace("| 3.38M |", "| 3.40M |");
        assert_eq!(out, expected);
        let out = rewrite(&out, &rows[0], "3,236");
        assert_eq!(out, expected.replace("| 3,235 |", "| 3,236 |"));
    }

    #[test]
    fn a_rewrite_keeps_indentation_spacing_and_crlf() {
        let text =
            "| Dataset | Rows |\r\n|---|---|\r\n  | [a](x.parquet) \\| b |   7   |  \r\nend\r\n";
        let rows = parse(text).unwrap();
        assert_eq!(rows[0].stated, "7");
        let out = rewrite(text, &rows[0], "12");
        assert_eq!(out, text.replace("|   7   |", "|   12   |"));
    }

    #[test]
    fn a_query_and_fragment_do_not_name_another_object() {
        assert_eq!(
            plain("https://l.example/a.parquet?v=abc#x"),
            "https://l.example/a.parquet"
        );
        assert_eq!(
            plain("https://l.example/a.parquet"),
            "https://l.example/a.parquet"
        );
    }
}
