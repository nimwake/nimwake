//! 실제 `nimwaked`를 띄우는 end-to-end 회귀 테스트.
//!
//! 요구사항: PRD §41 E2E Tests, §44 CI Strategy.
//! 마일스톤: `.docs/phases/phase-1/03-milestones/04-v0.0.4-e2e-performance-baseline.md`
//!
//! 여기까지 오면 in-process 조립이 아니라 **배포되는 바이너리**가 검증 대상이다.
//! CLI 파싱, tracing 초기화, signal 처리, 종료 순서가 모두 포함된다.
//!
//! 각 테스트는 자기 daemon을 `--port 0`으로 띄운다. 고정 port를 쓰면 서로 충돌한다.

#![cfg(unix)]

mod harness;

use std::time::Duration;

use harness::{fixture, free_port, is_alive, is_listening, wait_for, Apps, Daemon, Lifecycle};

fn echo(apps: &Apps, name: &str, port: u16, lifecycle: Lifecycle) {
    let command = [
        fixture("echo-server").display().to_string(),
        port.to_string(),
    ];
    apps.app(name, port, &command, lifecycle);
}

/// PRD §41의 primary regression 시나리오.
///
/// ```text
/// start nimwaked → backend process == 0 → 100 concurrent requests
///   → HTTP 200, unique backend PID == 1
///   → idle timeout → backend process == 0
///   → new request → 200, new PID != old PID
/// ```
#[test]
fn the_primary_regression_scenario() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "hello", port, Lifecycle::default().idle(1));
    let daemon = Daemon::start(&apps);

    assert!(!is_listening(port), "every application starts asleep");

    // 100개의 동시 요청이 하나의 cold start로 합쳐져야 한다. (PRD §16, §40)
    let gateway = daemon.port();
    let workers: Vec<_> = (0..100)
        .map(|_| std::thread::spawn(move || harness::get(gateway, "hello.localhost")))
        .collect();

    let responses: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().expect("client thread finished"))
        .map(|result| result.expect("gateway responds"))
        .collect();

    assert!(
        responses.iter().all(|response| response.status == 200),
        "every request must succeed: {:?}",
        responses.iter().map(|r| r.status).collect::<Vec<_>>(),
    );

    let pids: std::collections::HashSet<_> = responses.iter().map(|r| r.pid()).collect();
    assert_eq!(
        pids.len(),
        1,
        "100 concurrent requests must start one process"
    );
    let first = *pids.iter().next().expect("one pid");

    wait_for(
        "the idle timeout to stop the app",
        Duration::from_secs(10),
        || !is_listening(port),
    );

    let again = daemon.get("hello.localhost");
    assert_eq!(again.status, 200);
    assert_ne!(
        again.pid(),
        first,
        "waking up again must start a new process"
    );
}

#[test]
fn a_warm_request_reuses_the_process() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "warm", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    let first = daemon.get("warm.localhost");
    let second = daemon.get("warm.localhost");

    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    assert_eq!(first.pid(), second.pid());
}

/// 요청이 계속 오는 동안에는 idle timer가 매번 리셋된다. (PRD §29)
///
/// 여기서 process가 바뀐다면 stale timer가 현재 세대를 정지시킨 것이다.
#[test]
fn a_request_before_the_idle_deadline_keeps_the_app_alive() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "busy", port, Lifecycle::default().idle(1));
    let daemon = Daemon::start(&apps);

    let first = daemon.get("busy.localhost");

    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(400));
        let response = daemon.get("busy.localhost");
        assert_eq!(response.status, 200);
        assert_eq!(
            response.pid(),
            first.pid(),
            "a stale idle timer must not stop the current process",
        );
    }
}

#[test]
fn an_app_that_crashes_is_restarted_by_the_next_request() {
    let apps = Apps::new();
    let port = free_port();
    let command = [
        fixture("exit-after-server").display().to_string(),
        port.to_string(),
        "400".to_owned(),
    ];
    apps.app("flaky", port, &command, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    let first = daemon.get("flaky.localhost");
    assert_eq!(first.status, 200);

    wait_for("the app to die on its own", Duration::from_secs(10), || {
        !is_listening(port)
    });

    let second = daemon.get("flaky.localhost");
    assert_eq!(second.status, 200, "a crashed app restarts on demand");
    assert_ne!(second.pid(), first.pid());
}

/// readiness가 startup timeout 안에 오지 않으면 `502`다. (PRD §22)
#[test]
fn an_app_that_never_becomes_ready_returns_502() {
    let apps = Apps::new();
    let port = free_port();
    let command = [
        fixture("slow-start-server").display().to_string(),
        port.to_string(),
        "5000".to_owned(),
    ];
    apps.app("slow", port, &command, Lifecycle::default().startup(1));
    let daemon = Daemon::start(&apps);

    let response = daemon.get("slow.localhost");
    assert_eq!(response.status, 502, "body: {}", response.body);

    // 취소된 기동이 child를 남기지 않았어야 한다. (Invariant 10)
    std::thread::sleep(Duration::from_millis(5500));
    assert!(!is_listening(port), "a cancelled cold start left an orphan");
}

/// STOPPING 중 도착한 요청은 실패시키지 않고 기다렸다가 재기동으로 처리한다. (PRD §31)
#[test]
fn a_request_during_stopping_is_served_after_the_restart() {
    let apps = Apps::new();
    let port = free_port();
    let command = [
        fixture("stubborn-server").display().to_string(),
        port.to_string(),
    ];
    apps.app(
        "stubborn",
        port,
        &command,
        Lifecycle::default().idle(1).shutdown(3),
    );
    let daemon = Daemon::start(&apps);

    let first = daemon.get("stubborn.localhost");
    assert_eq!(first.status, 200);

    // idle timeout이 지나 STOPPING에 들어가기를 기다린다.
    // stubborn-server는 SIGTERM을 무시하므로 shutdown timeout 동안 STOPPING이다.
    std::thread::sleep(Duration::from_millis(1500));

    let second = daemon.get("stubborn.localhost");
    assert_eq!(
        second.status, 200,
        "a request during STOPPING must not fail"
    );
    assert_ne!(
        second.pid(),
        first.pid(),
        "shutdown is not cancelled, so a new process serves the request",
    );
}

/// 상한을 넘은 요청은 `503`이고, process를 추가로 만들지 않는다. (PRD §69)
#[test]
fn requests_beyond_the_pending_limit_get_503() {
    const LIMIT: usize = 2;

    let apps = Apps::new();
    let port = free_port();
    let command = [
        fixture("slow-start-server").display().to_string(),
        port.to_string(),
        "1500".to_owned(),
    ];
    apps.app(
        "queue",
        port,
        &command,
        Lifecycle::default().max_pending(LIMIT),
    );
    let daemon = Daemon::start(&apps);

    let gateway = daemon.port();
    let workers: Vec<_> = (0..10)
        .map(|_| std::thread::spawn(move || harness::get(gateway, "queue.localhost")))
        .collect();

    let responses: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().expect("client thread finished"))
        .map(|result| result.expect("gateway responds"))
        .collect();

    let ok: Vec<_> = responses.iter().filter(|r| r.status == 200).collect();
    let rejected = responses.iter().filter(|r| r.status == 503).count();

    assert!(!ok.is_empty(), "waiters within the limit must be served");
    assert!(rejected > 0, "requests beyond the limit must be rejected");
    assert!(
        ok.len() <= LIMIT,
        "at most {LIMIT} waiters may ride the cold start"
    );

    let pids: std::collections::HashSet<_> = ok.iter().map(|r| r.pid()).collect();
    assert_eq!(pids.len(), 1, "overload must not start extra processes");
}

/// stdout을 대량으로 쏟아도 child가 멈추지 않아야 한다. (PRD §19, §41)
#[test]
fn a_noisy_app_keeps_serving() {
    let apps = Apps::new();
    let port = free_port();
    let command = [
        fixture("noisy-server").display().to_string(),
        port.to_string(),
    ];
    apps.app("noisy", port, &command, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    let first = daemon.get("noisy.localhost");
    assert_eq!(first.status, 200);

    // 기본 pipe buffer를 훨씬 넘길 만큼 출력하도록 시간을 준다.
    std::thread::sleep(Duration::from_millis(700));

    for attempt in 0..5 {
        let response = daemon.get("noisy.localhost");
        assert_eq!(response.status, 200, "attempt {attempt}");
        assert_eq!(
            response.pid(),
            first.pid(),
            "the process must not have restarted"
        );
    }
}

/// cold start를 거쳐도 POST body가 그대로 전달된다. (PRD §24)
#[test]
fn a_post_body_survives_a_cold_start() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "echo", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    assert!(!is_listening(port), "the body must cross a real cold start");

    let payload = "nimwake end-to-end body";
    let response = daemon.post("echo.localhost", "/echo", payload);

    assert_eq!(response.status, 200);
    assert_eq!(response.body, payload);
}

/// SIGTERM을 무시하는 application이라도 shutdown timeout 뒤에는 반드시 정리된다. (PRD §30)
///
/// daemon이 정지 완료를 기다린다는 것까지 함께 본다. 기다리지 않으면 즉시 종료해 버린다.
#[test]
fn graceful_shutdown_waits_for_the_shutdown_timeout() {
    let apps = Apps::new();
    let port = free_port();
    let command = [
        fixture("stubborn-server").display().to_string(),
        port.to_string(),
    ];
    apps.app("stubborn", port, &command, Lifecycle::default().shutdown(2));
    let mut daemon = Daemon::start(&apps);

    let child = daemon.get("stubborn.localhost").pid();
    assert!(is_alive(child));

    let elapsed = daemon.stop();

    assert!(
        elapsed >= Duration::from_secs(2),
        "the daemon must wait for the shutdown timeout before SIGKILL, took {elapsed:?}",
    );
    assert!(!is_alive(child), "the child outlived the daemon");
}

/// child process의 수명은 daemon의 수명을 넘지 않는다. (Invariant 10 / PRD §71)
#[test]
fn no_child_survives_the_daemon() {
    let apps = Apps::new();
    let ports = [free_port(), free_port()];
    echo(&apps, "one", ports[0], Lifecycle::default());
    echo(&apps, "two", ports[1], Lifecycle::default());
    let mut daemon = Daemon::start(&apps);

    let children = [
        daemon.get("one.localhost").pid(),
        daemon.get("two.localhost").pid(),
    ];
    assert!(children.iter().all(|pid| is_alive(*pid)));

    daemon.stop();

    for pid in children {
        assert!(!is_alive(pid), "child {pid} outlived the daemon");
    }
}

/// port가 충돌하는 manifest는 기동을 거부한다. (PRD §21)
#[test]
fn a_port_conflict_refuses_to_start() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "one", port, Lifecycle::default());
    echo(&apps, "two", port, Lifecycle::default());

    let (code, output) = Daemon::run_expecting_failure(&apps);

    assert_ne!(code, 0, "the daemon must refuse to start");
    assert!(
        output.contains("duplicate port"),
        "unexpected output: {output}",
    );
}

/// 등록되지 않은 host는 `404`이고 아무것도 깨우지 않는다. (PRD §23)
#[test]
fn an_unknown_host_wakes_nothing() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "known", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    let response = daemon.get("unknown.localhost");

    assert_eq!(response.status, 404);
    assert!(!is_listening(port), "a 404 must not start anything");
}

/// benchmark mode는 구간 계측을 JSON 한 줄씩 내보낸다. (PRD §72)
#[test]
fn benchmark_mode_emits_span_measurements() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "traced", port, Lifecycle::default());
    let daemon = Daemon::start_with(&apps, &["--trace-json"]);

    assert_eq!(daemon.get("traced.localhost").status, 200);

    wait_for(
        "the trace events to be written",
        Duration::from_secs(5),
        || {
            let output = daemon.output();
            output.iter().any(|line| line.contains("nimwake::startup"))
                && output.iter().any(|line| line.contains("nimwake::request"))
        },
    );

    let output = daemon.output();
    let startup = output
        .iter()
        .find(|line| line.contains("nimwake::startup"))
        .expect("a startup trace is emitted");

    // cold start는 단일 숫자가 아니라 구간으로 나와야 한다. (PRD §42)
    for field in ["queue_ns", "spawn_ns", "readiness_ns", "total_ns"] {
        assert!(startup.contains(field), "`{field}` missing from: {startup}");
    }

    let request = output
        .iter()
        .find(|line| line.contains("nimwake::request"))
        .expect("a request trace is emitted");

    // 이름만 보면 안 된다. 한때 계측값을 `u128`로 두었더니 tracing이 JSON에
    // **문자열**로 적었고, 이름만 보는 단언은 그것을 통과시켰다. (D29)
    //
    // 숫자로 뽑아 구간 관계까지 본다.
    let spans = numeric_fields(
        request,
        &[
            "routing_ns",
            "acquire_ns",
            "proxy_connect_ns",
            "backend_ns",
            "ttfb_ns",
        ],
    );

    // proxy connect와 backend는 나뉘어 있어야 한다. (PRD §72)
    //
    // 한동안 proxy connect 구간이 backend 왕복 전체를 담고 있었다. 둘을 합쳐
    // 두면 "연결이 느린가 / application이 느린가"를 구분할 수 없다.
    let connect = spans["proxy_connect_ns"];
    let backend = spans["backend_ns"];
    let ttfb = spans["ttfb_ns"];

    assert!(
        connect + backend <= ttfb,
        "connect({connect}) + backend({backend}) must fit in ttfb({ttfb}): {request}",
    );
    assert!(
        spans["routing_ns"] + spans["acquire_ns"] + connect + backend <= ttfb,
        "the spans must be consecutive sub-intervals of ttfb: {request}",
    );
}

/// JSON 한 줄에서 숫자 필드를 뽑는다. 문자열로 적혔으면 panic한다.
///
/// `"queue_ns":142`는 통과하고 `"queue_ns":"142"`는 실패한다. 후자는 실제로
/// 겪은 일이다. 계측값을 `u128`로 두면 tracing이 그렇게 적는다. (D29)
fn numeric_fields<'a>(line: &str, names: &[&'a str]) -> std::collections::BTreeMap<&'a str, u64> {
    names
        .iter()
        .map(|name| {
            let needle = format!("\"{name}\":");
            let start = line
                .find(&needle)
                .unwrap_or_else(|| panic!("`{name}` missing from: {line}"))
                + needle.len();
            let rest = &line[start..];

            assert!(
                !rest.starts_with('"'),
                "`{name}` is a string, not a number: {line}",
            );

            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let value = digits
                .parse()
                .unwrap_or_else(|_| panic!("`{name}` is not a number: {line}"));
            (*name, value)
        })
        .collect()
}

/// 요청 구간은 요청마다 나가므로 평소에는 꺼져 있어야 한다.
///
/// 켜 두면 운영 중인 daemon이 요청 하나당 로그 한 줄을 남긴다.
/// 비용도 공짜가 아니다 — 켜져 있으면 요청당 약 2.5µs, 꺼져 있으면 약 0.3ns다.
#[test]
fn request_traces_are_off_unless_asked_for() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "quiet", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    assert_eq!(daemon.get("quiet.localhost").status, 200);

    // 기동은 드물게 일어나고 운영자가 보고 싶어 하므로 평소에도 남는다.
    wait_for("the startup trace", Duration::from_secs(5), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("nimwake::startup"))
    });

    assert!(
        !daemon
            .output()
            .iter()
            .any(|line| line.contains("nimwake::request")),
        "per-request traces must stay off by default",
    );
}

// 아래는 supervisor가 의존하는 외부 동작이다. 바뀌면 host 쪽이 조용히 깨진다. (PRD §74)

/// 설정 오류는 `78`이다. supervisor는 재기동하지 않고 operator에게 넘긴다.
#[test]
fn a_configuration_failure_exits_with_78() {
    let apps = Apps::new();

    // manifest가 하나도 없다.
    let (code, output) = Daemon::run_expecting_failure(&apps);
    assert_eq!(code, 78, "unexpected output: {output}");
    assert!(output.contains("no manifests found"), "{output}");

    // host/port가 충돌한다.
    let port = free_port();
    echo(&apps, "one", port, Lifecycle::default());
    echo(&apps, "two", port, Lifecycle::default());
    let (code, output) = Daemon::run_expecting_failure(&apps);
    assert_eq!(code, 78, "unexpected output: {output}");
    assert!(output.contains("duplicate port"), "{output}");
}

/// 잘못된 인자도 설정 오류다.
#[test]
fn a_bad_argument_exits_with_78() {
    let (code, output) = Daemon::run(&["--nonsense"]);
    assert_eq!(code, 78, "unexpected output: {output}");
    assert!(output.contains("unknown option"), "{output}");
}

/// bind 실패는 `69`다. 시간이 해결할 수 있으므로 supervisor는 backoff 후 재시도한다.
#[test]
fn a_bind_failure_exits_with_69() {
    let apps = Apps::new();
    let app_port = free_port();
    echo(&apps, "taken", app_port, Lifecycle::default());

    // 먼저 뜬 daemon이 port를 쥐고 있다.
    let first = Daemon::start(&apps);
    let gateway = first.port();

    let (code, output) = Daemon::run(&[
        "--apps",
        &apps.path().display().to_string(),
        "--port",
        &gateway.to_string(),
    ]);

    assert_eq!(code, 69, "unexpected output: {output}");
    assert!(output.contains("failed to bind"), "{output}");
}

/// 기본은 loopback이다. 외부 노출은 opt-in이어야 한다. (PRD §74, §46)
#[test]
fn the_gateway_stays_on_loopback_unless_asked() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "local", port, Lifecycle::default());

    let daemon = Daemon::start(&apps);
    assert!(
        daemon.listen_addr().starts_with("127.0.0.1:"),
        "unexpected listen address: {}",
        daemon.listen_addr(),
    );
}

/// `--listen`으로 요청하면 loopback 밖으로 연다.
#[test]
fn the_gateway_opens_beyond_loopback_when_asked() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "lan", port, Lifecycle::default());

    let daemon = Daemon::start_with(&apps, &["--listen", "0.0.0.0:0"]);

    assert!(
        daemon.listen_addr().starts_with("0.0.0.0:"),
        "unexpected listen address: {}",
        daemon.listen_addr(),
    );
    // loopback으로도 여전히 닿는다.
    assert_eq!(daemon.get("lan.localhost").status, 200);
}

/// health probe는 어떤 application의 lifecycle도 건드리지 않아야 한다. (PRD §74)
///
/// supervisor가 등록된 Host로 probe하면 그 요청이 `acquire()`를 거쳐 app을 깨우고
/// idle timer를 계속 리셋한다. **supervisor가 scale-to-zero를 무력화한다.**
/// 그래서 "미등록 Host 요청은 상태를 바꾸지 않는다"를 계약으로 고정한다.
#[test]
fn health_probes_do_not_keep_an_app_awake() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "sleepy", port, Lifecycle::default().idle(1));
    let daemon = Daemon::start(&apps);

    let awake = daemon.get("sleepy.localhost");
    assert_eq!(awake.status, 200);
    assert!(is_listening(port));

    // supervisor가 하듯 짧은 간격으로 계속 probe한다.
    // 이것이 idle timer를 건드린다면 app은 영원히 잠들지 못한다.
    let probes = std::thread::spawn({
        let gateway = daemon.port();
        move || {
            let mut seen = Vec::new();
            for _ in 0..20 {
                seen.push(harness::get(gateway, "nimwake-health.invalid").map(|r| r.status));
                std::thread::sleep(Duration::from_millis(200));
            }
            seen
        }
    });

    wait_for(
        "the app to sleep while health probes keep arriving",
        Duration::from_secs(6),
        || !is_listening(port),
    );

    let statuses = probes.join().expect("probe thread finished");
    assert!(
        statuses.iter().all(|status| matches!(status, Ok(404))),
        "every probe must be answered with 404: {statuses:?}",
    );
}

/// probe는 잠든 app을 깨우지도 않는다.
#[test]
fn health_probes_do_not_wake_a_sleeping_app() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "asleep", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    for _ in 0..10 {
        assert_eq!(daemon.get("nimwake-health.invalid").status, 404);
    }

    assert!(!is_listening(port), "a health probe woke an application");
}

// 아래는 fixture가 아니라 **실제 애플리케이션**으로 도는 경로다.
//
// 지금까지의 모든 검증은 133줄짜리 Rust fixture 위에서 돌았다. 그것으로는
// "node 같은 런타임이 올라오는 시간", "앱이 SIGTERM에 스스로 나가는가",
// "앱 하나가 차지하는 메모리"를 알 수 없다.
//
// node가 없는 환경에서는 건너뛴다. 예제를 CI에서만 강제하면 로컬 실행이 막힌다.

/// `node` 실행 파일. `NIMWAKE_NODE`로 지정할 수 있다.
fn node() -> Option<std::path::PathBuf> {
    if let Ok(explicit) = std::env::var("NIMWAKE_NODE") {
        let path = std::path::PathBuf::from(explicit);
        return path.is_file().then_some(path);
    }

    let output = std::process::Command::new("sh")
        .args(["-c", "command -v node"])
        .output()
        .ok()?;

    let path = std::path::PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    path.is_file().then_some(path)
}

/// 저장소의 `examples/hello-node`.
fn hello_node_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/hello-node")
        .canonicalize()
        .expect("the example directory exists")
}

fn hello_node_app(apps: &Apps, port: u16, node: &std::path::Path) {
    apps.manifest(
        "hello",
        &format!(
            "name = \"hello\"\n\
             \n\
             [server]\n\
             host = \"hello.localhost\"\n\
             port = {port}\n\
             \n\
             [runtime]\n\
             command = [{:?}, \"server.js\"]\n\
             working_dir = {:?}\n\
             \n\
             [runtime.env]\n\
             PORT = \"{port}\"\n\
             \n\
             [lifecycle]\n\
             idle_timeout_seconds = 1\n\
             startup_timeout_seconds = 30\n\
             shutdown_timeout_seconds = 5\n",
            node.display().to_string(),
            hello_node_dir().display().to_string(),
        ),
    );
}

/// `examples/hello-node`가 실제로 Nimwake를 통해 서빙되는지 본다.
///
/// 이 테스트가 없으면 예제는 저장소에 있지만 아무도 실행하지 않는 코드가 된다.
/// 실제로 `v0.0.5`까지 그랬다.
#[test]
fn the_node_example_serves_through_nimwake() {
    let Some(node) = node() else {
        eprintln!("skipped: `node` not found (set NIMWAKE_NODE to point at it)");
        return;
    };

    let apps = Apps::new();
    let port = free_port();
    hello_node_app(&apps, port, &node);
    let daemon = Daemon::start_with(&apps, &["--trace-json"]);

    assert!(!is_listening(port), "the example starts asleep");

    let first = daemon.get("hello.localhost");
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert!(
        first.body.contains("hello from nimwake"),
        "unexpected body: {}",
        first.body,
    );

    // 같은 process를 재사용한다.
    let second = daemon.get("hello.localhost");
    assert_eq!(
        second.body, first.body,
        "a warm request must reuse the process"
    );

    // idle timeout으로 잠들고, 다시 깨우면 새 process다.
    wait_for("the example to sleep", Duration::from_secs(10), || {
        !is_listening(port)
    });
    let third = daemon.get("hello.localhost");
    assert_eq!(third.status, 200);
    assert_ne!(
        third.body, first.body,
        "waking up again must start a new process"
    );

    // 실제 런타임의 기동 구간이 기록되어야 한다. (PRD §42)
    wait_for("the startup trace", Duration::from_secs(5), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("nimwake::startup"))
    });
}

/// 실제 앱이 `SIGTERM`에 스스로 나가는지 본다.
///
/// fixture는 기본 signal 동작에 맡기지만, 실제 앱은 handler를 둔다.
/// daemon 종료가 shutdown timeout을 다 쓰지 않아야 정상이다.
#[test]
fn the_node_example_shuts_down_gracefully() {
    let Some(node) = node() else {
        eprintln!("skipped: `node` not found (set NIMWAKE_NODE to point at it)");
        return;
    };

    let apps = Apps::new();
    let port = free_port();
    hello_node_app(&apps, port, &node);
    let mut daemon = Daemon::start(&apps);

    assert_eq!(daemon.get("hello.localhost").status, 200);
    assert!(is_listening(port));

    let elapsed = daemon.stop();

    assert!(
        elapsed < Duration::from_secs(5),
        "the app should exit on SIGTERM without waiting for the shutdown timeout, took {elapsed:?}",
    );
    assert!(!is_listening(port), "the app outlived the daemon");
}

/// `SIGHUP`으로 application을 추가해도 **돌고 있던 것은 건드리지 않는다.** (PRD §76)
///
/// 이 테스트가 §76의 존재 이유다. 건드린다면 daemon 재시작과 다를 바 없다.
///
/// "건드리지 않았다"를 app process의 pid로 본다. `echo-server`가 자기 pid를
/// body로 돌려주므로 재적재 전후를 HTTP로 직접 비교할 수 있다.
#[test]
fn a_reload_adds_an_app_without_touching_the_running_ones() {
    let apps = Apps::new();
    let blog_port = free_port();
    let api_port = free_port();

    echo(
        &apps,
        "blog",
        blog_port,
        Lifecycle {
            idle: 300,
            ..Lifecycle::default()
        },
    );

    let daemon = Daemon::start(&apps);

    // blog를 깨워 두고 pid를 기억한다.
    let before = daemon.get("blog.localhost");
    assert_eq!(before.status, 200);
    let blog_pid = before.body.clone();
    assert!(!blog_pid.is_empty(), "echo-server reports its pid");

    // 아직 등록되지 않은 host는 404다.
    assert_eq!(
        daemon.get("api.localhost").status,
        404,
        "api is not registered yet",
    );

    // manifest를 더하고 재적재한다.
    echo(
        &apps,
        "api",
        api_port,
        Lifecycle {
            idle: 300,
            ..Lifecycle::default()
        },
    );
    daemon.reload();

    wait_for("the reload to report", Duration::from_secs(10), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("reloaded:"))
    });

    // 새 app이 서빙한다.
    let api = daemon.get("api.localhost");
    assert_eq!(api.status, 200, "the new app must serve after a reload");

    // **blog는 같은 process다.**
    let after = daemon.get("blog.localhost");
    assert_eq!(after.status, 200);
    assert_eq!(
        after.body, blog_pid,
        "the running app must not be restarted by a reload",
    );

    assert!(
        is_listening(blog_port),
        "blog must still be listening on its own port",
    );
}

/// **재적재 양쪽 경로에서 alias가 살아남는다.** (PRD §87, §76)
///
/// 재적재는 집합을 **두 경로로** 만든다.
///
/// ```text
/// 새로 들어온 app   Inner::from_specs   기동 때와 같은 경로
/// 유지되는 app      Inner::insert       이쪽만 쓰는 경로
/// ```
///
/// 처음에는 새 app만 확인했더니 **`insert`에서 alias를 통째로 빼는 뮤테이션이
/// 잡히지 않았다.** 돌고 있던 app의 alias가 재적재 뒤에 사라져도 아무도 모른다.
#[test]
fn a_reloaded_app_resolves_by_its_aliases() {
    let apps = Apps::new();
    let first = free_port();
    let added = free_port();
    // blog는 재적재를 **건너서 유지된다** — `insert` 경로를 지난다.
    //
    // alias를 **대문자와 port suffix로** 적는다. 그 경로의 정규화까지 함께 본다.
    echo_with_aliases(&apps, "blog", first, &["WWW.Blog.LocalHost:9999"]);

    let daemon = Daemon::start(&apps);
    let blog_before = daemon.get("blog.localhost");
    assert_eq!(blog_before.status, 200);
    assert_eq!(daemon.get("www.blog.localhost").status, 200);

    // manifest를 더한다. alias를 **대문자와 port suffix로** 적는다.
    echo_with_aliases(&apps, "api", added, &["WWW.Api.LocalHost:9999"]);
    daemon.reload();

    wait_for("the reload to report", Duration::from_secs(10), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("reloaded:"))
    });

    let primary = daemon.get("api.localhost");
    assert_eq!(primary.status, 200, "새 app이 서빙해야 한다");

    let alias = daemon.get("www.api.localhost");
    assert_eq!(
        alias.status, 200,
        "재적재로 들어온 alias도 찾아져야 한다 — 색인을 정규화하지 않으면 못 찾는다",
    );
    assert_eq!(
        alias.pid(),
        primary.pid(),
        "alias는 같은 process가 받아야 한다",
    );

    // **유지된 app의 alias도 살아 있어야 한다.** 이쪽이 `insert` 경로다.
    let kept = daemon.get("www.blog.localhost");
    assert_eq!(
        kept.status, 200,
        "재적재를 건너서 유지된 app의 alias가 사라지면 안 된다",
    );
    assert_eq!(
        kept.pid(),
        blog_before.pid(),
        "유지된 app은 같은 process여야 한다",
    );

    drop(daemon);
}

/// manifest에서 빼고 재적재하면 정지되고 routing에서 빠진다. (PRD §76)
#[test]
fn a_reload_stops_an_app_that_left_the_manifest() {
    let apps = Apps::new();
    let keep_port = free_port();
    let drop_port = free_port();

    for (name, port) in [("keep", keep_port), ("gone", drop_port)] {
        echo(
            &apps,
            name,
            port,
            Lifecycle {
                idle: 300,
                ..Lifecycle::default()
            },
        );
    }

    let daemon = Daemon::start(&apps);

    // 둘 다 깨워 둔다.
    assert_eq!(daemon.get("keep.localhost").status, 200);
    assert_eq!(daemon.get("gone.localhost").status, 200);
    assert!(is_listening(drop_port));

    // manifest를 지우고 재적재한다.
    std::fs::remove_dir_all(apps.path().join("gone")).expect("the manifest is removed");
    daemon.reload();

    wait_for("the reload to report", Duration::from_secs(10), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("reloaded:"))
    });

    // routing에서 빠졌다.
    assert_eq!(
        daemon.get("gone.localhost").status,
        404,
        "the route must be gone",
    );

    // process도 정지했다.
    wait_for(
        "the retired app to stop listening",
        Duration::from_secs(10),
        || !is_listening(drop_port),
    );

    // 남은 app은 그대로 서빙한다.
    assert_eq!(
        daemon.get("keep.localhost").status,
        200,
        "the remaining app must keep serving",
    );
}

/// 잘못된 manifest 집합으로 재적재하면 **아무것도 바뀌지 않는다.** (PRD §76)
///
/// daemon은 종료하지 않는다. 기동 시점의 검증 실패는 종료 코드 `78`이지만(PRD §74),
/// 재적재 실패는 이미 서빙 중인 application을 내릴 이유가 되지 않는다.
#[test]
fn a_reload_that_fails_validation_changes_nothing() {
    let apps = Apps::new();
    let port = free_port();

    echo(
        &apps,
        "blog",
        port,
        Lifecycle {
            idle: 300,
            ..Lifecycle::default()
        },
    );

    let daemon = Daemon::start(&apps);

    let before = daemon.get("blog.localhost");
    assert_eq!(before.status, 200);
    let blog_pid = before.body.clone();

    // 같은 port를 쓰는 app을 더한다. 집합 검증(§22)이 거부해야 한다.
    echo(
        &apps,
        "clash",
        port,
        Lifecycle {
            idle: 300,
            ..Lifecycle::default()
        },
    );
    daemon.reload();

    wait_for("the reload to be rejected", Duration::from_secs(10), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("reload rejected by validation"))
    });

    // 충돌하는 app은 등록되지 않았다.
    assert_eq!(
        daemon.get("clash.localhost").status,
        404,
        "nothing may be applied from an invalid set",
    );

    // 기존 app은 같은 process로 계속 서빙한다.
    let after = daemon.get("blog.localhost");
    assert_eq!(after.status, 200);
    assert_eq!(
        after.body, blog_pid,
        "a rejected reload must not disturb the running app",
    );

    // daemon이 살아 있다는 것은 바로 위 요청이 응답한 것으로 이미 증명된다.
}

/// 계속 실패하는 application은 **요청마다 기동을 재시도하지 않는다.** (PRD §77)
///
/// 이 테스트가 §77의 존재 이유다. backoff가 없으면 요청 8회가 spawn 8회가 된다.
/// 측정된 상한은 초당 623회였다.
///
/// 기동 시도 횟수를 daemon 로그에서 센다. 상태 코드만 보면 "시도하고 실패했다"와
/// "시도하지 않았다"를 구분할 수 없다 — 그 구분이 이 기능의 전부다.
#[test]
fn a_crash_looping_app_stops_being_respawned() {
    let apps = Apps::new();
    let port = free_port();

    // `crash-server`는 port를 bind하지 않고 바로 종료한다.
    apps.app(
        "boom",
        port,
        &[fixture("crash-server").display().to_string()],
        Lifecycle {
            idle: 60,
            startup: 3,
            ..Lifecycle::default()
        },
    );

    let daemon = Daemon::start(&apps);

    let mut codes = Vec::new();
    let mut retry_after = Vec::new();
    for _ in 0..8 {
        let response = daemon.get("boom.localhost");
        codes.push(response.status);
        retry_after.push(response.header("retry-after"));
    }

    // 처음 세 번은 시도하고 실패한다. `502`다. (PRD §24)
    assert_eq!(
        &codes[..3],
        &[502, 502, 502],
        "임계값까지는 시도해야 한다: {codes:?}",
    );
    assert!(
        retry_after[..3].iter().all(Option::is_none),
        "시도한 실패에는 Retry-After를 붙이지 않는다: {retry_after:?}",
    );

    // 그 뒤로는 시도하지 않는다. `503`과 `Retry-After`다. (PRD §77)
    assert!(
        codes[3..].iter().all(|code| *code == 503),
        "backoff는 503이다: {codes:?}",
    );
    for value in &retry_after[3..] {
        let seconds = value
            .as_deref()
            .expect("backoff에는 Retry-After가 붙는다")
            .parse::<u64>()
            .expect("Retry-After는 초 단위 정수다");
        assert!(
            (1..=30).contains(&seconds),
            "Retry-After가 범위를 벗어났다: {seconds}",
        );
    }

    // **요청 8회에 기동 시도는 3회뿐이다.**
    let attempts = daemon
        .output()
        .iter()
        .filter(|line| line.contains("starting application"))
        .count();
    assert_eq!(
        attempts, 3,
        "요청 8회가 spawn 8회가 되면 안 된다: {attempts}회 시도",
    );
}

/// 고친 manifest를 재적재하면 **backoff가 걸려 있어도 바로 기동한다.** (PRD §76, §77)
///
/// 실사용에서 가장 흔한 순서다 — 앱이 crash loop에 빠지고, 운영자가 원인을
/// 고치고, `SIGHUP`을 보낸다. 거기서 30초를 더 기다리게 만들면 고친 보람이 없다.
///
/// §76이 spec이 바뀐 application의 actor를 교체하므로 실패 이력도 함께 사라진다.
/// 그것이 의도인지 확인한다.
#[test]
fn a_reload_clears_the_backoff() {
    let apps = Apps::new();
    let broken_port = free_port();
    let good_port = free_port();

    // 깨진 앱: port를 bind하지 않고 바로 죽는다.
    apps.app(
        "fixme",
        broken_port,
        &[fixture("crash-server").display().to_string()],
        Lifecycle {
            idle: 60,
            startup: 3,
            ..Lifecycle::default()
        },
    );

    let daemon = Daemon::start(&apps);

    // backoff에 들어갈 때까지 요청한다.
    for _ in 0..4 {
        daemon.get("fixme.localhost");
    }
    let backing_off = daemon.get("fixme.localhost");
    assert_eq!(backing_off.status, 503, "backoff에 들어가야 한다");
    assert!(
        backing_off.header("retry-after").is_some(),
        "backoff에는 Retry-After가 붙는다",
    );

    // 명령을 고치고 재적재한다. port까지 바꾼다 — spec이 바뀌면 교체된다.
    apps.app(
        "fixme",
        good_port,
        &[
            fixture("echo-server").display().to_string(),
            good_port.to_string(),
        ],
        Lifecycle {
            idle: 60,
            startup: 10,
            ..Lifecycle::default()
        },
    );
    daemon.reload();

    wait_for("the reload to report", Duration::from_secs(10), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("reloaded:"))
    });

    // 기다리지 않고 바로 서빙한다.
    let fixed = daemon.get("fixme.localhost");
    assert_eq!(
        fixed.status, 200,
        "고친 뒤에는 backoff가 남아 있으면 안 된다",
    );
    assert!(
        fixed.header("retry-after").is_none(),
        "성공 응답에 Retry-After가 붙을 이유가 없다",
    );
}

/// 가용 메모리가 임계값 아래면 깨우지 않고 `503`으로 거절한다. (PRD §78)
///
/// 실제 기기의 가용량보다 큰 임계값을 주면 항상 부족한 상태가 된다.
/// `Retry-After`가 **없어야** 한다 — 메모리가 언제 풀릴지 모른다.
#[test]
fn a_wake_is_refused_when_the_system_is_short_on_memory() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "blog", port, Lifecycle::default());

    // 어떤 기기에서도 부족한 값. u64의 상한 근처를 쓰면 파싱 한계에 걸리므로
    // 넉넉하면서 현실적으로 도달 불가능한 값을 쓴다 (1 PiB).
    let daemon = Daemon::start_with(&apps, &["--min-free-memory-mb", "1073741824"]);

    let response = daemon.get("blog.localhost");
    assert_eq!(response.status, 503, "메모리가 부족하면 503이다");
    assert!(
        response.header("retry-after").is_none(),
        "메모리는 언제 풀릴지 모른다. Retry-After를 붙이면 거짓말이다",
    );
    assert!(
        response.body.contains("memory"),
        "본문이 이유를 말해야 한다: {}",
        response.body,
    );

    // **spawn하지 않았다.** port가 열리지 않아야 한다.
    assert!(
        !is_listening(port),
        "거절했으면 process를 띄우지 않아야 한다",
    );

    // 로그가 운영자에게 숫자를 준다.
    wait_for("the refusal to be logged", Duration::from_secs(5), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("refusing to wake"))
    });
}

/// 임계값이 `0`(기본)이면 평소대로 깨운다. (PRD §78)
///
/// 기본값이 서비스를 막지 않는다는 것이 이 테스트의 전부다.
#[test]
fn the_default_threshold_does_not_block_anything() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "blog", port, Lifecycle::default());

    let daemon = Daemon::start_with(&apps, &["--min-free-memory-mb", "0"]);

    let response = daemon.get("blog.localhost");
    assert_eq!(response.status, 200, "기본값은 아무것도 막지 않는다");
    assert!(is_listening(port));
}

/// 임계값을 넘길 만큼 넉넉하면 깨운다. (PRD §78)
#[test]
fn a_reachable_threshold_lets_the_wake_through() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "blog", port, Lifecycle::default());

    // 1MiB. CI runner든 전화기든 이보다는 남아 있다.
    let daemon = Daemon::start_with(&apps, &["--min-free-memory-mb", "1"]);

    assert_eq!(daemon.get("blog.localhost").status, 200);
    assert!(is_listening(port));
}

/// 숫자가 아닌 값은 설정 오류(`78`)다. (PRD §74, §78)
#[test]
fn a_non_numeric_threshold_is_a_config_error() {
    let (code, output) = Daemon::run(&["--min-free-memory-mb", "lots"]);
    assert_eq!(code, 78, "설정 오류는 78이다: {output}");
    assert!(
        output.contains("--min-free-memory-mb"),
        "어느 인자가 틀렸는지 말해야 한다: {output}",
    );
}

/// 임계값이 **실제 가용량과 같은 축척**으로 비교되는지 확인한다. (PRD §78)
///
/// 이 테스트가 없으면 1024배 단위 오류가 빠져나간다. 임계값 1MiB와 1PiB는
/// `MemAvailable`을 kB로 읽든 MiB로 읽든 각각 통과·거절이므로 둘 다 통과한다.
///
/// 지금 가용량을 테스트가 직접 읽고 **그 값을 기준으로 양쪽을 고정한다.**
/// 1GiB 여유를 두어 다른 process의 변동에 흔들리지 않게 한다.
#[test]
fn the_threshold_is_compared_at_the_real_scale() {
    let available_mb = read_available_mb().expect("/proc/meminfo is readable on Linux");
    assert!(
        available_mb > 2_048,
        "이 테스트는 2GiB 이상 여유가 있어야 한다: {available_mb}MiB",
    );

    // 지금보다 1GiB 더 요구하면 거절해야 한다.
    {
        let apps = Apps::new();
        let port = free_port();
        echo(&apps, "blog", port, Lifecycle::default());
        let daemon = Daemon::start_with(
            &apps,
            &["--min-free-memory-mb", &(available_mb + 1_024).to_string()],
        );

        assert_eq!(
            daemon.get("blog.localhost").status,
            503,
            "가용량보다 1GiB 더 요구하면 거절해야 한다 (가용 {available_mb}MiB)",
        );
        assert!(!is_listening(port), "거절했으면 띄우지 않아야 한다");
    }

    // 1GiB 적게 요구하면 통과해야 한다.
    {
        let apps = Apps::new();
        let port = free_port();
        echo(&apps, "blog", port, Lifecycle::default());
        let daemon = Daemon::start_with(
            &apps,
            &["--min-free-memory-mb", &(available_mb - 1_024).to_string()],
        );

        assert_eq!(
            daemon.get("blog.localhost").status,
            200,
            "가용량보다 1GiB 적게 요구하면 통과해야 한다 (가용 {available_mb}MiB)",
        );
    }
}

/// 테스트가 직접 `MemAvailable`을 읽는다.
///
/// daemon과 같은 값을 보기 위해 **같은 방식으로** 읽는다. 다른 출처를 쓰면
/// 비교의 의미가 사라진다.
fn read_available_mb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let mut parts = rest.split_whitespace();
            let value: u64 = parts.next()?.parse().ok()?;
            if parts.next()? != "kB" {
                return None;
            }
            return Some(value / 1024);
        }
    }
    None
}

/// 파일이나 pipe로 나갈 때는 **색을 칠하지 않는다.**
///
/// 기기 72h soak의 로그에서 이것을 발견했다. `nimwaked.log` 1.19MB 중 **39.3%가
/// ANSI escape sequence**였다 — 492KB가 색상 코드다. supervisor가 stdout을
/// 파일로 리다이렉트하는데 기본값이 색 켬이기 때문이다.
///
/// 이 테스트가 있었다면 72시간을 기다리지 않고 잡혔다. harness는 pipe로 읽으므로
/// 터미널이 아니다.
#[test]
fn logs_carry_no_ansi_escapes_when_redirected() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "blog", port, Lifecycle::default());

    let daemon = Daemon::start(&apps);
    assert_eq!(daemon.get("blog.localhost").status, 200);

    wait_for(
        "the startup trace to be written",
        Duration::from_secs(5),
        || {
            daemon
                .output()
                .iter()
                .any(|line| line.contains("application started"))
        },
    );

    let escape = char::from(0x1b_u8);
    let output = daemon.output();
    let colored: Vec<&String> = output.iter().filter(|line| line.contains(escape)).collect();

    assert!(
        colored.is_empty(),
        "pipe로 나가는 로그에 escape sequence가 있다 ({}줄). 첫 줄: {:?}",
        colored.len(),
        colored.first(),
    );
}

/// `SIGUSR1`이 지금 상태를 로그에 쓴다. (PRD §79)
///
/// **버전이 보이는 것이 핵심이다.** `deploy`는 떠 있는 process를 바꾸지 않으므로
/// 디스크의 바이너리와 돌고 있는 것이 다를 수 있다. 실기기에서 그 차이를 모르고
/// 72시간 측정을 시작할 뻔했다 — 기동 로그를 grep해서 겨우 알아냈다.
///
/// **OS pid도 맞아야 한다.** `ProcessId`(`proc#1`)는 내부 식별자이고 `ps`와 맞춰
/// 볼 수 없다. `echo-server`가 자기 pid를 body로 돌려주므로 직접 비교한다.
#[test]
fn a_status_snapshot_reports_the_version_and_each_app() {
    let apps = Apps::new();
    let blog_port = free_port();
    let api_port = free_port();
    echo(&apps, "blog", blog_port, Lifecycle::default());
    echo(&apps, "api", api_port, Lifecycle::default());

    let daemon = Daemon::start(&apps);

    // 둘 다 잠든 상태에서 한 번.
    daemon.snapshot();
    wait_for("the first snapshot", Duration::from_secs(10), || {
        daemon
            .output()
            .iter()
            .any(|line| line.contains("status snapshot"))
    });

    let output = daemon.output();
    let header = output
        .iter()
        .find(|line| line.contains("status snapshot"))
        .expect("a snapshot header is logged");
    assert!(
        header.contains(env!("CARGO_PKG_VERSION")),
        "버전이 보여야 한다: {header}",
    );
    assert!(header.contains("apps=2"), "app 수가 보여야 한다: {header}");

    // 잠든 app은 SLEEPING이고 pid가 없다.
    let sleeping: Vec<&String> = output
        .iter()
        .filter(|line| line.contains("state=SLEEPING"))
        .collect();
    assert_eq!(sleeping.len(), 2, "둘 다 잠들어 있어야 한다: {sleeping:?}");

    // blog를 깨우고 다시 찍는다.
    let response = daemon.get("blog.localhost");
    assert_eq!(response.status, 200);
    let app_pid = response.body.trim().to_owned();
    assert!(!app_pid.is_empty(), "echo-server reports its pid");

    let before = daemon.output().len();
    daemon.snapshot();
    // 출력을 한 번만 읽는다. 두 번 읽으면 그 사이에 자라 서로 다른 것을 본다.
    wait_for("the second snapshot", Duration::from_secs(10), || {
        let output = daemon.output();
        output.len() > before
            && output[before..]
                .iter()
                .any(|line| line.contains("status snapshot"))
    });

    let output = daemon.output();
    let running = output[before..]
        .iter()
        .find(|line| line.contains("app=\"blog\"") && line.contains("state=RUNNING"))
        .expect("blog is reported as running");

    // **OS pid가 맞아야 한다.** `proc#N`은 내부 식별자라 ps와 맞출 수 없다.
    assert!(
        running.contains(&format!("pid=\"{app_pid}\"")),
        "보고된 OS pid가 app이 알린 것과 달라야 하지 않는다 (app={app_pid}): {running}",
    );
    assert!(
        running.contains("process=\"proc#"),
        "내부 식별자도 함께 보여야 한다: {running}",
    );

    // api는 여전히 잠들어 있다 — 스냅샷이 상태를 바꾸지 않는다.
    assert!(
        output[before..]
            .iter()
            .any(|line| line.contains("app=\"api\"") && line.contains("state=SLEEPING")),
        "스냅샷은 어떤 app도 깨우지 않는다",
    );
}

/// gateway가 넣은 `X-Forwarded-For`를 **application이 실제로 받는다.** (PRD §81)
///
/// 단위 테스트는 `append_forwarded_for`를 직접 부르므로 `to_backend_request`가
/// 그것을 호출하는지 모른다. 실제로 호출을 지워도 일곱 개가 모두 통과했다.
/// **받는 쪽에서 되돌려 받아야 그 빈틈이 닫힌다.**
#[test]
fn the_app_receives_the_forwarded_client_address() {
    let apps = Apps::new();
    let port = free_port();
    apps.app(
        "echo",
        port,
        &[
            fixture("header-echo-server").display().to_string(),
            port.to_string(),
        ],
        Lifecycle::default(),
    );

    let daemon = Daemon::start(&apps);
    let response = daemon.get("echo.localhost");
    assert_eq!(response.status, 200);

    // loopback으로 접속했으므로 관측된 peer는 127.0.0.1이다.
    let lower = response.body.to_lowercase();
    assert!(
        lower.contains("x-forwarded-for: 127.0.0.1"),
        "application이 X-Forwarded-For를 받지 못했다. 받은 header:\n{}",
        response.body,
    );

    // port는 들어가지 않는다 — 이 header는 주소 목록이다.
    let line = response
        .body
        .lines()
        .find(|line| line.to_lowercase().starts_with("x-forwarded-for:"))
        .expect("the header is present");
    assert!(
        !line.contains(':') || line.matches(':').count() == 1,
        "port가 들어갔다: {line}",
    );
}

/// 클라이언트가 보낸 값 **뒤에** 붙는다. 맨 오른쪽이 gateway가 관측한 것이다. (PRD §81)
///
/// gateway는 왼쪽의 값을 검증하지 않는다. 그것이 신뢰 경계이고, application이
/// 알고 읽어야 한다.
#[test]
fn a_client_supplied_chain_is_preserved_on_the_left() {
    let apps = Apps::new();
    let port = free_port();
    apps.app(
        "echo",
        port,
        &[
            fixture("header-echo-server").display().to_string(),
            port.to_string(),
        ],
        Lifecycle::default(),
    );

    let daemon = Daemon::start(&apps);

    // 클라이언트가 직접 X-Forwarded-For를 보낸다 — 스푸핑 시나리오다.
    let response = daemon
        .get_with_headers("echo.localhost", &[("x-forwarded-for", "198.51.100.23")])
        .expect("gateway responds");
    assert_eq!(response.status, 200);

    let line = response
        .body
        .lines()
        .find(|line| line.to_lowercase().starts_with("x-forwarded-for:"))
        .unwrap_or_else(|| panic!("헤더가 없다:\n{}", response.body));

    assert!(
        line.contains("198.51.100.23"),
        "클라이언트가 보낸 값이 남아야 한다: {line}",
    );
    assert!(
        line.trim_end().ends_with("127.0.0.1"),
        "맨 오른쪽이 gateway가 관측한 것이어야 한다: {line}",
    );
}

/// `--version`은 버전 한 줄만 내고 `0`으로 끝낸다. (PRD §74)
///
/// 호스트가 **daemon을 띄우지 않고** 이 binary가 무엇인지 물을 수 있어야 한다.
/// 모르는 인자는 설정 오류(`78`)이므로, 새 flag를 붙일지 결정하려면 먼저 버전을
/// 알아야 한다 — `nimwake-android`가 `--min-free-memory-mb`에서 그 문제를
/// 만났다 (nimwake-android#43).
#[test]
fn the_version_flag_prints_one_line_and_exits_zero() {
    for flag in ["--version", "-V"] {
        let (code, output) = Daemon::run(&[flag]);
        assert_eq!(code, 0, "`{flag}`는 0으로 끝난다: {output}");

        let lines: Vec<&str> = output.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.len(), 1, "`{flag}`는 한 줄만 낸다: {output:?}");
        assert!(
            lines[0].starts_with("nimwaked "),
            "`{flag}`의 출력 형식이 다르다: {}",
            lines[0],
        );
        assert!(
            lines[0].contains(env!("CARGO_PKG_VERSION")),
            "`{flag}`가 crate 버전을 내지 않았다: {}",
            lines[0],
        );
    }
}

/// `--version`은 manifest를 읽지 않는다. (PRD §74)
///
/// 디렉터리가 없어도 버전은 답해야 한다 — 호스트가 배포 **전에** 물을 수 있다.
#[test]
fn the_version_flag_does_not_need_manifests() {
    let (code, output) = Daemon::run(&["--apps", "/nonexistent", "--version"]);
    assert_eq!(code, 0, "manifest 없이도 버전은 답한다: {output}");
    assert!(output.contains("nimwaked "), "{output}");
}

/// peer 제한이 있는 manifest를 쓴다. (PRD §82)
fn echo_allowing(apps: &Apps, name: &str, port: u16, allow: &str) {
    let command = fixture("echo-server").display().to_string();
    apps.manifest(
        name,
        &format!(
            "name = \"{name}\"\n\
             \n\
             [server]\n\
             host = \"{name}.localhost\"\n\
             port = {port}\n\
             allow = [{allow}]\n\
             \n\
             [runtime]\n\
             command = [{command:?}, \"{port}\"]\n\
             working_dir = \".\"\n\
             \n\
             [lifecycle]\n\
             idle_timeout_seconds = 60\n\
             startup_timeout_seconds = 10\n\
             shutdown_timeout_seconds = 5\n\
             max_pending_requests = 100\n",
        ),
    );
}

/// 대역 밖의 peer는 `403`을 받고 **app은 깨어나지 않는다.** (PRD §82)
///
/// 깨우지 않는 것이 핵심이다 — 거절할 요청이 process를 띄우면 그것만으로
/// 자원 고갈 수단이 된다.
#[test]
fn a_peer_outside_the_allowlist_is_refused_without_waking_the_app() {
    let apps = Apps::new();
    let port = free_port();
    // 테스트는 127.0.0.1에서 접속한다. LAN 대역만 허용하면 막혀야 한다.
    echo_allowing(&apps, "lan-only", port, "\"192.168.0.0/16\"");
    let daemon = Daemon::start(&apps);

    assert!(!is_listening(port), "application starts asleep");

    let response = daemon.get("lan-only.localhost");
    assert_eq!(response.status, 403, "대역 밖의 peer는 거절한다");

    // **깨우지 않았는지가 이 테스트의 핵심이다.**
    assert!(
        !is_listening(port),
        "거절한 요청이 application을 깨우면 안 된다",
    );

    assert!(
        daemon
            .output()
            .iter()
            .any(|line| line.contains("peer is not allowed")),
        "막은 사실을 로그에 남긴다",
    );
}

/// 대역 안의 peer는 통과한다. (PRD §82)
#[test]
fn a_peer_inside_the_allowlist_is_served() {
    let apps = Apps::new();
    let port = free_port();
    echo_allowing(&apps, "loopback", port, "\"127.0.0.0/8\"");
    let daemon = Daemon::start(&apps);

    let response = daemon.get("loopback.localhost");
    assert_eq!(response.status, 200, "대역 안의 peer는 서빙한다");
    assert!(is_listening(port), "통과한 요청은 application을 깨운다");
}

/// `allow`를 적지 않으면 모두 허용한다. 기존 manifest는 그대로다. (PRD §82)
#[test]
fn an_absent_allowlist_permits_everyone() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "open", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    assert_eq!(daemon.get("open.localhost").status, 200);
}

/// **`X-Forwarded-For`로 우회할 수 없다.** (PRD §82)
///
/// 이 테스트가 §82에서 가장 중요하다. 접근 제어가 XFF를 믿으면 header 한 줄로
/// 뚫린다. 판단은 gateway가 직접 관측한 TCP peer로만 한다.
#[test]
fn a_forged_forwarded_header_cannot_bypass_the_allowlist() {
    let apps = Apps::new();
    let port = free_port();
    echo_allowing(&apps, "lan-only", port, "\"192.168.0.0/16\"");
    let daemon = Daemon::start(&apps);

    for forged in ["192.168.0.1", "192.168.0.1, 10.0.0.1", "127.0.0.1"] {
        let response = daemon
            .get_with_headers("lan-only.localhost", &[("X-Forwarded-For", forged)])
            .expect("gateway responds");
        assert_eq!(
            response.status, 403,
            "`X-Forwarded-For: {forged}`로 우회되면 안 된다",
        );
    }

    assert!(!is_listening(port), "거절한 요청은 깨우지 않는다");
}

/// 여러 대역 중 하나만 맞아도 통과한다. (PRD §82)
#[test]
fn any_matching_range_admits_the_peer() {
    let apps = Apps::new();
    let port = free_port();
    echo_allowing(
        &apps,
        "multi",
        port,
        "\"192.168.0.0/16\", \"127.0.0.1\", \"10.0.0.0/8\"",
    );
    let daemon = Daemon::start(&apps);

    assert_eq!(daemon.get("multi.localhost").status, 200);
}

/// 틀린 CIDR은 **daemon을 띄우지 않는다.** (PRD §82, §21)
///
/// 접근 제어 규칙을 조용히 건너뛰면 열린 채로 도는 것과 같다.
#[test]
fn a_malformed_range_refuses_to_start() {
    for bad in [
        "\"not-a-range\"",
        "\"192.168.0.0/33\"",
        "\"192.168.0.9/16\"",
    ] {
        let apps = Apps::new();
        let port = free_port();
        echo_allowing(&apps, "broken", port, bad);

        let (code, output) = Daemon::run_expecting_failure(&apps);
        assert_eq!(code, 78, "`allow = [{bad}]`는 기동을 막는다: {output}");
    }
}

/// 느린 header는 상한에 걸려 끊긴다. (PRD §83)
///
/// **이 테스트가 `timer` 누락을 잡는다.** hyper의 `header_read_timeout`은
/// `Builder::timer`가 없으면 조용히 동작하지 않는다 — 문서의 기본값 30초도
/// 적용되지 않는다. 그래서 §83 전까지 header 읽기에 아무 상한이 없었다.
#[test]
fn a_slow_header_is_cut_off() {
    use std::io::{Read, Write};

    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "slow", port, Lifecycle::default());
    let daemon = Daemon::start_with(&apps, &["--header-read-timeout-seconds", "1"]);

    let mut stream = std::net::TcpStream::connect(("127.0.0.1", daemon.port()))
        .expect("gateway accepts the connection");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout is set");

    // request line만 보내고 header를 끝내지 않는다 — slowloris의 모양이다.
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: slow.localhost\r\n")
        .expect("the opening bytes are written");
    stream.flush().expect("flushed");

    // 상한이 없으면 여기서 영원히 막힌다. 있으면 gateway가 끊는다.
    let mut sink = Vec::new();
    let read = stream.read_to_end(&mut sink);

    assert!(
        read.is_ok(),
        "gateway가 연결을 끊어야 한다. 읽기가 시간 초과로 실패했다면 상한이 없는 것이다: {read:?}",
    );
    assert!(
        !is_listening(port),
        "header도 다 받지 못한 요청이 application을 깨우면 안 된다",
    );
}

/// 상한을 끄면(`0`) 느린 header를 기다린다. (PRD §83)
///
/// 켜져 있다는 것을 보이려면 꺼진 쪽도 달라야 한다.
#[test]
fn the_header_timeout_can_be_turned_off() {
    use std::io::Write;

    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "patient", port, Lifecycle::default());
    let daemon = Daemon::start_with(&apps, &["--header-read-timeout-seconds", "0"]);

    let mut stream = std::net::TcpStream::connect(("127.0.0.1", daemon.port()))
        .expect("gateway accepts the connection");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout is set");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: patient.localhost\r\n")
        .expect("the opening bytes are written");
    stream.flush().expect("flushed");

    // 2초 안에 끊기지 않아야 한다 — 우리 쪽 읽기가 먼저 시간 초과한다.
    let mut buffer = [0_u8; 64];
    let outcome = std::io::Read::read(&mut stream, &mut buffer);
    assert!(
        outcome.is_err(),
        "상한을 껐으면 gateway가 기다려야 한다. 끊겼다: {outcome:?}",
    );
}

/// `Content-Length`가 상한을 넘으면 `413`이고 **app을 깨우지 않는다.** (PRD §83)
#[test]
fn a_declared_body_over_the_limit_is_refused_without_waking_the_app() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "small", port, Lifecycle::default());
    let daemon = Daemon::start_with(&apps, &["--max-request-body-mb", "1"]);

    assert!(!is_listening(port), "application starts asleep");

    // 2MiB를 선언한다. 실제로 보내지 않아도 header만으로 거절된다.
    let response = daemon
        .post_declaring("small.localhost", "/", 2 * 1024 * 1024)
        .expect("gateway responds");
    assert_eq!(response.status, 413, "선언된 본문이 상한을 넘으면 413이다");

    assert!(
        !is_listening(port),
        "거절할 요청이 application을 깨우면 안 된다",
    );
}

/// 상한 안의 본문은 통과한다. (PRD §83)
#[test]
fn a_body_within_the_limit_is_served() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "ok-size", port, Lifecycle::default());
    let daemon = Daemon::start_with(&apps, &["--max-request-body-mb", "1"]);

    let response = daemon.post("ok-size.localhost", "/", "hello");
    assert_eq!(response.status, 200);
}

/// 상한을 켜지 않으면 큰 본문도 통과한다. 기본은 꺼짐이다. (PRD §83)
#[test]
fn the_body_limit_is_off_by_default() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "unlimited", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    let body = "x".repeat(256 * 1024);
    let response = daemon.post("unlimited.localhost", "/", &body);
    assert_eq!(response.status, 200, "기본값은 본문을 제한하지 않는다");
}

/// 정지가 **끝난** 것과 걸린 시간을 로그에 남긴다. (PRD §79)
///
/// 전에는 `stopping application`만 있어서 정지가 끝났는지, 얼마나 걸렸는지
/// 로그로 알 수 없었다. `nimwake-android`가 블로그의 SIGTERM 정지를 재면서
/// **프로세스를 직접 봐야 했다** (그쪽 리포트 13).
#[test]
fn stopping_an_application_logs_its_completion_and_duration() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "brief", port, Lifecycle::default().idle(1));
    let daemon = Daemon::start(&apps);

    assert_eq!(daemon.get("brief.localhost").status, 200);
    assert!(is_listening(port), "application is awake");

    // **기다릴 것은 로그 한 줄이다.** 그것이 정지 완료를 함의한다.
    //
    // 전에는 포트가 닫히기를 10초, 로그가 오기를 또 10초 기다렸다. 두 예산이
    // 직렬이라 느린 러너에서 앞쪽이 먹어 버리면 뒤쪽이 모자란다 — CI에서
    // `timed out after 10s waiting for the stop completion`으로 실패했다.
    //
    // 완료 로그는 daemon이 `StopCompleted`를 처리할 때 쓰므로 프로세스가 사라진
    // 뒤다. 포트가 닫힌 것과 로그가 수집된 것은 다르다.
    wait_for(
        "the stop completion to reach the log",
        Duration::from_secs(30),
        || {
            daemon
                .output()
                .iter()
                .any(|line| line.contains("stopped application") && line.contains("app=brief"))
        },
    );

    assert!(
        !is_listening(port),
        "정지 완료 로그가 났으면 프로세스는 사라졌다",
    );

    let lines = daemon.output();
    let started = lines
        .iter()
        .find(|line| line.contains("stopping application") && line.contains("app=brief"));
    let finished = lines
        .iter()
        .find(|line| line.contains("stopped application") && line.contains("app=brief"));

    assert!(started.is_some(), "정지 시작은 전부터 남았다: {lines:?}");
    let finished = finished.unwrap_or_else(|| panic!("정지 완료가 로그에 없다: {lines:?}"));

    assert!(
        finished.contains("took_ms="),
        "걸린 시간이 없으면 재려고 프로세스를 봐야 한다: {finished}",
    );

    // 시작 줄과 완료 줄이 같은 operation으로 짝이 되어야 한다.
    let operation_of = |line: &str| {
        line.split_whitespace()
            .find(|field| field.starts_with("operation_id="))
            .map(ToOwned::to_owned)
    };
    assert_eq!(
        operation_of(started.expect("start line")),
        operation_of(finished),
        "시작과 완료가 같은 operation_id여야 짝을 지을 수 있다",
    );
}

/// 정지 중 요청이 합류해도 `took_ms`는 **정지가 시작된 때부터**다. (PRD §79)
///
/// 합류 지점에서 시각을 다시 잡으면 걸린 시간이 실제보다 짧게 나온다. 측정값이
/// 조용히 거짓이 되는 쪽이 아예 없는 것보다 나쁘다 — 그 수치를 보고 정지가
/// 빠르다고 판단하게 된다.
#[test]
fn a_request_joining_a_stop_does_not_shorten_the_reported_duration() {
    let apps = Apps::new();
    let port = free_port();
    let command = [
        fixture("stubborn-server").display().to_string(),
        port.to_string(),
    ];
    // stubborn-server는 SIGTERM을 무시하므로 shutdown timeout 내내 STOPPING이다.
    apps.app(
        "joiner",
        port,
        &command,
        Lifecycle::default().idle(1).shutdown(5),
    );
    let daemon = Daemon::start(&apps);

    assert_eq!(daemon.get("joiner.localhost").status, 200);

    // idle timeout(1초)이 지나 STOPPING에 들어간다. SIGTERM을 무시하므로 정지는
    // shutdown timeout(5초)만큼, 약 1초~6초 구간이다.
    //
    // **합류를 한참 뒤에 만든다.** 1.5초에 합류시키면 "합류부터"와 "정지 시작부터"가
    // 둘 다 2.5초가 되어 뮤테이션이 통과한다 — 실제로 겪었다. 3초면 3초 대 5초다.
    std::thread::sleep(Duration::from_millis(3000));
    assert_eq!(
        daemon.get("joiner.localhost").status,
        200,
        "정지 중 요청은 재기동으로 처리된다 (PRD §31)",
    );

    // 완료 로그가 수집되기를 기다린다 — 위 테스트와 같은 이유다.
    wait_for(
        "the stop completion to reach the log",
        Duration::from_secs(30),
        || {
            daemon
                .output()
                .iter()
                .any(|line| line.contains("stopped application") && line.contains("app=joiner"))
        },
    );

    let completion = daemon
        .output()
        .into_iter()
        .find(|line| line.contains("stopped application") && line.contains("app=joiner"))
        .unwrap_or_else(|| panic!("정지 완료 로그가 없다"));

    let took_ms: u128 = completion
        .split_whitespace()
        .find_map(|field| field.strip_prefix("took_ms="))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("took_ms를 읽을 수 없다: {completion}"));

    // SIGTERM을 무시하는 app이라 shutdown timeout(5초)만큼 걸린다. 합류 시각부터
    // 재면 3초 남짓으로 보인다.
    assert!(
        took_ms >= 4_000,
        "정지는 shutdown timeout(5초)만큼 걸렸는데 {took_ms}ms로 보고됐다 — \
         합류 지점부터 재고 있다: {completion}",
    );
}

/// WebSocket upgrade는 `501`이고 **app을 깨우지 않는다.** (PRD §84)
///
/// 전에는 `Upgrade`를 hop-by-hop으로 지우고 평범한 GET으로 넘겼다. backend가
/// 200을 돌려주면 클라이언트는 "handshake failed"만 보고 원인을 알 수 없다.
#[test]
fn a_websocket_upgrade_is_refused_without_waking_the_app() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "realtime", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    assert!(!is_listening(port), "application starts asleep");

    for value in ["websocket", "WebSocket", "websocket, h2c"] {
        let response = daemon
            .get_with_headers(
                "realtime.localhost",
                &[("Upgrade", value), ("Connection", "Upgrade")],
            )
            .expect("gateway responds");
        assert_eq!(
            response.status, 501,
            "`Upgrade: {value}`는 501이어야 한다 — 200이면 조용히 내려간 것이다",
        );
    }

    assert!(
        !is_listening(port),
        "거절할 요청이 application을 깨우면 안 된다",
    );
    assert!(
        daemon
            .output()
            .iter()
            .any(|line| line.contains("refusing a websocket upgrade")),
        "왜 거절했는지 로그에 남아야 한다",
    );
}

/// `websocket`이 아닌 upgrade 토큰은 지금처럼 통과한다. (PRD §84)
///
/// `Upgrade: h2c`를 덧붙이는 클라이언트가 있고 RFC는 서버가 무시해도 된다고 한다.
/// 지금 정상 처리되는 요청을 깨뜨리지 않는다.
#[test]
fn other_upgrade_tokens_still_pass_through() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "plain", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    for value in ["h2c", "TLS/1.2"] {
        let response = daemon
            .get_with_headers("plain.localhost", &[("Upgrade", value)])
            .expect("gateway responds");
        assert_eq!(
            response.status, 200,
            "`Upgrade: {value}`는 거절 대상이 아니다",
        );
    }
}

/// control socket으로 요청 한 줄을 보내고 응답 한 줄을 받는다. (PRD §85)
fn control(path: &std::path::Path, request: &str) -> std::io::Result<String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(request.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(line)
}

/// `status`가 §79의 로그 대신 기계가 읽는 형식을 준다. (PRD §85)
///
/// `nimwake-android`가 `kill -USR1` 뒤 `nimwaked.log`를 grep하고 있었다. 이
/// 창구가 그것을 대체한다.
#[test]
fn the_control_socket_answers_status() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "reported", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    // daemon이 `listening on`을 낸 뒤에는 socket이 이미 있어야 한다.
    let response = control(&socket, r#"{"command":"status"}"#).expect("control socket answers");

    assert!(
        response.contains(r#""contract":1"#),
        "계약 번호가 있어야 읽는 쪽이 형식 변경을 안다: {response}",
    );
    assert!(
        response.contains(&format!(r#""version":"{}""#, env!("CARGO_PKG_VERSION"))),
        "돌고 있는 daemon의 버전: {response}",
    );
    assert!(
        response.contains(r#""name":"reported""#),
        "app이 들어 있어야 한다: {response}",
    );
    assert!(
        response.contains(r#""state":"SLEEPING""#),
        "깨우지 않은 app은 SLEEPING이다: {response}",
    );
    assert!(
        response.contains(r#""host":"reported.localhost""#),
        "host가 있어야 라우팅과 맞출 수 있다: {response}",
    );

    // 상태를 묻는 것이 app을 깨우지 않는다.
    assert!(!is_listening(port), "status가 application을 깨우면 안 된다");

    drop(daemon);
}

/// 깨운 뒤에는 OS pid가 들어온다. (PRD §85)
///
/// **내부 식별자가 아니라 `ps`와 맞출 수 있는 값이어야 한다** — §79에서 한 번
/// 틀렸던 것이다.
#[test]
fn status_reports_the_os_pid_of_a_running_app() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "awake", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    let served = daemon.get("awake.localhost");
    assert_eq!(served.status, 200);

    let response = control(&socket, r#"{"command":"status"}"#).expect("control socket answers");
    assert!(
        response.contains(r#""state":"RUNNING""#),
        "서빙 중이면 RUNNING이다: {response}",
    );

    // backend가 자기 pid를 돌려준다. 그것과 같아야 한다.
    let reported = response
        .split(r#""pid":"#)
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|digits| digits.parse::<u32>().ok())
        .unwrap_or_else(|| panic!("pid를 읽을 수 없다: {response}"));

    assert_eq!(
        reported,
        served.pid(),
        "control socket의 pid가 backend가 말한 pid와 달라서는 안 된다 — \
         내부 식별자를 내보내고 있다: {response}",
    );

    drop(daemon);
}

/// 모르는 명령은 오류를 돌려주고 **연결을 끊지 않는다.** (PRD §85)
///
/// 끊으면 읽는 쪽이 "daemon이 죽었나"와 "명령을 모르나"를 구분할 수 없다.
#[test]
fn an_unknown_command_gets_an_error_not_a_closed_connection() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "any", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    for request in [
        r#"{"command":"nonsense"}"#,
        r#"{"not-a-command":1}"#,
        "not json at all",
        "",
    ] {
        let response = control(&socket, request)
            .unwrap_or_else(|error| panic!("`{request}`에 응답해야 한다: {error}"));
        assert!(
            response.contains(r#""error""#),
            "`{request}` → 오류 객체여야 한다: {response}",
        );
        assert!(
            response.contains(r#""contract":1"#),
            "오류에도 계약 번호가 있어야 한다: {response}",
        );
    }

    // 오류를 준 뒤에도 창구는 살아 있다.
    let after = control(&socket, r#"{"command":"status"}"#).expect("still answering");
    assert!(after.contains(r#""apps""#), "{after}");

    drop(daemon);
}

/// 켜지 않으면 socket을 만들지 않는다. (PRD §85)
#[test]
fn no_socket_is_created_unless_asked() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "quiet", port, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    assert_eq!(daemon.get("quiet.localhost").status, 200);

    let strays: Vec<_> = std::fs::read_dir(apps.path())
        .expect("apps dir is readable")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "sock"))
        .collect();
    assert!(
        strays.is_empty(),
        "요구하지 않은 socket을 만들면 안 된다: {:?}",
        strays
            .iter()
            .map(std::fs::DirEntry::path)
            .collect::<Vec<_>>(),
    );
}

/// 디렉터리가 없으면 **기동하지 않는다.** (PRD §85)
///
/// 만들어 주면 그 권한을 Core가 정하게 되고, 0600 socket의 의미가 사라진다.
#[test]
fn a_missing_socket_directory_refuses_to_start() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "nowhere", port, Lifecycle::default());

    let socket = apps.path().join("no-such-dir").join("control.sock");
    let (code, output) = Daemon::run(&[
        "--apps",
        &apps.path().display().to_string(),
        "--port",
        "0",
        "--control-socket",
        &socket.display().to_string(),
    ]);

    assert_eq!(code, 78, "디렉터리가 없으면 설정 오류다: {output}");
    assert!(
        output.contains("control socket"),
        "무엇이 문제인지 말해야 한다: {output}",
    );
}

/// 정상 종료에서 socket 파일을 남기지 않는다. (PRD §85)
///
/// **실패하면 무엇이 일어났는지 말한다.** `wait_for`만으로는 "지워지지 않았다"
/// 뿐이고, daemon이 정상 종료했는지 · 종료 로그를 어디까지 냈는지 · 디렉터리에
/// 무엇이 남았는지를 알 수 없다. CI에서 세 번 실패하면서 추론만 쌓았다.
#[test]
fn the_socket_file_is_removed_on_shutdown() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "tidy", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let mut daemon =
        Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);
    assert!(socket.exists(), "기동하면 socket이 있어야 한다");

    let took = daemon.stop();

    // 종료 순서에서 명시적으로 지운다. `stop()`이 돌아온 뒤에는 이미 없어야
    // 한다 — 예산은 느린 러너를 위한 여유다.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while socket.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    assert!(
        !socket.exists(),
        "socket 파일이 남았다.
         stop()이 걸린 시간: {took:?}  (SHUTDOWN_DEADLINE을 넘겼다면 SIGKILL이다)
         디렉터리에 남은 것: {:?}
         daemon의 마지막 출력:
{}",
        std::fs::read_dir(apps.path())
            .map(|entries| entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect::<Vec<_>>())
            .unwrap_or_default(),
        daemon.output().join(
            "
"
        ),
    );
}

/// JSON과 TOML을 다루는 테스트가 쓰는 문자. 소스에 직접 적으면 escape가
/// 겹쳐 읽기 어렵다.
const QUOTE: &str = "\"";
const BACKSLASH: &str = "\\";

/// `nimwake` CLI를 돌린다. (PRD §86)
fn cli(args: &[&str], socket_env: Option<&std::path::Path>) -> (i32, String, String) {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nimwake"));
    command.args(args);
    match socket_env {
        Some(path) => {
            command.env("NIMWAKE_SOCKET", path);
        }
        // 환경이 새어 들어오면 "경로를 주지 않았다"를 볼 수 없다.
        None => {
            command.env_remove("NIMWAKE_SOCKET");
        }
    }
    let out = command.output().expect("nimwake runs");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `nimwake status`가 사람이 읽는 표를 낸다. (PRD §86)
#[test]
fn the_cli_prints_a_table_of_applications() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "listed", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    let (code, out, err) = cli(&["status"], Some(&socket));
    assert_eq!(code, 0, "답을 받으면 0이다: {err}");
    assert!(
        out.contains(&format!("nimwaked {}", env!("CARGO_PKG_VERSION"))),
        "돌고 있는 daemon의 버전을 낸다: {out}",
    );
    assert!(out.contains("APP"), "표 머리: {out}");
    assert!(out.contains("listed"), "app 이름: {out}");
    assert!(out.contains("SLEEPING"), "깨우지 않은 app의 상태: {out}");

    // 상태를 묻는 것이 app을 깨우지 않는다.
    assert!(!is_listening(port), "status가 application을 깨우면 안 된다");

    drop(daemon);
}

/// `--json`은 daemon의 응답을 **가공하지 않고** 낸다. (PRD §86)
///
/// CLI가 다시 포맷하면 계약이 두 곳이 된다.
#[test]
fn the_cli_passes_json_through_unchanged() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "raw", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    let (code, out, err) = cli(&["status", "--json"], Some(&socket));
    assert_eq!(code, 0, "{err}");

    let line = out.trim();
    assert!(
        line.starts_with('{') && line.ends_with('}'),
        "JSON 한 줄: {out}"
    );
    assert!(line.contains(r#""contract":1"#), "{out}");
    assert!(line.contains(r#""name":"raw""#), "{out}");
    // 사람이 읽는 표가 섞이면 안 된다.
    assert!(!out.contains("APP"), "표가 섞였다: {out}");

    drop(daemon);
}

/// 깨운 뒤에는 pid가 표에 들어온다. (PRD §86)
#[test]
fn the_cli_shows_the_pid_of_a_running_app() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "busy", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    let served = daemon.get("busy.localhost");
    assert_eq!(served.status, 200);

    let (code, out, err) = cli(&["status"], Some(&socket));
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("RUNNING"), "{out}");
    assert!(
        out.contains(&served.pid().to_string()),
        "backend가 말한 pid가 표에 있어야 한다: {out}",
    );

    drop(daemon);
}

/// 플래그가 환경 변수를 이긴다. (PRD §86)
#[test]
fn the_socket_flag_wins_over_the_environment() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "flagged", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    // 환경은 엉뚱한 곳을 가리키고, 플래그가 맞는 곳을 가리킨다.
    let wrong = apps.path().join("not-a-socket.sock");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nimwake"));
    let out = command
        .args(["status", "--socket", &socket.display().to_string()])
        .env("NIMWAKE_SOCKET", &wrong)
        .output()
        .expect("nimwake runs");

    assert_eq!(
        out.status.code(),
        Some(0),
        "플래그를 따라야 한다: {}",
        String::from_utf8_lossy(&out.stderr),
    );

    drop(daemon);
}

/// 경로를 주지 않으면 **설정 오류(78)**다. 추측하지 않는다. (PRD §86)
#[test]
fn a_missing_socket_path_is_a_config_error() {
    let (code, _out, err) = cli(&["status"], None);
    assert_eq!(code, 78, "경로가 없으면 설정 오류다: {err}");
    assert!(
        err.contains("NIMWAKE_SOCKET") || err.contains("--socket"),
        "무엇을 주어야 하는지 말해야 한다: {err}",
    );
}

/// **닿지 못한 것(69)과 설정이 틀린 것(78)을 가른다.** (PRD §86)
///
/// 스크립트가 "아직 안 떴다"(기다린다)와 "설정이 틀렸다"(고친다)를 다르게
/// 다뤄야 한다. 둘을 같은 코드로 내면 재시도 루프가 영원히 돈다.
#[test]
fn an_unreachable_socket_is_distinct_from_a_config_error() {
    let apps = Apps::new();
    let missing = apps.path().join("nobody-is-here.sock");

    let (code, _out, err) = cli(&["status"], Some(&missing));
    assert_eq!(code, 69, "닿지 못하면 69다: {err}");
    assert!(err.contains("cannot reach"), "{err}");

    // 같은 상황에서 78이 나오면 스크립트가 영원히 재시도한다.
    assert_ne!(code, 78, "설정 오류와 구분되어야 한다");
}

/// 모르는 명령과 모르는 플래그는 78이다. (PRD §86)
#[test]
fn unknown_arguments_are_config_errors() {
    let apps = Apps::new();
    let socket = apps.path().join("control.sock");

    for args in [
        vec!["nonsense"],
        vec!["status", "--nope"],
        vec!["status", "extra"],
        vec!["status", "--socket"],
    ] {
        let (code, _out, err) = cli(&args, Some(&socket));
        assert_eq!(code, 78, "`{args:?}` → 78이어야 한다: {err}");
    }
}

/// `--help`과 `--version`은 socket 없이도 답한다. (PRD §86)
#[test]
fn help_and_version_need_no_socket() {
    let (code, out, _err) = cli(&["--help"], None);
    assert_eq!(code, 0);
    assert!(out.contains("nimwake"), "{out}");
    assert!(out.contains("EXIT CODES"), "종료 코드를 적어야 한다: {out}");

    let (code, out, _err) = cli(&["--version"], None);
    assert_eq!(code, 0);
    assert_eq!(out.trim(), format!("nimwake {}", env!("CARGO_PKG_VERSION")));
}

/// 연결해 놓고 보내지 않으면 **상한에 걸려 오류를 받는다.** (PRD §85)
///
/// 크기 상한만으로는 모자라다 — 아무것도 보내지 않는 쪽이 task를 영원히
/// 붙잡는다. §83이 gateway에서 막은 것과 같은 모양이다.
#[test]
fn a_silent_control_connection_is_cut_off() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;

    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "patient", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    let stream = UnixStream::connect(&socket).expect("control socket accepts");
    // 우리 쪽 읽기 상한은 서버의 10초보다 넉넉해야 한다 — 서버가 먼저 답해야 한다.
    stream
        .set_read_timeout(Some(Duration::from_secs(25)))
        .expect("read timeout is set");

    // 한 글자도 보내지 않는다.
    let mut line = String::new();
    let read = BufReader::new(stream).read_line(&mut line);

    assert!(
        read.is_ok(),
        "서버가 상한 안에 답해야 한다. 우리 쪽이 시간 초과했다면 상한이 없는 것이다: {read:?}",
    );
    assert!(
        line.contains(r#""error""#),
        "왜 끊겼는지 알려야 한다: {line:?}",
    );

    // 그 뒤에도 창구는 살아 있다.
    drop(daemon);
}

/// **`listening on` 직후의 `SIGTERM`도 종료 절차를 돈다.** (Invariant 10)
///
/// 전에는 종료 신호를 `gateway.serve(...)` 호출 시점에 처음 등록했는데 그것은
/// `listening on`보다 뒤다. 그 창에 `SIGTERM`이 오면 기본 동작인 **즉시 종료**가
/// 일어나 종료 절차가 하나도 돌지 않았다 — application이 살아남고 control
/// socket 파일도 남는다.
///
/// CI에서 드러났다: `stop()`이 20ms에 돌아왔고 daemon의 출력이 `listening on`
/// 에서 끝나 있었다. **supervisor가 띄우고 바로 멈추면 실기기에서도 같다.**
#[test]
fn a_shutdown_signal_right_after_startup_still_runs_the_shutdown_sequence() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "racy", port, Lifecycle::default());

    let socket = apps.path().join("control.sock");
    let mut daemon =
        Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    // `listening on`을 읽은 **직후**에 보낸다. 사이에 아무것도 하지 않는다 —
    // 그것이 이 테스트의 요점이다.
    daemon.stop();

    let output = daemon.output().join("\n");
    assert!(
        output.contains("shutdown signal received"),
        "종료 신호를 받았다는 기록이 없다 — 기본 동작으로 죽었다:\n{output}",
    );
    assert!(
        output.contains("stopping every application"),
        "종료 절차가 돌지 않았다 — application이 살아남는다 (Invariant 10):\n{output}",
    );
    assert!(
        !socket.exists(),
        "종료 절차가 돌았으면 socket 파일이 없다. 남은 것: {:?}",
        std::fs::read_dir(apps.path())
            .map(|entries| entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect::<Vec<_>>())
            .unwrap_or_default(),
    );
}

/// **escape와 unescape가 서로의 역임을 끝까지 확인한다.** (PRD §85, §86)
///
/// `control.rs`가 app 이름 · host · state · 오류 메시지를 JSON 문자열에 넣으며
/// escape하고, `nimwake`가 그것을 되돌린다. 둘은 짝이지만 **다른 crate에 있고
/// 각자의 단위 테스트만 있었다** — 짝이 맞는지는 아무도 보지 않았다.
///
/// 이름에 문자 제한이 없다. manifest의 `name`은 그냥 문자열이고, TOML의 literal
/// string(`'...'`)은 따옴표를 그대로 담는다.
#[test]
fn a_name_needing_escapes_survives_the_round_trip() {
    let apps = Apps::new();
    let port = free_port();
    let command = fixture("echo-server").display().to_string();

    // TOML literal string이라 escape가 필요 없다. 따옴표와 한글을 함께 넣는다.
    apps.manifest(
        "tricky",
        &format!(
            "name = 'say @hi@ 정상'NL             NL             [server]NL             host = @tricky.localhost@NL             port = {port}NL             NL             [runtime]NL             command = [{command:?}, @{port}@]NL             working_dir = @.@NL",
        )
        .replace('@', QUOTE)
        .replace("NL", "\n"),
    );

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    // `--json`은 가공하지 않은 응답이다. 유효한 JSON이어야 한다.
    let (code, raw, err) = cli(&["status", "--json"], Some(&socket));
    assert_eq!(code, 0, "{err}");

    // 따옴표가 escape되지 않았다면 개수가 홀수가 된다.
    assert_eq!(
        raw.matches(QUOTE).count() % 2,
        0,
        "따옴표 개수가 홀수다 — escape되지 않은 값이 섞였다: {raw}",
    );
    assert!(
        raw.contains(&format!("say {BACKSLASH}{QUOTE}hi{BACKSLASH}{QUOTE}")),
        "따옴표가 escape된 채로 와야 한다: {raw}",
    );

    // 사람이 읽는 표에서는 되돌아와 있어야 한다.
    let (code, table, err) = cli(&["status"], Some(&socket));
    assert_eq!(code, 0, "{err}");
    assert!(
        table.contains(&format!("say {QUOTE}hi{QUOTE}")),
        "표에서는 escape가 풀려 있어야 한다:\n{table}",
    );
    assert!(table.contains("정상"), "한글이 그대로 와야 한다:\n{table}");
    assert!(
        !table.contains(&format!("{BACKSLASH}{QUOTE}")),
        "표에 escape가 남아 있다 — 되돌리지 않았다:\n{table}",
    );

    drop(daemon);
}

/// 오류 메시지도 같은 경로를 지난다. (PRD §85)
///
/// `last_error`는 OS 메시지를 품을 수 있고 그것에 무엇이 들어올지 모른다.
#[test]
fn a_failed_app_reports_its_error_through_the_socket() {
    let apps = Apps::new();
    let port = free_port();
    // 없는 명령 → 기동 실패 → last_error가 채워진다.
    apps.manifest(
        "broken",
        &format!(
            "name = \"broken\"\n\
             \n\
             [server]\n\
             host = \"broken.localhost\"\n\
             port = {port}\n\
             \n\
             [runtime]\n\
             command = [\"/nonexistent/binary/for/this/test\"]\n\
             working_dir = \".\"\n\
             \n\
             [lifecycle]\n\
             startup_timeout_seconds = 2\n",
        ),
    );

    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    // 깨우면 실패한다.
    let response = daemon.get("broken.localhost");
    assert_ne!(response.status, 200, "없는 명령은 기동할 수 없다");

    let (code, raw, err) = cli(&["status", "--json"], Some(&socket));
    assert_eq!(code, 0, "{err}");

    let quotes = raw.matches('"').count();
    assert_eq!(quotes % 2, 0, "오류 메시지가 JSON을 깨뜨렸다: {raw}",);
    assert!(
        raw.contains(r#""state":"FAILED""#),
        "실패한 app은 FAILED다: {raw}",
    );
    assert!(
        !raw.contains(r#""error":null"#),
        "실패했으면 오류가 있어야 한다: {raw}",
    );

    // **사람이 읽는 표도 실패해서는 안 된다.** app의 `error` 필드를 daemon
    // 오류로 오인하면 상태를 가장 보고 싶을 때 CLI가 70으로 끝난다 — 실제로
    // 그랬고 이 테스트가 잡았다.
    let (code, table, err) = cli(&["status"], Some(&socket));
    assert_eq!(
        code, 0,
        "FAILED인 app이 있어도 status는 0이어야 한다. stderr: {err}",
    );
    assert!(
        table.contains("FAILED"),
        "표에 FAILED가 보여야 한다:\n{table}",
    );
    assert!(table.contains("broken"), "app 이름이 보여야 한다:\n{table}",);

    drop(daemon);
}

/// **daemon이 오류를 돌려주면 `70`이다.** (PRD §86)
///
/// 실제 daemon은 `status`에 늘 성공하므로 이 경로를 만들 수 없다. 그래서
/// 가짜 창구를 띄운다 — 버전이 어긋나 명령을 모르는 daemon의 모양이다.
///
/// 이 코드가 없어도 다른 테스트는 모두 통과했다. §86이 `70`을 약속하는데
/// 그것을 지키는 것이 없었다.
#[test]
fn a_daemon_error_is_exit_seventy() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let apps = Apps::new();
    let socket = apps.path().join("fake.sock");
    let listener = UnixListener::bind(&socket).expect("fake socket binds");

    // 요청 한 줄을 읽고 오류 객체로 답하는 창구. §85의 형식 그대로다.
    let server = std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut line = String::new();
            let mut reader = BufReader::new(&stream);
            let _ = reader.read_line(&mut line);
            let mut writer = &stream;
            let _ = writeln!(
                writer,
                r#"{{"contract":1,"error":"unknown command: status"}}"#
            );
            let _ = writer.flush();
        }
    });

    let (code, out, err) = cli(&["status"], Some(&socket));
    server.join().expect("fake server finished");

    assert_eq!(
        code, 70,
        "daemon이 오류를 돌려주면 70이다 (69는 닿지 못한 것, 78은 인자 문제).          stdout: {out} stderr: {err}",
    );
    assert!(
        err.contains("unknown command"),
        "daemon이 말한 이유를 전해야 한다: {err}",
    );
    assert!(out.trim().is_empty(), "오류일 때 표를 내면 안 된다: {out}",);
}

/// alias를 가진 app. (PRD §87)
fn echo_with_aliases(apps: &Apps, name: &str, port: u16, aliases: &[&str]) {
    let command = fixture("echo-server").display().to_string();
    let list = aliases
        .iter()
        .map(|alias| format!("{alias:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    apps.manifest(
        name,
        &format!(
            "name = \"{name}\"\n\
\
             \n\
\
             [server]\n\
\
             host = \"{name}.localhost\"\n\
\
             aliases = [{list}]\n\
\
             port = {port}\n\
\
             \n\
\
             [runtime]\n\
\
             command = [{command:?}, \"{port}\"]\n\
\
             working_dir = \".\"\n\
\
             \n\
\
             [lifecycle]\n\
\
             idle_timeout_seconds = 60\n\
\
             startup_timeout_seconds = 10\n\
\
             shutdown_timeout_seconds = 5\n\
\
             max_pending_requests = 100\n\
",
        ),
    );
}

/// **alias로 와도 같은 process가 응답한다.** (PRD §87)
///
/// 이것이 §87의 전부다. alias가 없으면 두 호스트명을 서빙하려고 manifest를 둘로
/// 나눠야 하고, `port` 중복이 거부되므로 **같은 application이 두 번 뜬다** —
/// 메모리도 cold start도 두 배다.
///
/// pid를 비교한다. 같은 handle을 가리키는 것만으로는 "같은 process가 응답했다"가
/// 되지 않는다.
#[test]
fn an_alias_reaches_the_same_process() {
    let apps = Apps::new();
    let port = free_port();
    echo_with_aliases(
        &apps,
        "blog",
        port,
        &["www.blog.localhost", "blog.tunnel.localhost"],
    );
    let daemon = Daemon::start(&apps);

    let primary = daemon.get("blog.localhost");
    assert_eq!(primary.status, 200);

    for alias in [
        "www.blog.localhost",
        "blog.tunnel.localhost",
        // port suffix와 대소문자를 무시한다.
        "WWW.Blog.LocalHost:8080",
    ] {
        let served = daemon.get(alias);
        assert_eq!(served.status, 200, "`{alias}`가 200이어야 한다");
        assert_eq!(
            served.pid(),
            primary.pid(),
            "`{alias}`는 같은 process가 받아야 한다 — 다르면 app이 두 번 뜬 것이다",
        );
    }

    // **모르는 host는 그대로 모른다.** §74의 health probe가 여기 걸려 있다.
    let probe = daemon.get("nimwake-health.invalid");
    assert_eq!(probe.status, 404, "alias를 더해도 probe는 404여야 한다");

    drop(daemon);
}

/// alias가 겹치면 **daemon이 뜨지 않는다.** (PRD §87, §21)
///
/// 조용히 덮으면 manifest 둘을 둔 사람이 한쪽이 사라진 것을 모른다.
#[test]
fn a_colliding_alias_refuses_to_start() {
    let apps = Apps::new();
    let first = free_port();
    let second = free_port();
    echo_with_aliases(&apps, "one", first, &["two.localhost"]);
    echo(&apps, "two", second, Lifecycle::default());

    let (code, output) = Daemon::run_expecting_failure(&apps);
    assert_eq!(code, 78, "겹치는 alias는 기동을 막는다: {output}");
}

/// 뜻이 없거나 너무 넓은 alias도 기동을 막는다. (PRD §87)
#[test]
fn a_meaningless_alias_refuses_to_start() {
    // 자기 host와 같은 것 · 와일드카드 · 빈 값.
    for bad in ["blog.localhost", "BLOG.LocalHost:8080", "*.localhost", "  "] {
        let apps = Apps::new();
        let port = free_port();
        echo_with_aliases(&apps, "blog", port, &[bad]);

        let (code, output) = Daemon::run_expecting_failure(&apps);
        assert_eq!(code, 78, "`aliases = [{bad:?}]`는 기동을 막는다: {output}");
    }
}

/// **응답 본문은 흘려보낸다. 모아 두지 않는다.** (PRD §25)
///
/// `GatewayBody`가 `BoxBody`이므로 구조적으로 스트리밍이지만 **그것을 확인하는
/// 것이 없었다.** 누가 응답을 들여다보려고 `.collect().await`를 한 줄 넣으면:
///
/// ```text
/// 자원    큰 파일 하나가 그만큼 daemon의 메모리에 들어온다.
///         정적 프론트엔드는 수 MB의 번들을 내보낸다
/// 지연    첫 바이트가 마지막 바이트와 같이 도착한다. TTFB가 전송 시간이 된다
/// ```
///
/// bench의 `echo-server`는 응답이 수십 바이트라 그 변화가 보이지 않는다.
///
/// `slow-body-server`는 header를 즉시 보내고 body를 20조각 x 100ms로 흘린다.
/// 흘려보내면 첫 조각이 바로 오고, 모아 두면 2초 뒤에 전부 함께 온다.
#[test]
fn a_response_body_is_streamed_not_buffered() {
    use std::io::{Read, Write};

    let apps = Apps::new();
    let port = free_port();
    let command = [
        fixture("slow-body-server").display().to_string(),
        port.to_string(),
    ];
    apps.app("stream", port, &command, Lifecycle::default());
    let daemon = Daemon::start(&apps);

    // 깨워 둔다. cold start가 TTFB에 섞이면 재는 것이 달라진다.
    assert_eq!(daemon.get("stream.localhost").status, 200);

    let mut stream = std::net::TcpStream::connect(("127.0.0.1", daemon.port()))
        .expect("gateway accepts the connection");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("read timeout is set");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: stream.localhost\r\nConnection: close\r\n\r\n")
        .expect("the request is written");
    stream.flush().expect("flushed");

    let started = std::time::Instant::now();
    let mut seen = Vec::new();
    let mut first_body_byte_at = None;
    let mut buffer = [0_u8; 256];

    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                seen.extend_from_slice(&buffer[..read]);
                // header가 끝난 뒤 한 바이트라도 왔으면 그때를 기록한다.
                if first_body_byte_at.is_none() {
                    if let Some(end) = find_header_end(&seen) {
                        if seen.len() > end {
                            first_body_byte_at = Some(started.elapsed());
                        }
                    }
                }
            }
            Err(error) => panic!("read failed after {seen:?} bytes: {error}"),
        }
    }

    let total = started.elapsed();
    let first = first_body_byte_at.expect("본문의 첫 바이트가 와야 한다");

    // fixture가 2초에 걸쳐 흘린다. 전송이 실제로 그만큼 걸렸는지 먼저 본다 —
    // 안 걸렸으면 fixture가 한 번에 보낸 것이고 이 테스트는 아무것도 재지 않는다.
    assert!(
        total >= Duration::from_millis(1_500),
        "fixture가 2초에 걸쳐 보내야 한다. {total:?}는 너무 빠르다",
    );

    // **첫 바이트가 전송의 절반도 지나기 전에 와야 한다.**
    //
    // 모아 두면 둘이 같아진다. 흘려보내면 첫 조각이 ~100ms에 온다.
    assert!(
        first * 2 < total,
        "흘려보내면 첫 바이트가 일찍 온다. 첫 {first:?} 대 전체 {total:?} — \
         둘이 비슷하면 응답을 모아 두고 있다",
    );

    let body_len = seen.len() - find_header_end(&seen).expect("header가 끝나야 한다");
    assert_eq!(body_len, 200, "본문 200바이트가 모두 와야 한다");

    drop(daemon);
}

/// `\r\n\r\n` 다음 위치. header가 아직 안 끝났으면 `None`.
fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
}

/// **재적재 중에 SIGTERM이 와도 제거된 app이 살아남지 않는다.** (Invariant 10, PRD §71 §76)
///
/// 의심한 구멍은 이렇다.
///
/// ```text
/// SIGHUP   → reload 시작. 제거된 app의 정지를 `tokio::spawn`으로 떼어 놓는다
/// SIGTERM  → gateway drain → reloader.abort() → registry.shutdown()
/// ```
///
/// 제거된 handle은 **이미 registry에서 빠졌으므로** `registry.shutdown()`이
/// 건드리지 않는다. 떼어 놓은 정지 작업이 끝나기 전에 런타임이 내려가면 그
/// process는 아무도 죽이지 않는다 — v0.1.2와 같은 부류다.
///
/// `stubborn-server`는 **SIGTERM을 무시한다.** 그래서 정지가 shutdown timeout을
/// 다 쓰고, 그 창이 넓어져 경쟁을 재현할 수 있다.
#[test]
fn a_reload_racing_shutdown_leaves_no_process() {
    let apps = Apps::new();
    let keep_port = free_port();
    let gone_port = free_port();

    // 남을 app.
    echo(
        &apps,
        "keep",
        keep_port,
        Lifecycle {
            idle: 300,
            ..Lifecycle::default()
        },
    );

    // 제거될 app. SIGTERM을 무시하므로 정지에 shutdown timeout이 다 걸린다.
    let stubborn = fixture("stubborn-server").display().to_string();
    apps.manifest(
        "gone",
        &format!(
            "name = \"gone\"\n\
             \n\
             [server]\n\
             host = \"gone.localhost\"\n\
             port = {gone_port}\n\
             \n\
             [runtime]\n\
             command = [{stubborn:?}, \"{gone_port}\"]\n\
             working_dir = \".\"\n\
             \n\
             [lifecycle]\n\
             idle_timeout_seconds = 300\n\
             startup_timeout_seconds = 10\n\
             shutdown_timeout_seconds = 5\n\
             max_pending_requests = 100\n",
        ),
    );

    let mut daemon = Daemon::start(&apps);

    // 둘 다 깨워 둔다. 깨어 있지 않으면 정지할 process가 없어 아무것도 재지 않는다.
    assert_eq!(daemon.get("keep.localhost").status, 200);
    assert_eq!(daemon.get("gone.localhost").status, 200);
    assert!(is_listening(gone_port), "gone이 떠 있어야 한다");
    assert!(is_listening(keep_port), "keep이 떠 있어야 한다");

    // manifest를 지우고 재적재를 **시작만** 시킨다.
    std::fs::remove_dir_all(apps.path().join("gone")).expect("the manifest is removed");
    daemon.reload();

    // reload가 정지 단계에 들어갈 틈을 준다. 끝나기를 기다리지 않는다 —
    // 기다리면 경쟁이 사라진다.
    std::thread::sleep(Duration::from_millis(300));

    // 그 와중에 종료시킨다.
    daemon.stop();

    // **둘 다 죽어 있어야 한다.** child의 수명은 daemon의 수명을 넘지 않는다.
    for (name, port) in [("keep", keep_port), ("gone", gone_port)] {
        // stubborn은 SIGTERM을 무시하므로 shutdown timeout(5초) 뒤 SIGKILL을
        // 받는다. 넉넉히 기다린다 — 안 죽는 것이 문제이고 느린 것은 아니다.
        let stopped = (0..100).any(|attempt| {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(100));
            }
            !is_listening(port)
        });
        assert!(
            stopped,
            "`{name}`의 process가 daemon보다 오래 살아남았다 (port {port}) — Invariant 10",
        );
    }
}

/// 일정을 가진 app. (PRD §89)
fn echo_scheduled(apps: &Apps, name: &str, port: u16, schedule: &str, extra: &str) {
    let command = fixture("echo-server").display().to_string();
    apps.manifest(
        name,
        &format!(
            "name = \"{name}\"\n\
             \n\
             [server]\n\
             host = \"{name}.localhost\"\n\
             port = {port}\n\
             \n\
             [runtime]\n\
             command = [{command:?}, \"{port}\"]\n\
             working_dir = \".\"\n\
             \n\
             [schedule]\n\
             wake = \"{schedule}\"\n\
             {extra}\n\
             \n\
             [lifecycle]\n\
             idle_timeout_seconds = 300\n\
             startup_timeout_seconds = 10\n\
             shutdown_timeout_seconds = 5\n\
             max_pending_requests = 100\n",
        ),
    );
}

/// **요청 없이 깨어난다.** (PRD §89)
///
/// 이것이 §89의 전부다. 지금까지 app을 깨우는 길은 요청뿐이었다 — Core가
/// 처음으로 먼저 움직이는 주체가 된다.
///
/// 매 분(`* * * * *`)을 걸어 둔다. 기다리는 시간이 테스트 시간이 되므로 가장
/// 잦은 일정을 쓴다 — 최악 60초다.
#[test]
fn a_schedule_wakes_the_app_without_a_request() {
    let apps = Apps::new();
    let port = free_port();
    echo_scheduled(&apps, "nightly", port, "* * * * *", "");
    let daemon = Daemon::start(&apps);

    // **아무 요청도 보내지 않는다.** 깨어 있으면 일정이 깨운 것이다.
    assert!(
        !is_listening(port),
        "기동 직후에는 잠들어 있어야 한다 — scale-to-zero",
    );

    // **로그를 먼저 기다린다.** port는 기동 중에 열리고 `scheduled wake`는
    // acquire가 돌아온 뒤에 찍힌다 — port를 보고 로그를 단언하면 너무 이르다.
    wait_for(
        "the schedule to log the wake",
        Duration::from_secs(120),
        || {
            daemon
                .output()
                .iter()
                .any(|line| line.contains("scheduled wake"))
        },
    );

    assert!(is_listening(port), "깨웠으면 app이 떠 있어야 한다");

    // **두 번 깨우지 않는다.** 잠이 due보다 일찍 끝나면 같은 due를 다시 보고
    // 두 번 깨울 수 있다 — 벽시계로 확인하는 이유다.
    let woke = daemon
        .output()
        .iter()
        .filter(|line| line.contains("scheduled wake"))
        .count();
    assert_eq!(woke, 1, "한 번만 깨워야 한다: {:?}", daemon.output());

    drop(daemon);
}

/// **경로를 적으면 한 번 찝는다.** (PRD §89)
///
/// 웹 서버 모양의 app을 그냥 깨우면 서버가 뜨기만 하고 아무 일도 일어나지
/// 않는다. `echo-server`는 받은 경로를 로그에 남기므로 그것으로 확인한다.
#[test]
fn a_schedule_with_a_path_sends_one_request() {
    let apps = Apps::new();
    let port = free_port();
    echo_scheduled(
        &apps,
        "poked",
        port,
        "* * * * *",
        "path = \"/cron/nightly\"",
    );
    let daemon = Daemon::start(&apps);

    wait_for(
        "the scheduled request to be logged",
        Duration::from_secs(90),
        || {
            daemon
                .output()
                .iter()
                .any(|line| line.contains("scheduled request"))
        },
    );

    let logged = daemon.output();
    let line = logged
        .iter()
        .find(|line| line.contains("scheduled request"))
        .expect("the scheduled request is logged");
    assert!(line.contains("/cron/nightly"), "경로를 남겨야 한다: {line}");
    assert!(line.contains("200"), "상태 코드를 남겨야 한다: {line}");

    drop(daemon);
}

/// **`keep_awake_seconds` 동안은 idle timeout이 돌지 않는다.** (PRD §89)
///
/// lease를 쥐는 것이 두 가지를 공짜로 해결한다 — idle timeout이 멈추고(§25–§26)
/// §80 eviction이 고르지 않는다. 그 기제를 쓰는 것이지 새 보호 장치를 더하는
/// 것이 아니다. 그것을 확인한다.
///
/// idle 1초 · keep_awake 8초. lease가 없으면 깨어난 뒤 1초에 잠든다.
#[test]
fn keep_awake_holds_a_lease_past_the_idle_timeout() {
    let apps = Apps::new();
    let port = free_port();
    let command = fixture("echo-server").display().to_string();
    apps.manifest(
        "held",
        &format!(
            "name = \"held\"
             
             [server]
             host = \"held.localhost\"
             port = {port}
             
             [runtime]
             command = [{command:?}, \"{port}\"]
             working_dir = \".\"
             
             [schedule]
             wake = \"* * * * *\"
             keep_awake_seconds = 8
             
             [lifecycle]
             idle_timeout_seconds = 1
             startup_timeout_seconds = 10
             shutdown_timeout_seconds = 5
             max_pending_requests = 100
",
        ),
    );
    let daemon = Daemon::start(&apps);

    wait_for(
        "the schedule to log the wake",
        Duration::from_secs(120),
        || {
            daemon
                .output()
                .iter()
                .any(|line| line.contains("scheduled wake"))
        },
    );

    // **idle 1초를 넉넉히 넘겨 본다.** lease가 없으면 여기서 이미 잠들어 있다.
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        is_listening(port),
        "keep_awake 동안은 idle timeout이 돌지 않아야 한다",
    );

    // lease를 놓으면 평소의 idle timeout이 돈다. 다시 잠든다.
    wait_for(
        "the app to sleep after the lease is released",
        Duration::from_secs(30),
        || !is_listening(port),
    );

    drop(daemon);
}

/// **일정이 틀리면 daemon이 뜨지 않는다.** (PRD §89, §21)
///
/// 조용히 건너뛰면 "새벽에 돌 줄 알았는데 안 돌았다"를 며칠 뒤에 안다.
#[test]
fn a_malformed_schedule_refuses_to_start() {
    for bad in [
        "0 18 * *",
        "60 * * * *",
        "*/0 * * * *",
        "@daily",
        "0 3 1 * 1",
    ] {
        let apps = Apps::new();
        let port = free_port();
        echo_scheduled(&apps, "broken", port, bad, "");

        let (code, output) = Daemon::run_expecting_failure(&apps);
        assert_eq!(code, 78, "`wake = \"{bad}\"`는 기동을 막는다: {output}");
    }
}

/// app 이름과 문구가 함께 있는 로그 줄 수.
///
/// 터미널이 아니어도 필드 이름에 색이 붙을 수 있으므로 `app=x`로 찾지 않는다.
fn logged(daemon: &Daemon, app: &str, phrase: &str) -> usize {
    daemon
        .output()
        .iter()
        .filter(|line| line.contains(phrase) && line.contains(app))
        .count()
}

/// **재적재로 처음 생긴 일정도 돈다.** (#124, PRD §89)
///
/// 스케줄러를 띄울지 기동할 때 한 번만 정하면, 일정 없이 시작한 daemon은
/// 재시작할 때까지 아무것도 깨우지 않는다. 배포가 바로 이 경로다.
#[test]
fn the_first_schedule_added_by_a_reload_runs() {
    let apps = Apps::new();
    echo(&apps, "plain", free_port(), Lifecycle::default());
    let daemon = Daemon::start(&apps);

    echo_scheduled(&apps, "latecomer", free_port(), "* * * * *", "");
    daemon.reload();

    wait_for(
        "the reloaded schedule to wake its app",
        Duration::from_secs(90),
        || logged(&daemon, "latecomer", "scheduled wake") > 0,
    );
}

/// **한 app의 `keep_awake_seconds`가 다른 app의 일정을 밀지 않는다.** (#125, PRD §89)
///
/// 이름 순으로 `aheld`가 먼저다. 차례로 기다리면 `bfree`는 10분 뒤에야 깬다.
/// 같은 app의 겹친 due는 건너뛰고 그 사실을 남긴다.
#[test]
fn a_long_keep_awake_does_not_delay_other_schedules() {
    let apps = Apps::new();
    echo_scheduled(
        &apps,
        "aheld",
        free_port(),
        "* * * * *",
        "keep_awake_seconds = 600",
    );
    echo_scheduled(&apps, "bfree", free_port(), "* * * * *", "");
    let daemon = Daemon::start(&apps);

    wait_for(
        "the other app to be woken twice",
        Duration::from_secs(150),
        || logged(&daemon, "bfree", "scheduled wake") >= 2,
    );
    wait_for(
        "the overlapping wake to be reported",
        Duration::from_secs(10),
        || logged(&daemon, "aheld", "skipping a scheduled wake") > 0,
    );
    assert_eq!(
        logged(&daemon, "aheld", "keep_awake_seconds"),
        1,
        "깨어 있는 동안 다시 깨우지 않는다: {:?}",
        daemon.output(),
    );
}

/// **`allow`가 LAN뿐이어도 예약 요청은 닿는다.** (#126, PRD §82 · §89)
///
/// 같은 loopback에서 온 **바깥 요청은 여전히 `403`이다** — 터널이 그 주소로 온다.
///
/// app이 오류로 답하면 WARN이다. 응답을 볼 사람이 없어 로그가 유일한 단서다.
#[test]
fn a_scheduled_request_is_not_subject_to_the_allowlist() {
    let apps = Apps::new();
    let command = fixture("echo-server").display().to_string();
    for (name, path) in [("lanonly", "/cron/nightly"), ("failing", "/status/503")] {
        let port = free_port();
        apps.manifest(
            name,
            &format!(
                "name = \"{name}\"\n\
                 [server]\n\
                 host = \"{name}.localhost\"\n\
                 port = {port}\n\
                 allow = [\"192.168.0.0/16\"]\n\
                 [runtime]\n\
                 command = [{command:?}, \"{port}\"]\n\
                 working_dir = \".\"\n\
                 [schedule]\n\
                 wake = \"* * * * *\"\n\
                 path = \"{path}\"\n",
            ),
        );
    }
    let daemon = Daemon::start(&apps);
    assert_eq!(daemon.get("lanonly.localhost").status, 403);

    wait_for(
        "both scheduled requests to be logged",
        Duration::from_secs(90),
        || {
            logged(&daemon, "lanonly", "scheduled request") > 0
                && logged(&daemon, "failing", "scheduled request") > 0
        },
    );

    let output = daemon.output();
    let line = |app: &str| {
        output
            .iter()
            .find(|line| line.contains("scheduled request") && line.contains(app))
            .expect("the scheduled request is logged")
    };
    assert!(line("lanonly").contains("200"), "{}", line("lanonly"));
    assert!(line("lanonly").contains("INFO"), "{}", line("lanonly"));
    assert!(line("failing").contains("503"), "{}", line("failing"));
    assert!(line("failing").contains("WARN"), "{}", line("failing"));

    assert_eq!(
        daemon.get("lanonly.localhost").status,
        403,
        "app이 깨어 있어도 바깥 요청은 여전히 거절한다",
    );
}

/// **밖에서 온 예약 표시는 app에 닿지 않는다.** (#126, PRD §89)
///
/// 밑줄로 적은 것도 지운다. CGI·WSGI 계열은 둘을 같은 변수로 읽는다.
#[test]
fn a_forged_schedule_marker_is_stripped() {
    let apps = Apps::new();
    let port = free_port();
    apps.app(
        "echo",
        port,
        &[
            fixture("header-echo-server").display().to_string(),
            port.to_string(),
        ],
        Lifecycle::default(),
    );
    let daemon = Daemon::start(&apps);

    let response = daemon
        .get_with_headers(
            "echo.localhost",
            &[
                ("Nimwake-Scheduled", "1"),
                ("nimwake_scheduled", "1"),
                ("x-kept", "yes"),
            ],
        )
        .expect("gateway responds");
    let body = response.body.to_lowercase();
    assert!(body.contains("x-kept"), "다른 header는 남는다: {body}");
    assert!(!body.contains("scheduled"), "위조한 표시가 남았다: {body}");
}

/// 재적재의 결과를 로그 없이 안다. (PRD §76, §85)
///
/// `nimwake-android`가 `SIGHUP` 뒤 로그에서 문구를 찾아 배포를 판단하고 있었다.
#[test]
fn status_reports_the_last_reload() {
    let apps = Apps::new();
    let port = free_port();
    echo(&apps, "blog", port, Lifecycle::default());
    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    let last = || {
        let reply = control(&socket, r#"{"command":"status"}"#).expect("control socket answers");
        assert!(reply.contains(r#""contract":1"#), "{reply}");
        let (_, last) = reply
            .split_once(r#""last_reload":"#)
            .expect("last_reload is always there");
        last.trim_end().to_owned()
    };
    let reload = |seq: u32| {
        daemon.reload();
        let prefix = format!(r#"{{"seq":{seq},"#);
        wait_for("the reload to finish", Duration::from_secs(10), || {
            last().starts_with(&prefix)
        });
        last()
    };
    assert_eq!(last(), "null}", "기동한 뒤 재적재가 없었다");

    let accepted = reload(1);
    assert!(accepted.contains(r#""ok":true,"error":null"#), "{accepted}");

    // 집합 검증이 거부한다.
    echo(&apps, "clash", port, Lifecycle::default());
    let rejected = reload(2);
    assert!(rejected.contains(r#""ok":false"#), "{rejected}");
    assert!(rejected.contains("duplicate port"), "{rejected}");

    // 읽지 못한 것도 센다. **틀린 줄의 내용은 싣지 않는다** — 비밀일 수 있다.
    apps.manifest("clash", "name = \"clash\"\nTOKEN = hunter2\n");
    let unreadable = reload(3);
    assert!(unreadable.contains(r#""ok":false"#), "{unreadable}");
    assert!(unreadable.contains("line 2"), "{unreadable}");
    assert!(!unreadable.contains("hunter2"), "{unreadable}");

    for name in ["blog", "clash"] {
        std::fs::remove_dir_all(apps.path().join(name)).expect("manifest dir is removable");
    }
    let empty = reload(4);
    assert!(empty.contains("no manifests found"), "{empty}");

    echo(&apps, "blog", port, Lifecycle::default());
    let recovered = reload(5);
    assert!(recovered.contains(r#""ok":true"#), "{recovered}");
}

/// 일정이 도는지 로그를 세지 않고 안다. (PRD §85, §89)
#[test]
fn status_reports_the_schedule() {
    let apps = Apps::new();
    echo(&apps, "plain", free_port(), Lifecycle::default());
    echo_scheduled(&apps, "good", free_port(), "* * * * *", "path = \"/\"");
    echo_scheduled(
        &apps,
        "bad",
        free_port(),
        "* * * * *",
        "path = \"/status/503\"",
    );
    let socket = apps.path().join("control.sock");
    let _daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    let schedule = |app: &str| {
        let reply = control(&socket, r#"{"command":"status"}"#).expect("control socket answers");
        let (_, rest) = reply
            .split_once(&format!(r#""name":"{app}""#))
            .expect("the app is listed");
        let (_, rest) = rest.split_once(r#""schedule":"#).expect("always there");
        let end = rest.find(r#"{"name":"#).unwrap_or(rest.len());
        rest[..end].to_owned()
    };
    assert!(schedule("plain").starts_with("null"), "일정이 없다");
    let before = schedule("good");
    assert!(before.starts_with(r#"{"next_at":"20"#), "{before}");
    assert!(before.contains(r#":00Z","last":"#), "{before}");

    wait_for("both schedules to run", Duration::from_secs(90), || {
        schedule("good").contains(r#""result":"ok","status":200"#)
            && schedule("bad").contains(r#""result":"request_failed","status":503"#)
    });

    // 사람이 읽는 표는 그대로다.
    let (code, table, _) = cli(&["status"], Some(&socket));
    assert_eq!(code, 0);
    assert!(table.contains("RUNNING"), "{table}");
}
