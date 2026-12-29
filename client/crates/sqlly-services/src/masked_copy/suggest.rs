//! First guesses for masking rules, for a person to review.

use std::collections::BTreeSet;

use sqlly_core::{CellValue, DisplayMessage};

use crate::mcp::pii::{PiiPolicy, is_sensitive_column};

use super::leak::long_number;
use super::mask::{Masker, like_a_name, plain_text, redact};
use super::messages::message;
use super::plan::{ColumnRule, CopyPlan, Groups, MaskKind, RowMode, TablePlan};
use super::schema::{Column, DatabaseSchema, TableId, TypeClass};

/// Rows read per table for suggestions.
pub const SAMPLE_ROWS: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub rule: ColumnRule,
    pub sensitive: bool,
    pub reason: DisplayMessage,
}

fn words_of(name: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut previous_lower = false;
    for c in name.chars() {
        if !c.is_alphanumeric() {
            words.push(String::new());
        } else {
            if c.is_uppercase() && previous_lower {
                words.push(String::new());
            }
            if let Some(word) = words.last_mut() {
                word.extend(c.to_lowercase());
            }
        }
        previous_lower = c.is_lowercase();
    }
    words.retain(|word| !word.is_empty());
    words
}

/// The mask a column name asks for, if the name suggests personal data.
pub(super) fn name_kind(name: &str) -> Option<MaskKind> {
    let words = words_of(name);
    let has = |word: &str| words.iter().any(|other| other == word);
    let any = |list: &[&str]| list.iter().any(|word| has(word));
    let compact = words.concat();
    // `email_verified`, `phone_type`, `address_id`: about the thing, not it.
    if words.last().is_some_and(|last| {
        [
            "id",
            "type",
            "count",
            "verified",
            "status",
            "kind",
            "enabled",
            "confirmed",
            "at",
            "code",
        ]
        .contains(&last.as_str())
    }) && !any(&[
        "zip", "postal", "post", "tax", "national", "passport", "ssn",
    ]) {
        return None;
    }
    if compact.contains("email") || compact.contains("mailaddress") {
        return Some(MaskKind::Email);
    }
    if any(&[
        "phone",
        "mobile",
        "cell",
        "tel",
        "telephone",
        "fax",
        "msisdn",
    ]) || compact.contains("phonenumber")
    {
        return Some(MaskKind::Phone);
    }
    if any(&[
        "password", "passwd", "pwd", "secret", "token", "apikey", "salt",
    ]) || compact.contains("passwordhash")
    {
        return Some(MaskKind::Hash);
    }
    if any(&["dob", "birthday", "birthdate"]) || (has("birth") && !any(&["place", "city"])) {
        return Some(MaskKind::DateShift);
    }
    if ["firstname", "givenname", "forename", "middlename"]
        .iter()
        .any(|word| compact.contains(word))
    {
        return Some(MaskKind::FirstName);
    }
    if ["lastname", "surname", "familyname", "maidenname"]
        .iter()
        .any(|word| compact.contains(word))
    {
        return Some(MaskKind::LastName);
    }
    if compact.contains("company")
        || compact.contains("organisation")
        || compact.contains("employer")
    {
        return Some(MaskKind::Company);
    }
    if any(&[
        "street", "address", "addr", "address1", "address2", "line1", "line2",
    ]) && !any(&["ip", "mac"])
    {
        return Some(MaskKind::Address);
    }
    if any(&["city", "town"]) {
        return Some(MaskKind::City);
    }
    if any(&[
        "zip",
        "zipcode",
        "postcode",
        "postal",
        "ip",
        "ipaddress",
        "iban",
        "licence",
        "license",
    ]) {
        return Some(MaskKind::Format);
    }
    let person = any(&[
        "customer",
        "contact",
        "user",
        "person",
        "patient",
        "employee",
        "member",
        "owner",
        "recipient",
        "cardholder",
        "full",
        "display",
        "guest",
        "client",
        "holder",
        "billing",
        "shipping",
        "username",
        "login",
        "nickname",
    ]);
    if (has("name") && person) || any(&["fullname", "username", "login", "nickname"]) {
        return Some(if any(&["username", "login", "user"]) {
            MaskKind::Format
        } else {
            MaskKind::FullName
        });
    }
    is_sensitive_column(name, &PiiPolicy::default()).then_some(MaskKind::Format)
}

/// Named after something people write.
fn named_as_text(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "note",
        "notes",
        "comment",
        "comments",
        "remark",
        "remarks",
        "memo",
        "message",
        "body",
        "description",
        "bio",
    ];
    words_of(name)
        .iter()
        .any(|word| WORDS.contains(&word.as_str()))
}

fn free_text(column: &Column) -> bool {
    column.class == TypeClass::Text
        && (column.max_chars.is_none_or(|max| max >= 400) || named_as_text(&column.name))
}

/// Whether a kept value is something a person may have written, with a name in
/// it that no pattern finds. A `text` column with a status in it is not.
pub(super) fn written_by_people(column: &Column, text: &str) -> bool {
    // Documents have names as values and as field names.
    let document = match column.class {
        TypeClass::Json | TypeClass::Xml => true,
        TypeClass::Text => text.trim_start().starts_with(['{', '[']),
        _ => false,
    };
    let sentence = named_as_text(&column.name) || text.split_whitespace().nth(1).is_some();
    column.allowed.is_empty()
        && !text.trim().is_empty()
        && (document || free_text(column) && sentence)
}

/// `assigned_to`, `created_by`: a few values, and each one a person.
fn names_people(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "agent",
        "approver",
        "assigned",
        "assignee",
        "author",
        "by",
        "contact",
        "creator",
        "customer",
        "doctor",
        "driver",
        "employee",
        "host",
        "manager",
        "nurse",
        "owner",
        "patient",
        "person",
        "rep",
        "representative",
        "reviewer",
        "salesperson",
        "seller",
        "staff",
        "student",
        "teacher",
        "user",
    ];
    words_of(name)
        .iter()
        .any(|word| WORDS.contains(&word.as_str()))
}

/// Suggests a rule from the name, the type and sampled values.
pub fn suggest(column: &Column, samples: &[CellValue]) -> Suggestion {
    let keep = |reason| Suggestion {
        rule: ColumnRule::new(MaskKind::Keep),
        sensitive: false,
        reason,
    };
    if let Some(kind) = name_kind(&column.name) {
        return Suggestion {
            rule: fitting(column, kind),
            sensitive: true,
            reason: message("suggestions.name_match", &[]),
        };
    }
    if column.display_masked {
        return Suggestion {
            rule: fitting(column, MaskKind::Format),
            sensitive: true,
            reason: message("suggestions.display_mask", &[]),
        };
    }
    let texts: Vec<String> = samples
        .iter()
        .filter(|value| !matches!(value, CellValue::Null))
        .map(plain_text)
        .filter(|text| !text.trim().is_empty())
        .collect();
    if column.class == TypeClass::Json {
        return Suggestion {
            rule: ColumnRule::new(MaskKind::Json),
            sensitive: true,
            reason: message("suggestions.free_text", &[]),
        };
    }
    let undecided = |reason| Suggestion {
        rule: ColumnRule::new(MaskKind::Undecided),
        sensitive: false,
        reason,
    };
    if column.class == TypeClass::Binary {
        return undecided(message("suggestions.binary", &[]));
    }
    // Nine digits and more: phone, tax and account numbers kept as numbers.
    let large = samples.iter().filter(|value| long_number(value)).count();
    let numeric = matches!(
        column.class,
        TypeClass::Integer | TypeClass::Decimal | TypeClass::Float
    );
    if numeric && !column.identity && large * 2 > texts.len() {
        return undecided(message("suggestions.large_numbers", &[]));
    }
    if !matches!(
        column.class,
        TypeClass::Text | TypeClass::Xml | TypeClass::Other
    ) || !column.allowed.is_empty()
    {
        return keep(message("suggestions.structural", &[]));
    }
    let hits = texts.iter().filter(|text| redact(text) != **text).count();
    if hits > 0 {
        let emails = texts
            .iter()
            .filter(|text| redact(text) == "[email]")
            .count();
        let phones = texts
            .iter()
            .filter(|text| redact(text) == "[phone]")
            .count();
        let kind = if emails * 2 > texts.len() {
            MaskKind::Email
        } else if phones * 2 > texts.len() {
            MaskKind::Phone
        } else if free_text(column) {
            MaskKind::Filler
        } else {
            MaskKind::Format
        };
        let percent = (hits * 100).div_ceil(texts.len()).to_string();
        return Suggestion {
            rule: fitting(column, kind),
            sensitive: true,
            reason: message("suggestions.value_match", &[("percent", &percent)]),
        };
    }
    if column.class != TypeClass::Text {
        return undecided(message("suggestions.unclear", &[]));
    }
    let distinct: BTreeSet<&str> = texts.iter().map(String::as_str).collect();
    // The ten people a ticket can be assigned to are few values as well.
    let names = distinct.iter().filter(|text| like_a_name(text)).count();
    if texts.len() >= 40
        && distinct.len() <= 12
        && names * 2 <= distinct.len()
        && !names_people(&column.name)
    {
        return keep(message(
            "suggestions.few_values",
            &[("count", &distinct.len().to_string())],
        ));
    }
    if free_text(column) {
        return Suggestion {
            rule: fitting(column, MaskKind::Filler),
            sensitive: true,
            reason: message("suggestions.free_text", &[]),
        };
    }
    undecided(message("suggestions.unclear", &[]))
}

/// `kind` if the column can take it, or the nearest mask that works.
fn fitting(column: &Column, kind: MaskKind) -> ColumnRule {
    let shape = super::mask::Shape::of(column);
    let nullable = column.nullable.then_some(MaskKind::Null);
    [kind, MaskKind::Format, MaskKind::Hash]
        .into_iter()
        .chain(nullable)
        .map(ColumnRule::new)
        .find(|rule| Masker::new(rule, shape.clone()).is_ok())
        .unwrap_or_else(|| ColumnRule::new(MaskKind::Undecided))
}

/// Adds every table and column the plan does not mention yet. Decisions
/// already made stay as they are. Returns the reasons, by table and column.
pub fn fill_plan(
    plan: &mut CopyPlan,
    schema: &DatabaseSchema,
    samples: &dyn Fn(&TableId, usize) -> Vec<CellValue>,
) -> std::collections::BTreeMap<(String, String), Suggestion> {
    let mut reasons = std::collections::BTreeMap::new();
    for table in schema.tables.values() {
        plan.tables.entry(table.id.to_string()).or_default();
    }
    let groups = Groups::new(plan, schema);
    for table in schema.tables.values() {
        let name = table.id.to_string();
        for (at, column) in table.columns.iter().enumerate() {
            if column.server_managed {
                continue;
            }
            let place = (table.id.clone(), column.name.clone());
            let follows = groups.leader(&place) != &place;
            let suggestion = if follows {
                Suggestion {
                    rule: ColumnRule::new(MaskKind::Follow),
                    sensitive: false,
                    reason: message("suggestions.reference", &[]),
                }
            } else {
                let mut suggestion = suggest(column, &samples(&table.id, at));
                // The leader's rule also has to suit the columns below it.
                if Masker::new(&suggestion.rule, groups.shape(schema, &place)).is_err() {
                    suggestion.rule = ColumnRule::new(MaskKind::Format);
                }
                suggestion.rule.suggested = suggestion.rule.mask == MaskKind::Keep;
                suggestion
            };
            if let Some(entry) = plan.tables.get_mut(&name) {
                entry
                    .columns
                    .entry(column.name.clone())
                    .or_insert_with(|| suggestion.rule.clone());
            }
            reasons.insert((name.clone(), column.name.clone()), suggestion);
        }
    }
    reasons
}

/// A starting point for a database nobody has planned yet: nothing is copied
/// until a starting table is chosen.
pub fn new_plan(schema: &DatabaseSchema) -> CopyPlan {
    let mut plan = CopyPlan::new(schema.engine);
    for table in schema.tables.values() {
        plan.tables.insert(
            table.id.to_string(),
            TablePlan {
                rows: RowMode::Related,
                ..TablePlan::default()
            },
        );
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(name: &str, max: Option<usize>) -> Column {
        let mut column = Column::new(name, "varchar", TypeClass::Text);
        column.max_chars = max;
        column
    }

    fn values(list: &[&str]) -> Vec<CellValue> {
        list.iter()
            .map(|value| CellValue::String((*value).into()))
            .collect()
    }

    #[test]
    fn names_lead_to_the_right_mask() {
        for (name, kind) in [
            ("EmailAddress", MaskKind::Email),
            ("mobile_phone", MaskKind::Phone),
            ("FirstName", MaskKind::FirstName),
            ("last_name", MaskKind::LastName),
            ("customer_name", MaskKind::FullName),
            ("date_of_birth", MaskKind::DateShift),
            ("billing_address", MaskKind::Address),
            ("City", MaskKind::City),
            ("postal_code", MaskKind::Format),
            ("password_hash", MaskKind::Hash),
            ("tax_id", MaskKind::Format),
            ("company_name", MaskKind::Company),
        ] {
            assert_eq!(name_kind(name), Some(kind), "{name}");
        }
        for name in [
            "address_id",
            "email_verified",
            "product_name",
            "status",
            "phone_type",
        ] {
            assert_eq!(name_kind(name), None, "{name}");
        }
    }

    #[test]
    fn values_speak_when_the_name_does_not() {
        let found = suggest(
            &text("contact", Some(80)),
            &values(&["a@corp.com", "b@corp.com", "c@corp.com"]),
        );
        assert_eq!(found.rule.mask, MaskKind::Email);
        assert!(found.sensitive);
        let mixed = suggest(
            &text("remarks", None),
            &values(&["call 415-555-2671 today", "nothing", "ok"]),
        );
        assert_eq!(mixed.rule.mask, MaskKind::Filler);
    }

    #[test]
    fn unclear_text_is_left_to_the_user() {
        let found = suggest(&text("label", Some(40)), &values(&["Desk", "Lamp"]));
        assert_eq!(found.rule.mask, MaskKind::Undecided);
        let codes: Vec<CellValue> = (0..60)
            .map(|n| CellValue::String(["new", "paid", "sent"][n % 3].into()))
            .collect();
        assert_eq!(
            suggest(&text("state", Some(10)), &codes).rule.mask,
            MaskKind::Keep
        );
        assert_eq!(
            suggest(&Column::new("total", "numeric", TypeClass::Decimal), &[])
                .rule
                .mask,
            MaskKind::Keep
        );
    }

    #[test]
    fn a_suggestion_always_fits_its_column() {
        assert_eq!(
            suggest(&text("email", Some(12)), &[]).rule.mask,
            MaskKind::Format
        );
        assert_eq!(
            suggest(&Column::new("dob", "varchar", TypeClass::Text), &[])
                .rule
                .mask,
            MaskKind::Format
        );
    }
}
