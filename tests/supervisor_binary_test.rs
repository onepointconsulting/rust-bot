//! `rust-bot bots ...` end to end, with the real binary.
//!
//! Bots are created with the CLI and served by `rust-bot bots serve` as real
//! gateway processes. Covered here (and not by the in-process tests):
//! - the CLI lifecycle commands and `admin-token`;
//! - a WebUI restart: the gateway exits with RESTART_REQUESTED and the
//!   supervisor starts it again;
//! - a CLI change while the supervisor runs, applied by its reconcile timer;
//! - the HTTP lifecycle API with a token from `admin-token`;
//! - killing the supervisor: its gateways see stdin close and shut down;
//! - a taken supervisor port: `bots serve` says so and starts no Bot.
//!
//! No model is called; the provider is configured but never used.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use rust_bot::security::jwt::{UserRole, generate_jwt_token};
use rust_bot::supervisor::create::TOKEN_ISSUER;
use rust_bot::supervisor::registry::{BotStore, port_is_free};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TIMEOUT: Duration = Duration::from_secs(120);

/// Run `rust-bot bots --root <root> <args...>` to completion.
fn bots_cli(root: &Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_rust-bot"))
        .arg("bots")
        .arg("--root")
        .arg(root)
        .args(args)
        .output()
        .expect("run rust-bot bots");
    assert!(
        output.status.success(),
        "rust-bot bots {args:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// `rust-bot bots --root <root> add-user --email <email> --password-stdin`.
fn add_user(root: &Path, email: &str, password: &str) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-bot"))
        .arg("bots")
        .arg("--root")
        .arg(root)
        .args([
            "add-user",
            "--email",
            email,
            "--role",
            "admin",
            "--password-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run rust-bot bots add-user");
    use std::io::Write as _;
    writeln!(child.stdin.take().unwrap(), "{password}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "add-user failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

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

/// A port nothing listens on right now.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The running `bots serve` process; killed when dropped so a failing test
/// does not leave it behind (its gateways then stop on their own).
struct Supervisor(Child);

impl Supervisor {
    fn start(root: &Path, port: u16) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-bot"))
            .arg("bots")
            .arg("--root")
            .arg(root)
            .args(["serve", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start rust-bot bots serve");
        // Keep both pipes drained so the supervisor never blocks on output.
        for pipe in [
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    eprintln!("[supervisor] {line}");
                }
            });
        }
        Self(child)
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap()
}

/// A web UI token as a Bot's login mints it; admin, so it may restart a Bot.
fn chat_token(store: &BotStore) -> String {
    generate_jwt_token(
        store.private_key_path(),
        TOKEN_ISSUER,
        "/ws",
        "webui",
        1,
        Some("admin@example.test".into()),
        Some(UserRole::Admin),
    )
    .unwrap()
    .token
}

/// The roster, or `None` while the supervisor is not answering yet.
async fn roster(base: &str, token: &str) -> Option<Vec<Value>> {
    let response = http()
        .get(format!("{base}/supervisor/v1/bots"))
        .bearer_auth(token)
        .send()
        .await
        .ok()?;
    response.json::<Vec<Value>>().await.ok()
}

/// Wait until the roster has exactly the Bots and states in `expected`.
async fn wait_for_states(base: &str, token: &str, expected: &[(&str, &str)]) {
    let started = Instant::now();
    loop {
        let current: Vec<(String, String)> = roster(base, token)
            .await
            .unwrap_or_default()
            .iter()
            .map(|bot| {
                (
                    bot["name"].as_str().unwrap_or_default().to_string(),
                    bot["state"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let wanted: Vec<(String, String)> = expected
            .iter()
            .map(|(name, state)| (name.to_string(), state.to_string()))
            .collect();
        if current == wanted {
            return;
        }
        assert!(
            started.elapsed() < TIMEOUT,
            "roster never became {wanted:?}; last seen {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The next JSON event on `socket`, or `None` once it closed.
async fn next_event(socket: &mut Socket) -> Option<Value> {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(30), socket.next())
            .await
            .expect("the gateway went quiet")?;
        match message {
            Ok(Message::Text(text)) => return serde_json::from_str(text.as_str()).ok(),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => continue,
        }
    }
}

/// Run `rust-bot bots --root <root> serve --port <port>` and wait for it to
/// exit by itself; panics (after killing it) if it is still running after
/// `limit`.
fn serve_until_exit(root: &Path, port: u16, limit: Duration) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-bot"))
        .arg("bots")
        .arg("--root")
        .arg(root)
        .args(["serve", "--port", &port.to_string()])
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start rust-bot bots serve");
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > limit {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "bots serve kept running on a taken port: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn a_taken_supervisor_port_is_reported_and_starts_no_bot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("bots");
    let template = write_template(dir.path());
    bots_cli(
        &root,
        &[
            "create",
            "alpha",
            "--from",
            template.to_str().unwrap(),
            "--minimal",
        ],
    );
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();

    let output = serve_until_exit(&root, port, Duration::from_secs(30));

    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{printed}");
    assert!(
        printed.contains(&format!("port {port} on 127.0.0.1 is already in use")),
        "{printed}"
    );
    assert!(printed.contains("--port"), "{printed}");
    assert!(!printed.contains("Starting Bot"), "{printed}");
    let alpha_log = root.join("alpha/.rust-bot/logs/rust-bot.log");
    assert!(!alpha_log.exists(), "alpha was started: {alpha_log:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bots_cli_and_supervisor_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("bots");
    let template = write_template(dir.path());
    let template = template.to_str().unwrap();

    // CLI: create two Bots and list them.
    bots_cli(&root, &["create", "alpha", "--from", template, "--minimal"]);
    bots_cli(&root, &["create", "beta", "--from", template, "--minimal"]);
    let listed = String::from_utf8(bots_cli(&root, &["list"]).stdout).unwrap();
    assert!(
        listed.contains("alpha") && listed.contains("beta"),
        "{listed}"
    );
    let admin = String::from_utf8(
        bots_cli(&root, &["admin-token", "--email", "admin@example.test"]).stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    add_user(&root, "user@example.test", "s3cret");

    let store = BotStore::new(&root);
    let alpha_port = store.get("alpha").unwrap().port;
    let port = free_port();
    let base = format!("http://127.0.0.1:{port}");
    let supervisor = Supervisor::start(&root, port);
    wait_for_states(
        &base,
        &chat_token(&store),
        &[("alpha", "running"), ("beta", "running")],
    )
    .await;

    // One sign-in for every Bot: the supervisor forwards it to a running Bot.
    let refused = http()
        .post(format!("{base}/supervisor/v1/login"))
        .json(&json!({"email": "user@example.test", "password": "wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 401);
    let signed_in: Value = http()
        .post(format!("{base}/supervisor/v1/login"))
        .json(&json!({"email": "user@example.test", "password": "s3cret"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let chat = signed_in["token"].as_str().expect("a token").to_string();
    wait_for_states(&base, &chat, &[("alpha", "running"), ("beta", "running")]).await;
    for bot in ["alpha", "beta"] {
        let (mut socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://127.0.0.1:{port}/bots/{bot}/ws?client_id=binary-test&token={chat}"
        ))
        .await
        .unwrap_or_else(|e| panic!("{bot} refused the shared sign-in: {e}"));
        let ready = next_event(&mut socket).await.expect("ready event");
        assert_eq!(ready["event"], "ready", "{bot}: {ready}");
    }

    // The web UI is served at the roster and at every Bot's page.
    for page in ["/", "/bots/alpha/"] {
        let response = http().get(format!("{base}{page}")).send().await.unwrap();
        assert_eq!(response.status(), 200, "{page}");
        assert!(response.text().await.unwrap().contains("<html"), "{page}");
    }

    // A WebUI restart makes alpha's gateway exit with RESTART_REQUESTED; the
    // supervisor starts it again, and a new connection is served.
    let alpha_ws =
        format!("ws://127.0.0.1:{port}/bots/alpha/ws?client_id=binary-test&token={chat}");
    let (mut socket, _) = tokio_tungstenite::connect_async(alpha_ws.as_str())
        .await
        .unwrap();
    let ready = next_event(&mut socket).await.expect("ready event");
    assert_eq!(ready["event"], "ready", "{ready}");
    let restart = json!({"type": "restart_gateway", "chat_id": ready["chat_id"], "webui": true});
    socket
        .send(Message::Text(restart.to_string().into()))
        .await
        .unwrap();
    let mut saw_restarting = false;
    while let Some(event) = next_event(&mut socket).await {
        assert_ne!(event["event"], "restart_error", "restart refused: {event}");
        saw_restarting |= event["event"] == "restarting";
    }
    assert!(saw_restarting, "the gateway never acknowledged the restart");
    let started = Instant::now();
    loop {
        if let Ok((mut again, _)) = tokio_tungstenite::connect_async(alpha_ws.as_str()).await
            && next_event(&mut again)
                .await
                .is_some_and(|event| event["event"] == "ready")
        {
            break;
        }
        assert!(started.elapsed() < TIMEOUT, "alpha was not restarted");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // A CLI change while the supervisor runs is applied by its reconcile timer.
    bots_cli(&root, &["disable", "beta"]);
    wait_for_states(&base, &chat, &[("alpha", "running"), ("beta", "stopped")]).await;

    // The HTTP lifecycle API with the CLI's admin token.
    let created = http()
        .post(format!("{base}/supervisor/v1/bots"))
        .bearer_auth(&admin)
        .json(&json!({"name": "gamma", "title": "Gamma"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let refused = http()
        .post(format!("{base}/supervisor/v1/bots/gamma/disable"))
        .bearer_auth(&chat)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        403,
        "a chat token must not run lifecycle methods"
    );
    let disabled: Value = http()
        .post(format!("{base}/supervisor/v1/bots/gamma/disable"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disabled["state"], "stopped");
    let deleted = http()
        .delete(format!("{base}/supervisor/v1/bots/gamma"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    assert!(store.get("gamma").is_err());

    // Killing the supervisor closes its gateways' stdin, and they shut down.
    drop(supervisor);
    let started = Instant::now();
    while !port_is_free(alpha_port) {
        assert!(
            started.elapsed() < TIMEOUT,
            "alpha kept running after its supervisor died"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
