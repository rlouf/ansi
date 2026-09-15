//! Attaches a human terminal to the live VM shell without starting a model turn.
use super::{
    CliError,
    args::{AttachArgs, SharedArgs},
};
use crate::interpreter::SessionHost as _;
use nix::sys::termios::{self, SetArg, Termios};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

struct Restore(Termios);
impl Drop for Restore {
    fn drop(&mut self) {
        let _restored = termios::tcsetattr(io::stdin(), SetArg::TCSANOW, &self.0);
    }
}
fn size() -> (u16, u16) {
    let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    (rows.max(1), columns.max(1))
}
fn exchange(connection: &mut BufReader<UnixStream>, request: Value) -> io::Result<Value> {
    crate::host::terminal::send(connection, &request)?;
    let mut line = String::new();
    let count = connection.take(65537).read_line(&mut line)?;
    if count == 0 || count > 65536 {
        return Err(io::Error::other("terminal connection closed"));
    }
    let response: Value = serde_json::from_str(&line)?;
    if let Some(error) = response.get("error").and_then(Value::as_str) {
        return Err(io::Error::other(error.to_owned()));
    }
    if let Some(data) = response.get("data") {
        let data: Vec<u8> = serde_json::from_value(data.clone())?;
        io::stdout().write_all(&data)?;
        io::stdout().flush()?;
    }
    Ok(response)
}
pub(super) fn run(args: AttachArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("ansi attach --shell requires a terminal").into());
    }
    let database = super::session::attachment_database(shared.session_store, &args.session)?;
    let runtime_socket = match args.attach {
        Some(socket) => socket,
        None => super::session::served_socket(&database)?
            .ok_or_else(|| io::Error::other("no runtime serves this session"))?,
    };
    let host = crate::host::InteractiveHost::connect_session(&runtime_socket, &args.session)
        .map_err(super::session_backend_error)?;
    let session = host.session_name().to_owned();
    drop(host);
    let socket = crate::host::terminal::socket_path(&database)?;
    let stream = UnixStream::connect(socket).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("this session has no reachable VM terminal ({error})"),
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(910)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut connection = BufReader::new(stream);
    eprintln!("Waiting for shell control · Ctrl-] returns control at the next command boundary");
    let (rows, columns) = size();
    let attached = exchange(
        &mut connection,
        json!({"action":"attach","session":session,"rows":rows,"columns":columns}),
    )?;
    let generation = attached["generation"]
        .as_u64()
        .ok_or_else(|| io::Error::other("missing shell generation"))?;
    let mut detaching = false;
    let saved = termios::tcgetattr(io::stdin()).map_err(io::Error::from)?;
    let mut raw = saved.clone();
    termios::cfmakeraw(&mut raw);
    let _restore = Restore(saved);
    termios::tcsetattr(io::stdin(), SetArg::TCSANOW, &raw).map_err(io::Error::from)?;
    connection
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(10)))?;
    let interrupted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut signals = Vec::new();
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGHUP] {
        signals.push(signal_hook::flag::register(signal, interrupted.clone())?);
    }
    struct Signals(Vec<signal_hook::SigId>);
    impl Drop for Signals {
        fn drop(&mut self) {
            for id in &self.0 {
                signal_hook::low_level::unregister(*id);
            }
        }
    }
    let _signals = Signals(signals);
    loop {
        if interrupted.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(130);
        }
        use std::os::fd::AsFd;
        let stdin = io::stdin();
        let mut descriptors = [nix::poll::PollFd::new(
            stdin.as_fd(),
            nix::poll::PollFlags::POLLIN,
        )];
        let ready = nix::poll::poll(&mut descriptors, 20_u16).map_err(io::Error::from)?;
        let mut bytes = [0; 4096];
        let count = if ready > 0 {
            io::stdin().read(&mut bytes)?
        } else {
            0
        };
        if ready > 0 && count == 0 {
            return Ok(0);
        }
        if bytes[..count].contains(&0x1d) {
            detaching = true;
            io::stderr().write_all(
                b"\r\nReturning control when the command finishes; Ctrl-C interrupts.\r\n",
            )?;
        }
        if detaching && bytes[..count].contains(&3) {
            exchange(
                &mut connection,
                json!({"action":"poll","generation":generation,"data":[3]}),
            )?;
        }
        let (rows, columns) = size();
        let data = if detaching { &[][..] } else { &bytes[..count] };
        let response = exchange(
            &mut connection,
            json!({"action":if detaching { "detach" } else { "poll" },"generation":generation,"data":data,"rows":rows,"columns":columns}),
        )?;
        if response["detached"].as_bool() == Some(true) {
            io::stdout().write_all(b"\r\nDetached.\r\n")?;
            return Ok(0);
        }
    }
}
