//! Column types compared: does every value of the old type fit the new one,
//! and does the change make the server rewrite the table?

use super::engine::Family;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    Same,
    /// Every value still fits.
    Wider,
    /// Some value may be cut, rounded or refused.
    Narrower,
    /// The two types are too different to say.
    Unknown,
}

/// How much text or how many bytes a column holds.
#[derive(Clone, Debug, PartialEq)]
struct Size {
    /// `None` is without a limit.
    limit: Option<u64>,
    /// The limit counts bytes, as MySQL's `text` types do, not characters.
    bytes: bool,
    /// Always filled to its length, so blanks at the end are lost.
    padded: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    /// `national` holds every character, the plain kind of SQL Server only
    /// those of its code page.
    Text {
        size: Size,
        national: bool,
    },
    /// Bytes, and whether it is unsigned.
    Integer {
        bytes: u8,
        unsigned: bool,
    },
    /// Digits before and after the point; `None` is without a limit.
    Decimal {
        digits: Option<(i64, i64)>,
        unsigned: bool,
    },
    /// MySQL's `double(10,2)` has digits too.
    Float {
        bytes: u8,
        digits: Option<(i64, i64)>,
        unsigned: bool,
    },
    /// The first and the last year.
    Date {
        years: (u16, u16),
    },
    /// Fraction digits.
    Time {
        fraction: u64,
    },
    Timestamp {
        zone: bool,
        fraction: u64,
        years: (u16, u16),
    },
    Binary(Size),
    Enum(Vec<String>),
    Boolean,
    Other(String),
}

/// `base` in lower case with single spaces, and what stood in parentheses.
fn split(text: &str) -> (String, Vec<String>) {
    let text = text.trim();
    let (Some(open), Some(close)) = (text.find('('), text.rfind(')')) else {
        return (without_collation(words(text)), Vec::new());
    };
    if close < open {
        return (without_collation(words(text)), Vec::new());
    }
    let mut args = vec![String::new()];
    let mut quoted = false;
    for c in text[open + 1..close].chars() {
        match c {
            '\'' => {
                quoted = !quoted;
                args.last_mut().expect("never empty").push(c);
            }
            ',' if !quoted => args.push(String::new()),
            _ => args.last_mut().expect("never empty").push(c),
        }
    }
    let base = without_collation(words(&format!("{} {}", &text[..open], &text[close + 1..])));
    let args = args.iter().map(|a| a.trim().to_string()).collect();
    (base, args)
}

/// A baseline keeps the character set and collation behind the type;
/// [`letters`] reads them.
fn without_collation(mut base: String) -> String {
    for clause in [" character set ", " collate "] {
        if let Some(at) = base.find(clause) {
            base.truncate(at);
        }
    }
    base
}

/// The character set and the collation written behind a type, in lower case.
fn letters(text: &str) -> (Option<String>, Option<String>) {
    let behind = text.rfind(')').map_or(text, |at| &text[at + 1..]);
    let behind = format!(" {} ", words(behind));
    let after = |clause: &str| {
        let at = behind.find(clause)? + clause.len();
        behind[at..].split(' ').next().map(str::to_string)
    };
    let set = after(" character set ").map(|set| match set.as_str() {
        "utf8" => "utf8mb3".to_string(),
        _ => set,
    });
    let collation = after(" collate ")
        .map(|name| {
            // PostgreSQL's baseline has the schema too: `pg_catalog."C"`.
            let name = name.rsplit('.').next().unwrap_or_default();
            let name = name.trim_matches(['"', '[', ']']);
            match name.strip_prefix("utf8_") {
                Some(rest) => format!("utf8mb3_{rest}"),
                None => name.to_string(),
            }
        })
        .filter(|name| name != "default");
    (set, collation)
}

/// MySQL's character sets and the most bytes one character takes.
const SETS: [(&str, u64); 41] = [
    ("armscii8", 1),
    ("ascii", 1),
    ("big5", 2),
    ("binary", 1),
    ("cp1250", 1),
    ("cp1251", 1),
    ("cp1256", 1),
    ("cp1257", 1),
    ("cp850", 1),
    ("cp852", 1),
    ("cp866", 1),
    ("cp932", 2),
    ("dec8", 1),
    ("eucjpms", 3),
    ("euckr", 2),
    ("gb18030", 4),
    ("gb2312", 2),
    ("gbk", 2),
    ("geostd8", 1),
    ("greek", 1),
    ("hebrew", 1),
    ("hp8", 1),
    ("keybcs2", 1),
    ("koi8r", 1),
    ("koi8u", 1),
    ("latin1", 1),
    ("latin2", 1),
    ("latin5", 1),
    ("latin7", 1),
    ("macce", 1),
    ("macroman", 1),
    ("sjis", 2),
    ("swe7", 1),
    ("tis620", 1),
    ("ucs2", 2),
    ("ujis", 3),
    ("utf16", 4),
    ("utf16le", 4),
    ("utf32", 4),
    ("utf8mb3", 3),
    ("utf8mb4", 4),
];

fn bytes_of(set: &str) -> Option<u64> {
    SETS.iter().find(|(name, _)| *name == set).map(|(_, n)| *n)
}

/// The character set a type names, or the one its collation belongs to.
fn set_of(family: Family, text: &str) -> Option<String> {
    let (set, collation) = letters(text);
    set.or_else(|| {
        let collation = collation.filter(|_| family.is_mysql_like() || family == Family::Other)?;
        let set = collation.split('_').next()?;
        bytes_of(set).map(|_| set.to_string())
    })
}

/// Whether every character of one set has a place in the other. A new type
/// that names none says nothing.
fn set_fit(old: Option<&str>, new: Option<&str>) -> Fit {
    const WHOLE: [&str; 5] = ["utf8mb4", "utf16", "utf16le", "utf32", "gb18030"];
    const THREE_BYTES: [&str; 2] = ["utf8mb3", "ucs2"];
    match (old, new) {
        (_, None) => Fit::Same,
        (None, Some(_)) => Fit::Unknown,
        (Some(old), Some(new)) if old == new => Fit::Same,
        (Some("binary"), _) | (_, Some("binary")) => Fit::Unknown,
        (_, Some(new)) if WHOLE.contains(&new) => Fit::Wider,
        (Some(old), Some(new)) if THREE_BYTES.contains(&new) => {
            if THREE_BYTES.contains(&old) || bytes_of(old) == Some(1) {
                Fit::Wider
            } else if WHOLE.contains(&old) {
                Fit::Narrower
            } else {
                Fit::Unknown
            }
        }
        (Some("ascii"), Some("latin1")) => Fit::Wider,
        (Some(old), _) if WHOLE.contains(&old) || THREE_BYTES.contains(&old) => Fit::Narrower,
        _ => Fit::Unknown,
    }
}

fn words(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn kind(family: Family, text: &str) -> Kind {
    let (base, args) = split(text);
    let base = base.trim_start_matches("pg_catalog.");
    let unsigned = base.contains("unsigned");
    let bare = base
        .replace(" unsigned", "")
        .replace(" signed", "")
        .replace(" zerofill", "");
    let number = |at: usize| {
        args.get(at)
            .and_then(|a| a.split_whitespace().next())
            .and_then(|a| a.parse::<u64>().ok())
    };
    let integer = |bytes| Kind::Integer { bytes, unsigned };
    let sized = |limit, bytes, padded| Size {
        limit,
        bytes,
        padded,
    };
    let text_kind = |limit, national| Kind::Text {
        size: sized(limit, false, false),
        national,
    };
    let padded_text = |limit, national| Kind::Text {
        size: sized(Some(limit), false, true),
        national,
    };
    let text_in_bytes = |limit| Kind::Text {
        size: sized(Some(limit), true, false),
        national: true,
    };
    let bytes_kind = |limit| Kind::Binary(sized(limit, true, false));
    let digits = || {
        let precision = number(0)? as i64;
        let scale = number_or_zero(&args, 1);
        Some((precision - scale, scale))
    };
    let float = |bytes| Kind::Float {
        bytes,
        digits: digits().filter(|_| args.len() == 2),
        unsigned,
    };
    match bare.trim() {
        // In ClickHouse the number counts bits; elsewhere `int8` has 8 bytes.
        "int8" | "uint8" if family == Family::ClickHouse => Kind::Integer {
            bytes: 1,
            unsigned: bare.starts_with('u'),
        },
        "int16" | "uint16" if family == Family::ClickHouse => Kind::Integer {
            bytes: 2,
            unsigned: bare.starts_with('u'),
        },
        "int32" | "uint32" if family == Family::ClickHouse => Kind::Integer {
            bytes: 4,
            unsigned: bare.starts_with('u'),
        },
        "int64" | "uint64" if family == Family::ClickHouse => Kind::Integer {
            bytes: 8,
            unsigned: bare.starts_with('u'),
        },
        "serial" if family.is_mysql_like() => Kind::Integer {
            bytes: 8,
            unsigned: true,
        },
        "tinyint" => Kind::Integer {
            bytes: 1,
            unsigned: unsigned || family == Family::SqlServer,
        },
        "smallint" | "int2" | "smallserial" => integer(2),
        "mediumint" => integer(3),
        "int" | "integer" | "int4" | "serial" if family != Family::Oracle => integer(4),
        "bigint" | "int8" | "bigserial" => integer(8),
        "boolean" | "bool" if family.is_mysql_like() => integer(1),
        "boolean" | "bool" | "bit" if args.is_empty() => Kind::Boolean,
        "decimal" | "numeric" | "dec" | "number" => Kind::Decimal {
            digits: digits().or(match family {
                Family::MySql | Family::MariaDb => Some((10, 0)),
                Family::SqlServer => Some((18, 0)),
                _ => None,
            }),
            unsigned,
        },
        "real" if family.is_mysql_like() => float(8),
        "real" | "float4" | "binary_float" => float(4),
        // SQL Server's and PostgreSQL's `float(24)` is the small one, and so
        // is MySQL's plain `float`, and its `float(7,3)`.
        "float" => float(match (number(0), family.is_mysql_like()) {
            (_, true) if args.len() == 2 => 4,
            (Some(bits), _) if bits <= 24 => 4,
            (None, true) => 4,
            _ => 8,
        }),
        "double" | "double precision" | "float8" | "binary_double" => float(8),
        "varchar" | "character varying" | "char varying" => text_kind(
            text_limit(&args, matches!(family, Family::Postgres | Family::Other)),
            family != Family::SqlServer,
        ),
        "varchar2" | "nvarchar2" => text_kind(text_limit(&args, false), true),
        "nvarchar" | "national character varying" => text_kind(text_limit(&args, false), true),
        "char" | "character" | "bpchar" => {
            padded_text(number(0).unwrap_or(1), family != Family::SqlServer)
        }
        "nchar" | "national character" => padded_text(number(0).unwrap_or(1), true),
        // MySQL picks the smallest type that holds the length.
        "text" | "blob" if family.is_mysql_like() && !args.is_empty() => {
            Kind::Other(format!("{base}({})", args.join(",")))
        }
        "tinytext" => text_in_bytes(255),
        "text" if family.is_mysql_like() => text_in_bytes(65_535),
        "mediumtext" => text_in_bytes(16_777_215),
        "text" | "longtext" | "clob" | "ntext" | "string" | "citext" => {
            text_kind(None, family != Family::SqlServer || bare.trim() == "ntext")
        }
        // Oracle's DATE has a time of day.
        "date" if family == Family::Oracle => Kind::Timestamp {
            zone: false,
            fraction: 0,
            years: years(family, "date"),
        },
        "date" => Kind::Date {
            years: years(family, "date"),
        },
        "time" | "time without time zone" => Kind::Time {
            fraction: number(0).unwrap_or(default_fraction(family)),
        },
        "timestamp" | "timestamp without time zone" | "datetime" | "datetime2" | "datetime64" => {
            Kind::Timestamp {
                zone: false,
                fraction: match (family, bare.trim()) {
                    (Family::SqlServer, "datetime") => 3,
                    (Family::ClickHouse, "datetime64") => number(0).unwrap_or(3),
                    (Family::ClickHouse, _) => 0,
                    _ => number(0).unwrap_or(default_fraction(family)),
                },
                years: years(family, bare.trim()),
            }
        }
        "timestamptz" | "timestamp with time zone" | "datetimeoffset" => Kind::Timestamp {
            zone: true,
            fraction: number(0).unwrap_or(default_fraction(family)),
            years: years(family, bare.trim()),
        },
        "tinyblob" => bytes_kind(Some(255)),
        "blob" if family.is_mysql_like() => bytes_kind(Some(65_535)),
        "mediumblob" => bytes_kind(Some(16_777_215)),
        "bytea" | "blob" | "longblob" => bytes_kind(None),
        "binary" => Kind::Binary(sized(Some(number(0).unwrap_or(1)), true, true)),
        "varbinary" | "raw" => bytes_kind(text_limit(&args, false)),
        "enum" => Kind::Enum(args),
        _ => Kind::Other(format!("{base}({})", args.join(","))),
    }
}

/// The first and the last year a date type holds.
fn years(family: Family, base: &str) -> (u16, u16) {
    match (family, base) {
        (Family::SqlServer, "datetime") => (1753, 9999),
        (Family::SqlServer, _) => (1, 9999),
        (Family::MySql | Family::MariaDb, "timestamp") => (1970, 2038),
        (Family::MySql | Family::MariaDb, _) => (1000, 9999),
        (Family::ClickHouse, "datetime" | "timestamp") => (1970, 2106),
        (Family::ClickHouse, "datetime64") => (1900, 2299),
        (Family::ClickHouse, "date") => (1970, 2149),
        _ => (0, 9999),
    }
}

fn years_fit(old: (u16, u16), new: (u16, u16)) -> Fit {
    if old == new {
        Fit::Same
    } else if new.0 <= old.0 && old.1 <= new.1 {
        Fit::Wider
    } else {
        Fit::Narrower
    }
}

fn number_or_zero(args: &[String], at: usize) -> i64 {
    args.get(at).and_then(|a| a.parse().ok()).unwrap_or(0)
}

/// `varchar(max)` and PostgreSQL's plain `varchar` have no limit; elsewhere
/// the plain word means one character.
fn text_limit(args: &[String], unlimited_without: bool) -> Option<u64> {
    match args.first() {
        None if unlimited_without => None,
        None => Some(1),
        Some(arg) if arg.eq_ignore_ascii_case("max") => None,
        Some(arg) => arg.split_whitespace().next().and_then(|n| n.parse().ok()),
    }
}

fn default_fraction(family: Family) -> u64 {
    match family {
        Family::MySql | Family::MariaDb => 0,
        Family::SqlServer => 7,
        _ => 6,
    }
}

fn limit_fit(old: Option<u64>, new: Option<u64>) -> Fit {
    match (old, new) {
        (None, None) => Fit::Same,
        (_, None) => Fit::Wider,
        (None, Some(_)) => Fit::Narrower,
        (Some(old), Some(new)) => number_fit(old, new),
    }
}

fn number_fit<T: Ord>(old: T, new: T) -> Fit {
    match new.cmp(&old) {
        std::cmp::Ordering::Equal => Fit::Same,
        std::cmp::Ordering::Greater => Fit::Wider,
        std::cmp::Ordering::Less => Fit::Narrower,
    }
}

/// Both parts of a type changed: narrower if either is.
fn both(a: Fit, b: Fit) -> Fit {
    match (a, b) {
        (Fit::Narrower, _) | (_, Fit::Narrower) => Fit::Narrower,
        (Fit::Unknown, _) | (_, Fit::Unknown) => Fit::Unknown,
        (Fit::Same, Fit::Same) => Fit::Same,
        _ => Fit::Wider,
    }
}

/// `char` and `binary` drop or add what stands at the end.
fn padding_fit(old: &Size, new: &Size) -> Fit {
    match (old.padded, new.padded) {
        (false, true) => Fit::Unknown,
        (true, false) => Fit::Wider,
        _ => Fit::Same,
    }
}

/// `letter` is the most bytes a character of the new column takes, `other_set`
/// says that it has another character set than the old one.
fn text_size_fit(old: &Size, new: &Size, letter: u64, other_set: bool) -> Fit {
    let (Some(from), Some(to)) = (old.limit, new.limit) else {
        return limit_fit(old.limit, new.limit);
    };
    let needed = match (old.bytes, new.bytes) {
        (false, true) => from.saturating_mul(letter),
        (true, true) if other_set => from.saturating_mul(letter),
        (true, false) => from,
        _ => return number_fit(from, to),
    };
    if needed <= to {
        Fit::Wider
    } else {
        Fit::Narrower
    }
}

/// Negative numbers have no place in an unsigned column.
fn sign_fit(old: bool, new: bool) -> Fit {
    match (old, new) {
        (false, true) => Fit::Narrower,
        (true, false) => Fit::Wider,
        _ => Fit::Same,
    }
}

fn digits_fit(old: Option<(i64, i64)>, new: Option<(i64, i64)>) -> Fit {
    match (old, new) {
        (None, None) => Fit::Same,
        (_, None) => Fit::Wider,
        (None, Some(_)) => Fit::Narrower,
        (Some(old), Some(new)) => both(number_fit(old.0, new.0), number_fit(old.1, new.1)),
    }
}

fn integer_digits(bytes: u8) -> i64 {
    match bytes {
        1 => 3,
        2 => 5,
        3 => 8,
        4 => 10,
        _ => 20,
    }
}

pub fn fit(family: Family, old: &str, new: &str) -> Fit {
    // `VARCHAR2(50 BYTE)` holds fewer than 50 letters when some take several
    // bytes; without a word the session decides.
    let in_letters = |text: &str| {
        split(text)
            .1
            .first()
            .is_some_and(|a| a.to_ascii_lowercase().ends_with(" char"))
    };
    if family == Family::Oracle && in_letters(old) && !in_letters(new) {
        return Fit::Unknown;
    }
    let sets = (set_of(family, old), set_of(family, new));
    let (from, to) = (kind(family, old), kind(family, new));
    let carries_letters = holds_letters(&from) && holds_letters(&to);
    let letter = sets.1.as_deref().and_then(bytes_of).unwrap_or(4);
    let other_set = sets.0.is_some() && sets.1.is_some() && sets.0 != sets.1;
    let fits = kind_fit(from, to, letter, other_set);
    if carries_letters {
        both(fits, set_fit(sets.0.as_deref(), sets.1.as_deref()))
    } else {
        fits
    }
}

fn holds_letters(kind: &Kind) -> bool {
    match kind {
        Kind::Text { .. } | Kind::Enum(_) => true,
        // MySQL's `set('a','b')`.
        Kind::Other(text) => text.starts_with("set("),
        _ => false,
    }
}

fn kind_fit(old: Kind, new: Kind, letter: u64, other_set: bool) -> Fit {
    match (old, new) {
        (
            Kind::Text {
                size: old,
                national: from,
            },
            Kind::Text {
                size: new,
                national: to,
            },
        ) => {
            let national = match (from, to) {
                (true, false) => Fit::Narrower,
                (false, true) => Fit::Wider,
                _ => Fit::Same,
            };
            both(
                both(text_size_fit(&old, &new, letter, other_set), national),
                padding_fit(&old, &new),
            )
        }
        (old, new) if old == new => Fit::Same,
        (
            Kind::Integer {
                bytes: old,
                unsigned: from,
            },
            Kind::Integer {
                bytes: new,
                unsigned: to,
            },
        ) => match (from, to) {
            // Negative numbers have no place in an unsigned column, and the
            // upper half of an unsigned range needs a larger signed one.
            (false, true) => Fit::Narrower,
            (true, false) if new > old => Fit::Wider,
            (true, false) => Fit::Narrower,
            _ => number_fit(old, new),
        },
        (
            Kind::Decimal {
                digits: old,
                unsigned: from,
            },
            Kind::Decimal {
                digits: new,
                unsigned: to,
            },
        ) => both(digits_fit(old, new), sign_fit(from, to)),
        (
            Kind::Integer {
                bytes,
                unsigned: from,
            },
            Kind::Decimal {
                digits,
                unsigned: to,
            },
        ) => {
            let whole = match digits {
                Some((whole, _)) if whole < integer_digits(bytes) => Fit::Narrower,
                _ => Fit::Wider,
            };
            both(whole, sign_fit(from, to))
        }
        (
            Kind::Integer {
                bytes: old,
                unsigned: from,
            },
            Kind::Float {
                bytes: new,
                digits,
                unsigned: to,
            },
        ) => {
            // A float holds whole numbers exactly up to 24 or 53 bits.
            let whole = digits.is_none_or(|(whole, _)| whole >= integer_digits(old));
            let exact = if old < new && whole {
                Fit::Wider
            } else {
                Fit::Narrower
            };
            both(exact, sign_fit(from, to))
        }
        (
            Kind::Float {
                bytes: old,
                digits: shown,
                unsigned: from,
            },
            Kind::Float {
                bytes: new,
                digits,
                unsigned: to,
            },
        ) => both(
            both(number_fit(old, new), digits_fit(shown, digits)),
            sign_fit(from, to),
        ),
        (Kind::Boolean, Kind::Integer { .. }) => Fit::Wider,
        (
            Kind::Decimal { .. } | Kind::Float { .. },
            Kind::Integer { .. } | Kind::Float { .. } | Kind::Decimal { .. },
        )
        | (Kind::Integer { .. }, Kind::Boolean) => Fit::Narrower,
        (Kind::Time { fraction: old }, Kind::Time { fraction: new }) => number_fit(old, new),
        (
            Kind::Timestamp {
                zone: from,
                fraction: old,
                years: before,
            },
            Kind::Timestamp {
                zone: to,
                fraction: new,
                years: after,
            },
        ) if from == to => both(number_fit(old, new), years_fit(before, after)),
        (Kind::Timestamp { .. }, Kind::Date { .. } | Kind::Time { .. }) => Fit::Narrower,
        (Kind::Date { years: old }, Kind::Timestamp { years: new, .. }) => {
            both(Fit::Wider, years_fit(old, new))
        }
        (Kind::Binary(old), Kind::Binary(new)) => {
            both(limit_fit(old.limit, new.limit), padding_fit(&old, &new))
        }
        (Kind::Enum(old), Kind::Enum(new)) => {
            if old.iter().all(|value| new.contains(value)) {
                Fit::Wider
            } else {
                Fit::Narrower
            }
        }
        // Not every run of bytes is text.
        (Kind::Binary(_), Kind::Text { .. }) => Fit::Unknown,
        // Any other value can be written as text without a limit.
        (_, Kind::Text { size, .. }) if size.limit.is_none() => Fit::Wider,
        (Kind::Text { .. }, _) => Fit::Narrower,
        _ => Fit::Unknown,
    }
}

/// Whether a change from `old` to `new` may cut, round or refuse a value.
pub fn may_lose(family: Family, old: &str, new: &str) -> bool {
    matches!(fit(family, old, new), Fit::Narrower | Fit::Unknown)
}

pub fn is_text(family: Family, text: &str) -> bool {
    matches!(kind(family, text), Kind::Text { .. })
}

/// Whether a column of this type has a character set.
pub fn has_character_set(family: Family, text: &str) -> bool {
    holds_letters(&kind(family, text))
}

/// The type without the character set and collation behind it.
pub fn without_character_set(text: &str) -> &str {
    let behind = text.rfind(')').map_or(0, |at| at + 1);
    let tail = text[behind..].to_ascii_lowercase();
    let cut = [" character set ", " collate "]
        .iter()
        .filter_map(|clause| tail.find(clause))
        .min();
    cut.map_or(text, |at| &text[..behind + at])
}

/// Whether the change gives the column another collation, or may do so.
pub fn changes_collation(family: Family, old: &str, new: &str) -> bool {
    if !has_character_set(family, old) || !has_character_set(family, new) {
        return false;
    }
    let ((_, old), (set, new)) = (letters(old), letters(new));
    if !family.is_mysql_like() {
        return old != new;
    }
    match (old, new) {
        (old, Some(new)) => old != Some(new),
        // A character set alone brings its default collation.
        (Some(old), None) => {
            set.is_some_and(|set| default_collation(family, &set) != Some(old.as_str()))
        }
        (None, None) => false,
    }
}

/// The collation a character set brings, where it is the same on every server
/// that has the collation.
fn default_collation(family: Family, set: &str) -> Option<&'static str> {
    match (family, set) {
        (_, "latin1") => Some("latin1_swedish_ci"),
        (_, "ascii") => Some("ascii_general_ci"),
        (Family::MySql, "utf8mb4") => Some("utf8mb4_0900_ai_ci"),
        (Family::MySql, "utf8mb3") => Some("utf8mb3_general_ci"),
        _ => None,
    }
}

/// Whether PostgreSQL keeps the table's files as they are: the old type is
/// binary coercible to the new one, or only a limit was lifted.
pub fn postgres_keeps_files(old: &str, new: &str) -> bool {
    let fits = matches!(fit(Family::Postgres, old, new), Fit::Same | Fit::Wider);
    let padded = |text: &str| matches!(split(text).0.as_str(), "char" | "character" | "bpchar");
    match (kind(Family::Postgres, old), kind(Family::Postgres, new)) {
        (Kind::Text { .. }, Kind::Text { .. }) => {
            fits && !padded(old) && !padded(new) || split(old) == split(new)
        }
        // A new scale changes every stored number.
        (
            Kind::Decimal {
                digits: Some(old), ..
            },
            Kind::Decimal {
                digits: Some(new), ..
            },
        ) => old.1 == new.1 && fits,
        (Kind::Decimal { .. }, Kind::Decimal { digits: None, .. }) => true,
        (Kind::Timestamp { zone: from, .. }, Kind::Timestamp { zone: to, .. }) => {
            from == to && fits
        }
        (Kind::Time { .. }, Kind::Time { .. }) => fits,
        (old, new) => old == new,
    }
}

/// Whether InnoDB changes the column in place: values added at the end of an
/// ENUM, or a VARCHAR made longer, with the same character set. The number of
/// bytes that store the value or its length must not change.
pub fn mysql_extends_in_place(old: &str, new: &str) -> bool {
    let set = |text: &str| set_of(Family::MySql, text);
    if set(new).is_some() && set(old) != set(new) {
        return false;
    }
    if let (Kind::Enum(old), Kind::Enum(new)) = (kind(Family::MySql, old), kind(Family::MySql, new))
    {
        return new.starts_with(&old) && (old.len() < 256) == (new.len() < 256);
    }
    let limit = |text: &str| match split(text) {
        (base, args) if base == "varchar" => args.first().and_then(|n| n.parse::<u64>().ok()),
        _ => None,
    };
    let (Some(old), Some(new)) = (limit(old), limit(new)) else {
        return false;
    };
    // One to four bytes for each character.
    new >= old && (1..=4).all(|bytes| (old * bytes < 256) == (new * bytes < 256))
}

/// Whether SQL Server only notes a larger limit: the same variable-length type,
/// and not `max`, which is stored in another way.
pub fn sql_server_only_lengthens(old: &str, new: &str) -> bool {
    let limit = |text: &str| {
        let (base, args) = split(text);
        let limit = args.first().and_then(|n| n.parse::<u64>().ok())?;
        matches!(base.as_str(), "varchar" | "nvarchar" | "varbinary").then_some((base, limit))
    };
    match (limit(old), limit(new)) {
        (Some((from, old)), Some((to, new))) => from == to && new >= old,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_server_lengthens_a_column_without_touching_its_rows() {
        assert!(sql_server_only_lengthens("varchar(50)", "VARCHAR(100)"));
        for (old, new) in [
            ("varchar(50)", "varchar(max)"),
            ("varchar(50)", "nvarchar(100)"),
            ("varchar(100)", "varchar(50)"),
            ("char(5)", "char(10)"),
        ] {
            assert!(!sql_server_only_lengthens(old, new), "{old} {new}");
        }
    }

    #[test]
    fn narrowing_is_found_in_every_kind_of_type() {
        for (family, old, new) in [
            (Family::Postgres, "text", "varchar(100)"),
            (Family::Postgres, "character varying(200)", "varchar(100)"),
            (Family::Postgres, "bigint", "int4"),
            (Family::Postgres, "numeric(12,2)", "numeric(10,2)"),
            (Family::Postgres, "numeric(12,4)", "numeric(12,2)"),
            (Family::Postgres, "numeric", "numeric(12,2)"),
            (Family::Postgres, "timestamp(6)", "date"),
            (Family::Postgres, "double precision", "real"),
            (Family::Postgres, "text", "integer"),
            (Family::MySql, "int", "int unsigned"),
            (Family::MySql, "int unsigned", "int"),
            (Family::MySql, "enum('a','b,c')", "enum('a')"),
            (Family::MySql, "longtext", "text"),
            (Family::SqlServer, "nvarchar(50)", "varchar(50)"),
            (Family::SqlServer, "varchar(max)", "varchar(8000)"),
            (Family::SqlServer, "datetime2(7)", "datetime2(3)"),
            (Family::Oracle, "VARCHAR2(50 CHAR)", "VARCHAR2(20 CHAR)"),
        ] {
            assert_eq!(fit(family, old, new), Fit::Narrower, "{old} to {new}");
        }
    }

    #[test]
    fn widening_and_synonyms_are_not_narrowing() {
        for (family, old, new, expected) in [
            (Family::Postgres, "int4", "integer", Fit::Same),
            (Family::Postgres, "varchar", "text", Fit::Same),
            (Family::Postgres, "varchar(10)", "text", Fit::Wider),
            (Family::Postgres, "integer", "bigint", Fit::Wider),
            (Family::Postgres, "integer", "numeric(12,2)", Fit::Wider),
            (Family::MySql, "enum('a')", "enum('a','b')", Fit::Wider),
            (Family::MySql, "smallint unsigned", "int", Fit::Wider),
            (Family::Postgres, "uuid", "text", Fit::Wider),
            (Family::Postgres, "json", "jsonb", Fit::Unknown),
        ] {
            assert_eq!(fit(family, old, new), expected, "{old} to {new}");
        }
    }

    #[test]
    fn postgres_rewrites_only_when_the_stored_values_change() {
        assert!(postgres_keeps_files("varchar(10)", "varchar(20)"));
        assert!(postgres_keeps_files("varchar(10)", "text"));
        assert!(postgres_keeps_files("numeric(10,2)", "numeric(12,2)"));
        assert!(!postgres_keeps_files("numeric(10,2)", "numeric(12,3)"));
        assert!(!postgres_keeps_files("integer", "bigint"));
        assert!(!postgres_keeps_files("char(5)", "text"));
        assert!(!postgres_keeps_files("timestamp", "timestamptz"));
    }

    #[test]
    fn a_varchar_that_crosses_the_length_byte_is_copied() {
        assert!(mysql_extends_in_place("varchar(10)", "varchar(60)"));
        assert!(mysql_extends_in_place("varchar(300)", "varchar(500)"));
        assert!(!mysql_extends_in_place("varchar(200)", "varchar(300)"));
        // Four bytes for each character: 63 is the last that fits one byte.
        assert!(!mysql_extends_in_place("varchar(50)", "varchar(100)"));
        assert!(!mysql_extends_in_place("varchar(60)", "varchar(10)"));
    }

    #[test]
    fn an_enum_grows_in_place_only_at_its_end() {
        assert!(mysql_extends_in_place(
            "enum('a','b')",
            "ENUM('a', 'b', 'c')"
        ));
        assert!(!mysql_extends_in_place(
            "enum('a','b')",
            "enum('a','c','b')"
        ));
    }

    #[test]
    fn what_a_baseline_keeps_behind_a_type_does_not_hide_it() {
        let old = "varchar(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin";
        assert_eq!(fit(Family::MySql, old, "varchar(10)"), Fit::Narrower);
        let (letters, bytes) = ("VARCHAR2(50 CHAR)", "VARCHAR2(50 BYTE)");
        assert_eq!(fit(Family::Oracle, letters, bytes), Fit::Unknown);
        assert_eq!(fit(Family::Oracle, letters, letters), Fit::Same);
    }

    fn not_narrower<'a>(cases: &[(Family, &'a str, &'a str)]) -> Vec<(&'a str, &'a str, Fit)> {
        cases
            .iter()
            .map(|(family, old, new)| (*old, *new, fit(*family, old, new)))
            .filter(|(_, _, found)| *found != Fit::Narrower)
            .collect()
    }

    #[test]
    fn a_smaller_type_of_the_same_family_is_narrower() {
        let wrong = not_narrower(&[
            (Family::MySql, "longblob", "mediumblob"),
            (Family::MySql, "longblob", "blob"),
            (Family::MySql, "mediumblob", "blob"),
            (Family::MySql, "blob", "tinyblob"),
            (Family::MariaDb, "longblob", "blob"),
            // 255 bytes, and a letter can take four.
            (Family::MySql, "varchar(200)", "tinytext"),
            (Family::MySql, "serial", "int"),
            (Family::MySql, "decimal(10,2)", "decimal(10,2) unsigned"),
            (Family::MySql, "real", "float"),
            (Family::MySql, "double", "double(10,2)"),
            (Family::ClickHouse, "bigint", "Int8"),
        ]);
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn a_date_type_with_a_smaller_range_or_precision_is_narrower() {
        let wrong = not_narrower(&[
            (Family::MySql, "datetime", "timestamp"),
            (Family::MariaDb, "datetime(3)", "timestamp(3)"),
            (Family::MySql, "date", "timestamp"),
            (Family::SqlServer, "datetime2(3)", "datetime"),
            (Family::SqlServer, "datetime2(2)", "datetime"),
            (Family::SqlServer, "date", "datetime"),
            (Family::ClickHouse, "DateTime64(3)", "DateTime"),
            (Family::ClickHouse, "DateTime64(6)", "DateTime"),
        ]);
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn a_smaller_character_set_is_narrower() {
        let wide = "varchar(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin";
        let wrong = not_narrower(&[
            (Family::MySql, wide, "varchar(20) CHARACTER SET latin1"),
            (Family::MySql, wide, "varchar(20) CHARACTER SET utf8mb3"),
            (Family::MariaDb, wide, "varchar(20) CHARACTER SET utf8"),
        ]);
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn a_character_set_that_holds_every_character_is_not_narrower() {
        for (old, new, expected) in [
            ("latin1", "utf8mb4", Fit::Wider),
            ("utf8mb3", "utf8mb4", Fit::Wider),
            ("utf8", "utf8mb3", Fit::Same),
            ("latin1", "latin2", Fit::Unknown),
        ] {
            let of = |set| format!("varchar(20) CHARACTER SET {set}");
            assert_eq!(fit(Family::MySql, &of(old), &of(new)), expected, "{old}");
        }
        // The letters fit, their bytes need not.
        let (old, new) = ("text CHARACTER SET latin1", "text CHARACTER SET utf8mb4");
        assert_eq!(fit(Family::MySql, old, new), Fit::Narrower);
        assert_eq!(
            fit(Family::MySql, "varchar(50)", "tinytext"),
            Fit::Wider,
            "50 letters of four bytes"
        );
    }

    #[test]
    fn a_collation_is_compared_by_its_name() {
        let changes = changes_collation;
        let column = "varchar(9) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci";
        assert!(!changes(Family::MySql, column, column));
        assert!(!changes(
            Family::MySql,
            column,
            "varchar(9) CHARACTER SET utf8mb4"
        ));
        assert!(changes(
            Family::MySql,
            "varchar(9) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
            "varchar(9) CHARACTER SET utf8mb4"
        ));
        assert!(!changes(
            Family::Postgres,
            "text COLLATE pg_catalog.\"C\"",
            "text COLLATE C"
        ));
        assert!(changes(Family::Postgres, "text COLLATE C", "text"));
        assert!(!changes(Family::Postgres, "text", "text COLLATE default"));
        assert_eq!(
            without_character_set("enum('a collate b') CHARACTER SET latin1"),
            "enum('a collate b')"
        );
    }

    #[test]
    fn types_that_hold_more_are_wider() {
        for (family, old, new) in [
            (Family::MySql, "timestamp", "datetime"),
            (Family::MySql, "date", "datetime"),
            (Family::MySql, "blob", "longblob"),
            (Family::MySql, "float(7,3)", "double"),
            (Family::SqlServer, "datetime", "datetime2(3)"),
            (Family::SqlServer, "date", "datetime2(0)"),
            (Family::ClickHouse, "DateTime", "DateTime64(3)"),
            (Family::ClickHouse, "Int8", "Int64"),
        ] {
            assert_eq!(fit(family, old, new), Fit::Wider, "{old} to {new}");
        }
    }
}
