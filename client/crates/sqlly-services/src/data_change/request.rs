//! The change request file: what will change, who asked, who agreed.
//!
//! The body is signed by its author. An approval signs the digest of that
//! exact body, so it covers the statement, the target, the table's shape and
//! the expected effect together; changing any of them voids it. Digests are
//! taken over the parsed body re-serialized in one fixed form, and unknown
//! fields are refused, so nothing in a file can go unsigned or unnoticed.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use sqlly_core::{ConnectionProfile, DatabaseType};

use super::catalog::hex::encode_lower;
use super::identity::{Identity, People, verify_signature};
use super::statement::StatementKind;
use super::{ChangeError, ChangeResult, refuse, storage};

/// One captured value as exact text; `None` is NULL.
pub type Cell = Option<String>;

pub const FORMAT: &str = "sqlly-change-request";
pub const VERSION: u32 = 1;
/// Ending of a request file's name.
pub const FILE_SUFFIX: &str = ".sqllychange.json";
/// Largest file accepted.
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
pub const DEFAULT_VALID_HOURS: i64 = 72;
const MAX_VALID_HOURS: i64 = 24 * 30;
/// Clocks on two machines may disagree this much.
const CLOCK_SKEW_MINUTES: i64 = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub engine: DatabaseType,
    /// `host:port`, or the file's path.
    pub address: String,
    pub database: String,
    /// An identity the server reports about itself, when it has one.
    pub server_id: Option<String>,
    pub schema: String,
    pub table: String,
    /// Digest of the table's columns, key, triggers and cascades.
    pub shape: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// The statement, sent exactly as written.
    Statement { sql: String },
    /// Puts back the values recorded by an earlier run.
    Restore {
        /// The request whose run is undone.
        of: Uuid,
        run: Uuid,
        /// What the undone statement did.
        undoes: StatementKind,
        /// Where the values being replaced came from. Missing is not known.
        #[serde(default)]
        sources: Option<Vec<Source>>,
    },
}

/// Where a changed column's new value comes from, so that a copy of a masked
/// value can stay masked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub column: String,
    /// The names in the expression that may be columns of the same table.
    pub reads: Vec<String>,
    /// Those of `reads` that are written `table.name`.
    #[serde(default)]
    pub of_row: Vec<String>,
    /// A SELECT of the expression, when it can read more than `reads` says:
    /// other tables, `*`, a whole row or what a function looks up. Empty when
    /// it cannot be followed at all.
    #[serde(default)]
    pub query: Option<String>,
}

/// One row, keyed. Cells line up with [`Effect::columns`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectRow {
    pub key: Vec<Cell>,
    /// `None` when the row does not exist before the change.
    pub before: Option<Vec<Cell>>,
    /// `None` when the row does not exist after it.
    pub after: Option<Vec<Cell>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    Update,
    Delete,
    /// Undo of a delete.
    Insert,
}

/// Something the reviewer should know, and undo cannot reverse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Warning {
    Trigger {
        name: String,
    },
    /// Rows of another table are deleted or changed by a foreign key.
    Cascade {
        table: String,
        action: String,
        rows: Option<u64>,
    },
    /// The value is decided when the change runs.
    DecidedAtRun {
        column: String,
    },
    FilterDecidedAtRun,
    /// A column SQLLY cannot store exactly, so a delete cannot be fully undone.
    NotRecorded {
        column: String,
    },
    /// This login may not be shown every trigger on the table.
    HiddenTriggers,
    /// An undo on a server other than the one that ran the change, such as a
    /// replica that took over at the same address.
    ServerChanged,
    /// This login may not be shown every foreign key that refers to the table,
    /// so rows elsewhere may be deleted or changed without a warning.
    HiddenForeignKeys,
    /// A row policy can hide rows of the table from this login. They are
    /// neither counted nor changed.
    RowPolicy,
    /// This login may not see whether there is one.
    HiddenRowPolicies,
    /// Foreign key checks were off for this connection. SQLLY switches them on
    /// for its own session.
    KeyChecksWereOff,
    /// Only in the history: written by a newer version. A request with a kind
    /// this version does not know cannot be opened.
    #[serde(skip_deserializing)]
    Unrecognized,
    /// PostgreSQL: the session has the role `replica`, where neither foreign
    /// keys nor ordinary triggers do anything.
    ReplicaRole,
    /// Matching rows that already hold the new values.
    AlreadySet {
        rows: u64,
    },
    /// The database updates this column by itself (`ON UPDATE CURRENT_TIMESTAMP`).
    Automatic {
        column: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Effect {
    pub kind: EffectKind,
    pub key_columns: Vec<String>,
    pub columns: Vec<String>,
    /// Columns the change assigns.
    pub changed: Vec<String>,
    /// Exactly how many rows change.
    pub row_count: u64,
    /// Covers every row and every column, including hidden ones.
    pub before_digest: String,
    pub after_digest: String,
    /// The rows a reviewer sees; possibly fewer than `row_count`.
    pub rows: Vec<EffectRow>,
    /// Columns whose values were left out of `rows`.
    pub hidden: Vec<String>,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestBody {
    pub format: String,
    pub version: u32,
    pub id: Uuid,
    pub created: DateTime<Utc>,
    pub expires: DateTime<Utc>,
    pub author: String,
    pub reason: String,
    pub ticket: Option<String>,
    pub second_person: bool,
    pub target: Target,
    pub change: Change,
    pub effect: Effect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signature {
    /// Compressed P-256 public key, base64.
    pub key: String,
    /// ECDSA P-256 signature, base64.
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub approved: bool,
    pub name: String,
    pub at: DateTime<Utc>,
    pub comment: String,
    pub signed: Signature,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeRequest {
    pub body: RequestBody,
    pub signed: Signature,
    pub decisions: Vec<Decision>,
    /// Added by whoever ran it, to hand back with the ticket.
    pub receipts: Vec<Receipt>,
}

/// Signed word of the person who ran the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub run: Uuid,
    pub at: DateTime<Utc>,
    pub name: String,
    /// False when the database never answered the commit.
    pub committed: bool,
    pub rows: u64,
    pub signed: Signature,
}

/// What the author adds to a preview.
#[derive(Debug, Clone)]
pub struct RequestDraft {
    pub reason: String,
    pub ticket: Option<String>,
    pub second_person: bool,
    pub valid_hours: i64,
    pub target: Target,
    pub change: Change,
    pub effect: Effect,
}

/// Where a request stands for the person looking at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalState {
    /// May run without a second person.
    NotRequired,
    Waiting,
    /// Someone signed, but their key is not one this computer trusts.
    UnknownApprover {
        name: String,
        key: String,
    },
    Approved {
        name: String,
        at: DateTime<Utc>,
    },
    Rejected {
        name: String,
        comment: String,
    },
}

pub(super) fn digest_parts(domain: &str, bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(domain.as_bytes());
    hash.update([0]);
    hash.update(bytes);
    hash.finalize().into()
}

/// Digest over rows, independent of the order they were read in. Every length
/// is written out, so no two different sets of cells share an encoding.
pub fn rows_digest<'a>(
    columns: &[String],
    rows: impl Iterator<Item = (&'a [Cell], Option<Vec<&'a Cell>>)>,
) -> String {
    let mut hash = Sha256::new();
    let field = |hash: &mut Sha256, cell: Option<&str>| match cell {
        None => hash.update([0]),
        Some(text) => {
            hash.update([1]);
            hash.update((text.len() as u64).to_le_bytes());
            hash.update(text.as_bytes());
        }
    };
    hash.update((columns.len() as u64).to_le_bytes());
    for column in columns {
        field(&mut hash, Some(column));
    }
    let mut encoded: Vec<[u8; 32]> = rows
        .map(|(key, cells)| {
            let mut row = Sha256::new();
            row.update((key.len() as u64).to_le_bytes());
            for cell in key {
                field(&mut row, cell.as_deref());
            }
            match cells {
                None => row.update([0]),
                Some(cells) => {
                    row.update([1]);
                    for cell in cells {
                        field(&mut row, cell.as_deref());
                    }
                }
            }
            row.finalize().into()
        })
        .collect();
    encoded.sort_unstable();
    hash.update((encoded.len() as u64).to_le_bytes());
    for row in encoded {
        hash.update(row);
    }
    encode_lower(&hash.finalize())
}

impl Effect {
    /// Claims a value for a column that is only decided when the change runs.
    fn guesses(&self) -> bool {
        self.warnings.iter().any(|w| match w {
            Warning::DecidedAtRun { column } => self
                .columns
                .iter()
                .position(|c| c == column)
                .is_some_and(|at| {
                    self.rows
                        .iter()
                        .filter_map(|r| r.after.as_ref())
                        .any(|cells| cells.get(at).is_some_and(Option::is_some))
                }),
            _ => false,
        })
    }

    /// Whether the file leaves out rows or values that the change touches, so
    /// that an approver does not see all of it.
    pub fn unseen(&self) -> bool {
        self.rows.len() as u64 != self.row_count
            || self.hidden.iter().any(|h| {
                self.kind != EffectKind::Update
                    || self.changed.contains(h)
                    || self.key_columns.contains(h)
            })
    }
}

impl RequestBody {
    fn bytes(&self) -> ChangeResult<Vec<u8>> {
        serde_json::to_vec(self).map_err(storage)
    }

    pub fn digest(&self) -> ChangeResult<[u8; 32]> {
        Ok(digest_parts("sqlly change request body v1", &self.bytes()?))
    }
}

/// What a decision signs: the request it is about and everything it says.
fn decision_digest(body: &[u8; 32], d: &Decision) -> ChangeResult<[u8; 32]> {
    let said = serde_json::to_vec(&(
        encode_lower(body),
        d.approved,
        &d.name,
        d.at,
        &d.comment,
        &d.signed.key,
    ))
    .map_err(storage)?;
    Ok(digest_parts("sqlly change request decision v1", &said))
}

fn receipt_digest(body: &[u8; 32], r: &Receipt) -> ChangeResult<[u8; 32]> {
    let said = serde_json::to_vec(&(
        encode_lower(body),
        r.run,
        r.at,
        &r.name,
        r.committed,
        r.rows,
        &r.signed.key,
    ))
    .map_err(storage)?;
    Ok(digest_parts("sqlly change request receipt v1", &said))
}

pub(super) fn already_run() -> ChangeError {
    refuse(
        "services.data_change.errors.already_run",
        "This request already ran. Create a new one to change the data again",
    )
}

fn damaged() -> ChangeError {
    refuse(
        "services.data_change.errors.tampered",
        "This request was changed after it was signed, so its signatures no longer match. It cannot be approved or run",
    )
}

impl ChangeRequest {
    pub fn create(draft: RequestDraft, author: &Identity) -> ChangeResult<Self> {
        let reason = draft.reason.trim().to_string();
        if reason.is_empty() {
            return Err(refuse(
                "services.data_change.errors.no_reason",
                "Say why this change is needed",
            ));
        }
        if draft.effect.row_count == 0 {
            return Err(refuse(
                "services.data_change.errors.no_rows",
                "No rows match, so there is nothing to request",
            ));
        }
        let created = now();
        let body = RequestBody {
            format: FORMAT.into(),
            version: VERSION,
            id: Uuid::new_v4(),
            created,
            expires: created + Duration::hours(draft.valid_hours.clamp(1, MAX_VALID_HOURS)),
            author: author.name.clone(),
            reason,
            ticket: draft
                .ticket
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
            second_person: draft.second_person,
            target: draft.target,
            change: draft.change,
            effect: draft.effect,
        };
        let signed = author.sign(&body.digest()?);
        Ok(ChangeRequest {
            body,
            signed,
            decisions: Vec::new(),
            receipts: Vec::new(),
        })
    }

    pub fn parse(text: &str) -> ChangeResult<Self> {
        let request: ChangeRequest = serde_json::from_str(text).map_err(|error| {
            let detail = error.to_string();
            refuse(
                "services.data_change.errors.not_a_request",
                format!("This is not a change request SQLLY can read: {detail}"),
            )
            .with_arg("detail", detail)
        })?;
        if request.body.format != FORMAT || request.body.version != VERSION {
            return Err(refuse(
                "services.data_change.errors.version",
                "This request was made by another version of SQLLY. Update both sides and create it again",
            ));
        }
        request.verify_signatures()?;
        if request.body.effect.guesses() {
            return Err(damaged());
        }
        Ok(request)
    }

    pub fn read(path: &std::path::Path) -> ChangeResult<Self> {
        let size = std::fs::metadata(path).map_err(storage)?.len();
        if size > MAX_FILE_BYTES {
            return Err(storage("the file is too large"));
        }
        Self::parse(&std::fs::read_to_string(path).map_err(storage)?)
    }

    pub fn to_json(&self) -> ChangeResult<String> {
        serde_json::to_string_pretty(self).map_err(storage)
    }

    pub fn write(&self, path: &std::path::Path) -> ChangeResult<()> {
        super::store::write_private(path, self.to_json()?.as_bytes())
    }

    /// Every signature in the file belongs to its key and to this content.
    /// Says nothing about whether those keys are trusted.
    pub fn verify_signatures(&self) -> ChangeResult<()> {
        let digest = self.body.digest()?;
        if !verify_signature(&self.signed, &digest) {
            return Err(damaged());
        }
        for decision in &self.decisions {
            if !verify_signature(&decision.signed, &decision_digest(&digest, decision)?) {
                return Err(damaged());
            }
        }
        for receipt in &self.receipts {
            if !verify_signature(&receipt.signed, &receipt_digest(&digest, receipt)?) {
                return Err(damaged());
            }
        }
        Ok(())
    }

    /// What `me` says about a run, ready to add to the file.
    pub(super) fn receipt(
        &self,
        me: &Identity,
        run: Uuid,
        committed: bool,
    ) -> ChangeResult<Receipt> {
        let mut receipt = Receipt {
            run,
            at: now(),
            name: me.name.clone(),
            committed,
            rows: self.body.effect.row_count,
            signed: Signature {
                key: me.public_key(),
                signature: String::new(),
            },
        };
        receipt.signed = me.sign(&receipt_digest(&self.body.digest()?, &receipt)?);
        Ok(receipt)
    }

    pub fn check_time(&self, at: DateTime<Utc>) -> ChangeResult<()> {
        let skew = Duration::minutes(CLOCK_SKEW_MINUTES);
        let body = &self.body;
        if body.created > at + skew
            || body.expires > body.created + Duration::hours(MAX_VALID_HOURS)
        {
            return Err(refuse(
                "services.data_change.errors.clock",
                "This request's dates do not make sense on this computer. Check the clock, then create it again",
            ));
        }
        if at > body.expires {
            return Err(refuse(
                "services.data_change.errors.expired",
                "This request has expired. Preview the change again and create a new one",
            ));
        }
        Ok(())
    }

    /// Adds the signed decision of `person`. The author can never decide.
    pub fn decide(&mut self, person: &Identity, approved: bool, comment: &str) -> ChangeResult<()> {
        self.verify_signatures()?;
        self.check_time(now())?;
        if approved && person.public_key() == self.signed.key {
            return Err(refuse(
                "services.data_change.errors.own_request",
                "You wrote this request, so someone else has to approve it",
            ));
        }
        let mut decision = Decision {
            approved,
            name: person.name.clone(),
            at: now(),
            comment: comment.trim().to_string(),
            signed: Signature {
                key: person.public_key(),
                signature: String::new(),
            },
        };
        let digest = decision_digest(&self.body.digest()?, &decision)?;
        decision.signed = person.sign(&digest);
        self.decisions.push(decision);
        Ok(())
    }

    /// Where the request stands. `people` are the keys trusted here, `me` the
    /// local identity. Any valid rejection by a trusted person or the author
    /// stops the request, whatever else was signed.
    pub fn approval(
        &self,
        required: bool,
        people: &People,
        me: Option<&Identity>,
    ) -> ApprovalState {
        let my_key = me.map(Identity::public_key);
        let trusted_name = |key: &str| {
            people.name_of(key).or_else(|| {
                me.filter(|_| my_key.as_deref() == Some(key))
                    .map(|me| me.name.as_str())
            })
        };
        let known = |key: &str| trusted_name(key).is_some();
        for d in self.decisions.iter().filter(|d| !d.approved) {
            if known(&d.signed.key) || d.signed.key == self.signed.key {
                return ApprovalState::Rejected {
                    name: self.shown_name(&d.signed.key, &d.name, people),
                    comment: d.comment.clone(),
                };
            }
        }
        if !required && !self.body.second_person {
            return ApprovalState::NotRequired;
        }
        let mut unknown = None;
        for d in self.decisions.iter().filter(|d| d.approved) {
            // One person holding two keys under one trusted name is still
            // one person.
            let same_person = d.signed.key == self.signed.key
                || matches!(
                    (trusted_name(&d.signed.key), trusted_name(&self.signed.key)),
                    (Some(a), Some(b)) if a.trim().to_lowercase() == b.trim().to_lowercase()
                );
            if same_person {
                continue;
            }
            if known(&d.signed.key) {
                return ApprovalState::Approved {
                    name: self.shown_name(&d.signed.key, &d.name, people),
                    at: d.at,
                };
            }
            unknown = Some((d.name.clone(), d.signed.key.clone()));
        }
        match unknown {
            Some((name, key)) => ApprovalState::UnknownApprover { name, key },
            None => ApprovalState::Waiting,
        }
    }

    /// The name this computer trusts for a key; a name in the file is only a
    /// claim.
    fn shown_name(&self, key: &str, claimed: &str, people: &People) -> String {
        people.name_of(key).unwrap_or(claimed).to_string()
    }

    /// Everything that must hold before a run, apart from the database.
    pub fn check_runnable(
        &self,
        policy_requires_second: bool,
        people: &People,
        me: Option<&Identity>,
    ) -> ChangeResult<ApprovalState> {
        self.verify_signatures()?;
        self.check_time(now())?;
        // The history on this computer cannot know about runs elsewhere; the
        // file does, if it came back.
        if self.receipts.iter().any(|r| r.committed) {
            return Err(already_run());
        }
        let required = policy_requires_second || self.body.second_person;
        let state = self.approval(policy_requires_second, people, me);
        let error = match &state {
            ApprovalState::NotRequired | ApprovalState::Approved { .. } => None,
            ApprovalState::Rejected { name, .. } => Some(
                refuse(
                    "services.data_change.errors.rejected",
                    format!("{name} rejected this request"),
                )
                .with_arg("name", name.clone()),
            ),
            ApprovalState::Waiting => Some(refuse(
                "services.data_change.errors.not_approved",
                "This change needs the approval of a second person first",
            )),
            ApprovalState::UnknownApprover { name, .. } => Some(
                refuse(
                    "services.data_change.errors.unknown_approver",
                    format!(
                        "It was approved by {name}, whose key is not in your list of trusted people. Compare the key's fingerprint with them, then add it"
                    ),
                )
                .with_arg("name", name.clone()),
            ),
        };
        if let Some(error) = error {
            return Err(error);
        }
        let author_known = people.name_of(&self.signed.key).is_some()
            || me.is_some_and(|me| me.public_key() == self.signed.key);
        if required && !author_known {
            return Err(refuse(
                "services.data_change.errors.unknown_author",
                format!(
                    "The author's key ({}) is not in your list of trusted people, so SQLLY cannot tell whether the author and the approver are two people",
                    self.body.author
                ),
            )
            .with_arg("name", self.body.author.clone()));
        }
        Ok(state)
    }

    pub fn file_name(&self) -> String {
        let id = self.body.id.simple().to_string();
        let table: String = self
            .body
            .target
            .table
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .take(40)
            .collect();
        format!("{table}-{}{FILE_SUFFIX}", &id[..8])
    }
}

/// Now, to the second, so a file reads back exactly.
pub(super) fn now() -> DateTime<Utc> {
    let now = Utc::now();
    DateTime::from_timestamp(now.timestamp(), 0).unwrap_or(now)
}

/// The address part of a target.
pub(super) fn address(profile: &ConnectionProfile) -> String {
    use sqlly_core::ConnectionKind::{DuckDbFile, SqliteFile};
    match profile.database_type.connection_kind() {
        SqliteFile | DuckDbFile => {
            let path = if profile.database_type == DatabaseType::Sqlite {
                sqlly_engines::sqlite::database_path(profile)
            } else {
                sqlly_engines::duckdb::database_path(profile)
            }
            .unwrap_or_default();
            std::fs::canonicalize(&path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(path)
        }
        _ => {
            let server = format!("{}:{}", profile.server.trim().to_lowercase(), profile.port);
            match route(profile) {
                via if via.is_empty() => server,
                via => format!("{server} via {via}"),
            }
        }
    }
}

/// The hops in front of the server. Behind a tunnel `localhost` can be any
/// machine. Names no people: a request file is sent around.
fn route(profile: &ConnectionProfile) -> String {
    let chain = profile.inline_transport();
    let mut hops = Vec::new();
    if let Some(proxy) = &chain.proxy {
        hops.push(format!("proxy {}:{}", proxy.host.trim(), proxy.port));
    }
    if let Some(ssh) = &chain.ssh {
        for hop in ssh.jump.iter().chain([&ssh.target]) {
            hops.push(format!("ssh {}:{}", hop.host.trim(), hop.port));
        }
    }
    if let Some(kube) = &chain.kube {
        hops.push(format!(
            "kubernetes {}/{}/{:?}/{}:{}",
            kube.context.as_deref().unwrap_or("current context"),
            kube.namespace,
            kube.target_kind,
            kube.target_name,
            kube.remote_port
        ));
    }
    if let Some(ssm) = &chain.ssm {
        hops.push(format!(
            "ssm {}/{}/{}",
            ssm.region.as_deref().unwrap_or("default region"),
            ssm.target,
            ssm.remote_host.as_deref().unwrap_or("itself")
        ));
    }
    hops.join(", ").to_lowercase()
}

impl Target {
    /// Whether `here` is the database this request was written for.
    pub(super) fn check_same(&self, here: &Target) -> ChangeResult<()> {
        // A cloned server can keep its original's identity, so the address
        // counts too, even when both identities are known.
        let same_server = self.address == here.address
            && match (&self.server_id, &here.server_id) {
                (Some(a), Some(b)) => a == b,
                // Refused below, with a reason of its own.
                _ => true,
            };
        let same = self.engine == here.engine
            && same_server
            && self.database == here.database
            && self.schema == here.schema
            && self.table == here.table;
        if !same {
            let wanted = format!("{} · {}", self.address, self.database);
            return Err(refuse(
                "services.data_change.errors.other_target",
                format!("This request was made for {wanted}, not for this connection"),
            )
            .with_arg("target", wanted));
        }
        if self.server_id.is_some() != here.server_id.is_some() {
            return Err(refuse(
                "services.data_change.errors.identity_one_sided",
                "The server said which one it is when this was previewed or does so now, but not both times, so SQLLY cannot tell whether it is the same server. Use a login with the same rights, or preview it again",
            ));
        }
        if self.shape != here.shape {
            return Err(refuse(
                "services.data_change.errors.shape_changed",
                "The table's columns, triggers or foreign keys are not the ones that were previewed: they changed, or this login sees others. Preview it again",
            ));
        }
        Ok(())
    }
}
