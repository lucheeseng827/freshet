//! `freshet-serve --state URL` against a real `freshet-state-server`: the daemon binary
//! starts from hosted state, commits to it, and a restarted daemon plans warm.
//!
//! The store's rules (catching up before a plan, a commit refused once the state has
//! moved, a failed commit staying staged) are pinned against a fake store in the
//! library's tests. What is pinned here is the flag, the client and the server together.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use freshet_state_server::client::HostedState;
use freshet_state_server::http::{self, Tokens};
use freshet_state_server::store::Store;
use serde_json::{json, Value};

/// What the tests put in `FRESHET_STATE_TOKEN`: a placeholder, not a credential.
const TOKEN: &str = "dev-placeholder";

fn scratch(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("freshet-serve-hosted-{case}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A state server on an ephemeral port, its states under `dir`. Its base URL.
fn state_server(dir: &Path) -> String {
    let store = Store::open(dir, 10).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let tokens = Tokens { commit: Some(TOKEN.to_string()), read: None };
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            http::serve_on(store, tokens, listener).await.unwrap();
        });
    });
    format!("http://{addr}")
}

/// The daemon binary on `project`, starting from `state`. Killed on drop.
struct Daemon {
    child: Child,
    addr: SocketAddr,
    stderr: PathBuf,
}

impl Daemon {
    fn start(project: &Path, state: &str, stderr: PathBuf) -> Daemon {
        // Port 0: the daemon binds a free port and names it on its startup line, so no
        // other process can take it between a pick here and the daemon's bind.
        let mut child = Command::new(env!("CARGO_BIN_EXE_freshet-serve"))
            .args(["--project", project.to_str().unwrap(), "--state", state, "--port", "0"])
            .env("FRESHET_STATE_TOKEN", TOKEN)
            .env_remove("FRESHET_SERVE_TOKEN")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        let read = || std::fs::read_to_string(&stderr).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(30);
        let addr: SocketAddr = loop {
            let log = read();
            if let Some(rest) = log.split("listening on http://").nth(1) {
                break rest.split_whitespace().next().unwrap().parse().unwrap();
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!("the daemon exited ({status}) before it listened: {log}");
            }
            assert!(Instant::now() < deadline, "the daemon never listened: {log}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(TcpStream::connect(addr).is_ok(), "the daemon names {addr} and answers on it");
        Daemon { child, addr, stderr }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    /// One `/rpc` request, over a plain socket.
    fn rpc(&self, request: Value) -> Value {
        let body = request.to_string();
        let mut stream = TcpStream::connect(self.addr).unwrap();
        write!(
            stream,
            "POST /rpc HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").expect("an HTTP reply");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        serde_json::from_str(body).unwrap()
    }

    fn plan(&self) -> (u64, Vec<String>) {
        let reply = self.rpc(json!({"op": "plan"}));
        assert_eq!(reply["status"], "plan", "{reply}");
        let models = reply["plan"]["models"].as_array().unwrap();
        let names = models.iter().map(|m| m["name"].as_str().unwrap().to_string()).collect();
        (reply["token"].as_u64().unwrap(), names)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn project(dir: &Path) -> PathBuf {
    let models = dir.join("models");
    std::fs::create_dir_all(&models).unwrap();
    for (name, sql) in [
        ("stg_orders", "select id, amount from raw_orders"),
        ("orders_daily", "select id, sum(amount) as total from stg_orders group by id"),
    ] {
        std::fs::write(models.join(format!("{name}.sql")), sql).unwrap();
    }
    models
}

#[test]
fn the_daemon_commits_to_hosted_state_and_a_restarted_one_plans_warm() {
    let dir = scratch("restart");
    let state = format!("{}/v1/shop", state_server(&dir.join("states")));
    let models = project(&dir);

    let first = Daemon::start(&models, &state, dir.join("first.log"));
    assert!(first.log().contains("has no commit yet"), "{}", first.log());
    let (token, planned) = first.plan();
    assert_eq!(planned, ["stg_orders", "orders_daily"], "nothing committed yet: cold");
    let reply = first.rpc(json!({"op": "commit", "token": token}));
    assert_eq!(reply["status"], "committed", "{reply}");
    assert_eq!(reply["state_version"], 1, "{reply}");

    // Hosted state holds it, and says who wrote it.
    let client = HostedState::with_token(&state, TOKEN.to_string()).unwrap();
    let (version, snapshot) = client.load().unwrap();
    assert_eq!((version, snapshot.fingerprints.len()), (Some(1), 2));
    let newest = &client.history(1, None).unwrap().commits[0];
    let context = &newest.summary["context"];
    assert_eq!(context["command"], "commit", "{}", newest.summary);
    assert!(context["client"].as_str().unwrap().starts_with("freshet-serve/"), "{}", newest.summary);
    drop(first);

    // A rollout: a new process, the same state.
    let second = Daemon::start(&models, &state, dir.join("second.log"));
    assert!(second.log().contains("at version 1, 2 model(s) committed"), "{}", second.log());
    let (_, planned) = second.plan();
    assert!(planned.is_empty(), "warm from hosted state: {planned:?}");

    // Another writer, such as `freshet --state` in CI, forgets a model; the daemon's
    // next plan reads that commit rather than what it loaded at startup.
    let (_, mut theirs) = client.load().unwrap();
    theirs.fingerprints.remove("orders_daily");
    client.commit(Some(1), &theirs, json!({"client": "test"})).unwrap();
    let (stale, planned) = second.plan();
    assert_eq!(planned, ["orders_daily"]);

    // And a plan from before another commit is refused, not written over it.
    client.commit(Some(2), &theirs, json!({"client": "test"})).unwrap();
    let reply = second.rpc(json!({"op": "commit", "token": stale}));
    assert_eq!(reply["status"], "error", "{reply}");
    let message = reply["message"].as_str().unwrap();
    assert!(message.starts_with("state moved:") && message.contains("version 3"), "{message}");
    assert_eq!(client.load().unwrap().0, Some(3), "nothing landed over it");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_daemon_whose_state_cannot_be_read_does_not_start() {
    let dir = scratch("unreadable");
    let models = project(&dir);
    let state = format!("{}/v1/shop", state_server(&dir.join("states")));
    let out = Command::new(env!("CARGO_BIN_EXE_freshet-serve"))
        .args(["--project", models.to_str().unwrap(), "--state", &state, "--port", "0"])
        .env("FRESHET_STATE_TOKEN", "not-the-token")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--state") && stderr.contains("401"), "{stderr}");

    let out = Command::new(env!("CARGO_BIN_EXE_freshet-serve"))
        .args(["--project", models.to_str().unwrap(), "--state", &state])
        .env_remove("FRESHET_STATE_TOKEN")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("FRESHET_STATE_TOKEN"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}
