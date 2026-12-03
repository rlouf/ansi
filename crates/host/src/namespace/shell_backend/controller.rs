use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ansi_shell_protocol::{PROTOCOL_VERSION, Request, Response, ResponseKind};

const MAX_RESPONSE: u64 = 32 * 1024 * 1024;
const MAX_REQUEST: usize = 256 * 1024;
type Pending = Arc<Mutex<BTreeMap<String, mpsc::SyncSender<Result<Response, String>>>>>;

pub(super) struct Reply {
    id: String,
    receiver: mpsc::Receiver<Result<Response, String>>,
    pending: Pending,
}

impl Reply {
    pub(super) fn poll(&self, timeout: Duration) -> io::Result<Option<Response>> {
        match self.receiver.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(Some(value)),
            Ok(Err(error)) => Err(io::Error::new(io::ErrorKind::BrokenPipe, error)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    pub(super) fn wait(&self, timeout: Duration) -> io::Result<Response> {
        self.poll(timeout)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::TimedOut, "shell controller reply timed out")
        })
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

pub(super) struct Controller {
    input: Mutex<ChildStdin>,
    child: Child,
    pending: Pending,
    reader: Option<JoinHandle<()>>,
    failed: Arc<Mutex<Option<String>>>,
}

impl Controller {
    pub(super) fn start(
        executable: &Path,
        workspace_root: &Path,
        socket: &Path,
        llm_proxy_socket: Option<&Path>,
    ) -> io::Result<Self> {
        let mut command = Command::new(executable);
        command
            .current_dir(workspace_root)
            .env("MINIMAL_VM_9P_SOCKET", socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(llm_socket) = llm_proxy_socket {
            command.env("MINIMAL_VM_LLM_PROXY_SOCKET", llm_socket);
        }
        Self::spawn(command)
    }

    fn spawn(mut command: Command) -> io::Result<Self> {
        let mut child = command.spawn()?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("shell controller has no stdin"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("shell controller has no stdout"))?;
        let pending: Pending = Arc::new(Mutex::new(BTreeMap::new()));
        let failed = Arc::new(Mutex::new(None));
        let (sender, ready) = mpsc::sync_channel(1);
        let requests = Arc::clone(&pending);
        let failure = Arc::clone(&failed);
        let reader = match thread::Builder::new()
            .name("ansi-shell-replies".into())
            .spawn(move || {
                let result = read_responses(output, &requests, sender);
                let message = match result {
                    Ok(()) => {
                        "shell controller disconnected; persistent Bash state was lost".to_owned()
                    }
                    Err(error) => {
                        format!("shell controller failed: {error}; persistent Bash state was lost")
                    }
                };
                if let Ok(mut failure) = failure.lock() {
                    *failure = Some(message.clone());
                }
                if let Ok(mut pending) = requests.lock() {
                    let pending = std::mem::take(&mut *pending);
                    for (_id, sender) in pending {
                        let _sent = sender.send(Err(message.clone()));
                    }
                }
            }) {
            Ok(reader) => reader,
            Err(error) => {
                let _killed = child.kill();
                let _waited = child.wait();
                return Err(error);
            }
        };
        let controller = Self {
            input: Mutex::new(input),
            child,
            pending,
            reader: Some(reader),
            failed,
        };
        controller.write(&Request::Hello {
            version: PROTOCOL_VERSION,
        })?;
        let response = ready
            .recv_timeout(Duration::from_secs(190))
            .map_err(io::Error::other)??;
        if response.kind != ResponseKind::Ready || response.version != Some(PROTOCOL_VERSION) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shell controller did not negotiate protocol v1",
            ));
        }
        Ok(controller)
    }

    fn write(&self, request: &Request) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(request)?;
        bytes.push(b'\n');
        if bytes.len() > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shell request exceeds 256 KiB",
            ));
        }
        let mut input = self
            .input
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        input.write_all(&bytes)?;
        input.flush()
    }

    pub(super) fn request(&self, mut request: Request) -> io::Result<Reply> {
        let failure = self
            .failed
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        if let Some(error) = &*failure {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, error.clone()));
        }
        let id = uuid::Uuid::new_v4().to_string();
        request.set_id(id.clone());
        let (sender, receiver) = mpsc::sync_channel(1);
        self.pending
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .insert(id.clone(), sender);
        drop(failure);
        let reply = Reply {
            id,
            receiver,
            pending: Arc::clone(&self.pending),
        };
        self.write(&request)?;
        Ok(reply)
    }
}

fn read_responses(
    output: impl Read,
    pending: &Pending,
    ready: mpsc::SyncSender<io::Result<Response>>,
) -> io::Result<()> {
    let mut output = BufReader::new(output);
    let mut ready = Some(ready);
    loop {
        let mut line = Vec::new();
        let count = (&mut output)
            .take(MAX_RESPONSE + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        if count as u64 > MAX_RESPONSE || line.last() != Some(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid shell response framing",
            ));
        }
        let response: Response = serde_json::from_slice(&line)?;
        if let Some(ready) = ready.take() {
            let _sent = ready.send(Ok(response));
            continue;
        }
        if let Some(id) = &response.id {
            let sender = pending
                .lock()
                .map_err(|error| io::Error::other(error.to_string()))?
                .remove(id);
            if let Some(sender) = sender {
                let _sent = sender.send(Ok(response));
            }
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let _sent = self.write(&Request::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.try_wait() {
                Ok(Some(_status)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                Ok(None) => {
                    let _killed = self.child.kill();
                    let _waited = self.child.wait();
                    break;
                }
                Err(_error) => {
                    let _killed = self.child.kill();
                    let _waited = self.child.wait();
                    break;
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            let _joined = reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec(command: &str) -> Request {
        Request::Exec {
            id: String::new(),
            session: "session".to_owned(),
            command: command.to_owned(),
            timeout_ms: None,
            generation: 0,
        }
    }

    #[test]
    fn routes_out_of_order_replies_and_handles_disconnect() {
        let script = r#"
import sys,json
json.loads(sys.stdin.readline())
print(json.dumps({'type':'ready','version':1}),flush=True)
a=json.loads(sys.stdin.readline()); b=json.loads(sys.stdin.readline())
for r in [b,a]:
 print(json.dumps({'type':'result','id':r['id'],'output':r['command']}),flush=True)
json.loads(sys.stdin.readline())
"#;
        let mut command = Command::new("python3");
        command
            .args(["-u", "-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let controller = Controller::spawn(command).unwrap();
        let a = controller.request(exec("first")).unwrap();
        let b = controller.request(exec("second")).unwrap();
        assert_eq!(a.wait(Duration::from_secs(3)).unwrap().output, "first");
        assert_eq!(b.wait(Duration::from_secs(3)).unwrap().output, "second");
        let c = controller.request(exec("disconnect")).unwrap();
        assert!(c.wait(Duration::from_secs(3)).is_err());
    }
}
