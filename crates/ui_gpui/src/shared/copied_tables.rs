//! Tidy Markdown tables in copied text.
//!
//! When a selection covers only some cells of a Markdown table, the text
//! view still copies the whole table: every row, with the cells that were
//! not selected left empty, plus the header's dashed delimiter row. Pasted
//! anywhere, that is mostly empty pipes. [`tidy`] keeps only what was
//! selected: it drops the rows and columns that are empty throughout, makes
//! the first remaining row the header when the real header was not
//! selected, and turns what is left into plain text when that is a single
//! row or a single cell.

/// `text` with every Markdown table in it tidied (see the module docs).
/// Text without tables comes back unchanged.
pub fn tidy(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut ix = 0;
    while ix < lines.len() {
        let start = ix;
        while ix < lines.len() && is_table_row(lines[ix]) {
            ix += 1;
        }
        if ix > start {
            out.extend(tidy_table(&lines[start..ix]));
        } else {
            out.push(lines[ix].to_owned());
            ix += 1;
        }
    }
    out.join("\n")
}

/// A line written as a table row: `| a | b |`.
fn is_table_row(line: &str) -> bool {
    let line = line.trim();
    line.len() >= 2 && line.starts_with('|') && line.ends_with('|')
}

/// The cells of a row, trimmed; `\|` stays inside its cell.
fn cells(line: &str) -> Vec<String> {
    let inner = line.trim();
    let inner = &inner[1..inner.len() - 1];
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cell.push('\\');
                cell.push(chars.next().unwrap_or('|'));
            }
            '|' => cells.push(std::mem::take(&mut cell).trim().to_owned()),
            _ => cell.push(c),
        }
    }
    cells.push(cell.trim().to_owned());
    cells
}

/// A header delimiter cell: `---`, `:--`, `--:` or `:-:`.
fn is_delimiter_cell(cell: &str) -> bool {
    let dashes = cell.trim_start_matches(':').trim_end_matches(':');
    !dashes.is_empty() && dashes.chars().all(|c| c == '-')
}

/// The text of `row`'s cell in `column`; empty past its end.
fn cell(row: &[String], column: usize) -> &str {
    row.get(column).map_or("", String::as_str)
}

fn row(cells: &[&str]) -> String {
    format!("| {} |", cells.join(" | "))
}

/// The lines of one table, tidied.
fn tidy_table(lines: &[&str]) -> Vec<String> {
    let rows: Vec<Vec<String>> = lines.iter().map(|line| cells(line)).collect();
    let delimiter = rows
        .iter()
        .position(|cells| cells.iter().all(|cell| is_delimiter_cell(cell)));
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);

    let data: Vec<&Vec<String>> = rows
        .iter()
        .enumerate()
        .filter(|&(ix, _)| Some(ix) != delimiter)
        .map(|(_, row)| row)
        .filter(|row| row.iter().any(|cell| !cell.is_empty()))
        .collect();
    let columns: Vec<usize> = (0..width)
        .filter(|&column| data.iter().any(|row| !cell(row, column).is_empty()))
        .collect();
    let nothing_dropped = data.len() + usize::from(delimiter.is_some()) == rows.len()
        && columns.len() == width
        && rows.iter().all(|row| row.len() == width);
    if data.is_empty() || nothing_dropped {
        return lines.iter().map(|line| (*line).to_owned()).collect();
    }

    let kept = |row: &Vec<String>| -> Vec<String> {
        columns
            .iter()
            .map(|&column| cell(row, column).to_owned())
            .collect()
    };
    match (data.as_slice(), columns.as_slice()) {
        // One cell: just its text.
        ([only], [column]) => vec![cell(only, *column).to_owned()],
        // One row: its cells, separated by tabs.
        ([only], _) => vec![kept(only).join("\t")],
        _ => {
            let alignment: Vec<String> = match delimiter {
                Some(ix) => columns
                    .iter()
                    .map(|&column| match cell(&rows[ix], column) {
                        "" => "---".to_owned(),
                        align => align.to_owned(),
                    })
                    .collect(),
                None => vec!["---".to_owned(); columns.len()],
            };
            let mut out = Vec::with_capacity(data.len() + 1);
            for (ix, data_row) in data.iter().enumerate() {
                let cells = kept(data_row);
                out.push(row(&cells.iter().map(String::as_str).collect::<Vec<_>>()));
                if ix == 0 {
                    out.push(row(&alignment
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()));
                }
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::tidy;

    #[test]
    fn text_without_tables_is_unchanged() {
        let text = "A paragraph | with a pipe\n\nand more.";
        assert_eq!(tidy(text), text);
    }

    #[test]
    fn a_whole_table_is_unchanged() {
        let text = "| Name | Size |\n| --- | ---: |\n| a | 1 |\n| b | 2 |";
        assert_eq!(tidy(text), text);
    }

    #[test]
    fn empty_rows_and_columns_go() {
        let copied = "| | | |\n| --- | :-: | --- |\n| | 1 | x |\n| | | |\n| | 2 | y |";
        assert_eq!(tidy(copied), "| 1 | x |\n| :-: | --- |\n| 2 | y |");
    }

    #[test]
    fn the_selected_header_stays_the_header() {
        let copied = "| Name | Size | |\n| --- | --- | --- |\n| a | 1 | |\n| b | 2 | |";
        assert_eq!(
            tidy(copied),
            "| Name | Size |\n| --- | --- |\n| a | 1 |\n| b | 2 |"
        );
    }

    #[test]
    fn one_row_becomes_tab_separated_and_one_cell_plain() {
        assert_eq!(tidy("| | |\n| --- | --- |\n| a | 1 |\n| | |"), "a\t1");
        assert_eq!(tidy("| | |\n| --- | --- |\n| | 1 |\n| | |"), "1");
    }

    #[test]
    fn text_around_the_table_and_escaped_pipes_survive() {
        let copied = "Before\n| | |\n| --- | --- |\n| a \\| b | |\n| c | |\nAfter";
        assert_eq!(tidy(copied), "Before\n| a \\| b |\n| --- |\n| c |\nAfter");
    }
}
