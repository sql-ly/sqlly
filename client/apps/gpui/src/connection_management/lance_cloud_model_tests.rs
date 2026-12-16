use std::path::Path;

use sqlly_core::lance_remote::{LanceRemoteConfig, LanceRemoteCredentials, LanceRemoteProvider};
use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use uuid::Uuid;

use super::*;

const SECRET: &str = "wJalrXUtnFEMI-K7MDENG-bPxRfiCYzEXAMPLEKEY";
const TOKEN: &str = "FwoGZXIvYXdzEXAMPLE-session-token";

fn ids() -> impl FnMut() -> Uuid {
    let mut n = 0u128;
    move || {
        n += 1;
        Uuid::from_u128(n)
    }
}

fn keychain(id: Uuid) -> SecretRef {
    SecretRef {
        provider: SecretProvider::MacOsKeychain,
        key: id.to_string(),
    }
}

fn s3_access_key_draft() -> LanceCloudDraft {
    let mut draft = LanceCloudDraft::new(LanceRemoteProvider::S3, &mut ids());
    draft.sign_in = LanceSignIn::AwsAccessKey;
    draft.region = " us-east-1 ".into();
    draft.access_key_id = concat!("AKIA", "IOSFODNN7EXAMPLE").into();
    draft.secret.entered = SECRET.into();
    draft.session_token.entered = TOKEN.into();
    draft
}

fn profile(location: &str, engine: DatabaseType, config: LanceRemoteConfig) -> ConnectionProfile {
    ConnectionProfile::lance_remote("cloud", location, engine, config).expect("valid cloud profile")
}

fn no_files(_: &Path) -> bool {
    false
}

fn any_file(_: &Path) -> bool {
    true
}

#[test]
fn saved_profile_json_holds_keychain_references_never_secret_values() {
    let draft = s3_access_key_draft();
    let config = draft.config(LanceRemoteProvider::S3, SecretMode::Save);
    let LanceRemoteCredentials::AwsAccessKey {
        access_key_id,
        secret_ref,
        session_token_ref,
    } = &config.credentials
    else {
        panic!("expected an access key sign-in");
    };
    assert_eq!(access_key_id, concat!("AKIA", "IOSFODNN7EXAMPLE"));
    assert_eq!(secret_ref.provider, SecretProvider::MacOsKeychain);
    assert_eq!(
        session_token_ref.as_ref().map(|r| r.provider.clone()),
        Some(SecretProvider::MacOsKeychain)
    );
    assert_eq!(config.region.as_deref(), Some("us-east-1"));

    let saved = profile("s3://bucket/db", DatabaseType::LanceDb, config);
    let json = serde_json::to_string(&saved).unwrap();
    assert!(!json.contains(SECRET), "{json}");
    assert!(!json.contains(TOKEN), "{json}");
    assert!(json.contains(concat!("AKIA", "IOSFODNN7EXAMPLE")));

    // The values go to the keychain under exactly the referenced ids.
    let writes = draft.secret_writes();
    let referenced: Vec<String> = saved
        .lance_remote
        .unwrap()
        .credentials
        .secret_refs()
        .into_iter()
        .map(|r| r.key.clone())
        .collect();
    assert_eq!(writes.len(), 2);
    for (id, value) in &writes {
        assert!(referenced.contains(&id.to_string()));
        assert!(value == SECRET || value == TOKEN);
    }
}

#[test]
fn test_mode_carries_typed_secrets_in_memory_only() {
    let config = s3_access_key_draft().config(LanceRemoteProvider::S3, SecretMode::Test);
    let refs = config.credentials.secret_refs();
    assert_eq!(refs.len(), 2);
    assert!(refs.iter().all(|r| r.provider == SecretProvider::InMemory));
    assert_eq!(refs[0].key, SECRET);
}

#[test]
fn a_saved_secret_is_kept_without_being_shown_or_rewritten() {
    let stored = Uuid::new_v4();
    let config = LanceRemoteConfig {
        region: Some("eu-west-1".into()),
        credentials: LanceRemoteCredentials::AzureAccountKey {
            secret_ref: keychain(stored),
        },
        azure_account: Some("acct".into()),
        ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Azure)
    };
    let draft = LanceCloudDraft::load(&config, None, &mut ids());
    assert_eq!(draft.sign_in, LanceSignIn::AzureAccountKey);
    assert!(
        draft.secret.entered.is_empty(),
        "saved secrets never reach a field"
    );
    assert!(draft.secret.has_stored_for(LanceSignIn::AzureAccountKey));
    assert!(draft.secret_writes().is_empty());
    assert!(
        draft
            .issues(LanceRemoteProvider::Azure, "az://container/db", any_file)
            .is_empty()
    );
    let saved = draft.config(LanceRemoteProvider::Azure, SecretMode::Save);
    assert_eq!(saved.credentials, config.credentials);
    // Region is not an Azure setting, so it is not written back.
    assert_eq!(saved.region, None);

    // Re-entering the key overwrites the same keychain entry.
    let mut retyped = draft.clone();
    retyped.secret.entered = "new-account-key".into();
    assert_eq!(
        retyped.secret_writes(),
        vec![(stored, "new-account-key".to_string())]
    );
}

#[test]
fn a_stored_secret_does_not_follow_a_changed_sign_in() {
    let config = LanceRemoteConfig {
        azure_account: Some("acct".into()),
        credentials: LanceRemoteCredentials::AzureAccountKey {
            secret_ref: keychain(Uuid::new_v4()),
        },
        ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Azure)
    };
    let mut draft = LanceCloudDraft::load(&config, None, &mut ids());
    draft.sign_in = LanceSignIn::AzureSas;
    assert_eq!(
        draft.issues(LanceRemoteProvider::Azure, "az://c/db", any_file),
        vec![LanceCloudIssue::SecretRequired]
    );
    let LanceRemoteCredentials::AzureSasToken { secret_ref } = draft
        .config(LanceRemoteProvider::Azure, SecretMode::Save)
        .credentials
    else {
        panic!("expected a SAS sign-in");
    };
    assert!(secret_ref.is_empty_in_memory());
}

#[test]
fn a_duplicate_asks_for_its_secrets_again_and_copies_none() {
    let original = profile(
        "db://prod",
        DatabaseType::LanceDb,
        LanceRemoteConfig {
            region: Some("us-east-1".into()),
            credentials: LanceRemoteCredentials::ApiKey {
                secret_ref: keychain(Uuid::new_v4()),
            },
            ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Managed)
        },
    );
    let copy = original.duplicate_named("cloud (copy)");
    assert!(
        copy.secrets.is_empty(),
        "cloud secrets are never queued for copying"
    );
    let mut draft = LanceCloudDraft::load(
        copy.profile.lance_remote.as_ref().unwrap(),
        None,
        &mut ids(),
    );
    draft.duplicated = true;
    assert!(draft.needs_reentry());
    assert!(
        draft
            .issues(LanceRemoteProvider::Managed, "db://prod", any_file)
            .contains(&LanceCloudIssue::SecretRequired)
    );
    let original_key = &original
        .lance_remote
        .as_ref()
        .unwrap()
        .credentials
        .secret_refs()[0]
        .key;
    let config = draft.config(LanceRemoteProvider::Managed, SecretMode::Save);
    assert!(
        config
            .credentials
            .secret_refs()
            .iter()
            .all(|r| &r.key != original_key)
    );

    draft.secret.entered = concat!("sk_", "live_example").into();
    assert!(!draft.needs_reentry());
    let saved = draft.config(LanceRemoteProvider::Managed, SecretMode::Save);
    let new_key = &saved.credentials.secret_refs()[0].key;
    assert_ne!(
        new_key, original_key,
        "the copy gets its own keychain entry"
    );
}

#[test]
fn validation_messages_cover_each_provider() {
    let mut ids = ids();
    let managed = LanceCloudDraft::new(LanceRemoteProvider::Managed, &mut ids);
    assert_eq!(
        managed.issues(LanceRemoteProvider::Managed, "db://", any_file),
        vec![
            LanceCloudIssue::RegionRequired,
            LanceCloudIssue::HostRequiredForBareDatabase,
            LanceCloudIssue::SecretRequired,
        ]
    );
    let mut managed = managed;
    managed.region = "us-east-1".into();
    managed.endpoint = "http://lancedb.internal".into();
    managed.ca_file = "/nope/ca.pem".into();
    managed.secret.entered = "key".into();
    assert_eq!(
        managed.issues(LanceRemoteProvider::Managed, "db://", no_files),
        vec![
            LanceCloudIssue::ManagedHostMustUseHttps,
            LanceCloudIssue::CaFileMissing,
        ]
    );

    let mut s3 = LanceCloudDraft::new(LanceRemoteProvider::S3, &mut ids);
    s3.endpoint = "http://127.0.0.1:9000".into();
    assert_eq!(
        s3.issues(LanceRemoteProvider::S3, "s3://b/db", any_file),
        vec![LanceCloudIssue::PlainHttpNeedsEmulatorOption]
    );
    s3.allow_http = true;
    assert!(
        s3.issues(LanceRemoteProvider::S3, "s3://b/db", any_file)
            .is_empty()
    );
    s3.endpoint = "https://minio.example".into();
    assert_eq!(
        s3.issues(LanceRemoteProvider::S3, "s3://b/db", any_file),
        vec![LanceCloudIssue::EmulatorOptionNeedsHttpEndpoint]
    );
    s3.allow_http = false;
    s3.endpoint = "minio.example".into();
    s3.sign_in = LanceSignIn::AwsProfile;
    assert_eq!(
        s3.issues(LanceRemoteProvider::S3, "s3://b/db", any_file),
        vec![
            LanceCloudIssue::EndpointInvalid,
            LanceCloudIssue::AwsProfileRequired,
        ]
    );
    s3.sign_in = LanceSignIn::AwsAccessKey;
    s3.endpoint.clear();
    assert_eq!(
        s3.issues(LanceRemoteProvider::S3, "s3://b/db", any_file),
        vec![
            LanceCloudIssue::AccessKeyIdRequired,
            LanceCloudIssue::SecretRequired,
        ]
    );

    let azure = LanceCloudDraft::new(LanceRemoteProvider::Azure, &mut ids);
    assert_eq!(
        azure.issues(LanceRemoteProvider::Azure, "az://c/db", any_file),
        vec![LanceCloudIssue::AzureAccountRequired]
    );
    assert!(
        azure
            .issues(
                LanceRemoteProvider::Azure,
                "abfss://c@acct.dfs.core.windows.net/db",
                any_file
            )
            .is_empty()
    );

    let mut gcs = LanceCloudDraft::new(LanceRemoteProvider::Gcs, &mut ids);
    gcs.sign_in = LanceSignIn::GcsServiceAccountFile;
    assert_eq!(
        gcs.issues(LanceRemoteProvider::Gcs, "gs://b/db", any_file),
        vec![LanceCloudIssue::KeyFileRequired]
    );
    gcs.key_file = "/missing/key.json".into();
    assert_eq!(
        gcs.issues(LanceRemoteProvider::Gcs, "gs://b/db", no_files),
        vec![LanceCloudIssue::KeyFileMissing]
    );
    assert!(
        gcs.issues(LanceRemoteProvider::Gcs, "gs://b/db", any_file)
            .is_empty()
    );
}

#[test]
fn every_issue_has_its_own_message() {
    let issues = [
        LanceCloudIssue::RegionRequired,
        LanceCloudIssue::HostRequiredForBareDatabase,
        LanceCloudIssue::ManagedHostMustUseHttps,
        LanceCloudIssue::EndpointInvalid,
        LanceCloudIssue::PlainHttpNeedsEmulatorOption,
        LanceCloudIssue::EmulatorOptionNeedsHttpEndpoint,
        LanceCloudIssue::AzureAccountRequired,
        LanceCloudIssue::AwsProfileRequired,
        LanceCloudIssue::AccessKeyIdRequired,
        LanceCloudIssue::SecretRequired,
        LanceCloudIssue::KeyFileRequired,
        LanceCloudIssue::KeyFileMissing,
        LanceCloudIssue::CaFileMissing,
    ];
    let messages: std::collections::BTreeSet<String> =
        issues.iter().map(|issue| issue.message()).collect();
    assert_eq!(messages.len(), issues.len());
    assert!(
        messages
            .iter()
            .all(|m| !m.is_empty() && !m.starts_with("lance."))
    );
}

#[test]
fn valid_drafts_map_to_configs_the_backend_accepts() {
    let mut ids = ids();
    let mut s3 = LanceCloudDraft::new(LanceRemoteProvider::S3, &mut ids);
    s3.sign_in = LanceSignIn::AwsProfile;
    s3.aws_profile = "analytics".into();
    s3.endpoint = "http://localhost:9000".into();
    s3.allow_http = true;
    s3.azure_account = "ignored".into();
    let config = s3.config(LanceRemoteProvider::S3, SecretMode::Save);
    assert_eq!(
        config.azure_account, None,
        "hidden fields stay out of the profile"
    );
    assert!(config.allow_http);
    profile("s3://bucket/t.lance", DatabaseType::Lance, config);

    let mut gcs = LanceCloudDraft::new(LanceRemoteProvider::Gcs, &mut ids);
    gcs.region = "ignored".into();
    gcs.endpoint = "https://ignored".into();
    gcs.allow_http = true;
    let config = gcs.config(LanceRemoteProvider::Gcs, SecretMode::Save);
    assert_eq!(
        (config.region, config.endpoint, config.allow_http),
        (None, None, false)
    );

    let mut managed = LanceCloudDraft::new(LanceRemoteProvider::Managed, &mut ids);
    managed.region = "us-east-1".into();
    managed.endpoint = "https://lancedb.internal".into();
    managed.ca_file = " /etc/ssl/private-ca.pem ".into();
    managed.secret.entered = "sk_example".into();
    let config = managed.config(LanceRemoteProvider::Managed, SecretMode::Save);
    let mut saved = profile("db://", DatabaseType::LanceDb, config);
    saved.tls_ca_file = managed.ca_file(LanceRemoteProvider::Managed);
    assert!(
        saved.validate_lance().is_empty(),
        "{:?}",
        saved.validate_lance()
    );
    assert_eq!(
        saved.tls_ca_file.as_deref(),
        Some(Path::new("/etc/ssl/private-ca.pem"))
    );
    // A CA file never reaches an object-store profile.
    assert_eq!(managed.ca_file(LanceRemoteProvider::S3), None);
}

#[test]
fn retarget_falls_back_to_a_choice_the_provider_offers() {
    let mut draft = LanceCloudDraft::new(LanceRemoteProvider::S3, &mut ids());
    draft.sign_in = LanceSignIn::AwsAccessKey;
    draft.retarget(LanceRemoteProvider::Gcs);
    assert_eq!(draft.sign_in, LanceSignIn::Ambient);
    draft.retarget(LanceRemoteProvider::Managed);
    assert_eq!(draft.sign_in, LanceSignIn::ApiKey);
    for provider in [
        LanceRemoteProvider::S3,
        LanceRemoteProvider::Azure,
        LanceRemoteProvider::Gcs,
        LanceRemoteProvider::Managed,
    ] {
        for choice in LanceSignIn::options(provider) {
            let mut draft = LanceCloudDraft::new(provider, &mut ids());
            draft.sign_in = *choice;
            let credentials = draft.config(provider, SecretMode::Save).credentials;
            assert!(
                credentials.provider().is_none_or(|p| p == provider),
                "{choice:?} signs in to {provider:?}"
            );
        }
    }
}

#[test]
fn a_runtime_in_memory_secret_moves_to_the_keychain_on_save() {
    let config = LanceRemoteConfig {
        region: Some("us-east-1".into()),
        credentials: LanceRemoteCredentials::ApiKey {
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: SECRET.into(),
            },
        },
        ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Managed)
    };
    let draft = LanceCloudDraft::load(&config, None, &mut ids());
    let saved = draft.config(LanceRemoteProvider::Managed, SecretMode::Save);
    assert!(!serde_json::to_string(&saved).unwrap().contains(SECRET));
    assert_eq!(draft.secret_writes().len(), 1);
}

#[test]
fn mark_saved_blanks_typed_secrets_and_remembers_their_references() {
    let mut draft = s3_access_key_draft();
    draft.duplicated = true;
    let saved = draft.config(LanceRemoteProvider::S3, SecretMode::Save);
    draft.mark_saved(&saved);
    assert!(draft.secret.entered.is_empty() && draft.session_token.entered.is_empty());
    assert!(!draft.duplicated);
    assert!(draft.secret_writes().is_empty());
    assert_eq!(
        draft.config(LanceRemoteProvider::S3, SecretMode::Save),
        saved
    );
}

#[test]
fn obsolete_ids_are_the_references_a_new_sign_in_dropped() {
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let old = LanceRemoteConfig {
        credentials: LanceRemoteCredentials::AwsAccessKey {
            access_key_id: "AKIA".into(),
            secret_ref: keychain(a),
            session_token_ref: Some(keychain(b)),
        },
        ..LanceRemoteConfig::for_provider(LanceRemoteProvider::S3)
    };
    let kept_secret = LanceRemoteConfig {
        credentials: LanceRemoteCredentials::AwsAccessKey {
            access_key_id: "AKIA".into(),
            secret_ref: keychain(a),
            session_token_ref: None,
        },
        ..old.clone()
    };
    assert_eq!(obsolete_secret_ids(&old, &kept_secret), vec![b]);
    let ambient = LanceRemoteConfig::for_provider(LanceRemoteProvider::S3);
    assert_eq!(obsolete_secret_ids(&old, &ambient), vec![a, b]);
    assert!(obsolete_secret_ids(&old, &old).is_empty());
}

#[test]
fn keychain_secret_ids_collects_every_keychain_uuid_for_cloud_to_local_cleanup() {
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let cloud = LanceRemoteConfig {
        credentials: LanceRemoteCredentials::AwsAccessKey {
            access_key_id: "AKIA".into(),
            secret_ref: keychain(a),
            session_token_ref: Some(keychain(b)),
        },
        ..LanceRemoteConfig::for_provider(LanceRemoteProvider::S3)
    };
    assert_eq!(keychain_secret_ids(&cloud), vec![a, b]);

    let non_keychain = LanceRemoteConfig {
        credentials: LanceRemoteCredentials::ApiKey {
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: a.to_string(),
            },
        },
        ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Managed)
    };
    assert!(keychain_secret_ids(&non_keychain).is_empty());

    let ambient = LanceRemoteConfig::for_provider(LanceRemoteProvider::S3);
    assert!(keychain_secret_ids(&ambient).is_empty());
}

#[test]
fn scrub_secrets_removes_typed_values_from_error_text() {
    let text = format!("denied for key {SECRET} at s3://bucket/tab");
    let scrubbed = scrub_secrets(&text, &[SECRET.to_string(), "ab".to_string()]);
    assert!(!scrubbed.contains(SECRET));
    assert!(scrubbed.contains("s3://bucket"));
    assert!(scrubbed.contains("ab"), "too-short values are left alone");
}

#[test]
fn the_location_label_follows_the_kind_of_location() {
    assert_eq!(
        remote_location_label_key(DatabaseType::Lance, LanceRemoteProvider::S3),
        "lance.connection.remote_dataset_location_label"
    );
    assert_eq!(
        remote_location_label_key(DatabaseType::LanceDb, LanceRemoteProvider::Gcs),
        "lance.connection.remote_database_location_label"
    );
    assert_eq!(
        remote_location_label_key(DatabaseType::LanceDb, LanceRemoteProvider::Managed),
        "lance.connection.managed_location_label"
    );
}
