//! Cross-platform location and credential handling (spec §9.1 Platforms).
//!
//! Everything here is pure string logic, so the Windows drive-letter, UNC and verbatim cases
//! run on macOS and Linux too. Credentials are exercised through the in-memory types that the
//! OS credential store resolves into; no real keychain, Credential Manager or Secret Service is
//! touched.

use sqlly_lance::remote::{
    ObjectStoreCredentials, ObjectStoreProvider, Redactor, RemoteLocation, SecretString,
    is_remote_uri, parse_remote_uri, redact_text,
};

#[test]
fn local_paths_on_every_platform_are_never_routed_to_the_object_store() {
    for local in [
        r"C:\data\vectors.lance",
        "C:/data/vectors.lance",
        r"c:\Users\Me\LanceDB",
        // A drive letter followed by `//` must not be read as a one-letter URI scheme.
        "c://data/vectors.lance",
        r"\\fileserver\share\db\t.lance",
        "//fileserver/share/db",
        r"\\?\C:\data\vectors.lance",
        r"\\?\UNC\fileserver\share\db",
        "/home/user/data/vectors.lance",
        "/Volumes/External Drive/db",
        "./relative/t.lance",
        "file:///C:/data/vectors.lance",
        "",
    ] {
        assert!(!is_remote_uri(local), "{local:?} must stay a local path");
        assert!(
            parse_remote_uri(local).is_err(),
            "{local:?} is not an object-store location"
        );
    }
}

#[test]
fn object_store_uris_keep_forward_slash_keys_and_reject_backslash_buckets() {
    let RemoteLocation::ObjectStore { provider, uri, .. } =
        parse_remote_uri("S3://my-bucket//Lance DBs///ünïcode.lance/").unwrap()
    else {
        panic!("expected an object-store location");
    };
    assert_eq!(provider, ObjectStoreProvider::S3);
    assert_eq!(uri, "s3://my-bucket/Lance DBs/ünïcode.lance");
    assert!(
        parse_remote_uri("gs://bucket/a/My Table.lance")
            .unwrap()
            .names_raw_dataset()
    );

    // A Windows path pasted after the scheme puts backslashes in the bucket name.
    for input in [
        r"s3://bucket\data\t.lance",
        r"az://container\db",
        r"gs://C:\data",
    ] {
        let error = parse_remote_uri(input).unwrap_err().to_string();
        assert!(error.contains("remote location"), "{input}: {error}");
    }
}

#[test]
fn azure_abfss_hosts_are_normalized_and_drive_letters_are_not_accounts() {
    assert_eq!(
        parse_remote_uri("ABFSS://data@Acct.DFS.core.windows.net/x/t.lance")
            .unwrap()
            .uri(),
        "abfss://data@acct.dfs.core.windows.net/x/t.lance"
    );
    assert!(parse_remote_uri(r"abfss://data@C:\x").is_err());
}

#[test]
fn credential_values_never_print_and_are_scrubbed_from_platform_error_text() {
    let secret = SecretString::new(r"wJalr\XUtnFEMI/K7MDENG+bPxRfiCY");
    let sas = SecretString::new("sv=2024-01-01&sig=AbCdEf0123456789%2B");
    let credentials = ObjectStoreCredentials::AwsAccessKey {
        access_key_id: "AKIAEXAMPLE".into(),
        secret_access_key: secret.clone(),
        session_token: Some(sas.clone()),
    };
    let debug = format!("{credentials:?}");
    assert!(!debug.contains("wJalr"), "{debug}");
    assert!(!debug.contains("AbCdEf"), "{debug}");
    assert!(
        debug.contains("AKIAEXAMPLE"),
        "the access key id is not a secret"
    );

    let redactor = Redactor::new([secret, sas]);
    for text in [
        // Windows SDK messages quote paths with backslashes next to the secret.
        r"failed to read C:\Users\me\.aws\credentials: key wJalr\XUtnFEMI/K7MDENG+bPxRfiCY rejected",
        r"GET https://acct.blob.core.windows.net/c/t.lance?sv=2024-01-01&sig=AbCdEf0123456789%2B failed",
        concat!(r"\\fileserver\share\db: token=", "AbCdEf0123456789%2B"),
    ] {
        let scrubbed = redactor.redact(text);
        assert!(!scrubbed.contains("wJalr"), "{scrubbed}");
        assert!(!scrubbed.contains("AbCdEf"), "{scrubbed}");
    }
    let path_only = r"open C:\data\vectors.lance failed";
    assert_eq!(redactor.redact(path_only), path_only);
}

#[test]
fn keychain_resolved_credentials_with_file_paths_stay_reference_only() {
    // A service-account *file* is a reference: the path may print, the key content never does.
    let file = ObjectStoreCredentials::GcsServiceAccountFile {
        path: r"C:\Users\me\keys\sa.json".into(),
    };
    assert!(format!("{file:?}").contains("sa.json"));
    let key = ObjectStoreCredentials::GcsServiceAccountKey {
        key_json: SecretString::new(r#"{"private_key":"-----BEGIN PRIVATE KEY-----\nMIIabc"}"#),
    };
    assert!(!format!("{key:?}").contains("MIIabc"));
    // An empty or whitespace-only value resolved from the store counts as missing.
    assert!(SecretString::new(" \t").is_empty());
    assert!(!SecretString::new("x").is_empty());
}

#[test]
fn secret_free_redaction_handles_unc_and_signed_urls() {
    let text = r"\\server\share\t.lance via https://user:hunter2@host/x?X-Amz-Signature=deadbeef";
    let scrubbed = redact_text(text);
    assert!(!scrubbed.contains("hunter2"), "{scrubbed}");
    assert!(!scrubbed.contains("deadbeef"), "{scrubbed}");
    assert!(
        scrubbed.starts_with(r"\\server\share\t.lance"),
        "{scrubbed}"
    );
}
