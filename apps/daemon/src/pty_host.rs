//! Terminal sessions.
//!
//! PTY output never enters the session event stream: it is high frequency, it
//! is not part of the conversation, and routing it through the replay buffer
//! would evict real timeline events (`docs/web-workbench.md` §6).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use tokio::sync::{broadcast, Mutex, OwnedSemaphorePermit, Semaphore};

use super::{PtyMessage, PtyReceiver, PTY_OUTPUT_QUEUE};

const MAX_TERMINALS: usize = 32;
const MAX_DIMENSION: u16 = 1000;
const MAX_INPUT_BYTES: usize = 1024 * 1024;

struct Terminal {
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn portable_pty::MasterPty + Send>>,
    closed: Arc<AtomicBool>,
    output: broadcast::Sender<PtyMessage>,
    _permit: OwnedSemaphorePermit,
}

pub struct Terminals {
    sessions: Mutex<HashMap<String, Arc<Terminal>>>,
    permits: Arc<Semaphore>,
}

impl Terminals {
    pub fn new() -> Arc<Self> {
        Arc::new(Terminals {
            sessions: Mutex::new(HashMap::new()),
            permits: Arc::new(Semaphore::new(MAX_TERMINALS)),
        })
    }

    /// Opens a terminal running directly as the daemon OS user.
    pub async fn open(&self, cwd: &Path, cols: u16, rows: u16) -> Result<(String, PtyReceiver)> {
        validate_dimensions(cols, rows)?;
        self.sessions
            .lock()
            .await
            .retain(|_, terminal| !terminal.closed.load(Ordering::Acquire));
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow!("too many terminals are already open"))?;
        let system = NativePtySystem::default();
        let pair = system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("allocating a pty")?;

        let mut command = CommandBuilder::new(default_shell());
        command.cwd(cwd);
        // Without this many tools emit escape sequences xterm.js cannot render.
        command.env("TERM", "xterm-256color");

        let mut child = pair
            .slave
            .spawn_command(command)
            .context("starting the shell")?;
        drop(pair.slave);

        let id = format!("pty_{}", uuid::Uuid::new_v4().simple());
        let writer = pair.master.take_writer()?;
        let reader = duplicate_pty_reader(pair.master.as_ref())?;
        let terminal_closed = Arc::new(AtomicBool::new(false));
        let (output, receiver) = broadcast::channel(PTY_OUTPUT_QUEUE);

        self.sessions.lock().await.insert(
            id.clone(),
            Arc::new(Terminal {
                writer: Mutex::new(writer),
                master: Mutex::new(pair.master),
                closed: terminal_closed.clone(),
                output: output.clone(),
                _permit: permit,
            }),
        );

        let closed = output.clone();
        // Reads run on a dedicated thread: the pty reader has no async form,
        // and parking it on the runtime would stall other tasks. Polling keeps
        // the fd blocking (so writes keep their normal backpressure) while
        // still letting close wake the thread.
        let reader_closed = terminal_closed.clone();
        std::thread::spawn(move || {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                let fd = reader.as_raw_fd();
                let mut buffer = [0u8; 8192];
                let mut reader = reader;
                loop {
                    let timeout = if reader_closed.load(Ordering::Acquire) {
                        100
                    } else {
                        500
                    };
                    let mut polled = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let ready = unsafe { libc::poll(&mut polled, 1, timeout) };
                    if ready < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if ready == 0 {
                        // Closed and the kernel buffer is drained: nothing
                        // more can arrive, so stop without losing the tail.
                        if reader_closed.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    }
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            let data = String::from_utf8_lossy(&buffer[..count]).to_string();
                            let _ = output.send(PtyMessage::Output(data));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let mut reader = reader;
                let mut buffer = [0u8; 8192];
                loop {
                    // Drain to EOF rather than stopping at the close flag: the
                    // child's last output may still be in the ConPTY pipe.
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            let data = String::from_utf8_lossy(&buffer[..count]).to_string();
                            let _ = output.send(PtyMessage::Output(data));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            }
        });

        // A shell can exit while this process still owns the PTY master. On
        // some platforms that means the reader does not observe EOF until the
        // master is dropped, so waiting for EOF before waiting for the child
        // deadlocks the close notification. The process handle is the source
        // of truth for exit and gets its own blocking waiter.
        std::thread::spawn(move || {
            let exit_code = child.wait().ok().map(|status| status.exit_code() as i32);
            terminal_closed.store(true, Ordering::Release);
            let _ = closed.send(PtyMessage::Closed(exit_code));
        });

        Ok((id, receiver))
    }

    pub async fn observe(&self, pty_id: &str) -> Result<PtyReceiver> {
        Ok(self.get(pty_id).await?.output.subscribe())
    }

    pub async fn write(&self, pty_id: &str, data: &str) -> Result<()> {
        if data.len() > MAX_INPUT_BYTES {
            return Err(anyhow!("terminal input is too large"));
        }
        let terminal = self.get(pty_id).await?;
        let mut writer = terminal.writer.lock().await;
        writer.write_all(data.as_bytes())?;
        writer.flush()?;
        Ok(())
    }

    pub async fn resize(&self, pty_id: &str, cols: u16, rows: u16) -> Result<()> {
        validate_dimensions(cols, rows)?;
        let terminal = self.get(pty_id).await?;
        terminal.master.lock().await.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        Ok(())
    }

    /// Closes a terminal by hanging it up, and deliberately no harder than
    /// that.
    ///
    /// A command stops with everything it started (`process.rs`); a terminal
    /// does not, and the difference is not an oversight in one of them. A
    /// person who typed `nohup make &` into this terminal meant for it to
    /// survive the terminal, which is what a terminal has meant since before
    /// any of this. Dropping the master hangs up the session; what chose to
    /// ignore the hangup chose it.
    pub async fn close(&self, pty_id: &str) -> Result<()> {
        if let Some(terminal) = self.sessions.lock().await.remove(pty_id) {
            terminal.closed.store(true, Ordering::Release);
            let _ = terminal.output.send(PtyMessage::Closed(None));
        }
        Ok(())
    }

    pub async fn close_all(&self) {
        let mut sessions = self.sessions.lock().await;
        for terminal in sessions.values() {
            terminal.closed.store(true, Ordering::Release);
            let _ = terminal.output.send(PtyMessage::Closed(None));
        }
        sessions.clear();
    }

    async fn get(&self, pty_id: &str) -> Result<Arc<Terminal>> {
        let mut sessions = self.sessions.lock().await;
        let terminal = sessions.get(pty_id).cloned();
        if terminal
            .as_ref()
            .is_some_and(|terminal| terminal.closed.load(Ordering::Acquire))
        {
            sessions.remove(pty_id);
            return Err(anyhow!("no such terminal: {pty_id}"));
        }
        terminal.ok_or_else(|| anyhow!("no such terminal: {pty_id}"))
    }
}

/// A reader on its own description of the pty master.
///
/// `dup` shares the open file description's status flags, so the reader stays
/// blocking: setting O_NONBLOCK here would also make the write side return
/// EAGAIN under backpressure. Closing is handled by polling this fd.
#[cfg(unix)]
fn duplicate_pty_reader(master: &dyn portable_pty::MasterPty) -> Result<std::fs::File> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let raw = master
        .as_raw_fd()
        .ok_or_else(|| anyhow!("the pty master has no file descriptor"))?;
    let duplicate = unsafe { libc::dup(raw) };
    if duplicate < 0 {
        return Err(std::io::Error::last_os_error()).context("duplicating the pty reader");
    }
    let fd = unsafe { OwnedFd::from_raw_fd(duplicate) };
    Ok(std::fs::File::from(fd))
}

#[cfg(not(unix))]
fn duplicate_pty_reader(master: &dyn portable_pty::MasterPty) -> Result<Box<dyn Read + Send>> {
    master.try_clone_reader()
}

fn validate_dimensions(cols: u16, rows: u16) -> Result<()> {
    if cols == 0 || rows == 0 || cols > MAX_DIMENSION || rows > MAX_DIMENSION {
        return Err(anyhow!(
            "terminal dimensions must be between 1 and {MAX_DIMENSION}"
        ));
    }
    Ok(())
}

fn default_shell() -> String {
    super::default_shell_for(cfg!(windows), |key| std::env::var(key).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_slow_reader_lags_only_its_terminal() {
        let (busy, mut slow) = broadcast::channel(2);
        let (quiet, mut independent) = broadcast::channel(2);
        for n in 0..5 {
            busy.send(PtyMessage::Output(n.to_string())).unwrap();
        }
        quiet.send(PtyMessage::Output("ready".into())).unwrap();
        assert!(matches!(
            slow.recv().await,
            Err(broadcast::error::RecvError::Lagged(3))
        ));
        assert!(
            matches!(independent.recv().await, Ok(PtyMessage::Output(data)) if data == "ready")
        );
        assert!(matches!(slow.recv().await, Ok(PtyMessage::Output(data)) if data == "3"));
    }

    async fn collect_output(inbound: &mut PtyReceiver, needle: &str) -> String {
        let mut seen = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), inbound.recv()).await {
                Ok(Ok(PtyMessage::Output(data))) => {
                    seen.push_str(&data);
                    if seen.contains(needle) {
                        return seen;
                    }
                }
                Ok(Ok(PtyMessage::Closed(_))) | Ok(Err(broadcast::error::RecvError::Closed)) => {
                    break
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) | Err(_) => continue,
            }
        }
        seen
    }

    /// Waits until the shell has printed its startup prompt and gone idle.
    ///
    /// Interactive startup files can query the terminal and consume input sent
    /// before the prompt exists. A real person cannot press Enter before the
    /// terminal is visible; tests must honor that same boundary.
    async fn wait_until_ready(terminals: &Terminals, pty_id: &str, inbound: &mut PtyReceiver) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut output = String::new();
        let mut answered_cursor_queries = 0usize;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), inbound.recv()).await {
                Ok(Ok(PtyMessage::Output(data))) => {
                    output.push_str(&data);
                    // Windows ConPTY asks the terminal emulator where its
                    // cursor is before cmd.exe prints the first prompt. The
                    // real xterm.js client answers this DSR request; this raw
                    // PTY test must emulate the same minimum behavior.
                    let cursor_queries = output.matches("\u{1b}[6n").count();
                    while answered_cursor_queries < cursor_queries {
                        terminals.write(pty_id, "\u{1b}[1;1R").await.unwrap();
                        answered_cursor_queries += 1;
                    }
                    if shell_prompt_visible(&output, cfg!(windows)) {
                        return;
                    }
                }
                Ok(Ok(PtyMessage::Closed(_))) | Ok(Err(broadcast::error::RecvError::Closed)) => {
                    break
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) | Err(_) => continue,
            }
        }
        panic!("the shell never printed its startup prompt; output: {output:?}");
    }

    fn shell_prompt_visible(output: &str, windows: bool) -> bool {
        let unix_prompt = ["# ", "$ ", "% "]
            .iter()
            .any(|prompt| output.ends_with(prompt));
        // ConPTY appends OSC title and cursor-visibility controls after
        // cmd.exe's `C:\\...>` prompt, so the visible prompt is not the final
        // byte in the raw stream.
        unix_prompt || (windows && output.contains('>'))
    }

    #[test]
    fn a_conpty_prompt_remains_visible_before_trailing_terminal_controls() {
        let startup = concat!(
            "\u{1b}[6nMicrosoft Windows\r\n",
            "C:\\Users\\runner\\Temp>",
            "\u{1b}]0;Administrator: cmd.exe\u{7}\u{1b}[?25h"
        );
        assert!(shell_prompt_visible(startup, true));
        assert!(!shell_prompt_visible("\u{1b}[6n", true));
        assert!(!shell_prompt_visible(startup, false));
    }

    #[tokio::test]
    async fn a_terminal_echoes_what_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let terminals = Terminals::new();
        let (id, mut inbound) = terminals.open(dir.path(), 80, 24).await.unwrap();

        wait_until_ready(&terminals, &id, &mut inbound).await;
        terminals.write(&id, "echo genehub-marker\r").await.unwrap();
        let output = collect_output(&mut inbound, "genehub-marker").await;
        assert!(output.contains("genehub-marker"), "got: {output:?}");

        terminals.close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn a_closed_terminal_reports_it_and_stops_accepting_writes() {
        let dir = tempfile::tempdir().unwrap();
        let terminals = Terminals::new();
        let (id, mut inbound) = terminals.open(dir.path(), 80, 24).await.unwrap();
        wait_until_ready(&terminals, &id, &mut inbound).await;
        // xterm sends carriage return for Enter. A bare line feed is output
        // translation on a terminal, not the key that submits the command.
        terminals.write(&id, "exit\r").await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut closed = false;
        let mut output = String::new();
        while tokio::time::Instant::now() < deadline && !closed {
            match tokio::time::timeout(Duration::from_millis(500), inbound.recv()).await {
                Ok(Ok(PtyMessage::Closed(_))) => {
                    closed = true;
                }
                Ok(Ok(PtyMessage::Output(data))) => output.push_str(&data),
                Ok(Err(_)) | Err(_) => {}
            }
        }
        assert!(
            closed,
            "the shell exiting must be reported; output: {output:?}"
        );

        terminals.close(&id).await.unwrap();
        assert!(terminals.write(&id, "x").await.is_err());
    }

    #[tokio::test]
    async fn resizing_an_open_terminal_succeeds_and_an_unknown_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        let terminals = Terminals::new();
        let (id, _inbound) = terminals.open(dir.path(), 80, 24).await.unwrap();
        assert!(terminals.resize(&id, 120, 40).await.is_ok());
        assert!(terminals.resize("nope", 120, 40).await.is_err());
    }

    #[tokio::test]
    async fn terminal_dimensions_and_input_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let terminals = Terminals::new();
        assert!(terminals.open(dir.path(), 0, 24).await.is_err());
        assert!(terminals
            .open(dir.path(), 80, MAX_DIMENSION + 1)
            .await
            .is_err());

        let (id, _inbound) = terminals.open(dir.path(), 80, 24).await.unwrap();
        assert!(terminals
            .write(&id, &"x".repeat(MAX_INPUT_BYTES + 1))
            .await
            .is_err());
        terminals.close(&id).await.unwrap();
    }
}
