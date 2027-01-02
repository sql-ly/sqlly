//! What may leave this computer: every feature that can contact a host, the
//! offline switch, and the log of this session.
//!
//! It lives in the base crate so the engines, the AI clients and the apps ask
//! the same switch. [`admit`] is the only decision; the HTTP client in
//! `sqlly_ai::outbound` calls it for every request, and [`permit_program`]
//! covers other programs SQLLY starts. The policy is one small file, read
//! again every few seconds, so a running `sqlly-cli mcp` follows the switch
//! in the app. A file that cannot be read counts as offline.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

/// Turns offline mode on for every SQLLY process that sees it, over the file.
pub const OFFLINE_ENV: &str = "SQLLY_OFFLINE";
/// Another place for the policy file (tests, managed installs).
pub const POLICY_FILE_ENV: &str = "SQLLY_PRIVACY_FILE";

const REREAD_AFTER: Duration = Duration::from_secs(2);
const LOG_CAP: usize = 1_000;
/// Follows `Feature::Privacy` in `sqlly_core::release`, which this crate cannot
/// ask. A test in `sqlly-services` fails when the two differ.
pub const PRIVACY_IS_RELEASED: bool = true;

const NO_DATA_FOLDER: &str = "this user account has no application data folder";

/// Everything in SQLLY that can contact a host. A new network client needs
/// its own entry here, or `every_network_client_is_listed` fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Feature {
    AiChat,
    AiAutocomplete,
    AiSummary,
    AiReview,
    AiDecision,
    AiEmbeddings,
    AiSetup,
    ModelDownload,
    AgentCli,
    McpServers,
    MediaFetch,
    MapTiles,
    Updates,
    Account,
    AppStore,
    Feedback,
    ComponentDownload,
    DuckDbExtensions,
    CloudDiscovery,
    PublicIp,
    Webhooks,
    AuditCopies,
    TeamLibrary,
    CloudStorage,
    ICloudSync,
    Fabric,
    CloudSignIn,
    SecretManager,
    RelayConnection,
    TeamServer,
    ReportServer,
    DatabaseConnection,
}

/// What offline mode does to a feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfflineRule {
    /// Stopped, unless the address is this computer itself.
    LocalOnly,
    /// Stopped even when the address is this computer, because the program
    /// there goes on to the internet, or because what does the reading (DuckDB)
    /// cannot be held to this computer.
    Stopped,
    /// Part of a connection the user opened, so it keeps working.
    Connection,
    /// Not behind the switch yet. Shown as such, never as stopped.
    NotCovered,
}

/// What to do with one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Send,
    /// Send straight to this computer, past any proxy.
    SendLocal,
    Block,
}

impl Feature {
    pub const ALL: [Self; 32] = [
        Self::AiChat,
        Self::AiAutocomplete,
        Self::AiSummary,
        Self::AiReview,
        Self::AiDecision,
        Self::AiEmbeddings,
        Self::AiSetup,
        Self::ModelDownload,
        Self::AgentCli,
        Self::McpServers,
        Self::MediaFetch,
        Self::MapTiles,
        Self::Updates,
        Self::Account,
        Self::AppStore,
        Self::Feedback,
        Self::ComponentDownload,
        Self::DuckDbExtensions,
        Self::CloudDiscovery,
        Self::PublicIp,
        Self::Webhooks,
        Self::AuditCopies,
        Self::TeamLibrary,
        Self::CloudStorage,
        Self::ICloudSync,
        Self::Fabric,
        Self::CloudSignIn,
        Self::SecretManager,
        Self::RelayConnection,
        Self::TeamServer,
        Self::ReportServer,
        Self::DatabaseConnection,
    ];

    /// Stable id, never translated.
    pub fn id(self) -> &'static str {
        match self {
            Self::AiChat => "ai_chat",
            Self::AiAutocomplete => "ai_autocomplete",
            Self::AiSummary => "ai_summary",
            Self::AiReview => "ai_review",
            Self::AiDecision => "ai_decision",
            Self::AiEmbeddings => "ai_embeddings",
            Self::AiSetup => "ai_setup",
            Self::ModelDownload => "model_download",
            Self::AgentCli => "agent_cli",
            Self::McpServers => "mcp_servers",
            Self::MediaFetch => "media_fetch",
            Self::MapTiles => "map_tiles",
            Self::Updates => "updates",
            Self::Account => "account",
            Self::AppStore => "app_store",
            Self::Feedback => "feedback",
            Self::ComponentDownload => "component_download",
            Self::DuckDbExtensions => "duckdb_extensions",
            Self::CloudDiscovery => "cloud_discovery",
            Self::PublicIp => "public_ip",
            Self::Webhooks => "webhooks",
            Self::AuditCopies => "audit_copies",
            Self::TeamLibrary => "team_library",
            Self::CloudStorage => "cloud_storage",
            Self::ICloudSync => "icloud_sync",
            Self::Fabric => "fabric",
            Self::CloudSignIn => "cloud_sign_in",
            Self::SecretManager => "secret_manager",
            Self::RelayConnection => "relay_connection",
            Self::TeamServer => "team_server",
            Self::ReportServer => "report_server",
            Self::DatabaseConnection => "database_connection",
        }
    }

    pub fn offline_rule(self) -> OfflineRule {
        match self {
            Self::AiChat
            | Self::AiAutocomplete
            | Self::AiSummary
            | Self::AiReview
            | Self::AiDecision
            | Self::AiEmbeddings
            | Self::AiSetup
            | Self::McpServers
            | Self::MediaFetch
            | Self::MapTiles
            | Self::Updates
            | Self::Account
            | Self::Feedback
            | Self::ComponentDownload
            | Self::CloudDiscovery
            | Self::PublicIp
            | Self::Webhooks
            | Self::AuditCopies
            | Self::TeamLibrary => OfflineRule::LocalOnly,
            Self::ModelDownload
            | Self::AppStore
            | Self::AgentCli
            | Self::DuckDbExtensions
            | Self::CloudStorage
            | Self::ICloudSync => OfflineRule::Stopped,
            Self::Fabric => OfflineRule::NotCovered,
            Self::CloudSignIn
            | Self::SecretManager
            | Self::RelayConnection
            | Self::TeamServer
            | Self::ReportServer
            | Self::DatabaseConnection => OfflineRule::Connection,
        }
    }

    /// Sends text to a model. These go out through
    /// `sqlly_ai::outbound::send_to_model`, which previews and logs the body.
    pub fn is_model_call(self) -> bool {
        matches!(
            self,
            Self::AiChat
                | Self::AiAutocomplete
                | Self::AiSummary
                | Self::AiReview
                | Self::AiDecision
                | Self::AiEmbeddings
        )
    }

    /// Sends while the user works, without a click for each request.
    pub fn is_automatic(self) -> bool {
        matches!(
            self,
            Self::AiAutocomplete | Self::AiSummary | Self::AiDecision | Self::AiEmbeddings
        )
    }
}

/// When to show a model request before it goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiPreview {
    /// The first request of a session from a feature to a host elsewhere.
    #[default]
    FirstTime,
    /// Every request that leaves this computer.
    Elsewhere,
    /// Every request, to a model on this computer too.
    All,
    Never,
}

impl AiPreview {
    pub const ALL: [Self; 4] = [Self::FirstTime, Self::Elsewhere, Self::All, Self::Never];

    /// The name in the policy file and on the command line.
    pub fn id(self) -> &'static str {
        match self {
            Self::FirstTime => "first_time",
            Self::Elsewhere => "elsewhere",
            Self::All => "all",
            Self::Never => "never",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.id() == id)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Policy {
    pub offline: bool,
    pub ai_preview: AiPreview,
}

/// The policy in force and where it comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub policy: Policy,
    /// What the file says, without what the environment forces. The default
    /// while the file cannot be read.
    pub saved: Policy,
    /// [`OFFLINE_ENV`] is set, so the switch in the app cannot turn it off.
    pub forced_by_environment: bool,
    /// The policy file could not be read, so offline mode is on.
    pub problem: Option<String>,
}

/// One host contacted, or stopped, this session. Repeats in a row are counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub first: SystemTime,
    pub last: SystemTime,
    pub feature: Feature,
    /// The host, or the program for one that SQLLY started.
    pub target: String,
    pub sent: bool,
    pub times: u32,
}

#[derive(Default)]
struct State {
    status: Status,
    read_at: Option<Instant>,
    log: VecDeque<LogEntry>,
}

static STATE: Mutex<State> = Mutex::new(State {
    status: Status {
        policy: Policy {
            offline: false,
            ai_preview: AiPreview::FirstTime,
        },
        saved: Policy {
            offline: false,
            ai_preview: AiPreview::FirstTime,
        },
        forced_by_environment: false,
        problem: None,
    },
    read_at: None,
    log: VecDeque::new(),
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether this is a test that Cargo built, which must neither follow nor
/// change the settings of the person who runs it. Every crate's tests ask
/// here, so `cfg(test)` cannot tell. A release build never takes this path:
/// it would ignore the offline switch.
fn is_test_program() -> bool {
    cfg!(debug_assertions)
        && std::env::current_exe()
            .is_ok_and(|exe| exe.parent().is_some_and(|dir| dir.ends_with("deps")))
}

/// Where the policy is kept: the app's data folder, found as the `dirs` crate
/// finds it. `None` when the user has none.
pub fn policy_path() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(path) = set(POLICY_FILE_ENV) {
        return Some(PathBuf::from(path));
    }
    if is_test_program() {
        let name = format!("sqlly-privacy-tests-{}.json", std::process::id());
        return Some(std::env::temp_dir().join(name));
    }
    // A service may run without HOME; the account still has a home folder.
    let home = || std::env::home_dir().filter(|dir| !dir.as_os_str().is_empty());
    let data = if cfg!(target_os = "macos") {
        home()?.join("Library/Application Support")
    } else if cfg!(windows) {
        match set("APPDATA") {
            Some(dir) => PathBuf::from(dir),
            None => home()?.join("AppData").join("Roaming"),
        }
    } else {
        match set("XDG_DATA_HOME").map(PathBuf::from) {
            Some(dir) if dir.is_absolute() => dir,
            _ => home()?.join(".local/share"),
        }
    };
    Some(data.join("SQLLY").join("privacy.json"))
}

/// A missing file is the default policy. Anything else unreadable is an error.
fn read_policy(path: &Path) -> Result<Policy, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Policy::default()),
        Err(error) => Err(error.to_string()),
    }
}

fn write_policy(path: &Path, policy: Policy) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&policy).map_err(|error| error.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let partial = path.with_extension(format!("{}.part", std::process::id()));
    std::fs::write(&partial, text).map_err(|error| error.to_string())?;
    std::fs::rename(&partial, path).map_err(|error| {
        let _ = std::fs::remove_file(&partial);
        error.to_string()
    })
}

/// Read, change and write under a lock, so that two programs changing
/// different settings both keep their change.
fn change_policy_at(path: &Path, change: impl FnOnce(&mut Policy)) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    // A file of its own: the settings file is replaced, not written over.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path.with_extension("lock"))
        .map_err(|error| error.to_string())?;
    match lock.lock() {
        // Some network folders have no locks.
        Err(error) if error.kind() != std::io::ErrorKind::Unsupported => {
            return Err(error.to_string());
        }
        _ => {}
    }
    let mut policy = match std::fs::read(path) {
        // A damaged file says nothing, so the other settings start again.
        Ok(text) => serde_json::from_slice(&text).unwrap_or_default(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Policy::default(),
        Err(error) => return Err(error.to_string()),
    };
    change(&mut policy);
    write_policy(path, policy)
}

/// Any value but a plain "no" turns offline mode on, so a misspelled one does
/// not quietly leave a managed computer online.
fn env_says_offline(value: Option<&str>) -> bool {
    !matches!(
        value
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// An unreadable file means offline, with every model request shown first.
fn status_from(read: Result<Policy, String>, forced: bool) -> Status {
    let (mut policy, saved, problem) = match read {
        Ok(policy) => (policy, policy, None),
        Err(error) => (
            Policy {
                offline: true,
                ai_preview: AiPreview::All,
            },
            Policy::default(),
            Some(error),
        ),
    };
    policy.offline |= forced;
    Status {
        policy,
        saved,
        forced_by_environment: forced,
        problem,
    }
}

fn load_status() -> Status {
    let forced = std::env::var_os(OFFLINE_ENV);
    let forced = env_says_offline(
        forced
            .as_ref()
            .map(|value| value.to_string_lossy())
            .as_deref(),
    );
    let named = std::env::var_os(POLICY_FILE_ENV).is_some_and(|value| !value.is_empty());
    let path = policy_path().filter(|path| named || may_hold_policy(path));
    status_from(read_from(path.as_deref()), forced)
}

/// While the Privacy page is held back, nobody could save settings in a data
/// folder that cannot be opened, so that folder counts as empty. A file that is
/// there and cannot be read still counts as unreadable.
fn may_hold_policy(path: &Path) -> bool {
    PRIVACY_IS_RELEASED || std::fs::symlink_metadata(path).is_ok()
}

/// Settings that cannot be looked up are unreadable, not missing, once the
/// Privacy page can change them.
fn read_from(path: Option<&Path>) -> Result<Policy, String> {
    match path {
        Some(path) => read_policy(path),
        None if PRIVACY_IS_RELEASED => Err(NO_DATA_FOLDER.to_string()),
        None => Ok(Policy::default()),
    }
}

fn refreshed(state: &mut State) -> &Status {
    if state.read_at.is_none_or(|at| at.elapsed() > REREAD_AFTER) {
        state.status = load_status();
        state.read_at = Some(Instant::now());
    }
    &state.status
}

/// The policy in force now.
pub fn status() -> Status {
    let mut status = refreshed(&mut state()).clone();
    status.policy.offline |= OFFLINE_HERE.get() > 0;
    status
}

pub fn offline() -> bool {
    offline_now(&mut state())
}

fn offline_now(state: &mut State) -> bool {
    refreshed(state).policy.offline || OFFLINE_HERE.get() > 0
}

thread_local! {
    static OFFLINE_HERE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Offline mode for the current thread until this is dropped, whatever the
/// policy says. It lets a test prove that a feature asks the switch without
/// changing the settings of the tests beside it. It can only stop requests,
/// never allow one.
#[must_use]
pub struct OfflineHere(std::marker::PhantomData<*const ()>);

impl OfflineHere {
    pub fn start() -> Self {
        OFFLINE_HERE.set(OFFLINE_HERE.get() + 1);
        Self(std::marker::PhantomData)
    }
}

impl Drop for OfflineHere {
    fn drop(&mut self) {
        OFFLINE_HERE.set(OFFLINE_HERE.get().saturating_sub(1));
    }
}

/// Change the saved settings and use them from the next request on. `change`
/// gets what the file says now, so it touches only what the user chose, and
/// never saves what the environment forces.
pub fn change_policy(change: impl FnOnce(&mut Policy)) -> Result<Status, String> {
    let path = policy_path().ok_or(NO_DATA_FOLDER)?;
    change_policy_at(&path, change)?;
    let mut state = state();
    state.read_at = None;
    Ok(refreshed(&mut state).clone())
}

/// Whether `host` is this computer: `localhost` or a loopback address.
pub fn is_this_computer(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

fn decide(offline: bool, rule: OfflineRule, local: bool) -> Verdict {
    if !offline {
        return Verdict::Send;
    }
    match rule {
        OfflineRule::Connection | OfflineRule::NotCovered => Verdict::Send,
        OfflineRule::LocalOnly if local => Verdict::SendLocal,
        OfflineRule::LocalOnly | OfflineRule::Stopped => Verdict::Block,
    }
}

/// Decide one request by `feature` to `host`, and log it. An allowed model
/// request is logged where its body is sent, not here.
pub fn admit(feature: Feature, host: &str) -> Verdict {
    let mut state = state();
    let offline = offline_now(&mut state);
    let verdict = decide(offline, feature.offline_rule(), is_this_computer(host));
    let sent = verdict != Verdict::Block;
    if !(sent && feature.is_model_call()) {
        push(&mut state.log, feature, host, sent, SystemTime::now());
    }
    verdict
}

/// Ask before starting another program that contacts hosts on its own.
/// `false` means offline mode stops it.
pub fn permit_program(feature: Feature, program: &str) -> bool {
    let mut state = state();
    let allowed = !offline_now(&mut state);
    push(&mut state.log, feature, program, allowed, SystemTime::now());
    allowed
}

/// Log a request decided elsewhere (a model request, after its preview).
pub fn record(feature: Feature, target: &str, sent: bool) {
    push(&mut state().log, feature, target, sent, SystemTime::now());
}

fn push(log: &mut VecDeque<LogEntry>, feature: Feature, target: &str, sent: bool, at: SystemTime) {
    if let Some(last) = log.back_mut()
        && last.feature == feature
        && last.target == target
        && last.sent == sent
    {
        last.last = at;
        last.times = last.times.saturating_add(1);
        return;
    }
    if log.len() == LOG_CAP {
        log.pop_front();
    }
    log.push_back(LogEntry {
        first: at,
        last: at,
        feature,
        target: target.to_string(),
        sent,
        times: 1,
    });
}

/// This session's log, newest first. Kept in memory only, at most
/// [`LOG_CAP`] entries.
pub fn log() -> Vec<LogEntry> {
    state().log.iter().rev().cloned().collect()
}

pub fn clear_log() {
    state().log.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_stops_everything_but_connections_and_this_computer() {
        for feature in Feature::ALL {
            let rule = feature.offline_rule();
            assert_eq!(decide(false, rule, false), Verdict::Send, "{feature:?}");
            let expected = match feature {
                Feature::CloudSignIn
                | Feature::SecretManager
                | Feature::RelayConnection
                | Feature::TeamServer
                | Feature::ReportServer
                | Feature::DatabaseConnection
                | Feature::Fabric => Verdict::Send,
                _ => Verdict::Block,
            };
            assert_eq!(decide(true, rule, false), expected, "{feature:?}");
        }
        let local = |feature: Feature| decide(true, feature.offline_rule(), true);
        assert_eq!(local(Feature::AiChat), Verdict::SendLocal);
        assert_eq!(local(Feature::AuditCopies), Verdict::SendLocal);
        assert_eq!(local(Feature::ModelDownload), Verdict::Block);
        assert_eq!(local(Feature::CloudStorage), Verdict::Block);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn tests_leave_the_settings_of_the_user_alone() {
        if std::env::var_os(POLICY_FILE_ENV).is_none() {
            assert!(policy_path().unwrap().starts_with(std::env::temp_dir()));
        }
    }

    #[test]
    fn a_thread_can_be_offline_on_its_own() {
        let held = OfflineHere::start();
        assert!(offline() && status().policy.offline);
        assert_eq!(admit(Feature::AuditCopies, "siem.test"), Verdict::Block);
        assert!(!permit_program(Feature::AgentCli, "claude"));
        assert_eq!(admit(Feature::SecretManager, "vault.test"), Verdict::Send);
        drop(held);
        assert_eq!(OFFLINE_HERE.get(), 0);
    }

    #[test]
    fn only_loopback_counts_as_this_computer() {
        for host in ["localhost", "LOCALHOST.", "127.0.0.1", "127.9.9.9", "[::1]"] {
            assert!(is_this_computer(host), "{host}");
        }
        assert!(is_this_computer("::ffff:127.0.0.1"));
        for host in [
            "",
            "localhost.evil.test",
            "127.0.0.1.evil.test",
            "10.0.0.5",
            "0.0.0.0",
            "gpu-box.local",
        ] {
            assert!(!is_this_computer(host), "{host}");
        }
    }

    #[test]
    fn an_unreadable_policy_means_offline() {
        let dir = std::env::temp_dir().join(format!("sqlly-privacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("privacy.json");
        assert_eq!(read_policy(&path), Ok(Policy::default()));

        let saved = Policy {
            offline: true,
            ai_preview: AiPreview::Elsewhere,
        };
        write_policy(&path, saved).unwrap();
        assert_eq!(read_policy(&path), Ok(saved));
        write_policy(&path, Policy::default()).unwrap();
        assert_eq!(read_policy(&path), Ok(Policy::default()));

        std::fs::write(&path, "{\"offline\": \"no\"}").unwrap();
        let status = status_from(read_policy(&path), false);
        assert!(status.policy.offline && status.problem.is_some());
        assert_eq!(status.policy.ai_preview, AiPreview::All);
        std::fs::remove_dir_all(&dir).unwrap();

        let nowhere = status_from(read_from(None), false);
        assert_eq!(nowhere.policy.offline, PRIVACY_IS_RELEASED);
        assert_eq!(nowhere.problem.is_some(), PRIVACY_IS_RELEASED);
    }

    /// A settings file of its own for one test.
    fn settings_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sqlly-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("privacy.json")
    }

    #[test]
    fn a_change_saves_only_what_the_user_chose() {
        let path = settings_file("privacy-change");
        // Offline is forced by the environment, not chosen.
        let forced = status_from(read_policy(&path), true);
        assert!(forced.policy.offline && !forced.saved.offline);
        change_policy_at(&path, |policy| policy.ai_preview = AiPreview::Never).unwrap();
        let online = Policy {
            offline: false,
            ai_preview: AiPreview::Never,
        };
        assert_eq!(read_policy(&path), Ok(online));

        // Another program turns offline mode on, then this one changes the rest.
        change_policy_at(&path, |policy| policy.offline = true).unwrap();
        change_policy_at(&path, |policy| policy.ai_preview = AiPreview::All).unwrap();
        let both = Policy {
            offline: true,
            ai_preview: AiPreview::All,
        };
        assert_eq!(read_policy(&path), Ok(both));

        // What is assumed while the file is damaged is not saved either.
        std::fs::write(&path, "{").unwrap();
        let damaged = status_from(read_policy(&path), false);
        assert!(damaged.policy.offline);
        assert_eq!(damaged.saved, Policy::default());
        change_policy_at(&path, |policy| policy.offline = false).unwrap();
        assert_eq!(read_policy(&path), Ok(Policy::default()));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn changes_made_at_the_same_time_are_all_kept() {
        let path = settings_file("privacy-together");
        for _ in 0..20 {
            change_policy_at(&path, |policy| *policy = Policy::default()).unwrap();
            std::thread::scope(|scope| {
                scope.spawn(|| change_policy_at(&path, |own| own.offline = true).unwrap());
                scope.spawn(|| {
                    change_policy_at(&path, |own| own.ai_preview = AiPreview::Never).unwrap();
                });
            });
            let both = Policy {
                offline: true,
                ai_preview: AiPreview::Never,
            };
            assert_eq!(read_policy(&path), Ok(both));
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// The Privacy page is held back, so nobody could turn offline mode off.
    #[test]
    fn an_account_without_a_home_folder_stays_online() {
        if PRIVACY_IS_RELEASED {
            return;
        }
        let status = status_from(read_from(None), false);
        assert!(!status.policy.offline);
        assert_eq!(status.policy.ai_preview, AiPreview::default());
        assert!(status_from(read_from(None), true).policy.offline);
    }

    #[test]
    fn only_a_policy_file_that_is_there_can_be_unreadable() {
        if PRIVACY_IS_RELEASED {
            return;
        }
        let file = std::env::temp_dir().join(format!("sqlly-no-folder-{}", std::process::id()));
        std::fs::write(&file, "{").unwrap();
        // The place of the data folder is taken by a file.
        assert!(!may_hold_policy(&file.join("privacy.json")));
        // A policy file named by the administrator is always read.
        #[cfg(unix)]
        assert!(read_policy(&file.join("privacy.json")).is_err());
        // A damaged file.
        assert!(may_hold_policy(&file));
        assert!(status_from(read_from(Some(&file)), false).policy.offline);
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn the_environment_can_only_turn_offline_on() {
        assert!(status_from(Ok(Policy::default()), true).policy.offline);
        let offline = Policy {
            offline: true,
            ..Policy::default()
        };
        assert!(status_from(Ok(offline), false).policy.offline);
        assert!(env_says_offline(Some(" On ")) && env_says_offline(Some("1")));
        assert!(
            env_says_offline(Some("enabled")),
            "a typo must not go online"
        );
        for no in ["", "0", "false", "No", " off "] {
            assert!(!env_says_offline(Some(no)), "{no}");
        }
        assert!(!env_says_offline(None));
    }

    #[test]
    fn repeats_are_counted_and_the_log_is_bounded() {
        let mut log = VecDeque::new();
        let at = SystemTime::UNIX_EPOCH;
        for _ in 0..3 {
            push(&mut log, Feature::MapTiles, "tiles.test", true, at);
        }
        push(&mut log, Feature::MapTiles, "tiles.test", false, at);
        assert_eq!(log.len(), 2);
        assert_eq!((log[0].times, log[1].sent), (3, false));
        for i in 0..LOG_CAP * 2 {
            push(&mut log, Feature::Updates, &i.to_string(), true, at);
        }
        assert_eq!(log.len(), LOG_CAP);
    }

    #[test]
    fn ids_are_unique_and_match_the_file() {
        let ids: std::collections::BTreeSet<_> = Feature::ALL.iter().map(|f| f.id()).collect();
        assert_eq!(ids.len(), Feature::ALL.len());
        for mode in AiPreview::ALL {
            assert_eq!(AiPreview::from_id(mode.id()), Some(mode));
            assert_eq!(
                serde_json::to_string(&mode).unwrap(),
                format!("\"{}\"", mode.id())
            );
        }
    }
}
