//! Drive either ACP entry point over JSON-RPC on its standard streams.
use serde_json::{Value, json};
use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub struct AcpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl AcpClient {
    pub fn spawn(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn ansi acp");
        let stdin = child.stdin.take().expect("acp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("acp stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    fn send(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{value}").expect("write jsonrpc");
        stdin.flush().expect("flush jsonrpc");
    }

    /// Reads messages until the response with `id` arrives, collecting any
    /// interleaved notifications along the way.
    pub fn request(&mut self, id: u64, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let mut notifications = Vec::new();
        loop {
            let mut line = String::new();
            let count = self.stdout.read_line(&mut line).expect("read jsonrpc line");
            assert!(count > 0, "ansi acp exited before replying to id={id}");
            let message: Value = serde_json::from_str(line.trim()).expect("valid jsonrpc");
            if message.get("id") == Some(&json!(id)) {
                return (message, notifications);
            }
            notifications.push(message);
        }
    }

    pub fn finish(mut self) {
        drop(self.stdin.take());
        let status = self.child.wait().expect("wait ansi acp");
        assert!(status.success(), "ansi acp exited with {status}");
    }
}
