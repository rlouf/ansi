use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ansi_shell_protocol::{PROTOCOL_VERSION, Request, Response};

use crate::vm::{VmLaunchConfig, inputs::VmInputs, session::InProcessVm};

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

enum ControllerOutput {
    Pipe(std::process::ChildStdin),
    Socket(UnixStream),
}

impl Write for ControllerOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Pipe(stdin) => stdin.write(buf),
            Self::Socket(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Pipe(stdin) => stdin.flush(),
            Self::Socket(stream) => stream.flush(),
        }
    }
}

impl ControllerOutput {
    fn close_write(&mut self) {
        if let Self::Socket(stream) = self {
            let _ = stream.shutdown(Shutdown::Write);
        }
    }

    fn close_both(&mut self) {
        if let Self::Socket(stream) = self {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

enum ControllerLifecycle {
    Subprocess(Child),
    InProcessVm(InProcessVm),
}

impl ControllerLifecycle {
    fn last_error(&self) -> Option<String> {
        match self {
            Self::Subprocess(_) => None,
            Self::InProcessVm(vm) => vm.last_error(),
        }
    }
}

pub(super) struct Controller {
    input: Mutex<ControllerOutput>,
    lifecycle: ControllerLifecycle,
    pending: Pending,
    reader: Option<JoinHandle<()>>,
    failed: Arc<Mutex<Option<String>>>,
}

impl Controller {
    pub(super) fn start_subprocess(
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
        Self::spawn(command, llm_proxy_socket.is_some())
    }

    pub(super) fn start_in_process(
        config: &VmLaunchConfig,
        workspace_root: &Path,
        socket: &Path,
        llm_proxy_socket: Option<&Path>,
    ) -> io::Result<Self> {
        let inputs = VmInputs::from_launch_config(
            config,
            workspace_root.to_path_buf(),
            socket.to_path_buf(),
            llm_proxy_socket.map(Path::to_path_buf),
        )?;
        let llm_proxy = inputs.llm_proxy_socket.is_some();
        let (vm, stream) = InProcessVm::start(inputs)?;
        let reader_stream = stream.try_clone()?;
        Self::connect(
            ControllerOutput::Socket(stream),
            reader_stream,
            ControllerLifecycle::InProcessVm(vm),
            llm_proxy,
        )
    }

    fn spawn(mut command: Command, llm_proxy: bool) -> io::Result<Self> {
        let mut child = command.spawn()?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("shell controller has no stdin"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("shell controller has no stdout"))?;
        Self::connect(
            ControllerOutput::Pipe(input),
            output,
            ControllerLifecycle::Subprocess(child),
            llm_proxy,
        )
    }

    fn connect(
        input: ControllerOutput,
        output: impl Read + Send + 'static,
        mut lifecycle: ControllerLifecycle,
        llm_proxy: bool,
    ) -> io::Result<Self> {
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
                match &mut lifecycle {
                    ControllerLifecycle::Subprocess(child) => {
                        let _killed = child.kill();
                        let _waited = child.wait();
                    }
                    ControllerLifecycle::InProcessVm(vm) => {
                        let _ = vm.shutdown();
                    }
                }
                return Err(error);
            }
        };
        let controller = Self {
            input: Mutex::new(input),
            lifecycle,
            pending,
            reader: Some(reader),
            failed,
        };
        controller.write(&Request::Hello {
            version: PROTOCOL_VERSION,
            llm_proxy,
        })?;
        let response = match ready.recv_timeout(Duration::from_secs(190)) {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(error),
            Err(error) => {
                // Give the supervisor a brief moment to record its exit diagnostic.
                thread::sleep(Duration::from_millis(25));
                if let Some(detail) = controller.lifecycle.last_error() {
                    return Err(io::Error::other(format!(
                        "shell controller failed before negotiation: {detail}"
                    )));
                }
                return Err(io::Error::other(error));
            }
        };
        match response {
            Response::Ready { version, .. } if version == PROTOCOL_VERSION => Ok(controller),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shell controller did not negotiate protocol v1",
            )),
        }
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
        if let Some(id) = response.id() {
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
        if let Ok(mut input) = self.input.lock() {
            input.close_write();
        }
        match &mut self.lifecycle {
            ControllerLifecycle::Subprocess(child) => {
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    match child.try_wait() {
                        Ok(Some(_status)) => break,
                        Ok(None) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(25))
                        }
                        Ok(None) | Err(_) => {
                            let _killed = child.kill();
                            let _waited = child.wait();
                            break;
                        }
                    }
                }
            }
            ControllerLifecycle::InProcessVm(vm) => {
                if !vm.shutdown()
                    && let Ok(mut input) = self.input.lock()
                {
                    // Ensure reader_stream unblocks if the VM supervisor timed out.
                    input.close_both();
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
hello = json.loads(sys.stdin.readline())
assert hello.get("llm_proxy", False) is False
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
        let controller = Controller::spawn(command, false).unwrap();
        let a = controller.request(exec("first")).unwrap();
        let b = controller.request(exec("second")).unwrap();
        match a.wait(Duration::from_secs(3)).unwrap() {
            Response::Result { output, .. } => assert_eq!(output, "first"),
            other => panic!("unexpected response: {other:?}"),
        }
        match b.wait(Duration::from_secs(3)).unwrap() {
            Response::Result { output, .. } => assert_eq!(output, "second"),
            other => panic!("unexpected response: {other:?}"),
        }
        let c = controller.request(exec("disconnect")).unwrap();
        assert!(c.wait(Duration::from_secs(3)).is_err());
    }
}
