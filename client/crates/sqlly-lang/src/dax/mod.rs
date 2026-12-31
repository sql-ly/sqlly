//! DAX: the lexer, the splitter that decides which text is one request, name
//! quoting, and the formatter. Pure, so the editor, the read-only gate and
//! the driver share one model of where a query begins and ends.

pub mod error_location;
pub mod format;
pub mod lexer;
pub mod query;

pub use error_location::{error_in_script, error_location, error_span};
pub use format::{FormatError, format_dax};
pub use query::{
    Query, QueryLanguage, queries, query_at, quote_column, quote_table, string_literal, unquote,
};

#[cfg(test)]
mod fuzz {
    //! Random slices and splices through every entry point: nothing may
    //! panic, and formatting is stable and changes only whitespace.

    const CORPUS: &[&str] = &[
        "DEFINE\n  MEASURE 'Sales'[M %] = VAR x = [A] - -1 RETURN DIVIDE(x, [B]) -- c\n  VAR y = {(1, \"a\"), (2, \"b\")}\nEVALUATE FILTER(VALUES('T'[c]), 'T'[c] IN {1, 2} && NOT ISBLANK([M %])) ORDER BY 'T'[c] DESC START AT 5",
        "DEFINE FUNCTION f = (a : SCALAR, b) => a + b\nEVALUATE ROW(\"x\", f(1, 2)) /* z\n*/ EVALUATE T",
        "SELECT NON EMPTY [Measures].[Sales] ON 0, [Date].[Year].&[2024] ON 1 FROM [Model]; SELECT * FROM $SYSTEM.TMSCHEMA_TABLES",
        "// a\nEVALUATE CALCULATETABLE(SUMMARIZECOLUMNS('Date'[Year], \"Sales\", [Total Sales]), KEEPFILTERS('Product'[Category] = \"It\"\"s\"), 'Region'[Name] <> \"North\") // b",
        "é🎉 ü\r\n\t--/*[\"'`|;(){}@&&||:= => 1e+ .5 $",
    ];

    fn boundary(s: &str, mut i: usize) -> usize {
        i = i.min(s.len());
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    #[test]
    fn random_slices_never_panic_and_formatting_is_stable() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        for _ in 0..6000 {
            let base = CORPUS[next() % CORPUS.len()];
            let a = boundary(base, next() % (base.len() + 1));
            let b = boundary(base, next() % (base.len() + 1));
            let mut text = base[a.min(b)..a.max(b)].to_string();
            if next() % 3 == 0 {
                let other = CORPUS[next() % CORPUS.len()];
                let at = boundary(&text, next() % (text.len() + 1));
                text.insert_str(at, &other[..boundary(other, next() % (other.len() + 1))]);
            }
            for q in super::queries(&text) {
                assert!(q.start < q.end && text.get(q.start..q.end).is_some());
            }
            let _ = super::query_at(&text, text.len() / 2);
            if let Ok(once) = super::format_dax(&text) {
                assert_eq!(
                    super::format_dax(&once).as_deref(),
                    Ok(once.as_str()),
                    "{text:?}"
                );
            }
        }
    }

    /// Text as it is typed, and a server that names places outside it.
    #[test]
    fn half_typed_text_and_wrong_places_never_panic() {
        for text in CORPUS
            .iter()
            .chain(&["--", "--\n\n", "//\r\n", "EVALUATE T\r\n\r\n"])
        {
            for end in (0..=text.len()).filter(|i| text.is_char_boundary(*i)) {
                let typed = &text[..end];
                for cursor in 0..=typed.len() + 2 {
                    let _ = super::query_at(typed, cursor);
                }
                let _ = super::format_dax(typed);
                for (line, column) in [(0, 0), (1, 1), (1, 9999), (2, 3), (9999, 1)] {
                    for message in [
                        format!("Query ({line}, {column}) é"),
                        format!("é (line {line}, column {column})"),
                    ] {
                        if let Some((a, b)) = super::error_span(&message, typed) {
                            assert!(typed.get(a..b).is_some(), "{typed:?}: {message}");
                        }
                        for q in super::queries(typed) {
                            let _ = super::error_in_script(&message, typed, q.start);
                        }
                    }
                }
            }
        }
    }
}
