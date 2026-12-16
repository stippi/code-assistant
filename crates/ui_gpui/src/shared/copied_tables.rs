//! Tidy Markdown tables in copied text.
//!
//! When a selection covers only some cells of a Markdown table, the text
//! view still copies the whole table: every row, with the cells that were
//! not selected left empty, plus the header's dashed delimiter row. Pasted
//! anywhere, that is mostly empty pipes. [`tidy`] keeps only what was
//! selected: it drops the rows and columns that are empty throughout, makes
//! the first remaining row the header when the real header was not
//! selected, and turns what is left into plain text when that is a single
//! row or a single cell (without the escape of `\|`).
//!
//! Only a table spelled as the text view writes it is touched (see
//! [`copied_width`]); other lines that look like table rows, such as a
//! table in a code block, stay as they are. A table written in exactly that
//! spelling inside a code block cannot be told apart and is tidied too.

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

/// The number of columns of `rows` when they are a table as the text view
/// copies it, `None` for anything else. The text view writes the header
/// row, then a delimiter row of `:--`, `:-:` or `--:` cells (never `---`)
/// for every header cell, then the other rows with at most as many cells
/// (it leaves out the cells a row's source omits). Tables written by hand,
/// in a code block or a diff, rarely spell their delimiter so.
fn copied_width(rows: &[Vec<String>]) -> Option<usize> {
    let [header, delimiter, rest @ ..] = rows else {
        return None;
    };
    let width = header.len();
    let is_delimiter = delimiter.len() == width
        && delimiter
            .iter()
            .all(|cell| matches!(cell.as_str(), ":--" | ":-:" | "--:"));
    (is_delimiter && rest.iter().all(|row| row.len() <= width)).then_some(width)
}

/// A cell's text as plain text: `\|` was only escaped for the table.
fn plain(cell: &str) -> String {
    cell.replace("\\|", "|")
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
    let unchanged = || lines.iter().map(|line| (*line).to_owned()).collect();
    let rows: Vec<Vec<String>> = lines.iter().map(|line| cells(line)).collect();
    let Some(width) = copied_width(&rows) else {
        return unchanged();
    };
    let delimiter = &rows[1];

    let data: Vec<&Vec<String>> = rows
        .iter()
        .enumerate()
        .filter(|&(ix, _)| ix != 1)
        .map(|(_, row)| row)
        .filter(|row| row.iter().any(|cell| !cell.is_empty()))
        .collect();
    let columns: Vec<usize> = (0..width)
        .filter(|&column| data.iter().any(|row| !cell(row, column).is_empty()))
        .collect();
    let nothing_dropped = data.len() + 1 == rows.len() && columns.len() == width;
    if data.is_empty() || nothing_dropped {
        return unchanged();
    }

    let kept = |row: &Vec<String>| -> Vec<String> {
        columns
            .iter()
            .map(|&column| cell(row, column).to_owned())
            .collect()
    };
    match (data.as_slice(), columns.as_slice()) {
        // One cell: just its text.
        ([only], [column]) => vec![plain(cell(only, *column))],
        // One row: its cells, separated by tabs.
        ([only], _) => vec![
            kept(only)
                .iter()
                .map(|cell| plain(cell))
                .collect::<Vec<_>>()
                .join("\t"),
        ],
        _ => {
            let alignment: Vec<String> = columns
                .iter()
                .map(|&column| cell(delimiter, column).to_owned())
                .collect();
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
        let text = "| Name | Size |\n| :-- | --: |\n| a | 1 |\n| b | 2 |";
        assert_eq!(tidy(text), text);
    }

    #[test]
    fn a_whole_table_with_short_rows_is_unchanged() {
        // The text view keeps the cells a row leaves out implicit.
        let text = "| Name | Size |\n| :-- | :-- |\n| a |\n| b | 2 |";
        assert_eq!(tidy(text), text);
    }

    #[test]
    fn empty_rows_and_columns_go() {
        let copied = "| | | |\n| :-- | :-: | :-- |\n| | 1 | x |\n| | | |\n| | 2 | y |";
        assert_eq!(tidy(copied), "| 1 | x |\n| :-: | :-- |\n| 2 | y |");
    }

    #[test]
    fn the_selected_header_stays_the_header() {
        let copied = "| Name | Size | |\n| :-- | :-- | :-- |\n| a | 1 | |\n| b | 2 | |";
        assert_eq!(
            tidy(copied),
            "| Name | Size |\n| :-- | :-- |\n| a | 1 |\n| b | 2 |"
        );
    }

    #[test]
    fn one_row_becomes_tab_separated_and_one_cell_plain() {
        assert_eq!(tidy("| | |\n| :-- | :-- |\n| a | 1 |\n| | |"), "a\t1");
        assert_eq!(tidy("| | |\n| :-- | :-- |\n| | 1 |\n| | |"), "1");
    }

    #[test]
    fn plain_cells_lose_the_escape_of_their_pipes() {
        assert_eq!(
            tidy("| | |\n| :-- | :-- |\n| a \\| b | `c` |\n| | |"),
            "a | b\t`c`"
        );
        assert_eq!(tidy("| | |\n| :-- | :-- |\n| | a \\| b |"), "a | b");
    }

    #[test]
    fn text_around_the_table_and_escaped_pipes_survive() {
        let copied = "Before\n| | |\n| :-- | :-- |\n| a \\| b | |\n| c | |\nAfter";
        assert_eq!(tidy(copied), "Before\n| a \\| b |\n| :-- |\n| c |\nAfter");
    }

    #[test]
    fn a_table_skeleton_in_a_code_block_is_unchanged() {
        let text = "| Item | Status |\n| --- | --- |\n| | |";
        assert_eq!(tidy(text), text);
        let fenced = "```markdown\n| Item | Status |\n|------|--------|\n|      |        |\n```";
        assert_eq!(tidy(fenced), fenced);
    }

    #[test]
    fn a_written_table_with_an_empty_row_or_column_is_unchanged() {
        // As in a code block or a diff of a Markdown file: written by hand,
        // not by the text view.
        let text = "| Name | Notes | |\n| :--- | ----: | --- |\n| a | | |\n| | | |";
        assert_eq!(tidy(text), text);
    }

    #[test]
    fn lines_that_only_start_and_end_with_a_pipe_are_unchanged() {
        for text in ["| a | |", "|x|\n| a | |", "| a | b |\n| :-- |\n| | c |"] {
            assert_eq!(tidy(text), text);
        }
    }
}
