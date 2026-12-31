//! Phase 2: `rawmate revoke-token` revokes an ingest token through the
//! reference server, and the token stops authenticating immediately.
//!
//! This is the local reference path; production revocation still needs the
//! deployed Supabase/agent-token flow (see docs/OFFLINE_HARDENING.md).

use std::path::PathBuf;
use std::process::Command;

fn temp_dir(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut path = std::env::temp_dir();
    path.push(format!(
        "rawmate-cli-revoke-{tag}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_token_invalidates_the_token() {
    let dir = temp_dir("e2e");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = rawmate_network::router(rawmate_network::state("admin-test"));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let config = dir.join("rawmate.toml");
    std::fs::write(
        &config,
        format!(
            "[model]\ndefault_provider = \"mock\"\ndefault_model = \"mock\"\n[runtime]\ndb_path = '{}'\n[network]\napi_base_url = \"http://{addr}\"\ntoken_env = \"RAWMATE_TOKEN\"\nadmin_token_env = \"RAWMATE_ADMIN_TOKEN\"\n",
            dir.join("rawmate.db").display()
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_rawmate");
    let isolated = [
        ("HOME", dir.to_str().unwrap()),
        ("USERPROFILE", dir.to_str().unwrap()),
        ("RAWMATE_ADMIN_TOKEN", "admin-test"),
    ];

    // Issue a token through the CLI.
    let issue = Command::new(bin)
        .args(["--config"])
        .arg(&config)
        .args(["token", "--scopes", "events:write"])
        .envs(isolated)
        .output()
        .unwrap();
    assert!(
        issue.status.success(),
        "issue failed: {}",
        String::from_utf8_lossy(&issue.stderr)
    );
    let token = String::from_utf8_lossy(&issue.stdout)
        .lines()
        .find(|line| line.starts_with("token:"))
        .expect("token output")
        .split_whitespace()
        .nth(1)
        .expect("token value")
        .to_string();

    // Revoke it through the CLI.
    let revoke = Command::new(bin)
        .args(["--config"])
        .arg(&config)
        .args(["revoke-token", &token])
        .envs(isolated)
        .output()
        .unwrap();
    assert!(
        revoke.status.success(),
        "revoke failed: {}",
        String::from_utf8_lossy(&revoke.stderr)
    );
    assert!(
        String::from_utf8_lossy(&revoke.stdout).contains("revoked: true"),
        "unexpected revoke output: {}",
        String::from_utf8_lossy(&revoke.stdout)
    );

    // The token is dead immediately.
    let me = reqwest::Client::new()
        .get(format!("http://{addr}/api/v1/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), 401);

    // Revoking an unknown token is an error, not a silent success.
    let again = Command::new(bin)
        .args(["--config"])
        .arg(&config)
        .args(["revoke-token", "rmt_doesnotexist"])
        .envs(isolated)
        .output()
        .unwrap();
    assert!(
        !again.status.success(),
        "unknown token revocation succeeded"
    );
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("token revocation failed"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&again.stderr)
    );

    server.abort();
}
