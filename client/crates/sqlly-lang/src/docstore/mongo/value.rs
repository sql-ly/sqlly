//! The values of the MongoDB shell: JavaScript literals and the shell's own
//! constructors, read into extended JSON and written back. Nothing is
//! evaluated.

use serde_json::{Map, Number, Value, json};

use super::MongoError;

/// Deepest nesting read; the server stops at 100 levels.
const MAX_DEPTH: usize = 120;

pub(super) struct Reader<'a> {
    pub text: &'a str,
    pub at: usize,
    depth: usize,
}

impl<'a> Reader<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            at: 0,
            depth: 0,
        }
    }

    pub fn error<T>(&self, message: impl Into<String>) -> Result<T, MongoError> {
        Err(MongoError {
            offset: self.at.min(self.text.len()),
            message: message.into(),
        })
    }

    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    /// The next character of code, past blanks and comments.
    pub fn peek(&mut self) -> Option<char> {
        loop {
            let rest = self.rest();
            let trimmed = rest.trim_start();
            self.at += rest.len() - trimmed.len();
            if trimmed.starts_with("//") {
                self.at += trimmed.find('\n').unwrap_or(trimmed.len());
            } else if let Some(comment) = trimmed.strip_prefix("/*") {
                self.at += comment.find("*/").map_or(trimmed.len(), |end| end + 4);
            } else {
                return trimmed.chars().next();
            }
        }
    }

    pub fn eat(&mut self, wanted: char) -> bool {
        let found = self.peek() == Some(wanted);
        if found {
            self.at += wanted.len_utf8();
        }
        found
    }

    pub fn expect(&mut self, wanted: char) -> Result<(), MongoError> {
        if self.eat(wanted) {
            return Ok(());
        }
        match self.peek() {
            Some(found) => self.error(format!("expected '{wanted}', found '{found}'")),
            None => self.error(format!("expected '{wanted}' before the end")),
        }
    }

    pub fn word(&mut self) -> Option<&'a str> {
        let first = self.peek()?;
        if !(first.is_alphabetic() || matches!(first, '_' | '$')) {
            return None;
        }
        let rest = self.rest();
        let end = rest
            .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$')))
            .unwrap_or(rest.len());
        self.at += end;
        Some(&rest[..end])
    }

    /// `(a, b, …)`.
    pub fn arguments(&mut self) -> Result<Vec<Value>, MongoError> {
        self.expect('(')?;
        self.list(')')
    }

    fn list(&mut self, close: char) -> Result<Vec<Value>, MongoError> {
        let mut out = Vec::new();
        loop {
            if self.eat(close) {
                return Ok(out);
            }
            out.push(self.value()?);
            if !self.eat(',') {
                self.expect(close)?;
                return Ok(out);
            }
        }
    }

    pub fn value(&mut self) -> Result<Value, MongoError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.error("this value is nested too deeply");
        }
        let value = self.value_inside();
        self.depth -= 1;
        value
    }

    fn value_inside(&mut self) -> Result<Value, MongoError> {
        match self.peek() {
            Some('{') => self.object(),
            Some('[') => {
                self.at += 1;
                Ok(Value::Array(self.list(']')?))
            }
            Some('"' | '\'' | '`') => self.string().map(Value::String),
            Some('/') => self.regex(),
            Some(c) if c.is_ascii_digit() || matches!(c, '-' | '+' | '.') => self.number(),
            Some(_) => self.named(),
            None => self.error("expected a value before the end"),
        }
    }

    fn object(&mut self) -> Result<Value, MongoError> {
        self.expect('{')?;
        let mut map = Map::new();
        loop {
            if self.eat('}') {
                return Ok(Value::Object(map));
            }
            let key = match self.peek() {
                Some('"' | '\'') => self.string()?,
                Some(c) if c.is_ascii_digit() => {
                    let rest = self.rest();
                    let end = rest
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(rest.len());
                    self.at += end;
                    rest[..end].to_string()
                }
                _ => match self.word() {
                    Some(word) => word.to_string(),
                    None => return self.error("expected a field name"),
                },
            };
            self.expect(':')?;
            let start = self.at;
            let value = self.value()?;
            // JavaScript would quietly keep the last one, which reads as if
            // both conditions applied.
            if map.contains_key(&key) {
                self.at = start;
                return self.error(format!("the field \"{key}\" is given twice"));
            }
            map.insert(key, value);
            if !self.eat(',') {
                self.expect('}')?;
                return Ok(Value::Object(map));
            }
        }
    }

    pub fn string(&mut self) -> Result<String, MongoError> {
        let Some(quote @ ('"' | '\'' | '`')) = self.peek() else {
            return self.error("expected a string");
        };
        let start = self.at;
        self.at += 1;
        let mut out = String::new();
        let mut units: Vec<u16> = Vec::new();
        let mut chars = self.rest().char_indices();
        while let Some((at, c)) = chars.next() {
            if c != '\\' && !units.is_empty() {
                out.push_str(&String::from_utf16_lossy(&units));
                units.clear();
            }
            if c == quote {
                self.at += at + 1;
                return Ok(out);
            }
            match c {
                '\n' if quote != '`' => break,
                '$' if quote == '`' && self.rest()[at + 1..].starts_with('{') => {
                    self.at += at;
                    return self.error("${…} in a string is JavaScript, which SQLly does not run");
                }
                '\\' => {
                    let Some((_, escaped)) = chars.next() else {
                        break;
                    };
                    let digits = match escaped {
                        'u' => 4,
                        'x' => 2,
                        _ => 0,
                    };
                    if digits > 0 {
                        let hex: String = chars.by_ref().take(digits).map(|(_, c)| c).collect();
                        match u16::from_str_radix(&hex, 16) {
                            Ok(unit) if hex.len() == digits => units.push(unit),
                            _ => {
                                self.at += at;
                                return self.error("this escape is not valid");
                            }
                        }
                        continue;
                    }
                    if !units.is_empty() {
                        out.push_str(&String::from_utf16_lossy(&units));
                        units.clear();
                    }
                    match escaped {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'v' => out.push('\u{b}'),
                        '0' => out.push('\0'),
                        '\n' => {}
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
        self.at = start;
        self.error("this string has no end")
    }

    fn regex(&mut self) -> Result<Value, MongoError> {
        let start = self.at;
        let body = &self.rest()[1..];
        let mut escaped = false;
        let mut class = false;
        for (at, c) in body.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '[' => class = true,
                ']' => class = false,
                '\n' => break,
                '/' if !class => {
                    let flags = &body[at + 1..];
                    let end = flags
                        .find(|c: char| !c.is_ascii_alphabetic())
                        .unwrap_or(flags.len());
                    self.at += 1 + at + 1 + end;
                    let mut options: Vec<char> = flags[..end].chars().collect();
                    options.sort_unstable();
                    if let Some(bad) = options.iter().find(|c| !"imsux".contains(**c)) {
                        return self
                            .error(format!("MongoDB has no regular expression flag '{bad}'"));
                    }
                    return Ok(json!({"$regularExpression": {
                        "pattern": body[..at].replace("\\/", "/"),
                        "options": options.into_iter().collect::<String>(),
                    }}));
                }
                _ => {}
            }
        }
        self.at = start;
        self.error("this regular expression has no end")
    }

    fn number(&mut self) -> Result<Value, MongoError> {
        let start = self.at;
        let negative = match self.rest().chars().next() {
            Some('-') => {
                self.at += 1;
                true
            }
            Some('+') => {
                self.at += 1;
                false
            }
            _ => false,
        };
        let sign = if negative { "-" } else { "" };
        if self.rest().starts_with("Infinity") {
            self.at += "Infinity".len();
            return Ok(double(&format!("{sign}Infinity")));
        }
        // Many processors make a NaN with a sign, and it is stored that way.
        if self.rest().starts_with("NaN") {
            self.at += "NaN".len();
            return Ok(double(&format!("{sign}NaN")));
        }
        let rest = self.rest();
        let mut end = 0;
        for (at, c) in rest.char_indices() {
            let exponent_sign =
                matches!(c, '+' | '-') && at > 0 && matches!(rest.as_bytes()[at - 1], b'e' | b'E');
            if !(c.is_ascii_alphanumeric() || c == '.' || exponent_sign) {
                break;
            }
            end = at + c.len_utf8();
        }
        let digits = &rest[..end];
        self.at += end;
        let octal =
            digits.len() > 1 && digits.starts_with('0') && digits.as_bytes()[1].is_ascii_digit();
        let value = if octal {
            // `010` is 8 in the shell.
            None
        } else if let Some(hex) = digits.strip_prefix("0x") {
            i64::from_str_radix(hex, 16)
                .ok()
                .map(|n| Value::from(if negative { -n } else { n }))
        } else if digits.contains(['.', 'e', 'E']) {
            digits
                .parse::<f64>()
                .ok()
                .map(|_| double(&format!("{sign}{digits}")))
        } else if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            None
        } else {
            match format!("{sign}{digits}").parse::<i64>() {
                Ok(n) => Some(Value::from(n)),
                // Past 64 bits JavaScript has a double as well.
                Err(_) => Some(double(&format!("{sign}{digits}"))),
            }
        };
        if let Some(value) = value {
            return Ok(value);
        }
        self.at = start;
        self.error("this is not a number")
    }

    fn named(&mut self) -> Result<Value, MongoError> {
        let start = self.at;
        let Some(mut word) = self.word() else {
            let found = self.peek().unwrap_or(' ');
            return self.error(format!("expected a value, found '{found}'"));
        };
        if word == "new" {
            word = self.word().unwrap_or_default();
        }
        match word {
            "true" => return Ok(Value::Bool(true)),
            "false" => return Ok(Value::Bool(false)),
            "null" => return Ok(Value::Null),
            "NaN" => return Ok(double("NaN")),
            "Infinity" => return Ok(double("Infinity")),
            _ => {}
        }
        let known = matches!(
            word,
            "ObjectId"
                | "ISODate"
                | "Date"
                | "NumberInt"
                | "Int32"
                | "NumberLong"
                | "Long"
                | "Double"
                | "NumberDecimal"
                | "Decimal128"
                | "UUID"
                | "Timestamp"
                | "BinData"
                | "RegExp"
                | "MinKey"
                | "MaxKey"
        );
        if !known {
            self.at = start;
            return self.error(format!(
                "\"{word}\" is JavaScript, which SQLly does not run; write the value itself"
            ));
        }
        if matches!(word, "MinKey" | "MaxKey") && self.peek() != Some('(') {
            return Ok(edge_key(word));
        }
        let arguments = self.arguments()?;
        match construct(word, &arguments) {
            Some(value) => Ok(value),
            None => {
                self.at = start;
                self.error(match (word, arguments.is_empty()) {
                    ("ObjectId" | "Date" | "ISODate" | "UUID", true) => {
                        format!("{word}() needs a value here; SQLly does not make one up")
                    }
                    _ => format!("{word}(…) has a value it does not take"),
                })
            }
        }
    }
}

fn double(text: &str) -> Value {
    json!({ "$numberDouble": text })
}

fn edge_key(word: &str) -> Value {
    if word == "MinKey" {
        json!({"$minKey": 1})
    } else {
        json!({"$maxKey": 1})
    }
}

fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn construct(name: &str, arguments: &[Value]) -> Option<Value> {
    let first = arguments.first();
    let hex = |text: &str, digits: usize| {
        text.len() == digits && text.bytes().all(|b| b.is_ascii_hexdigit())
    };
    if arguments.len() > 1 && !matches!(name, "Timestamp" | "BinData" | "RegExp") {
        return None;
    }
    Some(match name {
        "MinKey" | "MaxKey" => edge_key(name),
        "ObjectId" => {
            let text = first?.as_str().filter(|t| hex(t, 24))?;
            json!({"$oid": text.to_ascii_lowercase()})
        }
        "UUID" => {
            let text = first?.as_str()?;
            let plain = text.replace('-', "");
            if !hex(&plain, 32) {
                return None;
            }
            let dashed = [
                &plain[..8],
                &plain[8..12],
                &plain[12..16],
                &plain[16..20],
                &plain[20..],
            ]
            .join("-");
            json!({"$uuid": dashed.to_ascii_lowercase()})
        }
        "ISODate" | "Date" => match first? {
            Value::Number(ms) => json!({"$date": {"$numberLong": ms.as_i64()?.to_string()}}),
            Value::String(text) => json!({"$date": iso_date(text)?}),
            _ => return None,
        },
        "NumberInt" | "Int32" => Value::from(i32::try_from(whole(first?)?).ok()?),
        "NumberLong" | "Long" => json!({"$numberLong": whole(first?)?.to_string()}),
        "Double" => match first? {
            Value::Number(n) => double(&n.to_string()),
            Value::String(s) if s.parse::<f64>().is_ok() => double(s),
            Value::Object(map) if map.contains_key("$numberDouble") => first?.clone(),
            _ => return None,
        },
        "NumberDecimal" | "Decimal128" => {
            let text = match first? {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                Value::Object(map) => map.get("$numberDouble")?.as_str()?.to_string(),
                _ => return None,
            };
            json!({ "$numberDecimal": text })
        }
        "Timestamp" => {
            let (t, i) = match (first?, arguments.get(1)) {
                (Value::Object(map), None) => (whole(map.get("t")?)?, whole(map.get("i")?)?),
                (t, Some(i)) => (whole(t)?, whole(i)?),
                _ => return None,
            };
            json!({"$timestamp": {"t": u32::try_from(t).ok()?, "i": u32::try_from(i).ok()?}})
        }
        "BinData" => {
            let kind = u8::try_from(whole(first?)?).ok()?;
            let data = arguments.get(1)?.as_str()?;
            json!({"$binary": {"base64": data, "subType": format!("{kind:02x}")}})
        }
        "RegExp" => {
            let options = match arguments.get(1) {
                None => "",
                Some(flags) => flags.as_str()?,
            };
            json!({"$regularExpression": {"pattern": first?.as_str()?, "options": options}})
        }
        _ => return None,
    })
}

/// The forms `ISODate` takes that the wire format does not: a day alone, a
/// blank for the `T`, no seconds, no zone (which means UTC).
fn iso_date(text: &str) -> Option<String> {
    let text = text.trim();
    let (day, time) = match text.split_once(['T', 't', ' ']) {
        Some((day, time)) => (day, time),
        None => (text, "00:00:00Z"),
    };
    let digits =
        |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_digit());
    let mut parts = day.split('-');
    let good_day = digits(parts.next()?, 4)
        && digits(parts.next()?, 2)
        && digits(parts.next()?, 2)
        && parts.next().is_none();
    let zone_at = time.find(['Z', 'z', '+', '-']).unwrap_or(time.len());
    let (clock, zone) = time.split_at(zone_at);
    let clock = match clock.matches(':').count() {
        1 => format!("{clock}:00"),
        2 => clock.to_string(),
        _ => return None,
    };
    let good_clock = clock
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.'));
    let zone = match zone {
        "" | "z" => "Z".to_string(),
        "Z" => zone.to_string(),
        offset if digits(&offset[1..].replace(':', ""), 4) => {
            let digits = offset[1..].replace(':', "");
            format!("{}{}:{}", &offset[..1], &digits[..2], &digits[2..])
        }
        _ => return None,
    };
    (good_day && good_clock).then(|| format!("{day}T{clock}{zone}"))
}

/// One value of shell text, for an editor field.
pub fn parse_value(text: &str) -> Result<Value, MongoError> {
    let mut reader = Reader::new(text);
    let value = reader.value()?;
    match reader.peek() {
        None => Ok(value),
        Some(_) => reader.error("there is more text after the value"),
    }
}

/// Extended JSON as shell text that [`parse_value`] reads back as the same
/// types, laid out over several lines with `indent`.
pub fn to_shell(value: &Value, indent: bool) -> String {
    let mut out = String::new();
    write(value, indent.then_some(0), &mut out);
    out
}

fn write(value: &Value, level: Option<usize>, out: &mut String) {
    if let Some(text) = constructor(value) {
        out.push_str(&text);
        return;
    }
    let inner = level.map(|l| l + 1);
    let line = |level: Option<usize>, out: &mut String| {
        if let Some(level) = level {
            out.push('\n');
            out.push_str(&"  ".repeat(level));
        }
    };
    match value {
        Value::Object(map) if !map.is_empty() => {
            out.push('{');
            for (at, (key, value)) in map.iter().enumerate() {
                if at > 0 {
                    out.push_str(if level.is_some() { "," } else { ", " });
                }
                line(inner, out);
                out.push_str(&super::super::quoted(key));
                out.push_str(": ");
                write(value, inner, out);
            }
            line(level, out);
            out.push('}');
        }
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (at, value) in items.iter().enumerate() {
                if at > 0 {
                    out.push_str(if level.is_some() { "," } else { ", " });
                }
                line(inner, out);
                write(value, inner, out);
            }
            line(level, out);
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn constructor(value: &Value) -> Option<String> {
    let map = value.as_object().filter(|map| map.len() == 1)?;
    let (key, inner) = map.iter().next()?;
    let quoted = |v: &Value| v.as_str().map(super::super::quoted);
    match key.as_str() {
        "$oid" => Some(format!("ObjectId({})", quoted(inner)?)),
        "$uuid" => Some(format!("UUID({})", quoted(inner)?)),
        "$numberInt" => Some(inner.as_str()?.to_string()),
        "$numberLong" => Some(format!("NumberLong({})", quoted(inner)?)),
        "$numberDecimal" => Some(format!("NumberDecimal({})", quoted(inner)?)),
        "$numberDouble" => {
            let text = inner.as_str()?;
            // Without a point it would read back as a whole number.
            let plain = text.contains(['.', 'e', 'E', 'N', 'I']);
            Some(if plain {
                text.to_string()
            } else {
                format!("{text}.0")
            })
        }
        "$date" => match inner {
            Value::String(_) => Some(format!("ISODate({})", quoted(inner)?)),
            Value::Object(ms) => {
                let ms: i64 = ms.get("$numberLong")?.as_str()?.parse().ok()?;
                Some(match iso_text(ms) {
                    Some(text) => format!("ISODate(\"{text}\")"),
                    None => format!("new Date({ms})"),
                })
            }
            _ => None,
        },
        "$timestamp" => Some(format!(
            "Timestamp({}, {})",
            inner.get("t")?,
            inner.get("i")?
        )),
        "$binary" => {
            let kind = u8::from_str_radix(inner.get("subType")?.as_str()?, 16).ok()?;
            Some(format!(
                "BinData({kind}, {})",
                quoted(inner.get("base64")?)?
            ))
        }
        "$regularExpression" => Some(format!(
            "RegExp({}, {})",
            quoted(inner.get("pattern")?)?,
            quoted(inner.get("options")?)?
        )),
        "$minKey" => Some("MinKey()".to_string()),
        "$maxKey" => Some("MaxKey()".to_string()),
        _ => None,
    }
}

/// Milliseconds since 1970 as UTC text, within the years ISO writes with
/// four digits.
fn iso_text(ms: i64) -> Option<String> {
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    // Days since 0000-03-01, in 400-year cycles.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    if !(0..=9999).contains(&year) {
        return None;
    }
    let (hours, minutes) = (rest / 3_600_000, rest / 60_000 % 60);
    let (seconds, millis) = (rest / 1000 % 60, rest % 1000);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}.{millis:03}Z"
    ))
}

pub(super) fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Object(map) => map
            .get("$numberDouble")
            .or_else(|| map.get("$numberLong"))
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok()),
        _ => None,
    }
}

pub(super) fn whole_number(value: &Value) -> Option<Number> {
    let n = number(value)?;
    (n.fract() == 0.0 && n.abs() < 9e15).then(|| Number::from(n as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> Value {
        parse_value(text).unwrap_or_else(|e| panic!("{text}: {} at {}", e.message, e.offset))
    }

    #[test]
    fn literals_and_constructors_become_extended_json() {
        assert_eq!(
            ok(r#"{a: 1, 'b': -2.5, "c d": [true, null, 'it\'s', "\u00e9\ud83d\ude00"],} "#),
            json!({"a": 1, "b": {"$numberDouble": "-2.5"}, "c d": [true, null, "it's", "é😀"]})
        );
        for (text, value) in [
            (
                "ObjectId('65AABBCCDDEEFF0011223344')",
                json!({"$oid": "65aabbccddeeff0011223344"}),
            ),
            (
                "ISODate('2024-01-02')",
                json!({"$date": "2024-01-02T00:00:00Z"}),
            ),
            (
                "new Date(\"2024-01-02 03:04+0130\")",
                json!({"$date": "2024-01-02T03:04:00+01:30"}),
            ),
            ("new Date(5)", json!({"$date": {"$numberLong": "5"}})),
            (
                "NumberLong('9007199254740993')",
                json!({"$numberLong": "9007199254740993"}),
            ),
            ("NumberInt(3)", json!(3)),
            ("NumberDecimal('1.10')", json!({"$numberDecimal": "1.10"})),
            ("Timestamp(1, 2)", json!({"$timestamp": {"t": 1, "i": 2}})),
            (
                "/a\\/b[/]/mi",
                json!({"$regularExpression": {"pattern": "a/b[/]", "options": "im"}}),
            ),
            ("-Infinity", json!({"$numberDouble": "-Infinity"})),
            ("0x1F", json!(31)),
            ("MaxKey", json!({"$maxKey": 1})),
            (
                "// note\n UUID('00112233-4455-6677-8899-aabbccddeeff')",
                json!({"$uuid": "00112233-4455-6677-8899-aabbccddeeff"}),
            ),
        ] {
            assert_eq!(ok(text), value, "{text}");
        }
    }

    #[test]
    fn javascript_and_broken_values_are_refused() {
        for text in [
            "x + 1",
            "{a: Date.now()}",
            "function() { return 1 }",
            "`a${b}`",
            "new Date()",
            "ObjectId()",
            "ObjectId('xyz')",
            "ISODate('tomorrow')",
            "{a: 1, a: 2}",
            "'open",
            "/open",
            "[1, 2",
            "1 2",
            "12abc",
            "010",
            "-08",
            "",
            "NumberInt(3000000000)",
        ] {
            assert!(parse_value(text).is_err(), "{text}");
        }
        assert!(parse_value(&"[".repeat(100_000)).is_err());
    }

    /// Saving a document that was only looked at must not change a type.
    #[test]
    fn shell_text_reads_back_as_the_same_types() {
        let document = json!({
            "_id": {"$oid": "65aabbccddeeff0011223344"},
            "int": 5,
            "long": {"$numberLong": "5"},
            "double": {"$numberDouble": "5.0"},
            "big": {"$numberDouble": "1e300"},
            "nan": {"$numberDouble": "NaN"},
            "signed": {"$numberDouble": "-NaN"},
            "decimal": {"$numberDecimal": "5.00"},
            "when": {"$date": "2024-02-29T23:59:59.999Z"},
            "bin": {"$binary": {"base64": "AAE=", "subType": "80"}},
            "ts": {"$timestamp": {"t": 1, "i": 2}},
            "re": {"$regularExpression": {"pattern": "a/\"b", "options": "i"}},
            "list": [[], {}, {"a.b": "x\ny"}],
            "min": {"$minKey": 1}
        });
        for indent in [true, false] {
            assert_eq!(ok(&to_shell(&document, indent)), document);
        }
    }

    #[test]
    fn dates_are_written_in_utc() {
        let text = |ms: i64| to_shell(&json!({"$date": {"$numberLong": ms.to_string()}}), false);
        assert_eq!(text(0), "ISODate(\"1970-01-01T00:00:00.000Z\")");
        assert_eq!(
            text(1_709_251_199_999),
            "ISODate(\"2024-02-29T23:59:59.999Z\")"
        );
        assert_eq!(text(-1), "ISODate(\"1969-12-31T23:59:59.999Z\")");
        assert_eq!(text(i64::MAX), format!("new Date({})", i64::MAX));
    }

    #[test]
    fn a_canonical_int_reads_back_as_a_whole_number() {
        assert_eq!(to_shell(&json!({"$numberInt": "7"}), false), "7");
        assert_eq!(to_shell(&json!({"$numberDouble": "7"}), false), "7.0");
    }
}
