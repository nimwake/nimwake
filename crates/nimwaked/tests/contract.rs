//! `CONTRACT.md`의 약속을 실제 바이너리로 지킨다. (PRD §90)
//!
//! **여기를 고쳐야 통과하는 변경은 호환을 깨는 변경이다.** 1.0.0 뒤로는 major에서만
//! 할 수 있다. 더하는 변경은 이 파일을 고치지 않아도 통과한다.
//!
//! HTTP 상태 코드처럼 이미 다른 테스트가 지키는 약속은 §90의 표에 있다.

#![cfg(unix)]

#[allow(unused_imports)]
mod harness;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use harness::{fixture, free_port, Apps, Daemon};
use serde_json::Value;

/// v1의 모든 키. **키를 지우거나 이름을 바꾸면 이 manifest가 거부된다.**
fn every_key(name: &str, port: u16) -> String {
    format!(
        r#"
name = "{name}"

[server]
host = "{name}.localhost"
aliases = ["www.{name}.localhost"]
port = {port}
allow = ["127.0.0.0/8", "::1/128"]

[runtime]
command = ["{}", "{port}"]
working_dir = "."

[runtime.env]
GREETING = "hello"

[schedule]
wake = "0 3 1 1 *"
keep_awake_seconds = 1
path = "/cron"

[lifecycle]
idle_timeout_seconds = 60
startup_timeout_seconds = 5
shutdown_timeout_seconds = 5
response_header_timeout_seconds = 60
max_pending_requests = 256
"#,
        fixture("echo-server").display(),
    )
}

/// 필수 키만 있는 manifest. **필수 키를 더하면 이것이 거부된다.**
fn required_keys_only(name: &str, port: u16) -> String {
    format!(
        "name = \"{name}\"\n\
         [server]\nhost = \"{name}.localhost\"\nport = {port}\n\
         [runtime]\ncommand = [\"{}\", \"{port}\"]\nworking_dir = \".\"\n",
        fixture("echo-server").display(),
    )
}

fn status(socket: &Path) -> Value {
    let mut stream = UnixStream::connect(socket).expect("the socket answers");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout is set");
    stream
        .write_all(b"{\"command\":\"status\"}\n")
        .expect("the request is written");
    let mut reply = String::new();
    stream
        .read_to_string(&mut reply)
        .expect("one line, then close");
    serde_json::from_str(&reply).unwrap_or_else(|error| panic!("{error}: {reply}"))
}

/// 필드가 있고 타입이 맞는지 본다. **모르는 필드는 무시한다** — 더하는 것은 minor다.
///
/// `?`로 끝나는 타입은 `null`도 된다.
fn assert_shape(value: &Value, shape: &[(&str, &str)]) {
    for (key, expected) in shape {
        let field = value
            .get(key)
            .unwrap_or_else(|| panic!("`{key}` is promised: {value}"));
        let kind = match field {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        let nullable = expected.ends_with('?');
        assert!(
            kind == expected.trim_end_matches('?') || (nullable && kind == "null"),
            "`{key}` must be {expected}, got {kind}: {value}",
        );
    }
}

fn app<'a>(status: &'a Value, name: &str) -> &'a Value {
    status["apps"]
        .as_array()
        .expect("apps is an array")
        .iter()
        .find(|app| app["name"] == name)
        .unwrap_or_else(|| panic!("{name} is listed: {status}"))
}

const APP: &[(&str, &str)] = &[
    ("name", "string"),
    ("host", "string"),
    ("state", "string"),
    ("active", "number"),
    ("pending", "number"),
    ("pid", "number?"),
    ("since_ms", "number?"),
    ("idle_ms", "number?"),
    ("error", "string?"),
    ("schedule", "object?"),
];

#[test]
fn v1_manifests_run_and_the_status_json_keeps_its_shape() {
    let apps = Apps::new();
    apps.manifest("full", &every_key("full", free_port()));
    apps.manifest("small", &required_keys_only("small", free_port()));
    let socket = apps.path().join("control.sock");
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket.display().to_string()]);

    let asleep = status(&socket);
    assert_shape(
        &asleep,
        &[
            ("contract", "number"),
            ("version", "string"),
            ("apps", "array"),
            ("last_reload", "object?"),
        ],
    );
    assert_eq!(asleep["contract"], 1, "올리는 것은 major다");
    assert_eq!(asleep["version"], env!("CARGO_PKG_VERSION"));
    assert!(asleep["last_reload"].is_null());

    let small = app(&asleep, "small");
    assert_shape(small, APP);
    assert_eq!(small["state"], "SLEEPING");
    assert!(small["pid"].is_null() && small["schedule"].is_null());

    let schedule = &app(&asleep, "full")["schedule"];
    assert_shape(schedule, &[("next_at", "string?"), ("last", "object?")]);
    let next = schedule["next_at"].as_str().expect("there is a next one");
    assert!(next.ends_with("-01-01T03:00:00Z"), "UTC로 읽는다: {next}");

    // 대표 host와 alias가 모두 닿는다.
    assert_eq!(daemon.get("full.localhost").status, 200);
    assert_eq!(daemon.get("www.full.localhost").status, 200);

    daemon.reload();
    harness::wait_for("the reload to finish", Duration::from_secs(10), || {
        !status(&socket)["last_reload"].is_null()
    });

    let awake = status(&socket);
    let full = app(&awake, "full");
    assert_shape(full, APP);
    assert_eq!(full["state"], "RUNNING");
    assert!(full["pid"].is_number() && full["since_ms"].is_number());
    assert_shape(
        &awake["last_reload"],
        &[
            ("seq", "number"),
            ("at", "string"),
            ("ok", "bool"),
            ("error", "string?"),
        ],
    );
}

/// 모든 플래그를 받는다. `--version`이 뒤에 있으므로 앞의 것을 다 읽고 끝난다.
#[test]
fn every_flag_is_still_accepted() {
    let (code, output) = Daemon::run(&[
        "--apps",
        "/nonexistent",
        "--listen",
        "127.0.0.1:0",
        "--port",
        "0",
        "--min-free-memory-mb",
        "1",
        "--header-read-timeout-seconds",
        "1",
        "--max-request-body-mb",
        "1",
        "--control-socket",
        "/nonexistent/s",
        "--version",
    ]);
    assert_eq!(code, 0, "{output}");
    assert_eq!(
        output.trim(),
        format!("nimwaked {}", env!("CARGO_PKG_VERSION"))
    );

    let cli = Command::new(env!("CARGO_BIN_EXE_nimwake"))
        .args([
            "status",
            "--json",
            "--socket",
            "/nonexistent/s",
            "--version",
        ])
        .output()
        .expect("the CLI runs");
    assert_eq!(cli.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&cli.stdout).trim(),
        format!("nimwake {}", env!("CARGO_PKG_VERSION"))
    );
}

/// 78은 고쳐야 하고 69는 다시 해 볼 만하다. supervisor가 이것으로 갈린다.
#[test]
fn exit_codes_tell_fix_it_from_try_again() {
    let apps = Apps::new();
    apps.manifest("a", &required_keys_only("a", free_port()));
    let dir = apps.path().display().to_string();
    let socket = apps.path().join("control.sock").display().to_string();
    let daemon = Daemon::start_with(&apps, &["--control-socket", &socket]);

    let run = |args: &[&str]| Daemon::run(args).0;
    assert_eq!(run(&["--no-such-flag"]), 78, "모르는 플래그");
    assert_eq!(run(&["--apps", "/nonexistent"]), 78, "manifest가 없다");
    assert_eq!(
        run(&[
            "--apps",
            &dir,
            "--port",
            "0",
            "--control-socket",
            "/nonexistent/s"
        ]),
        78,
        "socket의 디렉터리가 없다",
    );
    let taken = format!("127.0.0.1:{}", daemon.port());
    assert_eq!(
        run(&["--apps", &dir, "--listen", &taken]),
        69,
        "주소를 다른 daemon이 쓴다",
    );
    assert_eq!(
        run(&["--apps", &dir, "--port", "0", "--control-socket", &socket]),
        69,
        "socket을 다른 daemon이 쓴다",
    );
}
