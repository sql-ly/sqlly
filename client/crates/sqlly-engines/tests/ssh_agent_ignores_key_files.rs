//! Agent-mode SSH sign-in asks only the agent. Its own binary because it
//! repoints `HOME` and `SSH_AUTH_SOCK`, which are process-global.
#![cfg(unix)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::start_ssh_server;
use rand::rng;
use russh::keys::{Algorithm, PrivateKey};
use sqlly_core::connection::{SshAuth, SshHop, SshTunnelConfig};
use sqlly_engines::ssh::known_hosts::{
    HostKeyPrompt, install_host_key_decider, set_known_hosts_path_for_tests,
};
use sqlly_engines::ssh::tunnel::open_tunnel;

// https://github.com/beekeeper-studio/beekeeper-studio/issues/4594
#[tokio::test]
async fn agent_mode_never_reads_default_key_files() {
    let home = tempfile::tempdir().unwrap();
    let ssh_dir = home.path().join(".ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    // An encrypted-looking key the client cannot parse: reading it at all
    // would fail with a key-format error instead of the agent's.
    for name in ["id_rsa", "id_ed25519"] {
        std::fs::write(
            ssh_dir.join(name),
            "-----BEGIN OPENSSH PRIVATE KEY-----\nnot a key\n-----END OPENSSH PRIVATE KEY-----\n",
        )
        .unwrap();
    }
    // SAFETY: this binary holds a single test, so no other thread reads the
    // environment while it is changed.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("SSH_AUTH_SOCK", home.path().join("no-agent.sock"));
    }
    install_host_key_decider(Arc::new(|_prompt: HostKeyPrompt| true));
    let known_hosts = tempfile::NamedTempFile::new().unwrap();
    set_known_hosts_path_for_tests(known_hosts.path().to_path_buf());

    let client_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
    let ssh_port = start_ssh_server(client_key.public_key(), None).await;
    let cfg = SshTunnelConfig {
        target: SshHop {
            host: "127.0.0.1".to_string(),
            port: ssh_port,
            username: "test".to_string(),
            auth: SshAuth::Agent,
        },
        jump: None,
        keepalive: Default::default(),
    };

    let err = open_tunnel(&cfg, "127.0.0.1", 9, Duration::from_secs(10))
        .await
        .err()
        .expect("no agent is running, so sign-in must fail");
    let message = err.to_string();
    assert!(message.contains("ssh-agent"), "{message}");
    for key_error in ["id_rsa", "id_ed25519", "private key", "key format"] {
        assert!(
            !message.to_ascii_lowercase().contains(key_error),
            "agent mode touched a key file: {message}"
        );
    }
}
