//! End-to-end: emit a local event, sync it to the reference ingest server,
//! then verify the second sync has nothing left to send.

use std::path::PathBuf;
use std::process::Command;

fn temp_dir(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut path = std::env::temp_dir();
    path.push(format!(
        "rawmate-cli-e2e-{tag}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn emit_then_sync_delivers_and_dedupes() {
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
            "[model]\ndefault_provider = \"mock\"\ndefault_model = \"mock\"\n[runtime]\ndb_path = \"rawmate.db\"\n[network]\napi_base_url = \"http://{addr}\"\ntoken_env = \"RAWMATE_TOKEN\"\nadmin_token_env = \"RAWMATE_ADMIN_TOKEN\"\n"
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_rawmate");

    let token_out = Command::new(bin)
        .args(["--config"])
        .arg(&config)
        .args(["token", "--scopes", "events:write"])
        .env("RAWMATE_ADMIN_TOKEN", "admin-test")
        .output()
        .unwrap();
    assert!(
        token_out.status.success(),
        "{}",
        String::from_utf8_lossy(&token_out.stderr)
    );
    let token_stdout = String::from_utf8_lossy(&token_out.stdout);
    let token = token_stdout
        .lines()
        .find(|line| line.starts_with("token:"))
        .expect("token output")
        .split_whitespace()
        .nth(1)
        .expect("token value");

    let emit = Command::new(bin)
        .args(["--config"])
        .arg(&config)
        .args([
            "emit",
            "--event-type",
            "company.discovered",
            "--entity-type",
            "company",
            "--entity-id",
            "e2e.example",
            "--payload",
            "{\"name\":\"E2E\"}",
        ])
        .output()
        .unwrap();
    assert!(
        emit.status.success(),
        "{}",
        String::from_utf8_lossy(&emit.stderr)
    );
    assert!(String::from_utf8_lossy(&emit.stdout).contains("queued:"));

    let sync1 = Command::new(bin)
        .args(["--config"])
        .arg(&config)
        .arg("sync")
        .env("RAWMATE_TOKEN", token)
        .output()
        .unwrap();
    let out1 = String::from_utf8_lossy(&sync1.stdout);
    assert!(
        sync1.status.success(),
        "{}",
        String::from_utf8_lossy(&sync1.stderr)
    );
    assert!(out1.contains("Synced 1 events"), "{out1}");

    let sync2 = Command::new(bin)
        .args(["--config"])
        .arg(&config)
        .arg("sync")
        .env("RAWMATE_TOKEN", token)
        .output()
        .unwrap();
    let out2 = String::from_utf8_lossy(&sync2.stdout);
    assert!(
        sync2.status.success(),
        "{}",
        String::from_utf8_lossy(&sync2.stderr)
    );
    assert!(out2.contains("Synced 0 events"), "{out2}");

    server.abort();
}
