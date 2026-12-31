//! Masked columns in what is copied or saved. Most formats hold the mask, as
//! the grid shows it. Running a SQL script would store the mask in a table, so
//! a script leaves the column out and names it. A `.sqllyexport` file lists
//! its masked columns.

use std::borrow::Cow;

use sqlly_core::{CellValue, DisplayMessage, ResultColumn};
use sqlly_lang::sqlmodel::DatabaseType;

use super::ExportFormat;
use crate::export_options::ExportOptions;
use crate::preferences::{ResultFormattingPreferences, ResultKind};

/// The columns of a result that are masked, by name, as masks are kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportMasks {
    names: Vec<String>,
    /// Whether copies and files hold the mask instead of the value.
    applied: bool,
}

impl ExportMasks {
    pub fn of(prefs: &ResultFormattingPreferences) -> Self {
        let overrides = prefs.column_overrides.iter();
        Self {
            names: overrides
                .filter(|(_, format)| format.kind == ResultKind::Mask)
                .map(|(name, _)| name.clone())
                .collect(),
            applied: prefs.exports_masked,
        }
    }

    /// For rows that hold masks whatever the settings are, in the columns
    /// called `names`.
    pub fn holding(mut self, names: impl Iterator<Item = String>) -> Self {
        if !self.applied {
            self.names.clear();
        }
        self.names.extend(names);
        self.applied = true;
        self
    }

    /// What a script in `format` leaves out of `columns`, for a message.
    /// An error when that is all of them.
    pub fn left_out(
        &self,
        format: ExportFormat,
        columns: &[ResultColumn],
    ) -> Result<Option<DisplayMessage>, DisplayMessage> {
        MaskedExport::new(format, columns, self).map(|export| export.left_out())
    }
}

fn is_script(format: ExportFormat) -> bool {
    matches!(
        format,
        ExportFormat::Insert | ExportFormat::TempTable | ExportFormat::SqlValues
    )
}

/// `name` on one line, and unable to end a comment around it.
fn in_comment(name: &str) -> String {
    // Numbers, not escapes: the browser font check reads an escape as drawn text.
    let breaks = |c: char| c.is_control() || matches!(u32::from(c), 0x2028 | 0x2029);
    let line = name.replace(breaks, " ");
    line.replace("*/", "* /").replace("/*", "/ *")
}

/// One copy or file: the columns it holds and what it says of the others.
pub struct MaskedExport {
    pub columns: Vec<ResultColumn>,
    /// Positions of `columns` in the result, when some are left out.
    kept: Option<Vec<usize>>,
    left_out: Vec<String>,
    listed: Vec<usize>,
    /// Whether the rows hold the masks.
    applied: bool,
}

impl MaskedExport {
    pub fn new(
        format: ExportFormat,
        columns: &[ResultColumn],
        masks: &ExportMasks,
    ) -> Result<Self, DisplayMessage> {
        let masked = |at: &usize| masks.names.contains(&columns[*at].name);
        let (hidden, kept): (Vec<usize>, Vec<usize>) = (0..columns.len()).partition(masked);
        let mut export = Self {
            columns: columns.to_vec(),
            kept: None,
            left_out: Vec::new(),
            listed: Vec::new(),
            applied: masks.applied,
        };
        if format == ExportFormat::SqllyExport {
            export.listed = hidden;
        } else if is_script(format) && masks.applied && !hidden.is_empty() {
            if kept.is_empty() {
                return Err(crate::localization::deferred_text(
                    "results.export.all_columns_masked",
                ));
            }
            export.columns = kept.iter().map(|&at| columns[at].clone()).collect();
            export.left_out = hidden
                .iter()
                .map(|&at| in_comment(&columns[at].name))
                .collect();
            export.kept = Some(kept);
        }
        Ok(export)
    }

    pub fn left_out(&self) -> Option<DisplayMessage> {
        (!self.left_out.is_empty()).then(|| {
            crate::localization::deferred(
                "results.export.masked_columns_left_out",
                &[("column_names", self.left_out.join(", "))],
            )
        })
    }

    pub fn row<'a>(&self, row: &'a [CellValue]) -> Cow<'a, [CellValue]> {
        match &self.kept {
            None => Cow::Borrowed(row),
            Some(kept) => {
                let cells = kept.iter().map(|&at| row.get(at).cloned());
                Cow::Owned(cells.map(|cell| cell.unwrap_or(CellValue::Null)).collect())
            }
        }
    }

    pub fn rows<'a>(&self, rows: &'a [Vec<CellValue>]) -> Cow<'a, [Vec<CellValue>]> {
        match &self.kept {
            None => Cow::Borrowed(rows),
            Some(_) => rows.iter().map(|row| self.row(row).into_owned()).collect(),
        }
    }

    /// [`Self::left_out`] as the first line of a KQL script; empty when the
    /// script holds every column.
    pub fn kql_comment(&self) -> String {
        self.left_out()
            .map(|note| format!("// {}\n", crate::localization::message(note)))
            .unwrap_or_default()
    }

    /// `text`, all of the output or its beginning, with the masked columns
    /// named. In English, as it is written off the UI thread.
    pub fn noted(&self, text: String) -> String {
        match self.left_out() {
            Some(note) => format!("-- {}\n{text}", note.fallback()),
            None => crate::import_export::with_masked(text, &self.listed, self.applied),
        }
    }
}

/// [`super::export_text_for_format_with`] for `rows` that hold the masks.
/// `Ok(None)` for formats that are no text.
pub fn export_masked_text(
    format: ExportFormat,
    db: DatabaseType,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    masks: &ExportMasks,
    opts: &ExportOptions,
) -> Result<Option<String>, DisplayMessage> {
    let export = MaskedExport::new(format, columns, masks)?;
    let rows = export.rows(rows);
    let text = super::export_text_for_format_with(format, db, &export.columns, &rows, opts);
    Ok(text.map(|text| export.noted(text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_column_name_cannot_leave_its_comment() {
        let [line, paragraph] = [0x2028, 0x2029].map(|c| char::from_u32(c).unwrap());
        let name = format!("a\r\nDROP TABLE t;\u{85}{line}{paragraph}*/ x /*");
        let safe = in_comment(&name);
        assert_eq!(safe.lines().count(), 1);
        assert!(!safe.contains(['\r', '\n', '\u{85}', line, paragraph]));
        assert!(!safe.contains("*/") && !safe.contains("/*"), "{safe}");
        let slashes = in_comment("*/*/");
        assert!(
            !slashes.contains("*/") && !slashes.contains("/*"),
            "{slashes}"
        );
    }
}
