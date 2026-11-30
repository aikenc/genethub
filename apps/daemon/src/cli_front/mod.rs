//! Verb implementations that used to live in the native `genet` binary.
//!
//! The native CLI now forwards argv here through loopback `POST /cli`.
//! See `docs/cli-thin-forwarder.md`.

mod converse;
mod desktop;
mod file;
pub(crate) use file::Registry as TransferRegistry;
mod generic;
mod hosted;
pub(crate) use hosted::Pool as HostedRoutes;
mod hub;
mod machine;
mod machines;
pub mod output;
mod place;
mod preview;
mod provider;
mod query;
mod rpc;
mod shell;
mod space;
pub mod target;
mod update;
pub(crate) use update::runtime as update_runtime;
mod project;

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::mpsc;

use crate::authz::Principal;
use crate::state::Shared;

// Frozen for scripts and agents, and shared with the native front door: a verb
// that runs here and a verb that stays on the CLI must not disagree about what
// exit 3 means (`genethub-cli.md` §3.2).
pub use genet_frontdoor::envelope::{EXIT_FAILED, EXIT_INVALID_ARGS, EXIT_OK, EXIT_UNREACHABLE};

tokio::task_local! {
    static CALLER: Caller;
    static COMMAND: (Invocation, mpsc::UnboundedSender<CliRecord>);
}

#[derive(Clone)]
struct Caller {
    state: Shared,
    principal: Principal,
}

pub struct Invocation {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub stdin: Vec<u8>,
}

#[derive(Debug)]
pub enum CliRecord {
    Stdout {
        line: String,
    },
    Frame {
        line: String,
        accepted: tokio::sync::oneshot::Sender<()>,
    },
    Stderr {
        text: String,
    },
    Exit {
        code: i32,
    },
}

/// Runs one CLI invocation against this daemon. Never calls `process::exit`.
///
/// Records are pushed on `sink` as the verb prints, so a long `agent run`
/// reaches the native CLI while it is still happening.
pub async fn invoke(
    state: Shared,
    principal: Principal,
    mut invocation: Invocation,
    sink: mpsc::UnboundedSender<CliRecord>,
) {
    // This is one ordered NDJSON stream. An earlier two-pump design waited
    // for task-local senders to be destroyed before emitting Exit; under the
    // Wasm host that made an Agent's CLI process hang after dispatch returned.
    let args = std::mem::take(&mut invocation.argv);
    let command = COMMAND.scope((invocation, sink.clone()), dispatch(args));
    let code = tokio::spawn(CALLER.scope(Caller { state, principal }, command))
        .await
        .unwrap_or(EXIT_FAILED);
    let _ = sink.send(CliRecord::Exit { code });
}

pub(crate) fn local_state() -> Result<Shared, String> {
    CALLER
        .try_with(|caller| Arc::clone(&caller.state))
        .map_err(|_| "cli front has no daemon state".to_string())
}

pub(crate) fn caller_cwd() -> PathBuf {
    COMMAND
        .try_with(|(invocation, _)| invocation.cwd.clone())
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub(crate) fn caller_stdin() -> Vec<u8> {
    COMMAND
        .try_with(|(invocation, _)| invocation.stdin.clone())
        .unwrap_or_default()
}

/// Runs `future` past the end of the invocation that started it, keeping the
/// daemon state and caller it needs to keep dialling other machines.
pub(crate) fn spawn_detached<F>(future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if let Ok(caller) = CALLER.try_with(Clone::clone) {
        tokio::spawn(CALLER.scope(caller, future));
    } else {
        tokio::spawn(future);
    }
}

pub(crate) fn caller_principal() -> Principal {
    CALLER
        .try_with(|caller| caller.principal.clone())
        .unwrap_or(Principal::LocalUser)
}

fn flow_output() -> Result<mpsc::UnboundedSender<CliRecord>, output::CliFailure> {
    COMMAND
        .try_with(|(_, sink)| sink.clone())
        .map_err(|_| output::CliFailure::daemon_unavailable("CLI output is closed"))
}

async fn write_flow(sink: &mpsc::UnboundedSender<CliRecord>, line: String) -> bool {
    confirm_flow(&mut queue_flow(sink, line)).await
}

fn queue_flow(
    sink: &mpsc::UnboundedSender<CliRecord>,
    line: String,
) -> Option<tokio::sync::oneshot::Receiver<()>> {
    let (accepted, read) = tokio::sync::oneshot::channel();
    sink.send(CliRecord::Frame { line, accepted })
        .is_ok()
        .then_some(read)
}

/// An interrupted wait keeps the outstanding acknowledgement in place.
async fn confirm_flow(receipt: &mut Option<tokio::sync::oneshot::Receiver<()>>) -> bool {
    let Some(waiting) = receipt.as_mut() else {
        return false;
    };
    let accepted = waiting.await.is_ok();
    *receipt = None;
    accepted
}

pub fn emit_stdout(line: impl AsRef<str>) {
    let line = line.as_ref();
    if COMMAND
        .try_with(|(_, sink)| {
            let _ = sink.send(CliRecord::Stdout {
                line: line.to_owned(),
            });
        })
        .is_err()
    {
        println!("{line}");
    }
}

pub fn emit_stderr(text: impl AsRef<str>) {
    let text = text.as_ref();
    if COMMAND
        .try_with(|(_, sink)| {
            let _ = sink.send(CliRecord::Stderr {
                text: text.to_owned(),
            });
        })
        .is_err()
    {
        eprint!("{text}");
        if !text.ends_with('\n') {
            eprintln!();
        }
    }
}

pub fn fail(code: &str, message: &str, exit: i32) -> i32 {
    emit_stderr(format!("error: {message}"));
    emit_stdout(output::generic_error_envelope(code, message).to_string());
    exit
}

pub fn ok(value: Value) -> i32 {
    emit_stdout(value.to_string());
    EXIT_OK
}

pub fn usage() -> i32 {
    emit_stderr(
        "usage: genet <command> … ; run `genet` with no arguments on the native CLI for the full list",
    );
    fail(
        "invalid_args",
        "no or unknown command; usage is on stderr",
        EXIT_INVALID_ARGS,
    )
}

async fn dispatch(args: Vec<String>) -> i32 {
    let command_help = !args.iter().any(|argument| argument == "--");
    let (selection, args) = match target::split(&args) {
        Ok(split) => split,
        Err(error) => return output::fail(error),
    };
    if command_help {
        if let Some(code) = query::help(&args) {
            return code;
        }
    }
    let head = args.first().map(String::as_str);
    let invocation = target::invocation(&args);
    let (explicit, words) = invocation.as_ref().map_or(
        (None, args.get(1..).unwrap_or_default()),
        |(name, words)| (Some(name.as_str()), *words),
    );
    // Bare hook and hook --workspace keep their legacy selector behavior.
    let name =
        explicit.or((head == Some("hook") && selection.machine.is_none()).then_some("hook.list"));
    let metadata = name.and_then(generic::command_metadata);
    if let Err(error) = target::enforce(&selection, explicit, metadata.as_ref()) {
        return output::fail(error);
    }
    if let Some((name, metadata)) = name.zip(metadata) {
        if name == "preview.feedback" && args.get(2).is_none_or(|verb| verb != "show") {
            return output::fail(output::CliFailure::invalid_args(metadata.synopsis));
        }
        if let Some(code) = generic::run_alias(name, words, &selection, metadata).await {
            return code;
        }
    }
    let message = match head {
        Some(verb @ ("sync" | "call" | "stream")) => {
            return Box::pin(generic::run(verb, &args[1..], &selection)).await;
        }
        Some(head @ ("session" | "agent")) if head == "agent" || args.len() > 1 => {
            return Box::pin(converse::dispatch(head, &args[1..], &selection)).await;
        }
        Some("workspace" | "file-access" | "access" | "session") => {
            return output::fail(query::unknown_arguments());
        }
        Some("preview") => return output::fail(preview::usage_error(
            args.get(1).map(String::as_str),
            selection.machine.is_some(),
        )),
        Some("provider") => "genet provider <list|configure|get|verify>",
        Some("shell") => return Box::pin(shell::shell(&args[1..], &selection)).await,
        Some("file") => return Box::pin(file::file(&args[1..], &selection)).await,
        Some("client") => "genet schema client.list",
        Some("speech") => "genet speech runtime <status|probe|register|unregister>",
        Some("space") if selection.machine.is_some() => {
            "space 命令只在当前根会话所在机器执行，不能使用 --machine"
        }
        Some("space") => {
            "usage: genet space open <dir>|inspect|children|component set|component remove|parent set|lifecycle set"
        }
        Some("process") => "genet process <list|kill|kill-all>",
        Some("hook") if selection.machine.is_some() => "hook 命令只在当前机器执行，不能使用 --machine",
        Some("hook") => {
            let Some(verb) = args.get(1) else { return usage() };
            return output::fail(output::CliFailure::invalid_args(format!(
                "`hook {verb}` is not a command; the only one is list. Hooks are files in .genethub/hooks/: write or delete the file. usage: {}",
                generic::command_synopsis("hook.list"),
            )));
        }
        Some("machine") => return Box::pin(machine::machine(&args[1..])).await,
        Some("device") => "genet device <list|invite|revoke>",
        Some("hub") => return Box::pin(hub::hub(&args[1..])).await,
        Some("desktop") => return Box::pin(desktop::desktop(&args[1..])).await,
        Some("update") => return Box::pin(update::update(&args[1..])).await,
        Some("status" | "daemon" | "agent-serve") => return fail(
            "invalid_args",
            "this verb stays on the native CLI and is not forwarded",
            EXIT_INVALID_ARGS,
        ),
        Some(head) if !head.starts_with('-') && args.len() > 1 => {
            return Box::pin(converse::dispatch(head, &args[1..], &selection)).await;
        }
        _ => return usage(),
    };
    output::fail(output::CliFailure::invalid_args(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn implicit_hook_and_preview_feedback_keep_their_usage_replies() {
        for (argv, message) in [
            (
                &["hook", "--machine", "m_remote"][..],
                "hook 命令只在当前机器执行，不能使用 --machine",
            ),
            (
                &["hook", "run"][..],
                "`hook run` is not a command; the only one is list. Hooks are files in .genethub/hooks/: write or delete the file. usage: genet hook list [--workspace <id>]",
            ),
            (
                &["preview", "feedback", "list", "--machine", "m_remote"][..],
                "genet preview feedback show <id> [--workspace <workspace-id>]",
            ),
        ] {
            let (sink, mut records) = mpsc::unbounded_channel();
            let argv: Vec<_> = argv.iter().map(|word| (*word).into()).collect();
            let command = Invocation { argv: vec![], cwd: PathBuf::new(), stdin: vec![] };
            let code = COMMAND.scope((command, sink), dispatch(argv)).await;
            assert_eq!(code, 2);
            assert!(matches!(records.recv().await, Some(CliRecord::Stderr { text }) if text == format!("error: {message}")));
            let expected = serde_json::json!({
                "type": "error",
                "schema": "genet.cli/v1",
                "error": { "code": "invalidArgs", "message": message, "retryable": false, "details": null },
            });
            assert!(matches!(records.recv().await, Some(CliRecord::Stdout { line }) if line == expected.to_string()));
            assert!(records.recv().await.is_none());
        }
    }
}
