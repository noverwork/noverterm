//! Runs non-interactive commands and SFTP operations on a host for callers
//! such as the MCP server that need a clean result rather than a terminal
//! screen.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use russh::client::Handle;
use russh::{Channel, ChannelMsg, ChannelWriteHalf, Disconnect, Sig};
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use crate::runtime::sftp::{open_sftp_session, SftpSession, TransferCancellation};
use crate::trust::{SshTrustStore, TrustCheck};

use super::authentication::{authenticate_session, client_config, ClientHandler};
use super::jump::{open_transport, OpenTransportError, SshHopInput};
use super::observation::{CommandPhase, Observing, PTY_COLS, PTY_ROWS};
use super::AuthMethod;

/// Each stream keeps at most this much; the rest is dropped and flagged.
const OUTPUT_LIMIT: usize = 64 * 1024;
/// Unread output a background command keeps; older bytes are dropped.
const BACKGROUND_OUTPUT_LIMIT: usize = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct ExecTarget {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    pub jumps: Vec<SshHopInput>,
}

#[derive(Debug, Default)]
pub struct ExecOutput {
    pub exit_status: Option<u32>,
    pub exit_signal: Option<String>,
    pub interrupts_sent: usize,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

// ponytail: one SSH connection per command; pool them if agents run many in a row.
pub(crate) async fn exec_command(
    trust_store: &SshTrustStore,
    target: ExecTarget,
    command: &str,
    run_timeout: Duration,
    observing: Observing,
) -> Result<ExecOutput, String> {
    let (session, channel) = open_command(trust_store, target, command, false)
        .await
        .inspect_err(|error| observing.finish(CommandPhase::Failed(error.clone())))?;
    let (mut read, write) = channel.split();
    let (control, interrupts) = DesktopControl::new(None);
    observing.enable_controls(control);

    let mut output = ExecOutput::default();
    let mut interrupts_sent = 0;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut rejected = false;
    let collect = async {
        while let Some(message) = read.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    observing.data(&data);
                    append(&mut stdout, &data, &mut output.truncated);
                }
                ChannelMsg::ExtendedData { data, .. } => {
                    observing.data(&data);
                    append(&mut stderr, &data, &mut output.truncated);
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    observing.disable_controls();
                    output.exit_status = Some(exit_status);
                }
                ChannelMsg::ExitSignal { signal_name, .. } => {
                    observing.disable_controls();
                    output.exit_signal = Some(format!("{signal_name:?}"));
                }
                ChannelMsg::Failure => rejected = true,
                ChannelMsg::Close => break,
                _ => {}
            }
        }
    };
    let finished = timeout(run_timeout, async {
        tokio::select! {
            _ = collect => (),
            _ = run_interrupts(&write, &observing, interrupts, None, || interrupts_sent += 1) => (),
        }
    })
    .await
    .is_ok();
    output.interrupts_sent = interrupts_sent;
    let timeout_error = (!finished).then(|| {
        let mut message = format!(
            "The command did not finish within {} seconds and was stopped",
            run_timeout.as_secs()
        );
        if output.interrupts_sent > 0 {
            message.push_str(". An interrupt was sent from the desktop");
        }
        message
    });
    let phase = match &timeout_error {
        Some(error) => CommandPhase::TimedOut(error.clone()),
        None => command_phase(output.exit_status, output.exit_signal.as_deref(), rejected),
    };
    observing.finish(phase);
    let _ = session
        .disconnect(Disconnect::ByApplication, "Command finished", "")
        .await;
    if let Some(error) = timeout_error {
        return Err(error);
    }

    output.stdout = String::from_utf8_lossy(&stdout).into_owned();
    output.stderr = String::from_utf8_lossy(&stderr).into_owned();
    Ok(output)
}

fn command_phase(
    exit_status: Option<u32>,
    exit_signal: Option<&str>,
    rejected: bool,
) -> CommandPhase {
    if let Some(signal) = exit_signal {
        return CommandPhase::Signaled(signal.to_string());
    }
    match exit_status {
        None if rejected => CommandPhase::Failed("SSH channel request failed".into()),
        None => CommandPhase::Failed("SSH channel closed without an exit status".into()),
        Some(status) => CommandPhase::Finished(status),
    }
}

type ControlReply = oneshot::Sender<Result<(), String>>;
type ExecWriter = ChannelWriteHalf<russh::client::Msg>;

#[derive(Clone)]
pub(crate) struct DesktopControl {
    interrupt: mpsc::Sender<ControlReply>,
    input: Option<mpsc::UnboundedSender<CommandInput>>,
}

enum CommandInput {
    Agent { data: Vec<u8>, close_stdin: bool },
    Desktop(String, ControlReply),
}

#[cfg(test)]
pub(crate) fn test_interrupt_receiver(observing: &Observing) -> mpsc::Receiver<ControlReply> {
    let (input, _) = mpsc::unbounded_channel();
    let (control, requests) = DesktopControl::new(Some(input));
    observing.enable_controls(control);
    requests
}

impl DesktopControl {
    fn new(
        input: Option<mpsc::UnboundedSender<CommandInput>>,
    ) -> (Self, mpsc::Receiver<ControlReply>) {
        let (interrupt, requests) = mpsc::channel(1);
        (Self { interrupt, input }, requests)
    }

    pub fn has_input(&self) -> bool {
        self.input.is_some()
    }

    pub async fn interrupt(&self) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.interrupt
            .try_send(reply)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => "An interrupt is already queued".to_string(),
                mpsc::error::TrySendError::Closed(_) => "The command already finished".to_string(),
            })?;
        result
            .await
            .map_err(|_| "The command finished before the interrupt was sent".to_string())?
    }

    pub async fn send_line(&self, line: String) -> Result<(), String> {
        if line.contains(['\r', '\n']) {
            return Err("Send one line at a time".into());
        }
        let input = self
            .input
            .as_ref()
            .ok_or("This command does not accept input")?;
        let (reply, result) = oneshot::channel();
        input
            .send(CommandInput::Desktop(line, reply))
            .map_err(|_| "The command already finished".to_string())?;
        result
            .await
            .map_err(|_| "The command finished before the input was sent".to_string())?
    }
}

async fn run_interrupts(
    writer: &ExecWriter,
    observing: &Observing,
    mut requests: mpsc::Receiver<ControlReply>,
    pty_input: Option<(&Mutex<()>, &StdMutex<BackgroundState>)>,
    mut on_interrupt: impl FnMut(),
) {
    while let Some(reply) = requests.recv().await {
        let (_input_guard, use_pty_input) = match pty_input {
            Some((gate, state)) => {
                let guard = gate.lock().await;
                (Some(guard), !state.lock().unwrap().stdin_closed)
            }
            None => (None, false),
        };
        if !observing.accepts_controls() {
            let _ = reply.send(Err(
                "The command is no longer accepting controls".to_string()
            ));
            continue;
        }
        let sent = if use_pty_input {
            writer.data(&b"\x03"[..]).await
        } else {
            writer.signal(Sig::INT).await
        };
        if sent.is_ok() {
            observing.interrupt_sent();
            on_interrupt();
        }
        let _ = reply.send(sent.map_err(|error| format!("Could not send interrupt: {error}")));
    }
    // The read loop still owns the lifetime of the SSH command when controls close early.
    std::future::pending::<()>().await;
}

async fn open_command(
    trust_store: &SshTrustStore,
    target: ExecTarget,
    command: &str,
    tty: bool,
) -> Result<(Handle<ClientHandler>, Channel<russh::client::Msg>), String> {
    let session = connect(trust_store, target).await?;
    let channel = session
        .channel_open_session()
        .await
        .map_err(|error| format!("Failed to open a channel: {error}"))?;
    if tty {
        channel
            .request_pty(
                true,
                "xterm-256color",
                PTY_COLS as u32,
                PTY_ROWS as u32,
                0,
                0,
                &[],
            )
            .await
            .map_err(|error| format!("Failed to request a TTY: {error}"))?;
    }
    channel
        .exec(true, command)
        .await
        .map_err(|error| format!("Failed to start the command: {error}"))?;
    Ok((session, channel))
}

async fn connect(
    trust_store: &SshTrustStore,
    target: ExecTarget,
) -> Result<Handle<ClientHandler>, String> {
    let exec_id = Uuid::new_v4().to_string();
    let config = client_config(None);
    let transport = timeout(
        CONNECT_TIMEOUT,
        open_transport(
            config,
            &target.host,
            target.port,
            target.jumps,
            trust_store,
            &exec_id,
        ),
    )
    .await
    .map_err(|_| format!("Timed out connecting to {}", target.host))?;

    let mut session = match transport {
        Ok(session) => session,
        Err(OpenTransportError::Connect { error, trust_check }) => {
            return Err(match trust_check.lock().await.clone() {
                Some(TrustCheck::TrustRequired(prompt)) => format!(
                    "The host key of {}:{} is not trusted yet. Connect to it once in noverterm to verify and trust it.",
                    prompt.host, prompt.port
                ),
                Some(TrustCheck::TrustMismatch(mismatch)) => format!(
                    "The host key of {}:{} changed since it was trusted. Refusing to connect; check it in noverterm.",
                    mismatch.host, mismatch.port
                ),
                _ => format!("Failed to connect: {error}"),
            });
        }
        Err(OpenTransportError::Other(error)) => return Err(error),
    };
    authenticate_session(&mut session, &target.username, target.auth, &exec_id).await?;
    Ok(session)
}

/// An SFTP session on its own SSH connection.
pub struct RemoteSftp {
    session: Handle<ClientHandler>,
    pub sftp: SftpSession,
}

pub async fn open_sftp(
    trust_store: &SshTrustStore,
    target: ExecTarget,
) -> Result<RemoteSftp, String> {
    let mut session = connect(trust_store, target).await?;
    match open_sftp_session(&mut session).await {
        Ok(sftp) => Ok(RemoteSftp { session, sftp }),
        Err(error) => {
            let _ = session
                .disconnect(Disconnect::ByApplication, "SFTP failed", "")
                .await;
            Err(error.to_string())
        }
    }
}

impl RemoteSftp {
    pub async fn close(self) {
        let _ = self.sftp.close().await;
        let _ = self
            .session
            .disconnect(Disconnect::ByApplication, "SFTP finished", "")
            .await;
    }
}

/// Copies one file or directory between this machine and the host over SFTP.
/// Returns the bytes moved.
pub async fn transfer(
    trust_store: &SshTrustStore,
    target: ExecTarget,
    upload: bool,
    local_path: &str,
    remote_path: &str,
    run_timeout: Duration,
) -> Result<u64, String> {
    let remote = open_sftp(trust_store, target).await?;
    let id = Uuid::new_v4().to_string();
    let cancel = TransferCancellation::new();
    let copy = async {
        if upload {
            remote
                .sftp
                .upload(local_path, remote_path, id, cancel, None)
                .await
        } else {
            remote
                .sftp
                .download(remote_path, local_path, id, cancel, None)
                .await
        }
    };
    let result = timeout(run_timeout, copy).await;
    remote.close().await;
    result
        .map_err(|_| {
            format!(
                "The transfer did not finish within {} seconds and was stopped",
                run_timeout.as_secs()
            )
        })?
        .map_err(|error| error.to_string())
}

/// A command left running on its own connection. Output piles up until read;
/// dropping it stops the command.
pub struct BackgroundCommand {
    input: mpsc::UnboundedSender<CommandInput>,
    state: Arc<StdMutex<BackgroundState>>,
    changed: Arc<Notify>,
    task: JoinHandle<()>,
}

#[derive(Debug, Default)]
pub struct BackgroundOutput {
    pub output: String,
    /// Older unread output was dropped to stay within the limit.
    pub dropped: bool,
    pub finished: bool,
    pub exit_status: Option<u32>,
    pub exit_signal: Option<String>,
    pub desktop_inputs: usize,
    pub interrupts_sent: usize,
}

#[derive(Default)]
struct BackgroundState {
    output: Vec<u8>,
    dropped: bool,
    finished: bool,
    stdin_closed: bool,
    exit_status: Option<u32>,
    exit_signal: Option<String>,
    desktop_inputs: usize,
    interrupts_sent: usize,
}

impl BackgroundState {
    fn accepts_input(&self) -> bool {
        !self.finished
            && !self.stdin_closed
            && self.exit_status.is_none()
            && self.exit_signal.is_none()
    }

    fn push(&mut self, data: &[u8]) {
        self.output.extend_from_slice(data);
        let excess = self.output.len().saturating_sub(BACKGROUND_OUTPUT_LIMIT);
        if excess > 0 {
            self.output.drain(..excess);
            self.dropped = true;
        }
    }

    fn take_output(&mut self) -> BackgroundOutput {
        BackgroundOutput {
            output: String::from_utf8_lossy(&std::mem::take(&mut self.output)).into_owned(),
            dropped: std::mem::take(&mut self.dropped),
            finished: self.finished,
            exit_status: self.exit_status,
            exit_signal: self.exit_signal.clone(),
            desktop_inputs: std::mem::take(&mut self.desktop_inputs),
            interrupts_sent: std::mem::take(&mut self.interrupts_sent),
        }
    }
}

pub(crate) async fn spawn_command(
    trust_store: &SshTrustStore,
    target: ExecTarget,
    command: &str,
    tty: bool,
    observing: Observing,
) -> Result<BackgroundCommand, String> {
    let (session, channel) = open_command(trust_store, target, command, tty)
        .await
        .inspect_err(|error| observing.finish(CommandPhase::Failed(error.clone())))?;
    let (input, input_rx) = mpsc::unbounded_channel();
    let (control, interrupts) = DesktopControl::new(Some(input.clone()));
    observing.enable_controls(control);
    let state = Arc::new(StdMutex::new(BackgroundState::default()));
    let changed = Arc::new(Notify::new());
    let (task_state, task_changed) = (state.clone(), changed.clone());
    let task = tokio::spawn(async move {
        let (mut read, write) = channel.split();
        let input_gate = Mutex::new(());
        let mut rejected = false;
        let read_output = async {
            while let Some(message) = read.wait().await {
                match message {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                        observing.data(&data);
                        task_state.lock().unwrap().push(&data);
                        task_changed.notify_waiters();
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        observing.disable_controls();
                        task_state.lock().unwrap().exit_status = Some(exit_status);
                    }
                    ChannelMsg::ExitSignal { signal_name, .. } => {
                        observing.disable_controls();
                        task_state.lock().unwrap().exit_signal = Some(format!("{signal_name:?}"));
                    }
                    ChannelMsg::Failure => rejected = true,
                    ChannelMsg::Close => break,
                    _ => {}
                }
            }
        };
        let write_error = tokio::select! {
            _ = read_output => None,
            error = run_background_input(&write, &observing, input_rx, &input_gate, tty, &task_state, &task_changed) => error,
            _ = run_interrupts(&write, &observing, interrupts, tty.then_some((&input_gate, &*task_state)), || {
                task_state.lock().unwrap().interrupts_sent += 1;
                task_changed.notify_waiters();
            }) => None,
        };
        let phase = {
            let mut state = task_state.lock().unwrap();
            if state.finished {
                CommandPhase::Stopped
            } else {
                state.finished = true;
                match write_error {
                    Some(error) => CommandPhase::Failed(error),
                    None => {
                        command_phase(state.exit_status, state.exit_signal.as_deref(), rejected)
                    }
                }
            }
        };
        observing.finish(phase);
        task_changed.notify_waiters();
        let _ = session
            .disconnect(Disconnect::ByApplication, "Command finished", "")
            .await;
    });
    Ok(BackgroundCommand {
        input,
        state,
        changed,
        task,
    })
}

async fn run_background_input(
    writer: &ExecWriter,
    observing: &Observing,
    mut input: mpsc::UnboundedReceiver<CommandInput>,
    gate: &Mutex<()>,
    tty: bool,
    state: &StdMutex<BackgroundState>,
    changed: &Notify,
) -> Option<String> {
    while let Some(input) = input.recv().await {
        // Agent and desktop input share this FIFO. A PTY interrupt may run
        // between whole writes, but cannot split a line or overtake an EOF in flight.
        let _guard = gate.lock().await;
        let (data, close_stdin, reply) = match input {
            CommandInput::Agent { data, close_stdin } => (data, close_stdin, None),
            CommandInput::Desktop(mut line, reply) => {
                line.push(if tty { '\r' } else { '\n' });
                (line.into_bytes(), false, Some(reply))
            }
        };
        let accepts_input = state.lock().unwrap().accepts_input();
        if !accepts_input || (reply.is_some() && !observing.accepts_controls()) {
            if let Some(reply) = reply {
                let _ = reply.send(Err("The command is no longer accepting input".to_string()));
            }
            continue;
        }
        let sent = async {
            if !data.is_empty() {
                writer.data(&data[..]).await?;
                if reply.is_none() {
                    observing.input_sent(false);
                }
            }
            if close_stdin {
                writer.eof().await?;
                state.lock().unwrap().stdin_closed = true;
                observing.input_sent(true);
            }
            Ok::<_, russh::Error>(())
        }
        .await;
        if let Err(error) = sent {
            let error = format!("SSH terminal write failed: {error}");
            if let Some(reply) = reply {
                let _ = reply.send(Err(error.clone()));
            }
            return Some(error);
        }
        if let Some(reply) = reply {
            observing.desktop_input_sent();
            state.lock().unwrap().desktop_inputs += 1;
            changed.notify_waiters();
            let _ = reply.send(Ok(()));
        }
    }
    std::future::pending().await
}

impl BackgroundCommand {
    pub(crate) fn stop(&self) {
        self.state.lock().unwrap().finished = true;
        self.task.abort();
        self.changed.notify_waiters();
    }

    /// Queues input and its optional EOF together so another write cannot split them.
    pub fn write(&self, data: Vec<u8>, close_stdin: bool) -> Result<(), String> {
        self.input
            .send(CommandInput::Agent { data, close_stdin })
            .map_err(|_| "The command already finished".to_string())
    }

    pub fn finished(&self) -> bool {
        self.state.lock().unwrap().finished
    }

    /// Takes the unread output, first waiting up to `wait` for some to arrive.
    pub async fn read(&self, wait: Duration) -> BackgroundOutput {
        let output = timeout(wait, async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                {
                    let mut state = self.state.lock().unwrap();
                    if !state.output.is_empty()
                        || state.finished
                        || state.desktop_inputs > 0
                        || state.interrupts_sent > 0
                    {
                        return state.take_output();
                    }
                }
                changed.await;
            }
        })
        .await;
        output.unwrap_or_else(|_| self.state.lock().unwrap().take_output())
    }
}

impl Drop for BackgroundCommand {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn append(buffer: &mut Vec<u8>, data: &[u8], truncated: &mut bool) {
    let room = OUTPUT_LIMIT.saturating_sub(buffer.len());
    if data.len() > room {
        *truncated = true;
    }
    buffer.extend_from_slice(&data[..data.len().min(room)]);
}
