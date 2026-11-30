//! Terminal sessions.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use tokio::sync::{broadcast, Mutex};

const PTY_OUTPUT_QUEUE: usize = 128;
const MAX_TERMINALS: usize = 32;
const MAX_DIMENSION: u16 = 1000;
const MAX_INPUT_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub enum PtyMessage {
    Output(String),
    Closed(Option<i32>),
}

pub type PtyReceiver = broadcast::Receiver<PtyMessage>;

#[cfg(not(target_family = "wasm"))]
#[path = "pty_host.rs"]
mod host;

#[cfg(target_family = "wasm")]
use guest::Terminal;
#[cfg(not(target_family = "wasm"))]
use host::Terminal;

pub struct Terminals {
    sessions: Mutex<HashMap<String, Arc<Terminal>>>,
    #[cfg(not(target_family = "wasm"))]
    permits: Arc<tokio::sync::Semaphore>,
}

impl Terminals {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            #[cfg(not(target_family = "wasm"))]
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_TERMINALS)),
        })
    }

    pub async fn observe(&self, pty_id: &str) -> Result<PtyReceiver> {
        Ok(self.get(pty_id).await?.output.subscribe())
    }

    pub async fn write(&self, pty_id: &str, data: &str) -> Result<()> {
        anyhow::ensure!(data.len() <= MAX_INPUT_BYTES, "terminal input is too large");
        self.get(pty_id).await?.write(data.as_bytes()).await
    }

    pub async fn resize(&self, pty_id: &str, cols: u16, rows: u16) -> Result<()> {
        validate_dimensions(cols, rows)?;
        self.get(pty_id).await?.resize(cols, rows).await
    }

    /// Deliver hangup by dropping the master. Processes that ignore hangup
    /// retain their usual shell semantics.
    pub async fn close(&self, pty_id: &str) -> Result<()> {
        if let Some(terminal) = self.sessions.lock().await.remove(pty_id) {
            close_terminal(&terminal);
        }
        Ok(())
    }

    pub async fn close_all(&self) {
        for (_, terminal) in self.sessions.lock().await.drain() {
            close_terminal(&terminal);
        }
    }

    async fn get(&self, pty_id: &str) -> Result<Arc<Terminal>> {
        let mut sessions = self.sessions.lock().await;
        let missing = || anyhow!("no such terminal: {pty_id}");
        let terminal = sessions.get(pty_id).ok_or_else(missing)?;
        if terminal.is_closed() {
            sessions.remove(pty_id);
            return Err(missing());
        }
        Ok(terminal.clone())
    }
}

fn close_terminal(terminal: &Terminal) {
    #[cfg(not(target_family = "wasm"))]
    terminal.mark_closed();
    let _ = terminal.output.send(PtyMessage::Closed(None));
}

fn validate_dimensions(cols: u16, rows: u16) -> Result<()> {
    anyhow::ensure!(
        cols != 0 && rows != 0 && cols <= MAX_DIMENSION && rows <= MAX_DIMENSION,
        "terminal dimensions must be between 1 and {MAX_DIMENSION}"
    );
    Ok(())
}

/// The shell a terminal opens, for the OS *behind* this build.
///
/// Native builds pass `cfg!(windows)`; the component passes
/// `guest_paths::windows_host()`, because its own target is always wasm and
/// `cfg!(windows)` can never answer for the machine it runs on. Two callers
/// used to keep two copies of this table and the component's copy silently
/// lost its Windows row — sharing one is how both stay right.
///
/// On a Windows host every environment value reaches the component in guest
/// form (`/c/Windows/system32/cmd.exe`), which is also the form the pty
/// import accepts: `host_path_from_guest` translates `argv[0]` back on the
/// way out.
fn default_shell_for(windows_host: bool, env: impl Fn(&str) -> Option<String>) -> String {
    if windows_host {
        env("COMSPEC").unwrap_or_else(|| "powershell.exe".into())
    } else {
        env("SHELL").unwrap_or_else(|| "/bin/sh".into())
    }
}

/// The same terminals, with the fork/exec half moved out to the shell.
///
/// What changes here is only where the blocking lives. Native parks a thread
/// per terminal on a blocking read; the guest has no threads to park and could
/// not afford to park one anyway — a blocking import suspends the whole
/// instance — so the shell keeps the threads and this side polls on a timer
/// (v2 proposal §6.10).
#[cfg(target_family = "wasm")]
mod guest {
    use std::path::Path;
    use std::sync::Arc;

    use super::{
        broadcast, validate_dimensions, PtyMessage, PtyReceiver, Terminals, MAX_TERMINALS,
        PTY_OUTPUT_QUEUE,
    };
    use anyhow::{anyhow, Result};
    use genet_wasi::pty::Session;
    const CHUNK: u32 = 8192;
    /// How often an idle terminal is asked whether anything arrived. Fast
    /// enough that typing feels immediate, slow enough that thirty-two idle
    /// terminals are not a busy loop.
    const POLL: std::time::Duration = std::time::Duration::from_millis(10);

    pub(super) struct Terminal {
        session: Session,
        pub(super) output: broadcast::Sender<PtyMessage>,
    }

    impl Terminals {
        pub async fn open(
            self: &Arc<Self>,
            cwd: &Path,
            cols: u16,
            rows: u16,
        ) -> Result<(String, PtyReceiver)> {
            validate_dimensions(cols, rows)?;
            let mut sessions = self.sessions.lock().await;
            if sessions.len() >= MAX_TERMINALS {
                return Err(anyhow!("too many terminals are already open"));
            }

            let argv = vec![default_shell()];
            let session = Session::open(
                &argv,
                &cwd.to_string_lossy(),
                // Without this many tools emit escape sequences xterm.js
                // cannot render.
                &[("TERM".to_owned(), "xterm-256color".to_owned())],
                cols,
                rows,
            )?;
            let id = format!("pty_{}", uuid::Uuid::new_v4().simple());
            let (output, receiver) = broadcast::channel(PTY_OUTPUT_QUEUE);
            let terminal = Arc::new(Terminal {
                session,
                output: output.clone(),
            });
            sessions.insert(id.clone(), terminal.clone());
            drop(sessions);

            let reader_id = id.clone();
            let owner = Arc::downgrade(self);
            // Weak on purpose: closing a terminal is removing it from the map,
            // and that only hangs the session up if nothing else is still
            // holding it. A reader with a strong claim would keep the master
            // open and the shell would never see the hangup.
            let reader = Arc::downgrade(&terminal);
            drop(terminal);
            tokio::spawn(async move {
                let mut budget = crate::blocking::WorkBudget::new();
                let exit_code = loop {
                    budget.checkpoint().await;
                    let Some(terminal) = reader.upgrade() else {
                        return;
                    };
                    match terminal.session.read(CHUNK) {
                        Err(_) | Ok(None) => break terminal.session.exit_code(),
                        Ok(Some(chunk)) if chunk.is_empty() => {
                            drop(terminal);
                            tokio::time::sleep(POLL).await;
                        }
                        Ok(Some(chunk)) => {
                            let data = String::from_utf8_lossy(&chunk).into_owned();
                            drop(terminal);
                            let _ = output.send(PtyMessage::Output(data));
                        }
                    }
                };
                if let Some(owner) = owner.upgrade() {
                    owner.sessions.lock().await.remove(&reader_id);
                }
                let _ = output.send(PtyMessage::Closed(exit_code));
            });

            Ok((id, receiver))
        }
    }

    impl Terminal {
        pub(super) fn is_closed(&self) -> bool {
            self.session.exit_code().is_some()
        }

        pub(super) async fn write(&self, mut rest: &[u8]) -> Result<()> {
            while !rest.is_empty() {
                let written = self.session.write(rest)?;
                if written == 0 {
                    tokio::time::sleep(POLL).await;
                    continue;
                }
                rest = &rest[written..];
            }
            Ok(())
        }

        pub(super) async fn resize(&self, cols: u16, rows: u16) -> Result<()> {
            self.session.resize(cols, rows)?;
            Ok(())
        }
    }

    fn default_shell() -> String {
        super::default_shell_for(crate::guest_paths::windows_host(), |key| {
            std::env::var(key).ok()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::default_shell_for;

    fn env_with<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn a_windows_host_prefers_comspec() {
        // The component sees COMSPEC in guest form; translating it back is
        // the pty import's job, not this table's.
        assert_eq!(
            default_shell_for(
                true,
                env_with(&[("COMSPEC", "/c/Windows/system32/cmd.exe")])
            ),
            "/c/Windows/system32/cmd.exe"
        );
    }

    #[test]
    fn a_windows_host_without_comspec_falls_back_to_powershell() {
        assert_eq!(default_shell_for(true, env_with(&[])), "powershell.exe");
    }

    #[test]
    fn a_unix_host_prefers_shell() {
        assert_eq!(
            default_shell_for(false, env_with(&[("SHELL", "/bin/zsh")])),
            "/bin/zsh"
        );
    }

    #[test]
    fn a_unix_host_without_shell_falls_back_to_sh() {
        assert_eq!(default_shell_for(false, env_with(&[])), "/bin/sh");
    }
}
