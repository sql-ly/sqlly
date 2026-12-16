//! Editing the value of a simple metadata filter for a Detective
//! counterfactual: `region = 'US'` becomes `region IN ('US', 'CA')`. Only a
//! single equality or `IN` predicate over one column is editable; anything
//! else (boolean combinations, ranges, functions) is refused rather than
//! guessed at. Pure, so the parsing rules are unit tested.

pub const MAX_FILTER_VALUES: usize = 64;
const MAX_FILTER_CHARS: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterLiteral {
    Text(String),
    /// Kept as written (already validated as a decimal number).
    Number(String),
}

impl FilterLiteral {
    fn to_sql(&self) -> String {
        match self {
            Self::Text(text) => format!("'{}'", text.replace('\'', "''")),
            Self::Number(number) => number.clone(),
        }
    }

    /// How the value list input shows this literal.
    fn display(&self) -> String {
        self.to_sql()
    }
}

/// `column = value` or `column IN (value, ...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimplePredicate {
    /// The column exactly as written (bare or double-quoted).
    pub column_sql: String,
    pub values: Vec<FilterLiteral>,
}

impl SimplePredicate {
    pub fn to_sql(&self) -> String {
        match self.values.as_slice() {
            [single] => format!("{} = {}", self.column_sql, single.to_sql()),
            values => format!(
                "{} IN ({})",
                self.column_sql,
                values
                    .iter()
                    .map(FilterLiteral::to_sql)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// The current values as the user edits them: `'US', 'CA'`.
    pub fn values_text(&self) -> String {
        self.values
            .iter()
            .map(FilterLiteral::display)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterEditError {
    /// The original run has no filter, or more than one.
    NoSingleFilter,
    /// The filter is not a single `=` or `IN` predicate.
    UnsupportedPredicate,
    /// The edited value list is empty or malformed.
    InvalidValues,
    TooManyValues,
    /// The edited predicate is the same as the original.
    Unchanged,
}

/// Parse a single-column equality or `IN` predicate.
pub fn parse_simple_predicate(expression: &str) -> Result<SimplePredicate, FilterEditError> {
    if expression.len() > MAX_FILTER_CHARS {
        return Err(FilterEditError::UnsupportedPredicate);
    }
    let mut cursor = Cursor::new(expression);
    cursor.skip_space();
    let column_sql = cursor
        .identifier()
        .ok_or(FilterEditError::UnsupportedPredicate)?;
    cursor.skip_space();
    let values = if cursor.eat("=") {
        cursor.skip_space();
        vec![
            cursor
                .literal()
                .ok_or(FilterEditError::UnsupportedPredicate)?,
        ]
    } else if cursor.eat_keyword("IN") {
        cursor.skip_space();
        if !cursor.eat("(") {
            return Err(FilterEditError::UnsupportedPredicate);
        }
        let values = cursor
            .literal_list(')')
            .ok_or(FilterEditError::UnsupportedPredicate)?;
        if !cursor.eat(")") {
            return Err(FilterEditError::UnsupportedPredicate);
        }
        values
    } else {
        return Err(FilterEditError::UnsupportedPredicate);
    };
    cursor.skip_space();
    if !cursor.at_end() || values.is_empty() || values.len() > MAX_FILTER_VALUES {
        return Err(FilterEditError::UnsupportedPredicate);
    }
    Ok(SimplePredicate { column_sql, values })
}

/// Parse the edited value list: comma-separated SQL literals. A bare word is
/// taken as text, so `US, CA` and `'US', 'CA'` mean the same thing.
pub fn parse_value_list(text: &str) -> Result<Vec<FilterLiteral>, FilterEditError> {
    if text.len() > MAX_FILTER_CHARS {
        return Err(FilterEditError::InvalidValues);
    }
    let mut cursor = Cursor::new(text);
    let values = cursor
        .literal_list_lenient()
        .ok_or(FilterEditError::InvalidValues)?;
    cursor.skip_space();
    if !cursor.at_end() || values.is_empty() {
        return Err(FilterEditError::InvalidValues);
    }
    if values.len() > MAX_FILTER_VALUES {
        return Err(FilterEditError::TooManyValues);
    }
    Ok(values)
}

/// The original predicate with its value(s) replaced; the column and the
/// rest of the search stay exactly as they were.
pub fn edit_filter_value(original: &str, values_text: &str) -> Result<String, FilterEditError> {
    let predicate = parse_simple_predicate(original)?;
    let values = parse_value_list(values_text)?;
    if values == predicate.values {
        return Err(FilterEditError::Unchanged);
    }
    Ok(SimplePredicate {
        column_sql: predicate.column_sql,
        values,
    }
    .to_sql())
}

struct Cursor<'a> {
    text: &'a str,
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, position: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.text[self.position..]
    }

    fn at_end(&self) -> bool {
        self.position >= self.text.len()
    }

    fn skip_space(&mut self) {
        let rest = self.rest();
        self.position += rest.len() - rest.trim_start().len();
    }

    fn eat(&mut self, token: &str) -> bool {
        if self.rest().starts_with(token) {
            self.position += token.len();
            true
        } else {
            false
        }
    }

    fn eat_keyword(&mut self, keyword: &str) -> bool {
        let rest = self.rest();
        let Some(head) = rest.get(..keyword.len()) else {
            return false;
        };
        let boundary = rest[keyword.len()..]
            .chars()
            .next()
            .is_none_or(|next| !(next.is_alphanumeric() || next == '_'));
        if head.eq_ignore_ascii_case(keyword) && boundary {
            self.position += keyword.len();
            true
        } else {
            false
        }
    }

    fn identifier(&mut self) -> Option<String> {
        let rest = self.rest();
        if rest.starts_with('"') {
            let mut chars = rest.char_indices().skip(1).peekable();
            while let Some((index, character)) = chars.next() {
                if character == '"' {
                    if chars.peek().map(|(_, next)| *next) == Some('"') {
                        chars.next();
                        continue;
                    }
                    let end = index + 1;
                    self.position += end;
                    return (end > 2).then(|| rest[..end].to_owned());
                }
            }
            return None;
        }
        let end = rest
            .char_indices()
            .find(|(_, character)| !(character.is_alphanumeric() || *character == '_'))
            .map_or(rest.len(), |(index, _)| index);
        let word = &rest[..end];
        let starts_well = word
            .chars()
            .next()
            .is_some_and(|first| first.is_alphabetic() || first == '_');
        if !starts_well {
            return None;
        }
        self.position += end;
        Some(word.to_owned())
    }

    fn quoted_text(&mut self) -> Option<String> {
        let rest = self.rest();
        if !rest.starts_with('\'') {
            return None;
        }
        let mut value = String::new();
        let mut chars = rest.char_indices().skip(1).peekable();
        while let Some((index, character)) = chars.next() {
            if character == '\'' {
                if chars.peek().map(|(_, next)| *next) == Some('\'') {
                    chars.next();
                    value.push('\'');
                    continue;
                }
                self.position += index + 1;
                return Some(value);
            }
            if character.is_control() {
                return None;
            }
            value.push(character);
        }
        None
    }

    fn number(&mut self) -> Option<String> {
        let rest = self.rest();
        let end = rest
            .char_indices()
            .find(|(index, character)| {
                !(character.is_ascii_digit()
                    || *character == '.'
                    || (*index == 0 && *character == '-'))
            })
            .map_or(rest.len(), |(index, _)| index);
        let candidate = &rest[..end];
        let digits = candidate.strip_prefix('-').unwrap_or(candidate);
        let mut parts = digits.split('.');
        let whole = parts.next().unwrap_or_default();
        let fraction = parts.next();
        let valid = !whole.is_empty()
            && whole.chars().all(|c| c.is_ascii_digit())
            && parts.next().is_none()
            && fraction.is_none_or(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()));
        if !valid {
            return None;
        }
        self.position += end;
        Some(candidate.to_owned())
    }

    fn literal(&mut self) -> Option<FilterLiteral> {
        if let Some(text) = self.quoted_text() {
            return Some(FilterLiteral::Text(text));
        }
        let number = self.number()?;
        // `1abc` is not a number literal.
        if self
            .rest()
            .chars()
            .next()
            .is_some_and(|next| next.is_alphanumeric() || next == '_')
        {
            return None;
        }
        Some(FilterLiteral::Number(number))
    }

    fn literal_list(&mut self, close: char) -> Option<Vec<FilterLiteral>> {
        let mut values = Vec::new();
        loop {
            self.skip_space();
            values.push(self.literal()?);
            self.skip_space();
            if self.eat(",") {
                continue;
            }
            return self.rest().starts_with(close).then_some(values);
        }
    }

    /// Like `literal_list`, but bare words become text and the list ends at
    /// the end of input.
    fn literal_list_lenient(&mut self) -> Option<Vec<FilterLiteral>> {
        let mut values = Vec::new();
        loop {
            self.skip_space();
            let start = self.position;
            let value = match self.literal() {
                Some(value) => value,
                None => {
                    self.position = start;
                    let rest = self.rest();
                    let end = rest.find(',').unwrap_or(rest.len());
                    let word = rest[..end].trim();
                    if word.is_empty()
                        || word.contains(['\'', '"', '(', ')', ';'])
                        || word.chars().any(char::is_control)
                    {
                        return None;
                    }
                    self.position += end;
                    FilterLiteral::Text(word.to_owned())
                }
            };
            values.push(value);
            self.skip_space();
            if self.eat(",") {
                continue;
            }
            return self.at_end().then_some(values);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> FilterLiteral {
        FilterLiteral::Text(value.into())
    }

    #[test]
    fn parses_equality_and_in_predicates_with_text_and_numbers() {
        assert_eq!(
            parse_simple_predicate("region = 'US'").unwrap(),
            SimplePredicate {
                column_sql: "region".into(),
                values: vec![text("US")],
            }
        );
        assert_eq!(
            parse_simple_predicate(" \"Tenant Id\"=42 ").unwrap(),
            SimplePredicate {
                column_sql: "\"Tenant Id\"".into(),
                values: vec![FilterLiteral::Number("42".into())],
            }
        );
        let predicate = parse_simple_predicate("region in ('US','O''Hare', -1.5)").unwrap();
        assert_eq!(
            predicate.values,
            vec![
                text("US"),
                text("O'Hare"),
                FilterLiteral::Number("-1.5".into())
            ]
        );
        assert_eq!(predicate.values_text(), "'US', 'O''Hare', -1.5");
    }

    #[test]
    fn refuses_anything_beyond_a_single_simple_predicate() {
        for expression in [
            "",
            "region = 'US' AND tier = 1",
            "region <> 'US'",
            "score > 3",
            "lower(region) = 'us'",
            "region = 'US",
            "region IN ()",
            "region IN ('US'",
            "region = US",
            "region = 1abc",
            "1 = 1",
            "region IN ('US'); DROP TABLE t",
            "regionin ('US')",
        ] {
            assert_eq!(
                parse_simple_predicate(expression),
                Err(FilterEditError::UnsupportedPredicate),
                "{expression}"
            );
        }
    }

    #[test]
    fn edits_the_value_into_an_in_list_and_back_to_equality() {
        assert_eq!(
            edit_filter_value("region = 'US'", "'US', 'CA'").unwrap(),
            "region IN ('US', 'CA')"
        );
        assert_eq!(
            edit_filter_value("region = 'US'", "US, CA").unwrap(),
            "region IN ('US', 'CA')"
        );
        assert_eq!(
            edit_filter_value("region IN ('US', 'CA')", "'CA'").unwrap(),
            "region = 'CA'"
        );
        assert_eq!(
            edit_filter_value("\"tier\" = 1", "1, 2").unwrap(),
            "\"tier\" IN (1, 2)"
        );
        assert_eq!(
            edit_filter_value("name = 'x'", "O'Brien").unwrap_err(),
            FilterEditError::InvalidValues
        );
        assert_eq!(
            edit_filter_value("name = 'x'", "'O''Brien'").unwrap(),
            "name = 'O''Brien'"
        );
    }

    #[test]
    fn rejects_empty_malformed_unchanged_and_oversized_value_lists() {
        assert_eq!(
            edit_filter_value("region = 'US'", "  "),
            Err(FilterEditError::InvalidValues)
        );
        assert_eq!(
            edit_filter_value("region = 'US'", "'US',"),
            Err(FilterEditError::InvalidValues)
        );
        assert_eq!(
            edit_filter_value("region = 'US'", "a) OR (1=1"),
            Err(FilterEditError::InvalidValues)
        );
        assert_eq!(
            edit_filter_value("region = 'US'", "US"),
            Err(FilterEditError::Unchanged)
        );
        let many = (0..=MAX_FILTER_VALUES)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            edit_filter_value("tier = 1", &many),
            Err(FilterEditError::TooManyValues)
        );
        assert_eq!(
            edit_filter_value("tier > 1", "2"),
            Err(FilterEditError::UnsupportedPredicate)
        );
    }
}
