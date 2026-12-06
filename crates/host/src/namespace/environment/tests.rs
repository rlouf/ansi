#![cfg(test)]

use super::*;
use crate::services::{Context, web::WebSearch};
use ansi_agent::AbortReason;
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

struct HelperOperation;
impl crate::services::Operation for HelperOperation {
    fn help(&self) -> String {
        "Helper fixture".into()
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!(true)
    }
    fn validate(&self, _input: &serde_json::Value) -> io::Result<()> {
        Ok(())
    }
    fn execute(
        &self,
        input: serde_json::Value,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> io::Result<crate::services::Outcome> {
        if input.get("slow").is_some() {
            std::thread::sleep(Duration::from_secs(2));
        }
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(crate::services::Outcome::Cancelled(input));
        }
        if input.get("fail").is_some() {
            return Ok(crate::services::Outcome::Failed(input));
        }
        Ok(crate::services::Outcome::Succeeded(input))
    }
}

#[test]
#[ignore = "requires macOS/Linux VM hypervisor, prepared image, and the Linux guest executable"]
fn real_vm_reuses_controller_preserves_sessions_and_recovers_from_abort() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let a = root_path.join("nested/My project");
    let b = root_path.join("beta");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let namespace = Namespace::new().unwrap();
    let shell = match std::env::var_os("ANSI_SHELL_CONTROLLER").filter(|value| !value.is_empty()) {
        Some(executable) => ShellBackend::for_test(
            PathBuf::from(executable),
            namespace.server.socket().to_owned(),
        ),
        None => {
            let env_path = |name: &str| {
                PathBuf::from(
                    std::env::var_os(name)
                        .filter(|value| !value.is_empty())
                        .unwrap_or_else(|| panic!("{name}")),
                )
            };
            ShellBackend::for_test_vm(
                crate::vm::VmLaunchConfig {
                    executor: env_path("MINIMAL_VM_EXECUTOR"),
                    kernel: env_path("MINIMAL_VM_KERNEL"),
                    initrd: env_path("MINIMAL_VM_INITRD"),
                    oci_rootfs: env_path("MINIMAL_VM_OCI_ROOTFS"),
                    cpus: None,
                    memory_mib: None,
                },
                namespace.server.socket().to_owned(),
            )
        }
    };
    let backend = Arc::new(Environment {
        shell: Arc::new(shell),
        namespace,
        _llm_proxy: None,
        direct_session_preparer: Mutex::new(None),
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
            Context::new("first".into(), "run-1".into(), database.clone()),
            Some(Arc::new(WebSearch::new(
                crate::services::WebSearchConfig::from_responses_endpoint(
                    &endpoint, "test", "first",
                )
                .unwrap(),
            ))),
        )
        .unwrap();
    backend
        .configure_tool(
            "test",
            "echo",
            Context::new("first".into(), "run-1".into(), database.clone()),
            Some(Arc::new(HelperOperation)),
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
        "pwd; cat /help /self /skills/help && export TOKEN=retained && cd /tmp && printf alpha > /workspace/proof",
    );
    assert_eq!(first.status, 0);
    assert!(first.stdout.starts_with("/workspace\n"));
    let toolset = run(
        "first",
        &a,
        r#"(set -e
# The OCI image supplies ordinary directories. They must stay read-only,
# and the guest kernel and private controller mounts must remain hidden.
for path in / /boot /sys /mnt /media /opt /root /srv /var /lost+found; do
    test ! -w "$path" || { echo "writable image path: $path" >&2; exit 1; }
done
for path in /sys/kernel /etc/shadow /etc/gshadow /run/agent-toolset /run/agent-workspaces /run/agent-9p-mount; do
    test ! -e "$path" || { echo "exposed private path: $path" >&2; exit 1; }
done
for name in bash cat ls jq rg git python3 patch ansi-invoke; do
    command -v "$name" >/dev/null || { echo "missing tool: $name" >&2; exit 1; }
done
test "$CARGO_TARGET_DIR" = /cache/cargo-target
test -w /cache
printf '{"value":42}' | jq -Mr .value
printf 'needle\n' | rg --color never needle
printf 'printf script-ok' > /tmp/toolset-script
/bin/bash /tmp/toolset-script
test ! -w /bin/bash
test ! -w /etc/passwd
)"#,
    );
    assert_eq!(toolset.status, 0, "{}\n{}", toolset.stdout, toolset.stderr);
    assert!(
        toolset.stdout.starts_with("42\nneedle\nscript-ok"),
        "{:?}",
        toolset.stdout
    );
    let shared = run(
        "same-workspace",
        &a,
        "printf '%s:' \"${TOKEN:-unset}\"; pwd; cat /workspace/proof",
    );
    assert_eq!(shared.status, 0);
    assert_eq!(shared.stdout, "unset:/workspace\nalpha");
    assert!(first.stdout.contains("/tools/"));
    assert_eq!(std::fs::read_to_string(a.join("proof")).unwrap(), "alpha");
    drop(ansi_dispatch::Dispatch::open(&database).unwrap());
    let terminal = crate::terminal::Server::start(Arc::downgrade(&backend), &database).unwrap();
    assert_eq!(
        run("first", &a, "LOCAL=before; hello() { printf function; }").status,
        0
    );
    {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        let socket = crate::terminal::socket_path(&database).unwrap();
        let mut connection = BufReader::new(UnixStream::connect(socket).unwrap());
        connection
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let exchange = |connection: &mut BufReader<UnixStream>, value: serde_json::Value| {
            crate::terminal::send(connection, &value).unwrap();
            let mut line = String::new();
            connection.read_line(&mut line).unwrap();
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(value.get("error").is_none(), "{value}");
            value
        };
        let attached = exchange(
            &mut connection,
            serde_json::json!({"action":"attach","session":"first","rows":33,"columns":101}),
        );
        let generation = attached["generation"].as_u64().unwrap();
        let input =
            b"printf 'state:%s:' \"$LOCAL\"; hello; LOCAL=after; stty size; printf '\\nREADY\\n'\n";
        let response = exchange(
            &mut connection,
            serde_json::json!({"action":"poll","generation":generation,"data":input.to_vec(),"rows":33,"columns":101}),
        );
        let mut transcript: Vec<u8> = serde_json::from_value(response["data"].clone()).unwrap();
        for _attempt in 0..100 {
            let response = exchange(
                &mut connection,
                serde_json::json!({"action":"poll","generation":generation,"rows":33,"columns":101}),
            );
            transcript.extend(serde_json::from_value::<Vec<u8>>(response["data"].clone()).unwrap());
            if String::from_utf8_lossy(&transcript).contains("state:before:function33 101") {
                break;
            }
        }
        assert!(
            String::from_utf8_lossy(&transcript).contains("state:before:function33 101"),
            "{}",
            String::from_utf8_lossy(&transcript)
        );
        let waiting = Arc::clone(&backend);
        let directory = a.clone();
        let (done, completion) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let output = waiting
                .run(
                    "first",
                    &directory,
                    "printf '%s' \"$LOCAL\"",
                    Duration::from_secs(10),
                    &Active,
                    &mut || Ok(()),
                )
                .unwrap();
            done.send(output).unwrap();
        });
        assert!(completion.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(run("second", &b, "printf peer").stdout, "peer");
        for attempt in 0..100 {
            let response = exchange(
                &mut connection,
                serde_json::json!({"action":"detach","generation":generation}),
            );
            if response["detached"].as_bool() == Some(true) {
                break;
            }
            assert!(attempt < 99);
        }
        assert_eq!(
            completion
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .stdout,
            "after"
        );
        worker.join().unwrap();
    }
    {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        let socket = crate::terminal::socket_path(&database).unwrap();
        let mut connection = BufReader::new(UnixStream::connect(socket).unwrap());
        connection
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        crate::terminal::send(
            &mut connection,
            &serde_json::json!({"action":"attach","session":"first"}),
        )
        .unwrap();
        let mut response = String::new();
        connection.read_line(&mut response).unwrap();
        assert!(response.contains("attached"), "{response}");
    }
    assert!(
        backend
            .run(
                "first",
                &a,
                "printf forbidden",
                Duration::from_secs(10),
                &Deadline(Instant::now()),
                &mut || Ok(())
            )
            .is_err()
    );
    {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        let socket = crate::terminal::socket_path(&database).unwrap();
        let mut connection = BufReader::new(UnixStream::connect(socket).unwrap());
        crate::terminal::send(
            &mut connection,
            &serde_json::json!({"action":"attach","session":"first"}),
        )
        .unwrap();
        let mut response = String::new();
        connection.read_line(&mut response).unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        let generation = response["generation"].as_u64().unwrap();
        for attempt in 0..100 {
            crate::terminal::send(
                &mut connection,
                &serde_json::json!({"action":"detach","generation":generation}),
            )
            .unwrap();
            let mut response = String::new();
            connection.read_line(&mut response).unwrap();
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert!(response.get("error").is_none(), "{response}");
            if response["detached"].as_bool() == Some(true) {
                break;
            }
            assert!(attempt < 99);
        }
    }
    assert_eq!(run("first", &a, "printf '%s' \"$LOCAL\"").stdout, "after");
    let (shell, binding) = backend.terminal_binding("first").unwrap();
    crate::shell_backend::terminal::check_in_process_connection(&shell, &binding);
    drop(shell);
    let command = r#"exec 3<> /agent/.actions/web/search/call
printf '%s\n' '{"id":"vm-test","input":{"query":"9P"}}' >&3
read -r reply <&3
exec 3>&-
invocation=$(printf '%s\n' "$reply" | jq -r '.resource_path')
printf '%s\n' "$invocation"
cat "/agent$invocation/result"
cat "/agent$invocation/status""#;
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
            event_type: Some("ansi.action.finished".into()),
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
    assert_eq!(run("second", &b, "test ! -e /tools/web/search").status, 0);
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
    let submit = r#"exec 3<> /agent/.actions/web/search/call
printf '%s\n' '{"id":"slow","input":{"query":"9P"}}' >&3
read -r reply <&3
exec 3>&-
printf '/agent%s' "$(printf '%s\n' "$reply" | jq -r '.resource_path')""#;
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
        let actors = backend.namespace.actors.lock().unwrap();
        assert!(backend.shell.shares_controller(
            (&actors["first"].binding, &a),
            (&actors["second"].binding, &b)
        ));
    }

    let failed = run(
        "first",
        &a,
        &format!(
            "set -euo pipefail\n{command}\ncat \"/agent$invocation/result\" > /workspace/search-copy.json\nansi_missing_test_command"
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
    // Debian ships fd-find as fdfind. Exercise the image's search tools
    // against the same workspace that is visible to the host.
    std::fs::write(b.join("example.rs"), "fn main() {}\n").unwrap();
    let filtered = run(
        "second",
        &b,
        r#"(set -eo pipefail
finder=$(command -v fdfind || command -v fd)
"$finder" --type f '^example[.]rs$' /workspace | xargs rg --color never --no-line-number --no-filename -F 'fn main()')"#,
    );
    assert_eq!(filtered.status, 0, "{}", filtered.stderr);
    assert_eq!(filtered.stdout, "fn main() {}\n");

    let web = run(
        "first",
        &a,
        r#"/tools/web/search --ansi-key vm-test --query 9P"#,
    );
    assert_eq!(web.status, 0, "{} {}", web.stdout, web.stderr);
    assert!(web.stdout.contains("VM result"));
    let help = run(
        "first",
        &a,
        "/tools/web/search --help >/tmp/tool-help 2>/tmp/tool-errors; test ! -s /tmp/tool-errors && grep -q 'Usage: /tools/web/search' /tmp/tool-help",
    );
    assert_eq!(help.status, 0, "{} {}", help.stdout, help.stderr);
    let options = run(
        "first",
        &a,
        r#"printf '{"options":true}' | /tools/test/echo --ansi-input - --ansi-key after-json --ansi-output /workspace/options.json 2>/tmp/save-diagnostics"#,
    );
    assert_eq!(options.status, 0, "{} {}", options.stdout, options.stderr);
    assert!(options.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(a.join("options.json")).unwrap(),
        "{\"options\":true}\n"
    );
    assert_eq!(
        run(
            "first",
            &a,
            "printf -- -42 | /tools/test/echo --ansi-input -"
        )
        .stdout,
        "-42\n"
    );
    assert_eq!(
        run(
            "first",
            &a,
            "/tools/test/echo --unknown-flag >/tmp/invoke-out 2>/tmp/invoke-errors; test $? = 2 && test ! -s /tmp/invoke-out"
        )
        .status,
        0
    );
    let helper = run(
        "first",
        &a,
        r#"printf '{"n":42,"b":false,"s":"001","a":[1,null]}' | /tools/test/echo --ansi-input -"#,
    );
    assert_eq!(helper.status, 0, "{} {}", helper.stdout, helper.stderr);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&helper.stdout).unwrap(),
        serde_json::json!({"n":42,"b":false,"s":"001","a":[1,null]})
    );
    let atomic = run(
        "first",
        &a,
        r#"printf '{"saved":true}' | /tools/test/echo --ansi-input - --ansi-output /workspace/helper.json --ansi-key save 2>/tmp/save-diagnostics"#,
    );
    assert_eq!(atomic.status, 0, "{} {}", atomic.stdout, atomic.stderr);
    assert_eq!(atomic.stdout, "");
    assert_eq!(
        std::fs::read_to_string(a.join("helper.json")).unwrap(),
        "{\"saved\":true}\n"
    );
    let failures = run(
        "first",
        &a,
        r#"printf '{"fail":true}' | /tools/test/echo --ansi-input - --ansi-force --ansi-output /workspace/helper.json >/tmp/helper-out 2>/tmp/helper-err
code=$?
test "$code" = 1 && test ! -s /tmp/helper-out && grep -q 'request key:' /tmp/helper-err && grep -q 'invocation:' /tmp/helper-err"#,
    );
    assert_eq!(
        failures.status, 0,
        "{} {}",
        failures.stdout, failures.stderr
    );
    assert_eq!(
        std::fs::read_to_string(a.join("helper.json")).unwrap(),
        "{\"saved\":true}\n"
    );
    assert_eq!(
        run(
            "first",
            &a,
            "printf 'null true' | /tools/test/echo --ansi-input - >/tmp/helper-out 2>/tmp/helper-err; test $? = 2 && test ! -s /tmp/helper-out"
        )
        .status,
        0
    );
    assert_eq!(
        run(
            "first",
            &a,
            "printf '{}' | /tools/test/echo --ansi-input - --ansi-output /missing/result >/tmp/helper-out 2>/tmp/helper-err; test $? = 3 && test ! -s /tmp/helper-out"
        )
        .status,
        0
    );
    let interrupted = run(
        "first",
        &a,
        r#"printf '{"slow":true}' | /tools/test/echo --ansi-input - --ansi-force --ansi-output /workspace/helper.json --ansi-key slow-helper >/tmp/helper-out 2>/tmp/helper-err &
pid=$!
sleep 0.3
kill -TERM "$pid"
wait "$pid"
code=$?
test "$code" = 4 && test ! -s /tmp/helper-out && grep -q 'slow-helper' /tmp/helper-err && test -z "$(find /workspace -maxdepth 1 -name '.ansi-invoke.*' -print)""#,
    );
    assert_eq!(
        interrupted.status, 0,
        "{} {}",
        interrupted.stdout, interrupted.stderr
    );
    assert_eq!(
        std::fs::read_to_string(a.join("helper.json")).unwrap(),
        "{\"saved\":true}\n"
    );
    let resumed = run(
        "first",
        &a,
        r#"printf '{"slow":true}' | /tools/test/echo --ansi-input - --ansi-key slow-helper"#,
    );
    assert_eq!(resumed.status, 0, "{}", resumed.stderr);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&resumed.stdout).unwrap(),
        serde_json::json!({"slow": true})
    );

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

    let (_, binding) = backend.terminal_binding("first").unwrap();
    let retired = backend.shell.retirement_check(&binding, &a);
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
    retired();
    assert_eq!(
        run("second", &b, "printf still-alive").stdout,
        "still-alive"
    );
    let socket = backend.namespace.server.socket().to_owned();
    drop(terminal);
    drop(backend);
    assert!(!socket.exists());
}

#[test]
fn mcp_mounts_are_scoped_and_revoked_cleanly() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let database = directory.path().join("journal.sqlite");
    let namespace = Namespace::new().unwrap();
    let environment = Environment {
        shell: Arc::new(ShellBackend::for_test(
            "/unused-controller".into(),
            namespace.server.socket().to_owned(),
        )),
        namespace,
        _llm_proxy: None,
        direct_session_preparer: Mutex::new(None),
    };
    let context = Context::new("first".into(), "run".into(), database);
    environment
        .configure_mcp(
            context.clone(),
            vec![crate::plugins::service::MountedTool {
                server: "example".into(),
                server_description: Some("Example MCP plugin.".into()),
                server_help: None,
                tool: "inspect".into(),
                permission: ansi_plugin::Permission::Read,
                operation: Arc::new(HelperOperation),
            }],
        )
        .unwrap();
    let expected_id: ansi_ninep::ActionId = "example.inspect".parse().unwrap();
    let catalog = environment.namespace.actors.lock().unwrap()["first"]
        .catalog
        .clone();
    assert_eq!(catalog.list_ids(), vec![expected_id.clone()]);
    let mut peer = context.clone();
    peer.session = "second".into();
    environment.configure_mcp(peer, Vec::new()).unwrap();
    assert!(
        environment.namespace.actors.lock().unwrap()["second"]
            .catalog
            .list_ids()
            .is_empty()
    );
    environment
        .configure_mcp(context.clone(), Vec::new())
        .unwrap();
    assert!(catalog.list_ids().is_empty());
    environment
        .configure_mcp(
            context,
            vec![crate::plugins::service::MountedTool {
                server: "example".into(),
                server_description: Some("Example MCP plugin.".into()),
                server_help: None,
                tool: "inspect".into(),
                permission: ansi_plugin::Permission::Read,
                operation: Arc::new(HelperOperation),
            }],
        )
        .unwrap();
    assert_eq!(catalog.list_ids(), vec![expected_id]);
    assert!(Arc::ptr_eq(
        &catalog,
        &environment.namespace.actors.lock().unwrap()["first"].catalog
    ));
}
