//! The Bot supervisor with real gateway processes.
//!
//! Two Bots are created from a template, started as real `rust-bot gateway
//! --supervised` processes and reached through the supervisor's router: the
//! roster, HTTP and WebSocket forwarding (the gateway, not the supervisor,
//! checks the token), disabling a Bot, and stopping everything. No model is
//! called; the provider is configured but never used.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use rust_bot::security::jwt::{UserRole, generate_jwt_token};
use rust_bot::supervisor::auth::mint_admin_token;
use rust_bot::supervisor::create::{TOKEN_ISSUER, TemplateSource};
use rust_bot::supervisor::lifecycle::{self, CreateBotRequest};
use rust_bot::supervisor::process::BotManager;
use rust_bot::supervisor::registry::{BotStore, port_is_free};
use rust_bot::supervisor::server::{SupervisorState, router};
use serde_json::{Value, json};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);

/// A config that builds a provider without any network access.
fn write_template(dir: &Path) -> PathBuf {
    let template = json!({
        "agents": { "provider": "openai", "model": "gpt-4o-mini" },
        "providers": { "openai": { "apiKey": "sk-not-used" } }
    });
    let path = dir.join("template.json");
    std::fs::write(&path, template.to_string()).unwrap();
    path
}

fn create_bot(store: &BotStore, name: &str, template: &Path) {
    let request = CreateBotRequest {
        name: name.to_string(),
        title: Some(name.to_uppercase()),
        description: format!("{name} test bot"),
        template: TemplateSource::File(template.to_path_buf()),
        port: None,
        minimal: true,
    };
    lifecycle::create(store, &request).unwrap();
}

fn chat_token(store: &BotStore) -> String {
    generate_jwt_token(
        store.private_key_path(),
        TOKEN_ISSUER,
        "/ws",
        "webui",
        1,
        Some("user@example.test".into()),
        Some(UserRole::User),
    )
    .unwrap()
    .token
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

/// Poll the roster until every Bot reports `state`.
async fn wait_for_roster(base: &str, token: &str, state: &str) -> Value {
    let started = Instant::now();
    loop {
        let roster: Value = http()
            .get(format!("{base}/supervisor/v1/bots"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let all_there = roster
            .as_array()
            .is_some_and(|bots| !bots.is_empty() && bots.iter().all(|bot| bot["state"] == state));
        if all_there {
            return roster;
        }
        assert!(
            started.elapsed() < STARTUP_TIMEOUT,
            "Bots never all reached '{state}': {roster}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bots_run_as_real_gateways_behind_the_supervisor() {
    let root = tempfile::tempdir().unwrap();
    let template = write_template(root.path());
    let store = BotStore::new(root.path().join("bots"));
    create_bot(&store, "alpha", &template);
    create_bot(&store, "beta", &template);
    let alpha_port = store.get("alpha").unwrap().port;

    let manager = Arc::new(BotManager::new(
        store.clone(),
        PathBuf::from(env!("CARGO_BIN_EXE_rust-bot")),
    ));
    manager.reconcile().await;
    let public_key = std::fs::read(store.public_key_path()).unwrap();
    let app = router(SupervisorState::new(
        store.clone(),
        Arc::clone(&manager),
        public_key,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let base = format!("http://{address}");
    let chat = chat_token(&store);
    let admin = mint_admin_token(&store, "admin@example.test", 1).unwrap();

    // Both Bots come up as separate gateway processes.
    let roster = wait_for_roster(&base, &chat, "running").await;
    let names: Vec<&str> = roster
        .as_array()
        .unwrap()
        .iter()
        .map(|bot| bot["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta"]);

    // Plain HTTP reaches the Bot's own gateway.
    let auth_config: Value = http()
        .get(format!("{base}/bots/alpha/v1/auth/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auth_config["requireLogin"], true);

    // The WebSocket is forwarded; the gateway checks the token.
    let ws_base = format!("ws://{address}/bots/alpha/ws?client_id=live-test");
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("{ws_base}&token={chat}"))
        .await
        .expect("a chat token opens the Bot's WebSocket");
    let first = tokio::time::timeout(Duration::from_secs(20), socket.next())
        .await
        .expect("the gateway greets the client")
        .unwrap()
        .unwrap();
    let ready: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(ready["event"], "ready", "first frame: {ready}");
    drop(socket);

    // Without a token the gateway refuses the handshake, and the client sees it.
    match tokio_tungstenite::connect_async(ws_base.clone()).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected the gateway's 401, got {other:?}"),
    }
    // A supervisor-admin token is not a chat token, so the gateway refuses it too.
    match tokio_tungstenite::connect_async(format!("{ws_base}&token={admin}")).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected the gateway to refuse an admin token, got {other:?}"),
    }

    // Disabling a Bot stops its process.
    let disabled: Value = http()
        .post(format!("{base}/supervisor/v1/bots/beta/disable"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disabled["state"], "stopped");
    let unavailable = http()
        .get(format!("{base}/bots/beta/v1/auth/config"))
        .send()
        .await
        .unwrap();
    assert_eq!(unavailable.status(), 503);

    // Stopping the supervisor stops every gateway and frees its port.
    manager.stop_all().await;
    server.abort();
    let started = Instant::now();
    while !port_is_free(alpha_port) {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "alpha still holds its port"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
