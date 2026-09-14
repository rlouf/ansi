#![cfg(test)]

use super::super::services::{Context, web::WebSearch};
use super::*;
use ansi_executor::AbortReason;
use std::path::PathBuf;
use std::time::Instant;

struct Active;
impl AbortSignal for Active {
    fn reason(&self) -> Option<AbortReason> {
        None
    }
}

struct Deadline(Instant);
impl AbortSignal for Deadline {
    fn reason(&self) -> Option<AbortReason> {
        if self.0.elapsed() > Duration::from_millis(150) {
            Some(AbortReason::Cancelled)
        } else {
            None
        }
    }
}

#[test]
#[ignore = "requires macOS, vfkit, prepared image, and the Linux guest executable"]
fn real_vm_reuses_controller_preserves_sessions_and_recovers_from_abort() {
    let executable =
        PathBuf::from(std::env::var_os("ANSI_SHELL_CONTROLLER").expect("ANSI_SHELL_CONTROLLER"));
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let a = root_path.join("nested/My project");
    let b = root_path.join("beta");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let mount = tempfile::tempdir_in("/tmp").unwrap();
    let server = ansi_ninep::Server::bind(mount.path().join("view.sock")).unwrap();
    let backend = Arc::new(Environment {
        shell: Arc::new(ShellBackend::for_test(
            executable,
            server.socket().to_owned(),
        )),
        server,
        _directory: mount,
        actors: Mutex::default(),
    });
    let run = |id: &str, directory: &Path, command: &str| {
        backend
            .run(
                id,
                directory,
                command,
                Duration::from_secs(10),
                &Active,
                &mut || Ok(()),
            )
            .unwrap()
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let database = root_path.join("tools.sqlite");
    backend
        .configure_tool(
            "web",
            "search",
            Context {
                session: "first".into(),
                run: "run-1".into(),
                database: database.clone(),
                sink: None,
            },
            Some(Arc::new(WebSearch::new(
                ansi_agent::WebSearchConfig::from_responses_endpoint(&endpoint, "test", "first")
                    .unwrap(),
            ))),
        )
        .unwrap();
    let provider = std::thread::spawn(move || {
        use std::io::{Read, Write};
        for attempt in 0..3 {
            let (mut stream, _address) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 8192];
            let count = stream.read(&mut request).unwrap();
            assert!(String::from_utf8_lossy(&request[..count]).contains("/alpha/search"));
            std::thread::sleep(Duration::from_millis(if attempt == 0 { 200 } else { 2000 }));
            let body = r#"{"output":"VM search proof","results":[{"url":"https://example.test","title":"VM result"}]}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap_or(());
        }
    });
    let first = run(
        "first",
        &a,
        "pwd; cat /help; cat /self; cat /skills/help; export TOKEN=retained; cd /tmp; printf alpha > /workspace/proof",
    );
    assert_eq!(first.status, 0);
    assert_eq!(
        run(
            "first",
            &a,
            "test ! -e /run/agent-workspaces && test ! -e /run/agent-9p-mount"
        )
        .status,
        0
    );
    assert!(first.stdout.starts_with("/workspace\n"));
    assert!(first.stdout.contains("ANSI environment"));
    assert_eq!(std::fs::read_to_string(a.join("proof")).unwrap(), "alpha");
    let command = r#"exec 3<> /tools/web/search/call
printf '%s\n' '{"id":"vm-test","input":{"query":"9P"}}' >&3
read -r invocation <&3
exec 3>&-
printf '%s\n' "$invocation"
cat "$invocation/result"
cat "$invocation/status""#;
    let search = run("first", &a, command);
    assert_eq!(search.status, 0, "{} {}", search.stdout, search.stderr);
    assert!(
        search.stdout.contains("VM result"),
        "{} {}",
        search.stdout,
        search.stderr
    );
    assert!(search.stdout.contains("succeeded"));
    assert_eq!(run("first", &a, command).stdout, search.stdout);
    let dispatch = ansi_dispatch::Dispatch::open(&database).unwrap();
    let events = dispatch
        .list_events(&ansi_journal::EventFilter {
            event_type: Some("ansi.filesystem.tool.finished".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(events.len(), 1);
    assert!(
        dispatch
            .trace_object(events[0].payload["result_id"].as_str().unwrap())
            .unwrap()
            .is_some()
    );
    assert_eq!(
        run("second", &b, "test ! -e /tools/web/search/call").status,
        0
    );
    let next = run("first", &a, "printf '%s:' \"$TOKEN\"; pwd");
    assert_eq!(next.stdout, "retained:/tmp\n");
    let peer = run(
        "second",
        &b,
        "printf '%s:' \"${TOKEN-unset}\"; pwd; cat /self",
    );
    assert!(peer.stdout.starts_with("unset:/workspace\n"));
    assert_eq!(run("second", &b, "true").stdout, "");
    assert_ne!(run("second", &b, "printf bad > /help").status, 0);
    let submit = r#"exec 3<> /tools/web/search/call
printf '%s\n' '{"id":"slow","input":{"query":"9P"}}' >&3
read -r invocation <&3
exec 3>&-
printf '%s' "$invocation""#;
    let invocation = run("first", &a, submit).stdout;
    let interrupted = backend
        .run(
            "first",
            &a,
            &format!("cat {invocation}/result"),
            Duration::from_secs(10),
            &Deadline(Instant::now()),
            &mut || Ok(()),
        )
        .err()
        .expect("expected interruption");
    assert_eq!(interrupted.kind(), io::ErrorKind::Interrupted);
    assert_eq!(run("second", &b, "cat /self").status, 0);
    let result = run("first", &a, &format!("cat {invocation}/result"));
    assert!(
        result.stdout.contains("VM result"),
        "{} {}",
        result.stdout,
        result.stderr
    );
    let invocation = run("first", &a, &submit.replace("\"slow\"", "\"cancelled\"")).stdout;
    let result = run(
        "first",
        &a,
        &format!(
            "printf 'cancel\\n' > {invocation}/ctl; cat {invocation}/result; cat {invocation}/status"
        ),
    );
    assert_eq!(result.status, 0, "{} {}", result.stdout, result.stderr);
    assert!(
        result.stdout.contains("cancelled"),
        "{} {}",
        result.stdout,
        result.stderr
    );
    provider.join().unwrap();
    {
        let actors = backend.actors.lock().unwrap();
        assert!(backend.shell.shares_controller(
            (&actors["first"].binding, &a),
            (&actors["second"].binding, &b)
        ));
    }

    let failed = run(
        "first",
        &a,
        &format!(
            "set -euo pipefail\n{command}\ncat \"$invocation/result\" > /workspace/search-copy.json\nansi_missing_test_command"
        ),
    );
    assert_ne!(failed.status, 0);
    assert!(
        failed
            .stderr
            .contains("ansi_missing_test_command: command not found"),
        "{} {}",
        failed.stdout,
        failed.stderr
    );
    assert!(
        std::fs::read_to_string(a.join("search-copy.json"))
            .unwrap()
            .contains("VM result")
    );
    let tools = run(
        "second",
        &b,
        "jq --version && rg --version && fd --version && ast-grep --version && sg --version",
    );
    assert_eq!(tools.status, 0, "{} {}", tools.stdout, tools.stderr);
    eprintln!("{}", tools.stdout);
    let filtered = run(
        "second",
        &b,
        "printf '{\"answer\":42}' | jq -r .answer; printf 'fn main() {}\\n' | ast-grep run --lang rust --pattern 'fn $NAME() { $$$BODY }' --stdin",
    );
    assert_eq!(
        filtered.status, 0,
        "{} {}",
        filtered.stdout, filtered.stderr
    );
    assert!(filtered.stdout.contains("42"));
    assert!(filtered.stdout.contains("fn main()"));

    let worker = Arc::clone(&backend);
    let workspace = a.clone();
    let slow = std::thread::spawn(move || {
        worker
            .run(
                "first",
                &workspace,
                "touch /workspace/started; sleep 3; printf slow",
                Duration::from_secs(10),
                &Active,
                &mut || Ok(()),
            )
            .unwrap()
    });
    let until = Instant::now() + Duration::from_secs(5);
    while !a.join("started").exists() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
    let begin = Instant::now();
    assert_eq!(run("second", &b, "printf fast").stdout, "fast");
    assert!(begin.elapsed() < Duration::from_secs(2));
    assert_eq!(slow.join().unwrap().stdout, "slow");

    let aborted = backend
        .run(
            "first",
            &a,
            "sleep 10; touch /workspace/should-not-exist",
            Duration::from_secs(15),
            &Deadline(Instant::now()),
            &mut || Ok(()),
        )
        .err()
        .expect("command should be interrupted");
    assert_eq!(aborted.kind(), io::ErrorKind::Interrupted);
    assert!(!a.join("should-not-exist").exists());
    let reopened = run("first", &a, "printf '%s:' \"${TOKEN-unset}\"; pwd");
    assert_eq!(reopened.stdout, "unset:/workspace\n");
    assert!(reopened.stderr.contains("state were lost"));
    assert_eq!(
        run("second", &b, "printf still-alive").stdout,
        "still-alive"
    );
    let socket = backend.server.socket().to_owned();
    drop(backend);
    assert!(!socket.exists());
}
