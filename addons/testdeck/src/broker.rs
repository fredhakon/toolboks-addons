//! HTTP API on 127.0.0.1 (loopback peers only), the 1 s tick loop and live rebinding when `config.port` changes.
use crate::scheduler::{Kind, Poll, Request, Ticket};
use crate::state::Shared;
use axum::extract::{ConnectInfo, Request as HttpRequest, State};
use axum::http::{header::CONTENT_TYPE, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// How long `/acquire` holds a waiting request before it answers "waiting".
pub const LONG_POLL: Duration = Duration::from_secs(20);

pub fn router(shared: Shared) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/acquire", post(acquire))
        .route("/started", post(started))
        .route("/heartbeat", post(heartbeat))
        .route("/release", post(release))
        .route("/cancel", post(cancel))
        .route("/pause", post(pause))
        .route("/resume", post(resume))
        .route("/orphans", get(orphans_list))
        .route("/orphans/kill", post(orphans_kill))
        .route("/cache/lookup", post(crate::cache::lookup))
        .route("/cache/wait", post(crate::cache::wait))
        .route("/cache/store", post(crate::cache::store))
        .route("/failed_first", post(crate::cache::failed_first))
        .route("/flaky", get(crate::known_red::flaky))
        .route(
            "/known_red",
            get(crate::known_red::get).post(crate::known_red::add),
        )
        .layer(middleware::from_fn_with_state(shared.clone(), seen))
        .layer(middleware::from_fn(loopback_only))
        .with_state(shared)
}

/// Notes when a script last asked for something; the AI setup section shows it.
async fn seen(State(s): State<Shared>, req: HttpRequest, next: Next) -> Response {
    s.lock().script_seen = Some(crate::winproc::local_minutes());
    next.run(req).await
}

async fn loopback_only(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: HttpRequest,
    next: Next,
) -> Response {
    if !peer.ip().is_loopback() {
        return (StatusCode::FORBIDDEN, Json(json!({"status": "forbidden"}))).into_response();
    }
    // A web page can post a body-less request (/pause, /resume) to 127.0.0.1 with a form content type and no CORS
    // preflight. A JSON content type forces a preflight the broker never answers, so every POST must carry one.
    let json_body = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("application/json"));
    if req.method() == Method::POST && !json_body {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({"status": "error", "reason": "POST needs Content-Type: application/json"})),
        )
            .into_response();
    }
    next.run(req).await
}

fn ok(found: bool) -> Response {
    if found {
        Json(json!({"status": "ok"})).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(json!({"status": "unknown"}))).into_response()
    }
}

async fn health() -> Json<Value> {
    Json(json!({"app": "testdeck", "version": env!("CARGO_PKG_VERSION")}))
}

async fn status(State(s): State<Shared>) -> Json<Value> {
    Json(s.status_json())
}

#[derive(Deserialize)]
struct AcquireBody {
    ticket: Option<Ticket>,
    kind: Option<Kind>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    requester: String,
    #[serde(default)]
    priority: i32,
    log_glob: Option<String>,
    /// The exact path of the job's log; wins over `log_glob`.
    log_path: Option<String>,
    shell_pid: Option<u32>,
    win_pid: Option<u32>,
    #[serde(default)]
    requeue_ok: bool,
    requeue_of: Option<Ticket>,
    suites: Option<u32>,
    max_workers: Option<u32>,
    label: Option<String>,
    #[serde(default)]
    rdb: bool,
}

/// New request (`kind` ...) or re-poll (`ticket`). A new waiting request answers at once so the client can show
/// its position; a re-poll waits up to `LONG_POLL` for a grant, a cancel or a position change.
async fn acquire(State(s): State<Shared>, Json(b): Json<AcquireBody>) -> Response {
    let (ticket, fresh) = match (b.ticket, b.kind) {
        (Some(t), _) => (t, false),
        (None, Some(kind)) => {
            let req = Request {
                kind,
                cwd: b.cwd,
                command: b.command,
                requester: b.requester,
                priority: b.priority,
                log_glob: b.log_path.or(b.log_glob),
                shell_pid: b.shell_pid,
                win_pid: b.win_pid,
                requeue_ok: b.requeue_ok,
                requeue_of: b.requeue_of,
                suites: b.suites,
                max_workers: b.max_workers,
                label: b.label,
                rdb: b.rdb,
            };
            (s.acquire(req), true)
        }
        (None, None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"status": "error", "reason": "kind or ticket required"})),
            )
                .into_response()
        }
    };
    let deadline = tokio::time::Instant::now() + LONG_POLL;
    let mut first_position = None;
    loop {
        let notified = s.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let reply = match s.poll(ticket) {
            Poll::Granted { workers } => {
                json!({"status": "granted", "ticket": ticket, "workers": workers})
            }
            Poll::Cancelled { reason } => {
                json!({"status": "cancelled", "ticket": ticket, "reason": reason})
            }
            Poll::Unknown => return ok(false),
            Poll::Waiting { position, why } => {
                let moved = first_position.is_some_and(|p| p != position);
                if !(fresh || moved || tokio::time::Instant::now() >= deadline) {
                    first_position.get_or_insert(position);
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = tokio::time::sleep_until(deadline) => {}
                    }
                    continue;
                }
                json!({"status": "waiting", "ticket": ticket, "position": position, "why": why})
            }
        };
        return Json(reply).into_response();
    }
}

#[derive(Deserialize)]
struct StartedBody {
    ticket: Ticket,
    pid: Option<u32>,
    log_glob: Option<String>,
    log_path: Option<String>,
    phase: Option<String>,
    lane: Option<String>,
}

async fn started(State(s): State<Shared>, Json(b): Json<StartedBody>) -> Response {
    let log = b.log_path.or(b.log_glob);
    ok(s.started(b.ticket, b.pid, log, b.phase.as_deref(), b.lane.as_deref()))
}

#[derive(Deserialize)]
struct TicketBody {
    ticket: Ticket,
}

async fn heartbeat(State(s): State<Shared>, Json(b): Json<TicketBody>) -> Response {
    if s.lock().sched.is_requeued(b.ticket) {
        return Json(json!({"status": "requeue"})).into_response();
    }
    ok(s.heartbeat(b.ticket))
}

async fn cancel(State(s): State<Shared>, Json(b): Json<TicketBody>) -> Response {
    ok(s.cancel(b.ticket))
}

#[derive(Deserialize)]
struct ReleaseBody {
    ticket: Ticket,
    exit_code: Option<i32>,
}

async fn release(State(s): State<Shared>, Json(b): Json<ReleaseBody>) -> Response {
    // The sink (SQLite in phase 2) and result.json reading block, so keep them off the async workers.
    ok(
        tokio::task::spawn_blocking(move || s.release(b.ticket, b.exit_code))
            .await
            .unwrap_or(false),
    )
}

async fn pause(State(s): State<Shared>) -> Response {
    s.set_paused(true);
    ok(true)
}

async fn resume(State(s): State<Shared>) -> Response {
    s.set_paused(false);
    ok(true)
}

/// `GET /orphans`: the same list as the Orphans section of Cleanup (a process snapshot, so off the async workers).
async fn orphans_list(State(s): State<Shared>) -> Json<Value> {
    let rows = tokio::task::spawn_blocking(move || crate::orphans::scan(&s))
        .await
        .unwrap_or_default();
    Json(json!({ "orphans": rows }))
}

#[derive(Deserialize)]
struct OrphanKillBody {
    pid: u32,
    start_unix: u64,
}

/// `POST /orphans/kill {pid, start_unix}`: the Kill button's code path; kills only a process a fresh scan still
/// lists as the same orphan, so it cannot reach a job's tree or a reused pid.
async fn orphans_kill(State(s): State<Shared>, Json(b): Json<OrphanKillBody>) -> Response {
    ok(
        tokio::task::spawn_blocking(move || crate::orphans::kill(&s, b.pid, b.start_unix))
            .await
            .unwrap_or(false),
    )
}

/// Binds `config.port` (0 = any free port) on 127.0.0.1, starts the server and the tick loop, and returns the
/// bound port. The tasks run on the current tokio runtime until it shuts down.
pub async fn start(shared: Shared) -> anyhow::Result<u16> {
    let port = shared.lock().config.port;
    let (bound, stop) = bind(&shared, port).await?;
    tokio::spawn(tick_loop(shared, port, stop));
    Ok(bound)
}

async fn bind(shared: &Shared, port: u16) -> anyhow::Result<(u16, oneshot::Sender<()>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let bound = listener.local_addr()?.port();
    let (stop, stopped) = oneshot::channel::<()>();
    let app = router(shared.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await;
    });
    shared.lock().bound_port = Some(bound);
    Ok((bound, stop))
}

async fn tick_loop(shared: Shared, mut port: u16, mut stop: oneshot::Sender<()>) {
    let mut every = tokio::time::interval(Duration::from_secs(1));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let s = shared.clone();
        let _ = tokio::task::spawn_blocking(move || s.tick()).await;
        let want = shared.lock().config.port;
        if want != port {
            // One attempt per change, so a taken port does not log every second.
            port = want;
            match bind(&shared, want).await {
                Ok((bound, new_stop)) => {
                    let _ = std::mem::replace(&mut stop, new_stop).send(());
                    eprintln!("testdeck: now listening on 127.0.0.1:{bound}");
                }
                Err(e) => {
                    eprintln!("testdeck: cannot bind port {want}: {e}; keeping the old listener")
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct JestResult {
    pub passed: u32,
    pub failed: u32,
    pub suites_total: u32,
    pub failing_suites: Vec<String>,
}

/// Resolves a jest log glob and reads jest's `result.json` next to the log (written by jt.sh).
pub fn jest_result(log_glob: &str) -> Option<JestResult> {
    let log = resolve_glob(log_glob)?;
    let text = std::fs::read_to_string(log.with_file_name("result.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0) as u32;
    let failing_suites = v
        .get("testResults")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|t| t.get("status").and_then(Value::as_str) == Some("failed"))
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    Some(JestResult {
        passed: n("numPassedTests"),
        failed: n("numFailedTests"),
        suites_total: n("numTotalTestSuites"),
        failing_suites,
    })
}

/// The newest existing path that matches `pattern`.
/// shortcut: one `*` in one path component (the shape of the jt.sh log dirs); use a glob crate if more is needed.
pub fn resolve_glob(pattern: &str) -> Option<PathBuf> {
    let path = Path::new(pattern);
    let comps: Vec<_> = path.components().collect();
    let Some(i) = comps
        .iter()
        .position(|c| c.as_os_str().to_string_lossy().contains('*'))
    else {
        return path.exists().then(|| path.to_path_buf());
    };
    let base: PathBuf = comps[..i].iter().collect();
    let rest: PathBuf = comps[i + 1..].iter().collect();
    let name = comps[i].as_os_str().to_string_lossy().into_owned();
    let (pre, suf) = name.split_once('*')?;
    std::fs::read_dir(&base)
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.len() >= pre.len() + suf.len() && n.starts_with(pre) && n.ends_with(suf)
        })
        .map(|e| e.path().join(&rest))
        .filter(|p| p.exists())
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::{AppState, Deps, FixedLoad, Shared};
    use serde_json::Value;
    use std::io::{Read, Write};

    /// A JSON POST; returns the whole response.
    fn post_json(port: u16, path: &str, body: &str) -> String {
        let mut s = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let len = body.len();
        write!(
            s,
            "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_exact_log_path_is_optional_and_wins_over_the_pattern() {
        // A scratch mirror dir: the default one is the machine-wide slot dir.
        let config = Config {
            mirror_dir: std::env::temp_dir()
                .join(format!("td-broker-test-{}", std::process::id()))
                .to_string_lossy()
                .into_owned(),
            ..Config::default()
        };
        let shared = AppState::new(config, None, Deps::fake());
        shared.lock().cores = 32;
        let (port, _stop) = bind(&shared, 0).await.unwrap();
        let s = shared.clone();
        tokio::task::spawn_blocking(move || {
            let log = |s: &Shared| s.lock().sched.running[0].req.log_glob.clone();
            // An old client's body.
            let old = r#"{"kind":"jest","log_glob":"jt-1-*"}"#;
            let r = post_json(port, "/acquire", old);
            assert!(r.contains(r#""status":"granted""#), "{r}");
            assert_eq!(log(&s).as_deref(), Some("jt-1-*"));
            assert!(s.lock().script_seen.is_some(), "a script was heard");
            let t = s.lock().sched.running[0].ticket;
            let body =
                format!(r#"{{"ticket":{t},"log_glob":"jt-2-*","log_path":"C:/a/jest.log"}}"#);
            assert!(post_json(port, "/started", &body).contains("200 OK"));
            assert_eq!(log(&s).as_deref(), Some("C:/a/jest.log"));
            let body = format!(r#"{{"ticket":{t}}}"#);
            assert!(post_json(port, "/started", &body).contains("200 OK"));
            assert_eq!(log(&s).as_deref(), Some("C:/a/jest.log"), "kept");
            s.release(t, None);
            post_json(
                port,
                "/acquire",
                r#"{"kind":"jest","log_path":"C:/b/jest.log"}"#,
            );
            assert_eq!(log(&s).as_deref(), Some("C:/b/jest.log"));
        })
        .await
        .unwrap();
    }

    /// A broker on a fixed load, with its own mirror dir.
    async fn admission(tag: &str, ram_free_gb: f32) -> (Shared, u16, impl Sized) {
        let config = Config {
            mirror_dir: std::env::temp_dir()
                .join(format!("td-admit-{tag}-{}", std::process::id()))
                .to_string_lossy()
                .into_owned(),
            ram_free_min_gb: 3.0,
            ..Config::default()
        };
        let mut deps = Deps::fake();
        deps.load = Box::new(FixedLoad {
            cpu: 0.0,
            ram_free_gb,
        });
        let shared = AppState::new(config, None, deps);
        shared.lock().cores = 32;
        let (port, stop) = bind(&shared, 0).await.unwrap();
        (shared, port, stop)
    }

    /// Sends an acquire and returns the reply's JSON.
    fn ask(port: u16, body: &str) -> Value {
        let r = post_json(port, "/acquire", body);
        // The body is the last line of the response.
        serde_json::from_str(r.lines().last().unwrap()).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e3_jobs_start_while_their_cores_fit_not_by_slot_count() {
        let (s, port, _stop) = admission("e3", 64.0).await;
        tokio::task::spawn_blocking(move || {
            for _ in 0..3 {
                let r = ask(port, r#"{"kind":"jest"}"#);
                assert_eq!(r["status"], "granted", "{r}");
            }
            let st = s.status_json();
            assert!(st.get("free_slots").is_none(), "{st}");
            assert!(st["free_cores"].is_u64(), "{st}");
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e4_a_second_grant_does_not_count_the_ram_the_first_was_promised() {
        // 6 GB free, 3 GB reserve: room for exactly one type check of 3 GB.
        let (s, port, _stop) = admission("e4", 6.0).await;
        tokio::task::spawn_blocking(move || {
            assert_eq!(ask(port, r#"{"kind":"tsc"}"#)["status"], "granted");
            assert_eq!(ask(port, r#"{"kind":"tsc"}"#)["status"], "waiting");
            let st = s.status_json();
            let why = st["queue"][0]["why"].as_str().unwrap_or_default();
            assert!(why.contains("RAM"), "{st}");
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e5_every_queued_job_says_why_it_waits() {
        let (s, port, _stop) = admission("e5", 64.0).await;
        tokio::task::spawn_blocking(move || {
            s.set_paused(true);
            let r = ask(port, r#"{"kind":"jest"}"#);
            ask(port, r#"{"kind":"tsc"}"#);
            assert_eq!(r["why"], "The queue is paused.", "{r}");
            let st = s.status_json();
            for i in 0..2 {
                assert_eq!(st["queue"][i]["why"], "The queue is paused.", "{st}");
                assert!(st["queue"][i].get("eta_secs").is_none(), "{st}");
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e7_the_new_fields_are_optional_and_cap_the_workers() {
        let (_s, port, _stop) = admission("e7", 64.0).await;
        tokio::task::spawn_blocking(move || {
            // An old client's body: the grant stays within what jt.sh runs.
            let old = ask(port, r#"{"kind":"jest","command":"jest"}"#);
            assert!((1..=8).contains(&old["workers"].as_u64().unwrap()), "{old}");
            let one = ask(
                port,
                r#"{"kind":"jest","suites":1,"label":"meta/a.test.ts","rdb":true}"#,
            );
            assert_eq!(one["workers"], 1, "{one}");
            let capped = ask(port, r#"{"kind":"jest","max_workers":3}"#);
            assert_eq!(capped["workers"], 3, "{capped}");
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e7_started_takes_an_optional_phase_and_lane() {
        let (s, port, _stop) = admission("e7-phase", 64.0).await;
        tokio::task::spawn_blocking(move || {
            let t = ask(port, r#"{"kind":"jest","rdb":true}"#)["ticket"].clone();
            let send = |body: String| {
                assert!(post_json(port, "/started", &body).contains(r#""status":"ok""#));
                s.status_json()["running"][0].clone()
            };
            // An old script sends neither.
            let r = send(format!(r#"{{"ticket":{t}}}"#));
            assert!(r["phase"].is_null() && r["lane"].is_null(), "{r}");
            let r = send(format!(r#"{{"ticket":{t},"phase":"lane-wait"}}"#));
            assert_eq!(r["phase"], "lane-wait", "{r}");
            let r = send(format!(r#"{{"ticket":{t},"phase":"run","lane":"B"}}"#));
            assert_eq!(
                (&r["phase"], &r["lane"]),
                (&"run".into(), &"B".into()),
                "{r}"
            );
            // A bare call keeps them; an unusable value is dropped, not stored.
            let r = send(format!(r#"{{"ticket":{t},"phase":"<b>","lane":""}}"#));
            assert_eq!(
                (&r["phase"], &r["lane"]),
                (&"run".into(), &"B".into()),
                "{r}"
            );
        })
        .await
        .unwrap();
    }

    /// One raw HTTP request to the broker; returns the status line.
    fn http(port: u16, method: &str, path: &str, content_type: Option<&str>) -> String {
        let mut s = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let ct = content_type
            .map(|c| format!("Content-Type: {c}\r\n"))
            .unwrap_or_default();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: x\r\n{ct}Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out.lines().next().unwrap_or_default().to_string()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_post_without_a_json_content_type_is_refused() {
        let shared = AppState::new(Config::default(), None, Deps::fake());
        let (port, _stop) = bind(&shared, 0).await.unwrap();
        let s = shared.clone();
        tokio::task::spawn_blocking(move || {
            // A cross-site form can send exactly these.
            for ct in [
                None,
                Some("text/plain"),
                Some("application/x-www-form-urlencoded"),
            ] {
                assert!(http(port, "POST", "/pause", ct).contains("415"), "{ct:?}");
            }
            assert!(!s.lock().sched.paused);
            assert!(http(port, "POST", "/pause", Some("application/json")).contains("200"));
            assert!(s.lock().sched.paused);
            assert!(http(
                port,
                "POST",
                "/resume",
                Some("application/json; charset=utf-8")
            )
            .contains("200"));
            assert!(!s.lock().sched.paused);
            assert!(http(port, "GET", "/health", None).contains("200"));
        })
        .await
        .unwrap();
    }
}
