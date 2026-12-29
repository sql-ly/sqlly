#![cfg(not(target_arch = "wasm32"))]
//! The app connects from gpui's background threads. Their 512 KiB of stack also
//! hold the frames of the tool that connects, and an overflow ends the whole
//! process, this test binary included.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{start_echo_server, start_ssh_server, write_client_key};
use rand::rng;
use russh::keys::{Algorithm, PrivateKey};
use sqlly_core::ConnectionProfile;
use sqlly_core::connection::{
    SecretProvider, SecretRef, SshAuth, SshHop, SshTunnelConfig, TransportChain,
};
use sqlly_engines::ssh::TunnelManager;
use sqlly_engines::ssh::known_hosts::{install_host_key_decider, set_known_hosts_path_for_tests};
use tempfile::NamedTempFile;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What is left for opening a tunnel. In a debug build on macOS, signing in to
/// the SSH server on the caller's own stack took more than 320 KiB; waiting for
/// a task that does it takes less than 48.
const SMALL_STACK: usize = 128 * 1024;

fn through_ssh(ssh_port: u16, key_file: &NamedTempFile, target_port: u16) -> ConnectionProfile {
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: "pw".to_string(),
    };
    let mut profile = ConnectionProfile::sql_login("t", "127.0.0.1", "ann", secret);
    profile.port = target_port;
    profile.transport = TransportChain {
        ssh: Some(SshTunnelConfig {
            target: SshHop {
                host: "127.0.0.1".to_string(),
                port: ssh_port,
                username: "test".to_string(),
                auth: SshAuth::KeyFile {
                    path: key_file.path().to_string_lossy().into_owned(),
                    passphrase: None,
                },
            },
            jump: None,
            keepalive: Default::default(),
        }),
        ..Default::default()
    };
    profile
}

#[test]
fn an_ssh_tunnel_opens_from_a_small_stack() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let known_hosts = NamedTempFile::new().unwrap();
    set_known_hosts_path_for_tests(known_hosts.path().to_path_buf());
    install_host_key_decider(Arc::new(|_| true));
    let key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
    let key_file = write_client_key(&key);
    let profile = runtime.block_on(async {
        let echo = start_echo_server().await;
        through_ssh(
            start_ssh_server(key.public_key(), None).await,
            &key_file,
            echo,
        )
    });
    let (handle, id) = (runtime.handle().clone(), profile.id);
    let (_, port) = std::thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(move || handle.block_on(TunnelManager::global().endpoint_for(&profile)))
        .unwrap()
        .join()
        .unwrap()
        .expect("the tunnel opens");
    runtime.block_on(async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
    });
    TunnelManager::global().close(&id);
}

/// Cancelling a connection attempt hangs up on the SSH server.
#[tokio::test]
async fn a_dropped_caller_stops_the_opening() {
    // Accepts and never says a word.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ssh_port = listener.local_addr().unwrap().port();
    let key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
    let key_file = write_client_key(&key);
    let mut profile = through_ssh(ssh_port, &key_file, 5432);
    profile.timeout_seconds = 60;

    let caller = tokio::spawn({
        let profile = profile.clone();
        async move { TunnelManager::global().endpoint_for(&profile).await }
    });
    let (mut socket, _) = listener.accept().await.unwrap();
    caller.abort();
    let hung_up = async {
        let mut greeting = Vec::new();
        let _ = socket.read_to_end(&mut greeting).await;
    };
    tokio::time::timeout(Duration::from_secs(10), hung_up)
        .await
        .expect("the opening went on without its caller");
    assert_eq!(TunnelManager::global().forward_count(&profile.id), 0);
}
