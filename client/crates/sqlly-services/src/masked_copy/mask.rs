//! Keyed, repeatable masking of single values.
//!
//! Everything here depends only on the secret, the kind of mask and the input,
//! so one value masks the same way in every table and every run.
//!
//! [`MaskKind::Format`] is a permutation: for a given layout (which positions
//! hold a letter, a digit or something else) two different inputs always give
//! two different outputs, which is what keeps unique and key columns valid.
//! The other kinds draw from word lists; on unique columns they append a
//! 60-bit token, and the writer stops if two still collide.

use std::sync::LazyLock;

use chrono::{Datelike, Duration, NaiveDate};
use hmac::{Hmac, KeyInit, Mac};
use regex::Regex;
use sha2::Sha256;
use sqlly_core::CellValue;

use super::names;
use super::plan::{ColumnRule, MaskKind};
use super::schema::{Column, TypeClass};

/// Shortest secret accepted. Short secrets can be guessed by masking likely
/// inputs and comparing.
pub const MIN_SECRET_CHARS: usize = 16;
const TOKEN_CHARS: usize = 12;
/// Below this a token no longer keeps large tables free of collisions.
pub const MIN_TOKEN_CHARS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretError {
    TooShort,
}

/// The user's secret, ready for use. It has no `Debug` output that shows it.
#[derive(Clone)]
pub struct MaskKey(Hmac<Sha256>);

impl std::fmt::Debug for MaskKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaskKey(..)")
    }
}

impl MaskKey {
    pub fn new(secret: &str) -> Result<Self, SecretError> {
        // Some Windows editors start a file with this mark.
        let secret = secret.trim_start_matches('\u{feff}').trim();
        if secret.chars().count() < MIN_SECRET_CHARS {
            return Err(SecretError::TooShort);
        }
        // HMAC accepts a key of any length.
        Ok(Self(
            Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key"),
        ))
    }

    /// A new random secret, 160 bits as text.
    pub fn generate_secret() -> String {
        let mut out = String::with_capacity(32);
        for _ in 0..2 {
            push_base32(
                &mut out,
                u128::from_be_bytes(rand::random::<[u8; 16]>()),
                16,
            );
        }
        out
    }

    /// A short value for plan files, to notice that a run uses another secret.
    pub fn check_value(&self) -> String {
        hex(&self.digest("check", &[])[..4])
    }

    /// Recognises a text again without holding it.
    pub(super) fn fingerprint(&self, parts: &[&str]) -> String {
        let parts: Vec<&[u8]> = parts.iter().map(|part| part.as_bytes()).collect();
        hex(&self.digest("accepted", &parts)[..16])
    }

    fn digest(&self, label: &str, parts: &[&[u8]]) -> [u8; 32] {
        let mut mac = self.0.clone();
        mac.update(label.as_bytes());
        for part in parts {
            mac.update(&(part.len() as u64).to_be_bytes());
            mac.update(part);
        }
        mac.finalize().into_bytes().into()
    }

    fn number(&self, label: &str, parts: &[&[u8]]) -> u128 {
        let digest = self.digest(label, parts);
        u128::from_be_bytes(digest[..16].try_into().expect("16 bytes"))
    }

    /// Keyed hash of a value, for remembering originals without keeping them.
    pub fn remember(&self, value: &str) -> [u8; 16] {
        self.digest("seen", &[value.as_bytes()])[..16]
            .try_into()
            .expect("16 bytes")
    }

    /// A permutation of `0..size`: a Feistel network over the next even
    /// number of bits, walked until the result lands inside the range.
    fn permute(&self, tweak: &[u8], value: u128, size: u128) -> u128 {
        debug_assert!(value < size);
        if size < 2 {
            return value;
        }
        let bits = (128 - (size - 1).leading_zeros()).max(2);
        let half = bits.div_ceil(2);
        let mask = (1u128 << half) - 1;
        let mut current = value;
        loop {
            let (mut left, mut right) = (current >> half, current & mask);
            for round in 0u8..10 {
                let next = left
                    ^ (self.number("feistel", &[tweak, &[round], &right.to_be_bytes()]) & mask);
                left = right;
                right = next;
            }
            current = (left << half) | right;
            if current < size {
                return current;
            }
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn push_base32(out: &mut String, mut value: u128, chars: usize) {
    const ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    for _ in 0..chars {
        out.push(char::from(ALPHABET[(value & 31) as usize]));
        value >>= 5;
    }
}

/// What a column asks of its masked values. Columns joined by a relationship
/// share one shape, so they also share their results.
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub class: TypeClass,
    pub max_chars: Option<usize>,
    pub max_integer: Option<i64>,
    pub unique: bool,
    /// Values that differ only by case are different values.
    pub case_sensitive: bool,
    /// Spaces at the end do not count when values are compared.
    pub pads: bool,
}

impl Shape {
    pub fn of(column: &Column) -> Self {
        Self {
            class: column.class,
            max_chars: column.max_chars,
            max_integer: column.max_integer,
            unique: column.unique,
            case_sensitive: column.case_sensitive,
            pads: column.pads,
        }
    }

    /// The tightest of two shapes.
    pub fn and(&self, other: &Self) -> Self {
        fn least<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        }
        Self {
            class: self.class,
            max_chars: least(self.max_chars, other.max_chars),
            max_integer: least(self.max_integer, other.max_integer),
            unique: self.unique || other.unique,
            case_sensitive: self.case_sensitive && other.case_sensitive,
            pads: self.pads || other.pads,
        }
    }
}

/// Why a rule cannot be used on a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Misfit {
    /// The kind does not produce values of this type.
    Type,
    /// The result would not fit the length.
    Length,
    /// The kind cannot keep a unique column unique.
    Unique,
    /// The fixed value or value list is missing or not valid for the type.
    Value,
}

/// One column's mask, checked against its shape.
#[derive(Debug, Clone)]
pub struct Masker {
    rule: ColumnRule,
    shape: Shape,
    keep: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Masked {
    /// NULL, blank, a zero date: there is nothing in it to mask.
    Nothing,
    /// Left as it was: a keep pattern matched, or the rule is Keep.
    Kept,
    Changed(CellValue),
}

impl Masker {
    pub fn new(rule: &ColumnRule, shape: Shape) -> Result<Self, Misfit> {
        check_fit(rule, &shape)?;
        Ok(Self {
            keep: rule.keep.iter().map(|p| p.trim().to_lowercase()).collect(),
            rule: rule.clone(),
            shape,
        })
    }

    /// Whether a JSON field name is masked along with the values.
    pub fn masks_field(&self, name: &str) -> bool {
        !self.rule.fields.iter().any(|field| field == name)
            && (self.rule.mask_fields || personal_field(name))
    }

    /// Whether somebody said this field name can be copied.
    pub fn approves_field(&self, name: &str) -> bool {
        self.rule.fields.iter().any(|field| field == name)
    }

    pub fn kind(&self) -> MaskKind {
        self.rule.mask
    }

    /// Masks one value. `link` is the value of the rule's `by` column, for
    /// date shifts that keep intervals within one person's rows. NULL stays
    /// NULL and blank text stays blank.
    pub fn apply(&self, key: &MaskKey, value: &CellValue, link: Option<&CellValue>) -> Masked {
        if matches!(value, CellValue::Null) {
            return Masked::Nothing;
        }
        if self.rule.mask == MaskKind::Keep {
            return Masked::Kept;
        }
        if self.rule.mask == MaskKind::Null {
            return Masked::Changed(CellValue::Null);
        }
        if matches!(value, CellValue::String(text) if text.trim().is_empty()) {
            return Masked::Nothing;
        }
        let text = plain_text(value);
        if !self.keep.is_empty() {
            let folded = text.to_lowercase();
            if self
                .keep
                .iter()
                .any(|pattern| crate::mcp::table_policy::matches_glob(pattern, &folded))
            {
                return Masked::Kept;
            }
        }
        match self.change(key, value, &text, link) {
            Some(masked) => Masked::Changed(masked),
            None => Masked::Nothing,
        }
    }

    /// What a mask is drawn from: the value as the database compares it, so
    /// that values it joins as equal get the same mask, in every table.
    fn seed(&self, text: &str) -> String {
        let unique = self.shape.unique;
        let text = if unique { text } else { text.trim() };
        comparable(text, self.shape.case_sensitive, self.shape.pads)
    }

    fn change(
        &self,
        key: &MaskKey,
        value: &CellValue,
        text: &str,
        link: Option<&CellValue>,
    ) -> Option<CellValue> {
        let seed = self.seed(text);
        let input = seed.as_bytes();
        Some(match self.rule.mask {
            MaskKind::Keep | MaskKind::Null | MaskKind::Follow | MaskKind::Undecided => {
                value.clone()
            }
            MaskKind::Constant => typed(
                self.rule.value.as_deref().unwrap_or_default(),
                self.shape.class,
            )
            .unwrap_or(CellValue::Null),
            MaskKind::Pick => {
                let choices = &self.rule.values;
                let at = key.number("pick", &[input]) % choices.len().max(1) as u128;
                choices
                    .get(at as usize)
                    .and_then(|choice| typed(choice, self.shape.class))
                    .unwrap_or(CellValue::Null)
            }
            MaskKind::Format => self.format(key, value, text),
            MaskKind::Hash => self.hash(key, input),
            MaskKind::DateShift => {
                let seed = link
                    .filter(|value| !matches!(value, CellValue::Null))
                    .map_or_else(
                        || text.trim().to_lowercase(),
                        |value| plain_text(value).to_lowercase(),
                    );
                let days = self.rule.days.unwrap_or(DEFAULT_SHIFT_DAYS);
                shift_value(key, seed.as_bytes(), value, text, days)?
            }
            MaskKind::Filler => CellValue::String(filler(key, input, text.chars().count())),
            MaskKind::Redact => CellValue::String(clip(redact(text), self.shape.max_chars)),
            MaskKind::Json => {
                CellValue::String(mask_json(key, text, &|name| self.masks_field(name)))
            }
            MaskKind::Email => CellValue::String(self.email(key, &seed)),
            MaskKind::Phone => CellValue::String(phone(key, text, self.shape.unique)),
            MaskKind::FullName
            | MaskKind::FirstName
            | MaskKind::LastName
            | MaskKind::Address
            | MaskKind::City
            | MaskKind::Company
                if !self.shape.unique =>
            {
                CellValue::String(self.words(key, text.trim().to_lowercase().as_bytes()))
            }
            MaskKind::FullName
            | MaskKind::FirstName
            | MaskKind::LastName
            | MaskKind::Address
            | MaskKind::City
            | MaskKind::Company => CellValue::String(self.words(key, input)),
        })
    }

    fn words(&self, key: &MaskKey, input: &[u8]) -> String {
        let mut draw = Draw::new(key, "words", input);
        let base = match self.rule.mask {
            MaskKind::FirstName => draw.word(names::FIRST).to_string(),
            MaskKind::LastName => draw.word(names::LAST).to_string(),
            MaskKind::Address => format!(
                "{} {} {}",
                1 + draw.below(980),
                draw.word(names::STREETS),
                draw.word(names::STREET_KINDS)
            ),
            MaskKind::City => format!(
                "{}{}",
                draw.word(names::CITY_STARTS),
                draw.word(names::CITY_ENDS)
            ),
            MaskKind::Company => format!(
                "{} {} {}",
                draw.word(names::COMPANY_WORDS),
                draw.word(names::COMPANY_WORDS),
                draw.word(names::COMPANY_KINDS)
            ),
            _ => format!("{} {}", draw.word(names::FIRST), draw.word(names::LAST)),
        };
        if !self.shape.unique {
            return clip(base, self.shape.max_chars);
        }
        // The token is what keeps the value unique, so the words give way.
        let room = self.shape.max_chars.unwrap_or(usize::MAX);
        let token = token(key, "words-token", input, room.min(TOKEN_CHARS));
        let words = clip(base, Some(room.saturating_sub(token.len() + 1)));
        if words.is_empty() {
            token
        } else {
            format!("{words} {token}")
        }
    }

    /// `anna.miller.<token>@example.com`. The token is always there, so an
    /// address matches across tables whether or not the column is unique, and
    /// example.com is reserved: mail to it goes nowhere. Two spellings of one
    /// address are one person: they get the same mask, with other capitals.
    fn email(&self, key: &MaskKey, seed: &str) -> String {
        let person = seed.trim().to_lowercase();
        let input = person.as_bytes();
        const DOMAIN: &str = "@example.com";
        let room = self.shape.max_chars.unwrap_or(usize::MAX);
        let token = token(
            key,
            "email",
            input,
            room.saturating_sub(DOMAIN.len()).min(TOKEN_CHARS),
        );
        let mut draw = Draw::new(key, "words", input);
        let name = format!(
            "{}.{}.",
            draw.word(names::FIRST).to_lowercase(),
            draw.word(names::LAST).to_lowercase()
        );
        let mut masked = if name.len() + token.len() + DOMAIN.len() <= room {
            format!("{name}{token}")
        } else {
            token
        };
        if person != seed {
            let mut bits = key.number("spelling", &[seed.as_bytes()]);
            masked = masked
                .chars()
                .map(|letter| {
                    let raise = bits & 1 == 1;
                    bits >>= u32::from(letter.is_ascii_alphabetic());
                    if raise {
                        letter.to_ascii_uppercase()
                    } else {
                        letter
                    }
                })
                .collect();
        }
        masked + DOMAIN
    }

    fn hash(&self, key: &MaskKey, input: &[u8]) -> CellValue {
        let digest = key.digest("hash", &[input]);
        match self.shape.class {
            TypeClass::Uuid => CellValue::String(uuid_from(&digest)),
            TypeClass::Binary => {
                let length = self.shape.max_chars.unwrap_or(32).min(32);
                CellValue::Bytes(digest[..length].to_vec())
            }
            _ => {
                let mut text = hex(&digest);
                text.truncate(self.shape.max_chars.unwrap_or(32).min(64));
                CellValue::String(text)
            }
        }
    }

    fn format(&self, key: &MaskKey, value: &CellValue, text: &str) -> CellValue {
        if let CellValue::I64(number) = value {
            return CellValue::I64(permute_integer(
                key,
                *number,
                self.shape.max_integer.unwrap_or(i64::MAX),
            ));
        }
        if let CellValue::F64(number) = value {
            let masked = permute_decimal(key, &number.to_string()).parse::<f64>();
            return CellValue::F64(masked.ok().filter(|n| n.is_finite()).unwrap_or(0.0));
        }
        if let Ok(id) = uuid::Uuid::try_parse(text) {
            return CellValue::String(permute_uuid(key, id, text));
        }
        if self.shape.class == TypeClass::Decimal {
            return CellValue::String(permute_decimal(key, text));
        }
        // Spaces at the end say nothing where the database ignores them.
        let kept = if self.shape.pads {
            text.trim_end_matches(' ').len()
        } else {
            text.len()
        };
        CellValue::String(permute_text(key, &text[..kept]) + &text[kept..])
    }
}

pub const DEFAULT_SHIFT_DAYS: u32 = 180;

fn check_fit(rule: &ColumnRule, shape: &Shape) -> Result<(), Misfit> {
    let text = shape.class == TypeClass::Text;
    let room = shape.max_chars.unwrap_or(usize::MAX);
    let temporal = matches!(shape.class, TypeClass::Date | TypeClass::DateTime);
    // Other types (arrays, hstore, network addresses, ranges) have a syntax
    // of their own, which a name or a line of filler text would break.
    let words = text || shape.class == TypeClass::Xml;
    match rule.mask {
        MaskKind::Keep | MaskKind::Null | MaskKind::Follow | MaskKind::Undecided => Ok(()),
        MaskKind::Constant => {
            let value = rule.value.as_deref().ok_or(Misfit::Value)?;
            if shape.unique {
                Err(Misfit::Unique)
            } else if typed(value, shape.class).is_none() {
                Err(Misfit::Value)
            } else if text && value.chars().count() > room {
                Err(Misfit::Length)
            } else {
                Ok(())
            }
        }
        MaskKind::Pick => {
            if rule.values.is_empty()
                || rule
                    .values
                    .iter()
                    .any(|value| typed(value, shape.class).is_none())
            {
                Err(Misfit::Value)
            } else if shape.unique {
                Err(Misfit::Unique)
            } else if text && rule.values.iter().any(|value| value.chars().count() > room) {
                Err(Misfit::Length)
            } else {
                Ok(())
            }
        }
        MaskKind::Format => {
            if matches!(
                shape.class,
                TypeClass::Text
                    | TypeClass::Integer
                    | TypeClass::Decimal
                    | TypeClass::Float
                    | TypeClass::Uuid
            ) {
                Ok(())
            } else {
                Err(Misfit::Type)
            }
        }
        MaskKind::Hash => match shape.class {
            TypeClass::Uuid => Ok(()),
            TypeClass::Text | TypeClass::Binary if shape.unique && room < 12 => Err(Misfit::Length),
            TypeClass::Text | TypeClass::Binary => Ok(()),
            _ => Err(Misfit::Type),
        },
        MaskKind::DateShift if !temporal => Err(Misfit::Type),
        MaskKind::DateShift if shape.unique => Err(Misfit::Unique),
        MaskKind::DateShift if rule.days == Some(0) => Err(Misfit::Value),
        MaskKind::DateShift => Ok(()),
        MaskKind::Json => {
            if shape.class == TypeClass::Json || (text && shape.max_chars.is_none()) {
                Ok(())
            } else {
                Err(Misfit::Type)
            }
        }
        _ if !words => Err(Misfit::Type),
        MaskKind::Filler | MaskKind::Redact if shape.unique => Err(Misfit::Unique),
        MaskKind::Email if room < "@example.com".len() + MIN_TOKEN_CHARS => Err(Misfit::Length),
        MaskKind::FullName
        | MaskKind::FirstName
        | MaskKind::LastName
        | MaskKind::Address
        | MaskKind::City
        | MaskKind::Company
            if shape.unique && room < MIN_TOKEN_CHARS =>
        {
            Err(Misfit::Length)
        }
        _ => Ok(()),
    }
}

/// Parses a plan's text into a value of the column's type.
fn typed(value: &str, class: TypeClass) -> Option<CellValue> {
    match class {
        TypeClass::Integer => value.trim().parse().ok().map(CellValue::I64),
        TypeClass::Float => value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(CellValue::F64),
        TypeClass::Decimal => value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(|_| CellValue::String(value.trim().to_string())),
        TypeClass::Bool => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(CellValue::Bool(true)),
            "false" | "0" => Some(CellValue::Bool(false)),
            _ => None,
        },
        TypeClass::Date | TypeClass::DateTime => {
            let date = value.trim().get(..10)?;
            NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
            Some(CellValue::String(value.trim().to_string()))
        }
        TypeClass::Uuid => uuid::Uuid::try_parse(value.trim())
            .ok()
            .map(|id| CellValue::String(id.to_string())),
        TypeClass::Json => serde_json::from_str::<serde_json::Value>(value)
            .ok()
            .map(|_| CellValue::String(value.to_string())),
        TypeClass::Binary => None,
        TypeClass::Text | TypeClass::Xml | TypeClass::Time | TypeClass::Other => {
            Some(CellValue::String(value.to_string()))
        }
    }
}

pub(super) fn plain_text(value: &CellValue) -> String {
    match value {
        CellValue::Null => String::new(),
        CellValue::Bool(flag) => flag.to_string(),
        CellValue::I64(number) => number.to_string(),
        CellValue::F64(number) => number.to_string(),
        CellValue::String(text) => text.clone(),
        CellValue::Bytes(bytes) => hex(bytes),
    }
}

/// Independent draws for one input.
struct Draw<'a> {
    key: &'a MaskKey,
    label: &'a str,
    input: &'a [u8],
    at: u8,
}

impl<'a> Draw<'a> {
    fn new(key: &'a MaskKey, label: &'a str, input: &'a [u8]) -> Self {
        Self {
            key,
            label,
            input,
            at: 0,
        }
    }

    fn below(&mut self, bound: usize) -> usize {
        let number = self.key.number(self.label, &[self.input, &[self.at]]);
        self.at += 1;
        (number % bound as u128) as usize
    }

    fn word(&mut self, list: &'static [&'static str]) -> &'static str {
        list[self.below(list.len())]
    }
}

fn token(key: &MaskKey, label: &str, input: &[u8], chars: usize) -> String {
    let mut out = String::with_capacity(chars);
    push_base32(&mut out, key.number(label, &[input]), chars);
    out
}

fn clip(text: String, max: Option<usize>) -> String {
    match max {
        Some(max) if text.chars().count() > max => text
            .chars()
            .take(max)
            .collect::<String>()
            .trim_end()
            .to_string(),
        _ => text,
    }
}

/// The form a value takes when the database compares it.
pub(super) fn comparable(text: &str, case_sensitive: bool, pads: bool) -> String {
    let text = if pads { text.trim_end() } else { text };
    if case_sensitive {
        text.to_string()
    } else {
        text.to_lowercase()
    }
}

/// A new id in the spelling of the old one: 32 digits stay 32 digits, and
/// braces, dashes and capitals stay where they were.
fn permute_uuid(key: &MaskKey, id: uuid::Uuid, text: &str) -> String {
    let start = if text.len() == 45 {
        "urn:uuid:".len()
    } else {
        0
    };
    let (prefix, body) = text.split_at(start);
    let has = |test: fn(&char) -> bool| body.chars().any(|c| test(&c));
    let upper = has(char::is_ascii_uppercase);
    let mut seed = id.to_string();
    if upper && has(char::is_ascii_lowercase) {
        // Mixed capitals: another spelling is another value to a column that
        // tells them apart.
        seed.push_str(body);
    }
    let masked = uuid_from(&key.digest("hash", &[seed.as_bytes()]));
    let mut digits = masked.chars().filter(char::is_ascii_hexdigit);
    let body = body.chars().map(|c| {
        if !c.is_ascii_hexdigit() {
            return c;
        }
        let digit = digits.next().unwrap_or(c);
        if upper {
            digit.to_ascii_uppercase()
        } else {
            digit
        }
    });
    prefix.chars().chain(body).collect()
}

fn uuid_from(digest: &[u8; 32]) -> String {
    uuid::Builder::from_custom_bytes(digest[..16].try_into().expect("16 bytes"))
        .into_uuid()
        .to_string()
}

/// Keeps the sign and the number of digits, and stays inside the column.
fn permute_integer(key: &MaskKey, value: i64, max: i64) -> i64 {
    let magnitude = u128::from(value.unsigned_abs());
    let digits = magnitude.checked_ilog10().unwrap_or(0);
    // Zero shares the one-digit numbers, but there is no minus zero.
    let low = match digits {
        0 => u128::from(value < 0),
        _ => 10u128.pow(digits),
    };
    let limit = u128::from(max.unsigned_abs());
    let high = (10u128.pow(digits + 1) - 1).min(limit).max(magnitude);
    let tweak = [b'i', digits as u8, u8::from(value < 0)];
    let masked = low + key.permute(&tweak, magnitude - low, high - low + 1);
    let masked = i64::try_from(masked).unwrap_or(i64::MAX);
    if value < 0 { -masked } else { masked }
}

fn permute_decimal(key: &MaskKey, text: &str) -> String {
    let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_digit).collect();
    // Beyond 38 digits, or with an exponent, fall back to digit by digit.
    if digits.is_empty()
        || digits.len() > 38
        || text
            .bytes()
            .any(|b| !b.is_ascii_digit() && !matches!(b, b'.' | b'-' | b'+'))
    {
        return permute_text(key, text);
    }
    let value = digits
        .iter()
        .fold(0u128, |total, digit| total * 10 + u128::from(digit - b'0'));
    // Leading zeros stay, so 0.50 stays below one.
    let zeros = digits.iter().take_while(|digit| **digit == b'0').count();
    let rest = digits.len() - zeros;
    if rest == 0 {
        return text.to_string();
    }
    let low = 10u128.pow(rest as u32 - 1);
    let layout: Vec<u8> = text
        .bytes()
        .map(|b| if b.is_ascii_digit() { b'0' } else { b })
        .chain([zeros as u8])
        .collect();
    let masked = low + key.permute(&layout, value - low, low * 9);
    let masked = format!("{masked:0width$}", width = digits.len());
    let mut next = masked.chars();
    text.chars()
        .map(|c| {
            if c.is_ascii_digit() {
                next.next().unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

/// Letters become letters and digits become digits, with case, punctuation
/// and length kept.
fn permute_text(key: &MaskKey, text: &str) -> String {
    const CHUNK: usize = 20;
    let folded = text.to_lowercase();
    let mut chars: Vec<char> = text.chars().collect();
    let mut layout = String::with_capacity(chars.len());
    let mut slots: Vec<(usize, u8, u8)> = Vec::with_capacity(chars.len());
    for (at, c) in chars.iter_mut().enumerate() {
        if c.is_ascii_digit() {
            slots.push((at, 10, *c as u8 - b'0'));
            layout.push('0');
        } else if c.is_ascii_alphabetic() {
            slots.push((at, 26, c.to_ascii_lowercase() as u8 - b'a'));
            layout.push('a');
        } else if !c.is_ascii() && !c.is_whitespace() {
            // Everything else outside ASCII, marks and signs included, does
            // not survive either. The layout holds the original, so two
            // values that differ only there still end up apart.
            layout.extend(c.to_lowercase());
            let pick = key.number("letter", &[folded.as_bytes(), &at.to_be_bytes()]);
            let letter = char::from(b'a' + (pick % 26) as u8);
            *c = if c.is_numeric() {
                char::from(b'0' + (pick % 10) as u8)
            } else if c.is_uppercase() {
                letter.to_ascii_uppercase()
            } else {
                letter
            };
        } else {
            layout.push(*c);
        }
    }
    let total = slots.len();
    let mut run = |range: std::ops::Range<usize>, pass: u8, around: &[u8]| -> Vec<u8> {
        let part = &mut slots[range.clone()];
        let size = part
            .iter()
            .fold(1u128, |size, slot| size * u128::from(slot.1));
        let value = part.iter().fold(0u128, |value, slot| {
            value * u128::from(slot.1) + u128::from(slot.2)
        });
        let tweak = key.digest(
            "chunk",
            &[
                layout.as_bytes(),
                &[pass],
                &range.start.to_be_bytes(),
                around,
            ],
        );
        let mut masked = key.permute(&tweak, value, size);
        for slot in part.iter_mut().rev() {
            slot.2 = (masked % u128::from(slot.1)) as u8;
            masked /= u128::from(slot.1);
        }
        slots.iter().map(|slot| slot.2).collect()
    };
    if total == 0 {
        return chars.into_iter().collect();
    }
    let starts: Vec<usize> = (0..total).step_by(CHUNK).collect();
    // Each part is permuted under what the parts before it already became,
    // then once more in the other direction, so every character depends on the
    // whole value while the mapping stays one-to-one.
    let mut state: Vec<u8> = Vec::new();
    for start in &starts {
        let before = state.get(..*start).unwrap_or_default().to_vec();
        state = run(*start..(*start + CHUNK).min(total), 0, &before);
    }
    if starts.len() > 1 {
        for start in starts.iter().rev() {
            let end = (*start + CHUNK).min(total);
            let after = state[end..].to_vec();
            state = run(*start..end, 1, &after);
        }
    }
    for (at, radix, value) in slots {
        let base = if radix == 10 { b'0' } else { b'a' };
        let masked = char::from(base + value);
        chars[at] = if chars[at].is_ascii_uppercase() {
            masked.to_ascii_uppercase()
        } else {
            masked
        };
    }
    chars.into_iter().collect()
}

/// North American numbers move to the 555 exchange, which is not given to
/// subscribers apart from a few services. That leaves too few numbers for a
/// unique column, so those, numbers from elsewhere, and anything with other
/// text in it (a name, an extension) only keep the layout.
fn phone(key: &MaskKey, text: &str, unique: bool) -> String {
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    let national = match (digits.len(), digits.starts_with('1')) {
        (10, _) => Some(digits.as_str()),
        (11, true) => Some(&digits[1..]),
        _ => None,
    }
    .filter(|number| !number.starts_with(['0', '1']))
    .filter(|_| {
        text.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '+' | '-' | '(' | ')' | '.' | '/'))
    });
    let (Some(national), false) = (national, unique) else {
        return permute_text(key, text);
    };
    let seed = key.number("phone", &[national.as_bytes()]);
    let masked = format!("{:03}555{:04}", 200 + seed % 790, (seed >> 32) % 10_000);
    let mut next = masked.chars();
    let mut skip = digits.len() - national.len();
    text.chars()
        .map(|c| {
            if !c.is_ascii_digit() {
                c
            } else if skip > 0 {
                skip -= 1;
                c
            } else {
                next.next().unwrap_or(c)
            }
        })
        .collect()
}

/// The offset for `seed`, from `-span` to `span` days and never zero.
fn shift_days(key: &MaskKey, seed: &[u8], days: u32) -> i64 {
    let span = i64::from(days.max(1));
    let pick = (key.number("date", &[seed]) % (2 * span as u128)) as i64;
    if pick < span {
        pick - span
    } else {
        pick - span + 1
    }
}

/// `None` when there is no date to move.
fn shift_value(
    key: &MaskKey,
    seed: &[u8],
    value: &CellValue,
    text: &str,
    days: u32,
) -> Option<CellValue> {
    const DAY: i64 = 86_400;
    let offset = shift_days(key, seed, days);
    match value {
        // SQLite keeps dates as seconds or milliseconds since 1970, or as a
        // Julian day.
        CellValue::I64(0) => None,
        CellValue::I64(time) => {
            let unit = if time.unsigned_abs() < 100_000_000_000 {
                DAY
            } else {
                DAY * 1000
            };
            Some(CellValue::I64(time.saturating_add(offset * unit)))
        }
        CellValue::F64(time) => {
            let unit = if time.abs() < 10_000_000.0 { 1 } else { DAY };
            Some(CellValue::F64(time + (offset * unit) as f64))
        }
        _ => shift_date(offset, text).map(CellValue::String),
    }
}

static TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?)?(?: ?(?:Z|[+-]\d{2}(?::?\d{2}(?::\d{2})?)?))?$",
    )
    .expect("built-in pattern")
});

/// Moves the date and leaves the time of day. `None` for zero dates and
/// infinity, which carry nothing to move.
fn shift_date(offset: i64, text: &str) -> Option<String> {
    let text = text.trim();
    let (head, tail) = text.split_at_checked(10).unwrap_or((text, ""));
    let plain = TIME.is_match(tail);
    if matches!(text, "infinity" | "-infinity") || head == "0000-00-00" && plain {
        return None;
    }
    // Anything that is not a plain date, which includes text in a SQLite date
    // column and years before Christ, gives way to a date drawn from it.
    let (date, tail) = match read_date(head) {
        Some(date) if plain => (date, tail),
        _ => (NaiveDate::default(), ""),
    };
    let common = 1900..=2078;
    let moved = date
        .checked_add_signed(Duration::days(offset))
        // The smallest range among the engines' date types.
        .filter(|moved| common.contains(&moved.year()) || !common.contains(&date.year()))
        .or_else(|| date.checked_add_signed(Duration::days(-offset)))
        .unwrap_or_default();
    Some(format!("{}{tail}", moved.format("%Y-%m-%d")))
}

/// MySQL also stores `1984-00-00` and `2023-02-31`. Those become a real day of
/// the same month before they move.
fn read_date(text: &str) -> Option<NaiveDate> {
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(date);
    }
    let mut parts = text.split('-').map(str::parse::<u32>);
    let (Some(Ok(year)), Some(Ok(month)), Some(Ok(day)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    NaiveDate::from_ymd_opt(year.max(1) as i32, month.clamp(1, 12), day.clamp(1, 28))
}

fn filler(key: &MaskKey, input: &[u8], length: usize) -> String {
    let mut out = String::with_capacity(length + 12);
    let mut state = key.number("filler", &[input]);
    let mut words = 0u32;
    while out.len() < length {
        if words > 0 {
            out.push(' ');
        }
        if words % 24 == 23 {
            state = key.number("filler", &[input, &words.to_be_bytes()]);
        }
        out.push_str(names::FILLER[(state % names::FILLER.len() as u128) as usize]);
        state /= names::FILLER.len() as u128;
        words += 1;
    }
    out.truncate(length);
    // A cut or a space at the end keeps the length: some columns check it.
    if out.ends_with(' ') {
        out.pop();
        out.push('.');
    }
    out
}

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"[\w.%+'-]+@[\w.-]+\.\w{2,}", "[email]"),
        (r"\b\d{3}-\d{2}-\d{4}\b", "[ssn]"),
        (
            r"\b[A-Z]{2}\d{2}(?: ?[A-Z0-9]{4}){2,7}(?: ?[A-Z0-9]{1,4})?\b",
            "[iban]",
        ),
        (r"\b(?:\d[ -]?){12,18}\d\b", "[card]"),
        (r"(?:\+|\b)\d[\d ().-]{7,}\d\b", "[phone]"),
        (r"\b\d{1,3}(?:\.\d{1,3}){3}\b", "[ip]"),
        (r"\beyJ[\w-]+\.[\w-]+\.[\w-]*", "[token]"),
        (r"\bAKIA[0-9A-Z]{16}\b", "[token]"),
        (r"(?i)\bbearer\s+[\w.~+/=-]{16,}", "[token]"),
        (r"\b(?:sk|pk|ghp|gho|xoxb|xoxp)[-_][\w-]{10,}", "[token]"),
    ]
    .into_iter()
    .map(|(pattern, label)| (Regex::new(pattern).expect("built-in pattern"), label))
    .collect()
});

/// Replaces what looks like an address, a number or a token inside text.
/// Names are not found: only a full replacement removes those.
pub(super) fn redact(text: &str) -> String {
    PATTERNS
        .iter()
        .fold(text.to_string(), |text, (pattern, label)| {
            pattern.replace_all(&text, *label).into_owned()
        })
}

/// Whether text that is left over after [`redact`] still says something.
pub(super) fn left_by_redact(redacted: &str) -> bool {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\[(?:email|ssn|iban|card|phone|ip|token)\]").expect("built-in pattern")
    });
    LABEL
        .replace_all(redacted, "")
        .chars()
        .any(char::is_alphanumeric)
}

/// `Anna Miller`, but also `In Progress`: enough to ask.
pub(super) fn like_a_name(text: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    (2..=3).contains(&words.len())
        && words.iter().all(|word| {
            word.chars().next().is_some_and(char::is_uppercase)
                && word
                    .chars()
                    .all(|c| c.is_alphabetic() || matches!(c, '-' | '.' | '\'' | '’'))
        })
}

/// A JSON field name that is data: an address, a number, a person's name.
/// `status` and `first_name` describe the document and stay.
pub(super) fn personal_field(name: &str) -> bool {
    redact(name) != name
        || like_a_name(name)
        || name.chars().filter(|c| c.is_numeric()).count() >= 6
}

/// Every field name of a document, once per place it is used.
pub(super) fn each_field(value: &serde_json::Value, found: &mut dyn FnMut(&str)) {
    match value {
        serde_json::Value::Object(fields) => fields.iter().for_each(|(name, item)| {
            found(name);
            each_field(item, found);
        }),
        serde_json::Value::Array(items) => items.iter().for_each(|item| each_field(item, found)),
        _ => {}
    }
}

fn mask_json(key: &MaskKey, text: &str, hides: &dyn Fn(&str) -> bool) -> String {
    fn walk(key: &MaskKey, value: &mut serde_json::Value, hides: &dyn Fn(&str) -> bool) {
        use serde_json::Value;
        match value {
            Value::String(text) => *text = permute_text(key, text),
            Value::Number(number) => {
                *number = match number.as_i64() {
                    Some(whole) => permute_integer(key, whole, i64::MAX).into(),
                    None => permute_decimal(key, &number.to_string())
                        .parse()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .unwrap_or_else(|| 0.into()),
                };
            }
            Value::Array(items) => items.iter_mut().for_each(|item| walk(key, item, hides)),
            Value::Object(fields) => {
                for (name, mut item) in std::mem::take(fields) {
                    walk(key, &mut item, hides);
                    let mut name = if hides(&name) {
                        permute_text(key, &name)
                    } else {
                        name
                    };
                    while fields.contains_key(&name) {
                        name.push('_');
                    }
                    fields.insert(name, item);
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(mut value) => {
            walk(key, &mut value, hides);
            value.to_string()
        }
        // A text column holding something else: mask it as text.
        Err(_) => permute_text(key, text),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn key() -> MaskKey {
        MaskKey::new("a test secret, long enough").expect("key")
    }

    #[test]
    fn a_secret_file_from_a_windows_editor_is_the_same_secret() {
        let saved = MaskKey::new("\u{feff}a test secret, long enough\r\n").expect("key");
        assert_eq!(saved.check_value(), key().check_value());
    }

    fn shape(class: TypeClass) -> Shape {
        Shape {
            class,
            max_chars: None,
            max_integer: None,
            unique: false,
            case_sensitive: true,
            pads: false,
        }
    }

    fn mask(kind: MaskKind, shape: Shape, value: &str) -> String {
        let masker = Masker::new(&ColumnRule::new(kind), shape).expect("fits");
        match masker.apply(&key(), &CellValue::String(value.into()), None) {
            Masked::Changed(value) => plain_text(&value),
            Masked::Nothing | Masked::Kept => value.to_string(),
        }
    }

    #[test]
    fn short_secrets_are_refused_and_the_check_value_tells_secrets_apart() {
        assert_eq!(MaskKey::new("  short  ").err(), Some(SecretError::TooShort));
        let other = MaskKey::new("another test secret here").expect("key");
        assert_ne!(key().check_value(), other.check_value());
        assert_eq!(key().check_value().len(), 8);
        assert!(!format!("{:?}", key()).contains("secret"));
        let generated = MaskKey::generate_secret();
        assert_eq!(generated.len(), 32);
        assert_ne!(generated, MaskKey::generate_secret());
    }

    #[test]
    fn permutations_are_one_to_one() {
        let key = key();
        for size in [2u128, 3, 10, 26, 97, 1000] {
            let seen: HashSet<u128> = (0..size).map(|v| key.permute(b"t", v, size)).collect();
            assert_eq!(seen.len() as u128, size);
            assert!(seen.iter().all(|value| *value < size));
        }
    }

    #[test]
    fn integers_keep_their_length_and_stay_unique_inside_the_column() {
        let key = key();
        let seen: HashSet<i64> = (0..10_000)
            .map(|v| permute_integer(&key, v, 32_767))
            .collect();
        assert_eq!(seen.len(), 10_000);
        for value in [2_000_000_000, 2_147_483_647, 1_000_000_000] {
            let masked = permute_integer(&key, value, 2_147_483_647);
            assert!(
                (1_000_000_000..=2_147_483_647).contains(&masked),
                "{masked}"
            );
        }
        let negative: HashSet<i64> = (-99..0).map(|v| permute_integer(&key, v, 127)).collect();
        assert!(negative.iter().all(|value| *value < 0));
        // Reaching the edges must not overflow.
        permute_integer(&key, i64::MAX, i64::MAX);
        permute_integer(&key, i64::MIN + 1, i64::MAX);
    }

    #[test]
    fn text_keeps_its_layout_and_stays_unique() {
        let key = key();
        let masked = permute_text(&key, "AB-1234/x");
        assert_eq!(masked.len(), 9);
        assert!(masked.starts_with(|c: char| c.is_ascii_uppercase()));
        assert_eq!(masked.as_bytes()[2], b'-');
        assert_eq!(masked.as_bytes()[7], b'/');
        assert!(masked[3..7].bytes().all(|b| b.is_ascii_digit()));
        let seen: HashSet<String> = (0..5_000)
            .map(|n| permute_text(&key, &format!("ACC{n:05}")))
            .collect();
        assert_eq!(seen.len(), 5_000);
        // Case differences do not change which letters come out.
        assert_eq!(
            permute_text(&key, "abc").to_uppercase(),
            permute_text(&key, "ABC")
        );
    }

    #[test]
    fn a_long_value_changes_everywhere_when_its_end_changes() {
        let key = key();
        let start = "a".repeat(40);
        let first = permute_text(&key, &format!("{start}b"));
        let second = permute_text(&key, &format!("{start}c"));
        assert_ne!(first[..20], second[..20]);
        assert_ne!(first[20..40], second[20..40]);
    }

    #[test]
    fn letters_outside_ascii_do_not_survive() {
        let masked = permute_text(&key(), "Žofie Müller 12");
        assert!(masked.is_ascii(), "{masked}");
        assert_eq!(masked.chars().count(), 15);
        assert_eq!(permute_text(&key(), "--"), "--");
    }

    #[test]
    fn decimals_keep_their_scale_and_size() {
        let key = key();
        let masked = permute_decimal(&key, "1234.50");
        assert_eq!(masked.len(), 7);
        assert_eq!(masked.as_bytes()[4], b'.');
        assert!(!masked.starts_with('0'));
        assert!(permute_decimal(&key, "0.05").starts_with("0.0"));
        assert_eq!(permute_decimal(&key, "0.00"), "0.00");
        assert!(permute_decimal(&key, "-7.1").starts_with('-'));
    }

    #[test]
    fn email_is_the_same_everywhere_and_goes_nowhere() {
        let plain = mask(MaskKind::Email, shape(TypeClass::Text), "Jo@Corp.com");
        let mut unique = shape(TypeClass::Text);
        unique.unique = true;
        assert_eq!(plain, mask(MaskKind::Email, unique.clone(), "Jo@Corp.com"));
        // Another spelling is the same person, and another value to a column
        // that tells them apart.
        let lower = mask(MaskKind::Email, unique, "jo@corp.com");
        assert_ne!(plain, lower);
        assert_eq!(plain.to_lowercase(), lower);
        assert!(plain.ends_with("@example.com"));
        let mut narrow = shape(TypeClass::Text);
        narrow.max_chars = Some(24);
        assert!(mask(MaskKind::Email, narrow, "jo@corp.com").len() <= 24);
    }

    #[test]
    fn unique_word_masks_carry_a_token_and_fit() {
        let mut tight = shape(TypeClass::Text);
        tight.unique = true;
        tight.max_chars = Some(20);
        let seen: HashSet<String> = (0..3_000)
            .map(|n| mask(MaskKind::Company, tight.clone(), &format!("Company {n}")))
            .collect();
        assert_eq!(seen.len(), 3_000);
        assert!(seen.iter().all(|name| name.chars().count() <= 20));
    }

    #[test]
    fn misfits_are_named() {
        let mut unique = shape(TypeClass::Text);
        unique.unique = true;
        let fit = |rule: &ColumnRule, shape: &Shape| Masker::new(rule, shape.clone()).err();
        let mut constant = ColumnRule::new(MaskKind::Constant);
        assert_eq!(fit(&constant, &unique), Some(Misfit::Value));
        constant.value = Some("x".into());
        assert_eq!(fit(&constant, &unique), Some(Misfit::Unique));
        assert_eq!(
            fit(&constant, &shape(TypeClass::Integer)),
            Some(Misfit::Value)
        );
        assert_eq!(
            fit(
                &ColumnRule::new(MaskKind::Email),
                &shape(TypeClass::Integer)
            ),
            Some(Misfit::Type)
        );
        let mut narrow = shape(TypeClass::Text);
        narrow.max_chars = Some(10);
        assert_eq!(
            fit(&ColumnRule::new(MaskKind::Email), &narrow),
            Some(Misfit::Length)
        );
        assert_eq!(
            fit(
                &ColumnRule::new(MaskKind::DateShift),
                &shape(TypeClass::Text)
            ),
            Some(Misfit::Type)
        );
    }

    #[test]
    fn null_empty_and_kept_values_are_left_alone() {
        let mut rule = ColumnRule::new(MaskKind::Email);
        rule.keep = vec!["*@ourcompany.com".into()];
        let masker = Masker::new(&rule, shape(TypeClass::Text)).expect("fits");
        let apply = |value: CellValue| masker.apply(&key(), &value, None);
        assert_eq!(apply(CellValue::Null), Masked::Nothing);
        assert_eq!(apply(CellValue::String("  ".into())), Masked::Nothing);
        assert_eq!(
            apply(CellValue::String("QA@OurCompany.com".into())),
            Masked::Kept
        );
        assert_ne!(apply(CellValue::String("a@b.com".into())), Masked::Kept);
    }

    #[test]
    fn dates_move_but_never_stay_and_can_keep_intervals() {
        let mut rule = ColumnRule::new(MaskKind::DateShift);
        rule.days = Some(3);
        let masker = Masker::new(&rule, shape(TypeClass::DateTime)).expect("fits");
        let link = CellValue::I64(42);
        let shift =
            |text: &str| match masker.apply(&key(), &CellValue::String(text.into()), Some(&link)) {
                Masked::Changed(value) => plain_text(&value),
                Masked::Nothing => text.to_string(),
                Masked::Kept => unreachable!(),
            };
        let day = |text: &str| NaiveDate::parse_from_str(&text[..10], "%Y-%m-%d").expect("date");
        let first = shift("2024-03-01T10:11:12.5");
        assert!(first.ends_with("T10:11:12.5"));
        assert_eq!(
            day(&shift("2024-03-09T00:00:00")) - day(&first),
            Duration::days(8)
        );
        for n in 1..=28 {
            let text = format!("2024-02-{n:02}");
            let moved = shift_date(shift_days(&key(), text.as_bytes(), 3), &text).expect("a date");
            let distance = (day(&moved) - day(&text)).num_days().abs();
            assert!((1..=3).contains(&distance), "{text} -> {moved}");
        }
        assert_eq!(shift("0000-00-00 00:00:00"), "0000-00-00 00:00:00");
        assert_eq!(shift("infinity"), "infinity");
    }

    #[test]
    fn free_text_loses_patterns_or_everything() {
        let text = "Call Jo on +1 (415) 555-2671 or jo@corp.com, SSN 123-45-6789, card 4111 1111 1111 1111 from 10.0.0.1";
        let redacted = redact(text);
        for secret in ["2671", "corp.com", "6789", "4111", "10.0.0.1"] {
            assert!(!redacted.contains(secret), "{redacted}");
        }
        assert!(redacted.contains("[email]") && redacted.contains("Call Jo"));
        let filled = mask(MaskKind::Filler, shape(TypeClass::Text), text);
        assert_eq!(filled.len(), text.len());
        assert!(!filled.contains("Jo"));
    }

    #[test]
    fn json_keeps_its_keys() {
        let masked = mask(
            MaskKind::Json,
            shape(TypeClass::Json),
            r#"{"name":"Jo Lee","age":41,"tags":["vip"],"ok":true,"none":null}"#,
        );
        let value: serde_json::Value = serde_json::from_str(&masked).expect("json");
        assert!(value["name"].is_string() && value["name"] != "Jo Lee");
        assert_eq!(value["ok"], true);
        assert!(value["none"].is_null());
        assert!((10..100).contains(&value["age"].as_i64().expect("age")));
        assert_ne!(value["tags"][0], "vip");
    }

    #[test]
    fn north_american_phones_use_the_555_exchange() {
        let masked = mask(MaskKind::Phone, shape(TypeClass::Text), "+1 (415) 867-5309");
        assert!(masked.starts_with("+1 ("), "{masked}");
        assert_eq!(&masked[9..12], "555");
        assert_ne!(
            mask(MaskKind::Phone, shape(TypeClass::Text), "+44 20 7946 0958"),
            "+44 20 7946 0958"
        );
    }

    #[test]
    fn uuids_stay_uuids_in_any_spelling() {
        let id = "6f9619ff-8b86-d011-b42d-00cf4fc964ff";
        let lower = mask(MaskKind::Format, shape(TypeClass::Uuid), id);
        assert!(uuid::Uuid::try_parse(&lower).is_ok());
        assert_eq!(
            mask(MaskKind::Format, shape(TypeClass::Text), &id.to_uppercase()),
            lower.to_uppercase()
        );
        assert_eq!(mask(MaskKind::Hash, shape(TypeClass::Uuid), id), lower);
    }
}
