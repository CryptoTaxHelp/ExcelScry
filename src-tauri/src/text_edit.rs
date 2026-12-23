//! Editing delimited text tables and writing them back.
//!
//! A delimited file is a list of records, so an edit is either a cell value or
//! a whole record or field. Edits live in memory until the user saves; the
//! history is a stack of inverse operations in file order, which lets undo and
//! redo work without copying the table on every keystroke.
//!
//! Saving reproduces the shape the file arrived in — delimiter, encoding, byte
//! order mark, line ending and whether the last record ended in one — while
//! quoting fields the way RFC 4180 does. A workbook is never written.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::model::{Cell, LoadedWorkbook, SheetData, TextInfo};
use crate::text_table::{Encoding, TextShape, MAX_COLS, MAX_ROWS};
use crate::workbook::MAX_CELLS;

/// The edit history of one open text table.
#[derive(Debug, Clone, Default)]
pub struct TextHistory {
    pub undo: Vec<TextUndo>,
    pub redo: Vec<TextUndo>,
}

impl TextHistory {
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}

/// One change, with what is needed to take it back or apply it again.
#[derive(Debug, Clone)]
pub enum TextUndo {
    Cell {
        row: usize,
        col: usize,
        before: Cell,
        after: Cell,
        before_len: usize,
        created_row: bool,
        cols_before: usize,
    },
    InsertRow {
        row: usize,
        cells: Vec<Cell>,
        cols_before: usize,
    },
    DeleteRow {
        row: usize,
        cells: Vec<Cell>,
        cols_before: usize,
    },
    InsertCol {
        col: usize,
        old_lens: Vec<usize>,
        cols_before: usize,
    },
    DeleteCol {
        col: usize,
        removed: Vec<Option<Cell>>,
        cols_before: usize,
    },
}

/// What the UI needs to know after an edit or an undo step.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextMutation {
    /// Where the selection should be, in file order after any unsorting.
    pub row: usize,
    pub col: Option<usize>,
    pub rows: usize,
    pub cols: usize,
    pub used_cells: usize,
    pub first_used_row: Option<usize>,
    pub first_used_col: Option<usize>,
    pub dirty: bool,
    /// True when the edit put a sorted table back in file order.
    pub sort_cleared: bool,
    pub can_undo: bool,
    pub can_redo: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextSaveSummary {
    pub path: String,
    pub bytes: u64,
}

/// Refuse an edit to anything that is not a completely loaded text table.
fn check_ready(wb: &LoadedWorkbook) -> Result<(), String> {
    let Some(text) = wb.text.as_ref() else {
        return Err("Only a delimited text file can be edited.".to_string());
    };
    if wb.truncated {
        return Err(
            "This table was only partly loaded, so editing it would drop the rest of the file."
                .to_string(),
        );
    }
    if text.undecodable {
        return Err("Choose the right encoding before editing this file.".to_string());
    }
    if text.shape.is_none() {
        return Err("This file's layout is not known, so it cannot be written back.".to_string());
    }
    Ok(())
}

/// Put the table back in file order, returning where `view_row` went and
/// whether anything moved.
fn unsort_at(data: &mut SheetData, view_row: usize) -> (usize, bool) {
    let Some(order) = data.original_order.as_ref() else {
        return (view_row, false);
    };
    let file_row = order.get(view_row).copied().unwrap_or(view_row);
    data.restore_file_order();
    (file_row, true)
}

fn cell_from_text(value: &str) -> Cell {
    if value.is_empty() {
        Cell::Empty
    } else {
        Cell::Text(value.to_string())
    }
}

fn materialized(rows: &[Vec<Cell>]) -> usize {
    rows.iter().map(Vec::len).sum()
}

fn budget(count: usize, added: usize) -> Result<(), String> {
    if added > MAX_CELLS.saturating_sub(count) {
        Err("This edit would exceed the table's cell limit.".to_string())
    } else {
        Ok(())
    }
}

fn column_count(rows: &[Vec<Cell>]) -> usize {
    rows.iter().map(Vec::len).max().unwrap_or(0)
}

fn clamped_row(data: &SheetData, row: usize) -> usize {
    if data.rows.is_empty() {
        0
    } else {
        row.min(data.rows.len() - 1)
    }
}

fn clamped_col(data: &SheetData, col: usize) -> usize {
    if data.cols == 0 {
        0
    } else {
        col.min(data.cols - 1)
    }
}

fn make_result(
    data: &SheetData,
    text: &TextInfo,
    row: usize,
    col: Option<usize>,
    sort_cleared: bool,
) -> TextMutation {
    TextMutation {
        row: clamped_row(data, row),
        col: col.map(|col| clamped_col(data, col)),
        rows: data.rows.len(),
        cols: data.cols,
        used_cells: data
            .rows
            .iter()
            .map(|row| row.iter().filter(|cell| !cell.is_empty()).count())
            .sum(),
        first_used_row: data.first_used_row(),
        first_used_col: data.first_used_col(),
        dirty: text.dirty,
        sort_cleared,
        can_undo: !text.history.undo.is_empty(),
        can_redo: !text.history.redo.is_empty(),
    }
}

fn finish(wb: &mut LoadedWorkbook, result: TextMutation) -> TextMutation {
    wb.used_cells = result.used_cells;
    wb.total_cells = wb
        .sheets
        .iter()
        .map(|sheet| materialized(&sheet.rows))
        .sum();
    result
}

/// Split a checked workbook into its sheets and text information.
macro_rules! checked_parts {
    ($wb:expr, $sheet:expr) => {{
        check_ready($wb)?;
        let LoadedWorkbook { sheets, text, .. } = $wb;
        let data = sheets
            .get_mut($sheet)
            .ok_or_else(|| "That worksheet no longer exists.".to_string())?;
        let text = text.as_mut().expect("checked above");
        (data, text)
    }};
}

/// Set one cell's text. An empty value clears the cell.
pub fn set_cell(
    wb: &mut LoadedWorkbook,
    sheet: usize,
    view_row: usize,
    view_col: usize,
    value: &str,
) -> Result<TextMutation, String> {
    let (result, _sort_cleared) = {
        let (data, text) = checked_parts!(wb, sheet);
        if view_row > data.rows.len() || view_row >= MAX_ROWS {
            return Err("That cell is outside the table.".to_string());
        }
        if view_col >= MAX_COLS
            || (data.cols == 0 && view_col != 0)
            || (data.cols > 0 && view_col >= data.cols)
        {
            return Err("That cell is outside the table.".to_string());
        }
        let after = cell_from_text(value);
        let view_before = data
            .rows
            .get(view_row)
            .and_then(|row| row.get(view_col))
            .cloned()
            .unwrap_or(Cell::Empty);
        if view_before == after {
            let result = make_result(data, text, view_row, Some(view_col), false);
            (result, false)
        } else {
            let (file_row, sort_cleared) = unsort_at(data, view_row);
            let row = file_row;
            let cols_before = data.cols;
            let created_row = row == data.rows.len();
            let before_len = data.rows.get(row).map_or(0, Vec::len);
            let needed = before_len.max(view_col + 1);
            let before = data
                .rows
                .get(row)
                .and_then(|cells| cells.get(view_col))
                .cloned()
                .unwrap_or(Cell::Empty);
            let delta = needed.saturating_sub(before_len);
            budget(materialized(&data.rows), delta)?;
            if created_row {
                if data.rows.len() >= MAX_ROWS {
                    return Err("This table already has as many rows as it can hold.".to_string());
                }
                data.rows.push(vec![Cell::Empty; view_col + 1]);
            } else {
                let cells = &mut data.rows[row];
                if cells.len() <= view_col {
                    cells.resize(view_col + 1, Cell::Empty);
                }
            }
            data.rows[row][view_col] = after.clone();
            data.cols = data.cols.max(data.rows[row].len());
            text.history.undo.push(TextUndo::Cell {
                row,
                col: view_col,
                before,
                after,
                before_len,
                created_row,
                cols_before,
            });
            text.history.redo.clear();
            text.dirty = true;
            let result = make_result(data, text, row, Some(view_col), sort_cleared);
            (result, sort_cleared)
        }
    };
    Ok(finish(wb, result))
}

/// Insert a row above or below the selected one.
pub fn insert_row(
    wb: &mut LoadedWorkbook,
    sheet: usize,
    view_row: usize,
    below: bool,
) -> Result<TextMutation, String> {
    let result = {
        let (data, text) = checked_parts!(wb, sheet);
        if data.rows.len() >= MAX_ROWS {
            return Err("This table already has as many rows as it can hold.".to_string());
        }
        if !data.rows.is_empty() && view_row >= data.rows.len() {
            return Err("That row is outside the table.".to_string());
        }
        let width = data.cols.clamp(1, MAX_COLS);
        budget(materialized(&data.rows), width)?;
        let (file_row, sort_cleared) = unsort_at(data, view_row);
        let position = if data.rows.is_empty() {
            0
        } else if below {
            file_row + 1
        } else {
            file_row
        };
        let cols_before = data.cols;
        let cells = vec![Cell::Empty; width];
        data.rows.insert(position, cells.clone());
        data.cols = data.cols.max(width);
        text.history.undo.push(TextUndo::InsertRow {
            row: position,
            cells,
            cols_before,
        });
        text.history.redo.clear();
        text.dirty = true;
        make_result(data, text, position, None, sort_cleared)
    };
    Ok(finish(wb, result))
}

/// Delete the selected row.
pub fn delete_row(
    wb: &mut LoadedWorkbook,
    sheet: usize,
    view_row: usize,
) -> Result<TextMutation, String> {
    let result = {
        let (data, text) = checked_parts!(wb, sheet);
        if view_row >= data.rows.len() {
            return Err("There is no row to delete.".to_string());
        }
        let (file_row, sort_cleared) = unsort_at(data, view_row);
        let row = file_row;
        if row >= data.rows.len() {
            return Err("There is no row to delete.".to_string());
        }
        let cols_before = data.cols;
        let cells = data.rows.remove(row);
        data.cols = column_count(&data.rows);
        text.history.undo.push(TextUndo::DeleteRow {
            row,
            cells,
            cols_before,
        });
        text.history.redo.clear();
        text.dirty = true;
        make_result(data, text, row, None, sort_cleared)
    };
    Ok(finish(wb, result))
}

/// Insert a column to the left or right of the selected one.
pub fn insert_col(
    wb: &mut LoadedWorkbook,
    sheet: usize,
    view_row: usize,
    view_col: usize,
    right: bool,
) -> Result<TextMutation, String> {
    let result = {
        let (data, text) = checked_parts!(wb, sheet);
        if data.cols >= MAX_COLS {
            return Err("This table already has as many columns as it can hold.".to_string());
        }
        if data.cols > 0 && view_col >= data.cols {
            return Err("That column is outside the table.".to_string());
        }
        if data.cols == 0 && view_col != 0 {
            return Err("That column is outside the table.".to_string());
        }
        let at = if data.cols == 0 {
            0
        } else {
            view_col + usize::from(right)
        };
        if at > data.cols {
            return Err("That column is outside the table.".to_string());
        }
        let mut delta = 0usize;
        for row in &data.rows {
            delta += if at < row.len() {
                1
            } else {
                at + 1 - row.len()
            };
        }
        budget(materialized(&data.rows), delta)?;
        let (file_row, sort_cleared) = unsort_at(data, clamped_row(data, view_row));
        let mut old_lens = Vec::with_capacity(data.rows.len());
        for row in &mut data.rows {
            old_lens.push(row.len());
            if at < row.len() {
                row.insert(at, Cell::Empty);
            } else if at >= row.len() {
                row.resize(at + 1, Cell::Empty);
            }
        }
        let cols_before = data.cols;
        data.cols = cols_before + 1;
        text.history.undo.push(TextUndo::InsertCol {
            col: at,
            old_lens,
            cols_before,
        });
        text.history.redo.clear();
        text.dirty = true;
        let row = clamped_row(data, file_row);
        make_result(data, text, row, Some(at), sort_cleared)
    };
    Ok(finish(wb, result))
}

/// Delete the selected column.
pub fn delete_col(
    wb: &mut LoadedWorkbook,
    sheet: usize,
    view_row: usize,
    view_col: usize,
) -> Result<TextMutation, String> {
    let result = {
        let (data, text) = checked_parts!(wb, sheet);
        if data.cols == 0 || view_col >= data.cols {
            return Err("There is no column to delete.".to_string());
        }
        let (file_row, sort_cleared) = unsort_at(data, clamped_row(data, view_row));
        let mut removed = Vec::with_capacity(data.rows.len());
        for row in &mut data.rows {
            if view_col < row.len() {
                removed.push(Some(row.remove(view_col)));
            } else {
                removed.push(None);
            }
        }
        let cols_before = data.cols;
        data.cols = column_count(&data.rows);
        text.history.undo.push(TextUndo::DeleteCol {
            col: view_col,
            removed,
            cols_before,
        });
        text.history.redo.clear();
        text.dirty = true;
        let row = clamped_row(data, file_row);
        make_result(data, text, row, Some(view_col), sort_cleared)
    };
    Ok(finish(wb, result))
}

/// Undo the most recent edit.
pub fn undo(
    wb: &mut LoadedWorkbook,
    sheet: usize,
    view_row: usize,
    view_col: usize,
) -> Result<TextMutation, String> {
    let result = {
        let (data, text) = checked_parts!(wb, sheet);
        if data.original_order.is_some() {
            return Err("Undo is not available while the table is sorted.".to_string());
        }
        let Some(entry) = text.history.undo.pop() else {
            return Err("There is nothing to undo.".to_string());
        };
        let (row, col) = undo_entry(data, &entry);
        text.history.redo.push(entry);
        text.dirty = true;
        let (row, col) = match (row, col) {
            (Some(row), col) => (row, col),
            (None, col) => (clamped_row(data, view_row), col),
        };
        let col = col.or(Some(view_col));
        make_result(data, text, row, col, false)
    };
    Ok(finish(wb, result))
}

/// Apply the most recently undone edit again.
pub fn redo(
    wb: &mut LoadedWorkbook,
    sheet: usize,
    view_row: usize,
    view_col: usize,
) -> Result<TextMutation, String> {
    let result = {
        let (data, text) = checked_parts!(wb, sheet);
        if data.original_order.is_some() {
            return Err("Redo is not available while the table is sorted.".to_string());
        }
        let Some(entry) = text.history.redo.pop() else {
            return Err("There is nothing to redo.".to_string());
        };
        let (row, col) = redo_entry(data, &entry);
        text.history.undo.push(entry);
        text.dirty = true;
        let (row, col) = match (row, col) {
            (Some(row), col) => (row, col),
            (None, col) => (clamped_row(data, view_row), col),
        };
        let col = col.or(Some(view_col));
        make_result(data, text, row, col, false)
    };
    Ok(finish(wb, result))
}

fn insert_cell_at(row: &mut Vec<Cell>, col: usize, cell: Cell) {
    if col > row.len() {
        row.resize(col, Cell::Empty);
    }
    if col < row.len() {
        row.insert(col, cell);
    } else {
        row.push(cell);
    }
}

fn undo_entry(data: &mut SheetData, entry: &TextUndo) -> (Option<usize>, Option<usize>) {
    match entry {
        TextUndo::Cell {
            row,
            col,
            before,
            after: _,
            before_len,
            created_row,
            cols_before,
        } => {
            if *created_row {
                if *row < data.rows.len() {
                    data.rows.remove(*row);
                }
            } else if let Some(cells) = data.rows.get_mut(*row) {
                if cells.len() <= *col {
                    cells.resize(*col + 1, Cell::Empty);
                }
                cells[*col] = before.clone();
                cells.truncate(*before_len);
            }
            data.cols = *cols_before;
            (Some(*row), Some(*col))
        }
        TextUndo::InsertRow {
            row,
            cells: _,
            cols_before,
        } => {
            if *row < data.rows.len() {
                data.rows.remove(*row);
            }
            data.cols = *cols_before;
            (Some(*row), None)
        }
        TextUndo::DeleteRow {
            row,
            cells,
            cols_before,
        } => {
            let at = (*row).min(data.rows.len());
            data.rows.insert(at, cells.clone());
            data.cols = *cols_before;
            (Some(*row), None)
        }
        TextUndo::InsertCol {
            col,
            old_lens,
            cols_before,
        } => {
            for (index, row) in data.rows.iter_mut().enumerate() {
                let old_len = old_lens.get(index).copied().unwrap_or(row.len());
                if *col >= old_len {
                    row.truncate(old_len);
                } else if *col < row.len() {
                    row.remove(*col);
                }
            }
            data.cols = *cols_before;
            (None, Some(*col))
        }
        TextUndo::DeleteCol {
            col,
            removed,
            cols_before,
        } => {
            for (index, row) in data.rows.iter_mut().enumerate() {
                if let Some(Some(cell)) = removed.get(index) {
                    insert_cell_at(row, *col, cell.clone());
                }
            }
            data.cols = *cols_before;
            (None, Some(*col))
        }
    }
}

fn redo_entry(data: &mut SheetData, entry: &TextUndo) -> (Option<usize>, Option<usize>) {
    match entry {
        TextUndo::Cell {
            row,
            col,
            before: _,
            after,
            before_len: _,
            created_row,
            cols_before,
        } => {
            let base = *cols_before;
            if *created_row {
                if *row >= data.rows.len() {
                    data.rows.push(vec![Cell::Empty; *col + 1]);
                }
            } else if let Some(cells) = data.rows.get_mut(*row) {
                if cells.len() <= *col {
                    cells.resize(*col + 1, Cell::Empty);
                }
            }
            if let Some(cells) = data.rows.get_mut(*row) {
                if cells.len() <= *col {
                    cells.resize(*col + 1, Cell::Empty);
                }
                cells[*col] = after.clone();
                let width = cells.len();
                data.cols = base.max(width);
            }
            (Some(*row), Some(*col))
        }
        TextUndo::InsertRow {
            row,
            cells,
            cols_before,
        } => {
            let at = (*row).min(data.rows.len());
            data.rows.insert(at, cells.clone());
            data.cols = (*cols_before).max(cells.len());
            (Some(*row), None)
        }
        TextUndo::DeleteRow {
            row,
            cells: _,
            cols_before: _,
        } => {
            if *row < data.rows.len() {
                data.rows.remove(*row);
            }
            data.cols = column_count(&data.rows);
            (Some(*row), None)
        }
        TextUndo::InsertCol {
            col,
            old_lens,
            cols_before,
        } => {
            for (index, row) in data.rows.iter_mut().enumerate() {
                let old_len = old_lens.get(index).copied().unwrap_or(0);
                if *col < old_len {
                    row.insert(*col, Cell::Empty);
                } else {
                    row.resize(*col + 1, Cell::Empty);
                }
            }
            data.cols = *cols_before + 1;
            (None, Some(*col))
        }
        TextUndo::DeleteCol {
            col,
            removed,
            cols_before: _,
        } => {
            for (index, row) in data.rows.iter_mut().enumerate() {
                if removed.get(index).is_some_and(|cell| cell.is_some()) && *col < row.len() {
                    row.remove(*col);
                }
            }
            data.cols = column_count(&data.rows);
            (None, Some(*col))
        }
    }
}

fn needs_quoting(text: &str, delimiter: u8) -> bool {
    text.bytes()
        .any(|byte| byte == delimiter || byte == b'"' || byte == b'\r' || byte == b'\n')
}

/// Write the table as delimited text in the shape it was read.
pub fn render(rows: &[Vec<Cell>], shape: &TextShape) -> String {
    let delimiter = shape.delimiter as char;
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            out.push_str(shape.line_ending);
        }
        for (col, cell) in row.iter().enumerate() {
            if col > 0 {
                out.push(delimiter);
            }
            let text = match cell {
                Cell::Empty => String::new(),
                Cell::Text(text) => text.clone(),
                other => other.display(),
            };
            if needs_quoting(&text, shape.delimiter) {
                out.push('"');
                for ch in text.chars() {
                    if ch == '"' {
                        out.push('"');
                    }
                    out.push(ch);
                }
                out.push('"');
            } else {
                out.push_str(&text);
            }
        }
    }
    if shape.trailing_newline && !rows.is_empty() {
        out.push_str(shape.line_ending);
    }
    out
}

/// Turn the text into the bytes the file's encoding calls for.
pub fn encode(shape: &TextShape, text: &str) -> Result<Vec<u8>, String> {
    match shape.encoding {
        Encoding::Utf8 => {
            let mut bytes = Vec::with_capacity(text.len() + 3);
            if shape.bom {
                bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            }
            bytes.extend_from_slice(text.as_bytes());
            Ok(bytes)
        }
        Encoding::Utf16Le => {
            let mut bytes = Vec::with_capacity(text.len() * 2 + 2);
            if shape.bom {
                bytes.extend_from_slice(&[0xFF, 0xFE]);
            }
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            Ok(bytes)
        }
        Encoding::Utf16Be => {
            let mut bytes = Vec::with_capacity(text.len() * 2 + 2);
            if shape.bom {
                bytes.extend_from_slice(&[0xFE, 0xFF]);
            }
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_be_bytes());
            }
            Ok(bytes)
        }
        Encoding::Legacy(encoding) => {
            let (bytes, _, had_errors) = encoding.encode(text);
            if had_errors {
                return Err(format!(
                    "{} cannot represent every character in this table, so the file was not changed. Change or remove those characters, or read the file as UTF-8 before editing it.",
                    encoding.name()
                ));
            }
            Ok(bytes.into_owned())
        }
    }
}

/// Serialize, encode, and replace the file through a temporary sibling.
pub fn save_in_place(path: &Path, shape: &TextShape, rows: &[Vec<Cell>]) -> Result<u64, String> {
    let text = render(rows, shape);
    let bytes = encode(shape, &text)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| format!("Cannot save \"{}\": it has no file name.", path.display()))?;
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let temporary = parent.join(format!(".{file_name}.{pid}.{nanos}.excelscry.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| {
            format!(
                "Cannot save \"{}\": {error}. Check that you can write to this folder.",
                path.display()
            )
        })?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!(
            "Cannot save \"{}\": {error}. Check that the disk has room and try again.",
            path.display()
        ));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!(
            "Cannot replace \"{}\": {error}. Is the file open in another program?",
            path.display()
        ));
    }
    Ok(bytes.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_table::{self, Dialect};
    use std::path::PathBuf;

    fn directory(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("excelscry-text-edit").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a directory for the fixture");
        dir
    }

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    fn load(path: &Path) -> LoadedWorkbook {
        let meta = std::fs::metadata(path).expect("metadata");
        let kind = text_table::kind_of(path).expect("a delimited file");
        text_table::load_with(path, &meta, kind, Dialect::default()).expect("load")
    }

    fn shown(wb: &LoadedWorkbook) -> Vec<Vec<String>> {
        wb.sheets[0]
            .rows
            .iter()
            .map(|row| row.iter().map(Cell::display).collect())
            .collect()
    }

    fn edit_text(wb: &mut LoadedWorkbook, row: usize, col: usize, value: &str) -> TextMutation {
        set_cell(wb, 0, row, col, value).expect("edit")
    }

    #[test]
    fn saving_reproduces_line_endings_bom_and_trailing_newline() {
        let dir = directory("shape");
        let cases: &[(&str, &[u8], &str, bool)] = &[
            ("crlf-no-tail.csv", b"a,b\r\nc,d", "\r\n", false),
            ("crlf-tail.csv", b"a,b\r\nc,d\r\n", "\r\n", true),
            ("lf-tail.csv", b"a,b\nc,d\n", "\n", true),
            ("cr.csv", b"a,b\rc,d", "\r", false),
        ];
        for (name, bytes, ending, trailing) in cases {
            let path = write_file(&dir, name, bytes);
            let mut wb = load(&path);
            let shape = wb.text.as_ref().unwrap().shape.unwrap();
            assert_eq!(shape.line_ending, *ending, "{name}");
            assert_eq!(shape.trailing_newline, *trailing, "{name}");
            assert!(!shape.bom, "{name}");
            edit_text(&mut wb, 0, 0, "A");
            let saved = save_in_place(&path, &shape, &wb.sheets[0].rows).expect("save");
            let expected = format!("A,b{}c,d{}", ending, if *trailing { *ending } else { "" });
            assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes(), "{name}");
            assert_eq!(saved, expected.len() as u64);
        }

        let bom = write_file(&dir, "bom.csv", b"\xEF\xBB\xBFa,b\n");
        let mut wb = load(&bom);
        let shape = wb.text.as_ref().unwrap().shape.unwrap();
        assert!(shape.bom);
        edit_text(&mut wb, 0, 0, "A");
        save_in_place(&bom, &shape, &wb.sheets[0].rows).expect("save");
        assert_eq!(std::fs::read(&bom).unwrap(), b"\xEF\xBB\xBFA,b\n");
    }

    #[test]
    fn edited_fields_are_quoted_only_when_needed() {
        let dir = directory("quoting");
        let path = write_file(&dir, "data.csv", b"a,b\nc,d\n");
        let mut wb = load(&path);
        edit_text(&mut wb, 0, 0, "plain");
        edit_text(&mut wb, 0, 1, "one, two");
        edit_text(&mut wb, 1, 0, "said \"hi\"");
        edit_text(&mut wb, 1, 1, "two\nlines");
        let shape = wb.text.as_ref().unwrap().shape.unwrap();
        assert_eq!(
            render(&wb.sheets[0].rows, &shape),
            "plain,\"one, two\"\n\"said \"\"hi\"\"\",\"two\nlines\"\n"
        );
        let text = render(&wb.sheets[0].rows, &shape);
        let again = write_file(&dir, "again.csv", text.as_bytes());
        let round_trip = load(&again);
        assert_eq!(shown(&round_trip), shown(&wb));
    }

    #[test]
    fn utf16_and_legacy_files_are_written_in_their_own_encoding() {
        let dir = directory("encodings");

        let utf16_path = write_file(&dir, "wide.tsv", &[0xFF, 0xFE, b'a', 0, b'\t', 0, b'b', 0]);
        let mut wb = load(&utf16_path);
        edit_text(&mut wb, 0, 0, "é");
        let shape = wb.text.as_ref().unwrap().shape.unwrap();
        assert!(shape.bom);
        save_in_place(&utf16_path, &shape, &wb.sheets[0].rows).expect("save utf16");
        let bytes = std::fs::read(&utf16_path).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "é\tb");

        let (legacy, _, had_errors) = encoding_rs::WINDOWS_1252.encode("name,city\nAndré,Zürich\n");
        assert!(!had_errors);
        let legacy_path = write_file(&dir, "legacy.csv", &legacy);
        let mut wb = load(&legacy_path);
        let shape = wb.text.as_ref().unwrap().shape.unwrap();
        assert_eq!(shape.encoding, Encoding::Legacy(encoding_rs::WINDOWS_1252));
        edit_text(&mut wb, 1, 1, "München");
        save_in_place(&legacy_path, &shape, &wb.sheets[0].rows).expect("save legacy");
        let bytes = std::fs::read(&legacy_path).unwrap();
        let (decoded, _, had_errors) = encoding_rs::WINDOWS_1252.decode(&bytes);
        assert!(!had_errors);
        assert_eq!(decoded, "name,city\nAndré,München\n");
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));

        let before_failed = std::fs::read(&legacy_path).unwrap();
        edit_text(&mut wb, 1, 1, "東京");
        let error = save_in_place(&legacy_path, &shape, &wb.sheets[0].rows).unwrap_err();
        assert!(error.contains("cannot represent"), "{error}");
        assert_eq!(
            std::fs::read(&legacy_path).unwrap(),
            before_failed,
            "a failed save leaves the file as it was"
        );
    }

    #[test]
    fn rows_and_columns_can_be_inserted_deleted_and_undone() {
        let dir = directory("structure");
        let path = write_file(&dir, "data.csv", b"h1,h2\na,b\nc,d\n");
        let mut wb = load(&path);

        let m = insert_row(&mut wb, 0, 1, true).expect("insert row");
        assert_eq!(
            shown(&wb),
            vec![
                vec!["h1", "h2"],
                vec!["a", "b"],
                vec!["", ""],
                vec!["c", "d"],
            ]
        );
        assert!(m.dirty && m.can_undo && !m.can_redo);
        edit_text(&mut wb, 2, 0, "new");

        let m = insert_col(&mut wb, 0, 0, 0, true).expect("insert col");
        assert_eq!(m.cols, 3);
        assert_eq!(
            shown(&wb),
            vec![
                vec!["h1", "", "h2"],
                vec!["a", "", "b"],
                vec!["new", "", ""],
                vec!["c", "", "d"],
            ]
        );

        let m = delete_row(&mut wb, 0, 3).expect("delete row");
        assert_eq!(m.rows, 3);
        assert_eq!(
            shown(&wb),
            vec![
                vec!["h1", "", "h2"],
                vec!["a", "", "b"],
                vec!["new", "", ""],
            ]
        );

        let m = delete_col(&mut wb, 0, 0, 1).expect("delete col");
        assert_eq!(m.cols, 2);
        assert_eq!(
            shown(&wb),
            vec![vec!["h1", "h2"], vec!["a", "b"], vec!["new", ""],]
        );

        undo(&mut wb, 0, 0, 1).expect("undo delete col");
        assert_eq!(
            shown(&wb),
            vec![
                vec!["h1", "", "h2"],
                vec!["a", "", "b"],
                vec!["new", "", ""],
            ]
        );
        undo(&mut wb, 0, 0, 0).expect("undo delete row");
        assert_eq!(
            shown(&wb),
            vec![
                vec!["h1", "", "h2"],
                vec!["a", "", "b"],
                vec!["new", "", ""],
                vec!["c", "", "d"],
            ]
        );
        undo(&mut wb, 0, 0, 1).expect("undo insert col");
        assert_eq!(
            shown(&wb),
            vec![
                vec!["h1", "h2"],
                vec!["a", "b"],
                vec!["new", ""],
                vec!["c", "d"],
            ]
        );
        undo(&mut wb, 0, 2, 0).expect("undo cell");
        assert_eq!(
            shown(&wb),
            vec![
                vec!["h1", "h2"],
                vec!["a", "b"],
                vec!["", ""],
                vec!["c", "d"],
            ]
        );
        assert!(wb.sheets[0].rows[2].iter().all(Cell::is_empty));
        undo(&mut wb, 0, 1, 0).expect("undo insert row");
        assert_eq!(
            shown(&wb),
            vec![vec!["h1", "h2"], vec!["a", "b"], vec!["c", "d"],]
        );
        assert!(undo(&mut wb, 0, 0, 0).is_err());

        redo(&mut wb, 0, 0, 0).expect("redo insert row");
        redo(&mut wb, 0, 0, 0).expect("redo cell");
        redo(&mut wb, 0, 0, 0).expect("redo insert col");
        redo(&mut wb, 0, 0, 0).expect("redo delete row");
        redo(&mut wb, 0, 0, 0).expect("redo delete col");
        assert_eq!(
            shown(&wb),
            vec![vec!["h1", "h2"], vec!["a", "b"], vec!["new", ""],]
        );
    }

    #[test]
    fn editing_a_sorted_table_puts_it_back_in_file_order() {
        let dir = directory("sorted");
        let path = write_file(&dir, "data.csv", b"Name,Units\nBeta,10\nalpha,9\nGamma,2\n");
        let mut wb = load(&path);
        wb.sort_text(0, Some(0), 0, false).expect("sort");
        assert_eq!(shown(&wb)[1][0], "alpha");
        assert_eq!(shown(&wb)[2][0], "Beta");

        let m = set_cell(&mut wb, 0, 2, 1, "11").expect("edit sorted");
        assert!(m.sort_cleared);
        assert_eq!(m.row, 1);
        assert_eq!(
            shown(&wb),
            vec![
                vec!["Name", "Units"],
                vec!["Beta", "11"],
                vec!["alpha", "9"],
                vec!["Gamma", "2"],
            ]
        );
        assert!(wb.sheets[0].original_order.is_none());

        wb.sort_text(0, Some(0), 0, false).expect("sort again");
        let m = set_cell(&mut wb, 0, 1, 0, "alpha").expect("no-op");
        assert!(!m.sort_cleared);
        assert_eq!(shown(&wb)[1][0], "alpha");
        assert!(wb.sheets[0].original_order.is_some());

        let m = insert_row(&mut wb, 0, 1, true).expect("insert while sorted");
        assert!(m.sort_cleared);
        assert_eq!(shown(&wb)[1][0], "Beta");
        assert_eq!(shown(&wb)[2][0], "alpha");
        assert_eq!(shown(&wb)[3][0], "");
        assert_eq!(shown(&wb)[4][0], "Gamma");
    }

    #[test]
    fn an_empty_table_grows_from_its_first_edit() {
        let dir = directory("empty");
        let path = write_file(&dir, "empty.csv", b"");
        let mut wb = load(&path);
        assert_eq!(wb.sheets[0].rows.len(), 0);
        assert_eq!(wb.sheets[0].cols, 0);
        let m = set_cell(&mut wb, 0, 0, 0, "first").expect("create cell");
        assert_eq!((m.rows, m.cols, m.used_cells), (1, 1, 1));
        assert_eq!(shown(&wb), vec![vec!["first"]]);
        undo(&mut wb, 0, 0, 0).expect("undo");
        assert!(wb.sheets[0].rows.is_empty());
        assert_eq!(wb.sheets[0].cols, 0);
        redo(&mut wb, 0, 0, 0).expect("redo");
        assert_eq!(shown(&wb), vec![vec!["first"]]);
    }

    #[test]
    fn an_incomplete_or_unknown_text_file_is_refused() {
        let dir = directory("guards");
        let path = write_file(&dir, "data.csv", b"a,b\n");
        let mut wb = load(&path);
        wb.truncated = true;
        assert!(set_cell(&mut wb, 0, 0, 0, "x").is_err());
        let mut wb = load(&path);
        wb.text.as_mut().unwrap().undecodable = true;
        assert!(set_cell(&mut wb, 0, 0, 0, "x").is_err());
        let mut wb = load(&path);
        wb.text.as_mut().unwrap().shape = None;
        assert!(set_cell(&mut wb, 0, 0, 0, "x").is_err());
        let mut wb = load(&path);
        wb.text = None;
        assert!(set_cell(&mut wb, 0, 0, 0, "x").is_err());
    }

    #[test]
    fn a_saved_file_reopens_with_the_same_shape() {
        let dir = directory("reopen");
        let path = write_file(&dir, "data.csv", b"col1;col2\r\n1;\"two\r\nlines\"\r\n");
        let mut wb = load(&path);
        edit_text(&mut wb, 1, 1, "new;value");
        let shape = wb.text.as_ref().unwrap().shape.unwrap();
        save_in_place(&path, &shape, &wb.sheets[0].rows).expect("save");
        let again = load(&path);
        let again_shape = again.text.as_ref().unwrap().shape.unwrap();
        assert_eq!(again_shape.delimiter, b';');
        assert_eq!(again_shape.line_ending, "\r\n");
        assert!(again_shape.trailing_newline);
        assert_eq!(
            shown(&again),
            vec![vec!["col1", "col2"], vec!["1", "new;value"]]
        );
    }
}
