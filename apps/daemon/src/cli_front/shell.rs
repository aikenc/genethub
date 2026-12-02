//! Run a command through the selected daemon and preserve separate stdout/stderr records.
//! The command status appears in shell.exit; the CLI exit reports delivery.

use std::collections::{BTreeMap, VecDeque};

use genehub_proto::{ShellFrame, ShellRunRequest};
use serde_json::json;

use super::output::{self, CliFailure};
use super::query;
use super::rpc::Rpc;
use super::target::Selection;
use super::{EXIT_FAILED, EXIT_OK};

/// Default retained output budget, split between the beginning and the end.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

pub async fn shell(args: &[String], selection: &Selection) -> i32 {
    let result = async {
        let request = parse(args)?;
        let rpc = query::connect_selected(selection).await?;
        run(&rpc, request, selection).await
    };
    result.await.unwrap_or_else(output::fail)
}

/// Both parsing stages share the same options. Only the environment changes
/// from ordered flags to a map, preserving last-value-wins behavior.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Options<E> {
    workspace_id: Option<String>,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    env: E,
    #[serde(rename = "timeout")]
    timeout_seconds: Option<u64>,
    /// Zero means all of it.
    #[serde(rename = "maxOutput", default = "default_output_bytes")]
    max_output_bytes: usize,
}

type Ask = Options<BTreeMap<String, String>>;

fn default_output_bytes() -> usize {
    DEFAULT_MAX_OUTPUT_BYTES
}

fn parse(args: &[String]) -> Result<Ask, CliFailure> {
    let options: Options<Vec<String>> = super::generic::command_arguments("shell", args)?;
    super::generic::validate([
        (
            options.argv.is_empty(),
            "nothing to run; genet shell -- <command> [args...]",
        ),
        (
            options.timeout_seconds == Some(0),
            "--timeout takes a whole number of seconds greater than zero",
        ),
    ])?;
    let env = options
        .env
        .into_iter()
        .map(|item| {
            item.split_once('=')
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .ok_or_else(|| CliFailure::invalid_args("--env takes NAME=VALUE"))
        })
        .collect::<Result<_, _>>()?;
    Ok(Options {
        env,
        workspace_id: options.workspace_id,
        argv: options.argv,
        timeout_seconds: options.timeout_seconds,
        max_output_bytes: options.max_output_bytes,
    })
}

async fn run(rpc: &Rpc, ask: Ask, selection: &Selection) -> Result<i32, CliFailure> {
    let here = selection.machine.is_none();
    let located =
        super::place::locate(rpc, ask.workspace_id, selection.cwd.as_deref(), here).await?;
    let (workspace_id, cwd) = match located {
        super::place::Located::In(workspace_id, cwd) => (workspace_id, cwd),
        super::place::Located::Uncovered(path) => {
            return Err(super::place::uncovered(
                &path,
                "a command runs inside a workspace, so open it there first or pass --workspace <id>",
            ));
        }
    };

    let stdin = super::caller_stdin();
    if let Some(message) = genet_frontdoor::stdin_limit_error(stdin.len()) {
        return Err(CliFailure::invalid_args(message));
    }
    let request = ShellRunRequest {
        workspace_id,
        argv: ask.argv,
        cwd,
        env: ask.env,
        timeout_ms: ask.timeout_seconds.map(|seconds| seconds * 1_000),
    };
    let sink = super::flow_output()?;
    let reply = |kind, data| super::write_flow(&sink, output::envelope(kind, data).to_string());
    let (_, stream) = rpc
        .open_exchange("shell.run", json!(&request), stdin)
        .await?;
    let mut running = super::rpc::JsonFrames::new(stream);

    reply(
        "shell.started",
        json!({
            "argv": request.argv,
            "workspace": request.workspace_id,
            "cwd": request.cwd,
        }),
    )
    .await;

    let mut output = Budget::of(ask.max_output_bytes);
    let exit = loop {
        let record = match running.next::<ShellFrame>().await {
            Ok(Some(ShellFrame::Stdout { data })) => output.take("stdout", data),
            Ok(Some(ShellFrame::Stderr { data })) => output.take("stderr", data),
            Ok(Some(ShellFrame::Exit {
                code,
                signal,
                timed_out,
            })) => {
                break Some(json!({"exitCode": code, "signal": signal, "timedOut": timed_out}));
            }
            _ => break None,
        };
        if let Some(record) = record {
            super::write_flow(&sink, record.into_line()).await;
        }
    };
    for record in output.held_back() {
        super::write_flow(&sink, record.into_line()).await;
    }
    if let Some(exit) = exit {
        reply("shell.exit", exit).await;
        return Ok(EXIT_OK);
    }
    // The stream ended without the machine saying how the command finished, so
    // it may well still be running over there. Saying "it failed" would be a
    // guess, and saying nothing would be worse.
    Err(CliFailure {
        code: "commandInterrupted",
        message: "the connection ended before the command reported an exit status; it may still \
                  be running on that machine"
            .into(),
        retryable: false,
        details: Some(json!({"argv": request.argv})),
        exit: EXIT_FAILED,
    })
}

/// Print the head immediately and retain whole chunks from the tail.
struct Budget {
    head_remaining: usize,
    tail_limit: usize,
    tail: VecDeque<(&'static str, String)>,
    tail_bytes: usize,
    dropped_bytes: usize,
    unlimited: bool,
}

impl Budget {
    fn of(bytes: usize) -> Self {
        Budget {
            head_remaining: bytes / 2,
            tail_limit: bytes - bytes / 2,
            tail: VecDeque::new(),
            tail_bytes: 0,
            dropped_bytes: 0,
            unlimited: bytes == 0,
        }
    }

    fn take(&mut self, stream: &'static str, data: String) -> Option<Held> {
        if self.unlimited || self.head_remaining > 0 {
            self.head_remaining = self.head_remaining.saturating_sub(data.len());
            return Some(Held::Output(stream, data));
        }
        self.tail_bytes += data.len();
        self.tail.push_back((stream, data));
        while self.tail_bytes > self.tail_limit {
            let Some((_, dropped)) = self.tail.pop_front() else {
                break;
            };
            self.tail_bytes -= dropped.len();
            self.dropped_bytes += dropped.len();
        }
        None
    }

    fn held_back(&mut self) -> impl Iterator<Item = Held> + '_ {
        let dropped = std::mem::take(&mut self.dropped_bytes);
        self.tail_bytes = 0;
        (dropped > 0)
            .then_some(Held::Truncated(dropped))
            .into_iter()
            .chain(
                self.tail
                    .drain(..)
                    .map(|(stream, data)| Held::Output(stream, data)),
            )
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Held {
    Truncated(usize),
    Output(&'static str, String),
}

impl Held {
    fn into_line(self) -> String {
        let (kind, data) = match self {
            Self::Truncated(dropped) => (
                "shell.truncated",
                json!({
                    "droppedBytes": dropped,
                    "reason": "the command produced more output than --max-output \
                               allows; the beginning and the end are kept",
                }),
            ),
            Self::Output(stream, data) => ("shell.output", json!({"stream": stream, "data": data})),
        };
        output::envelope(kind, data).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(input: &[&str]) -> Vec<String> {
        input.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn the_command_keeps_its_own_flags() {
        // `target::split` has already removed `--machine`, `--cwd` and the
        // `--`; what arrives here is the command and nothing else.
        let ask = parse(&words(&["cargo", "test", "--release", "--", "-q"])).unwrap();
        assert_eq!(ask.argv, words(&["cargo", "test", "--release", "--", "-q"]));
        assert_eq!(ask.workspace_id, None);
    }

    #[test]
    fn a_workspace_can_be_named_ahead_of_the_command() {
        for args in [
            words(&["--workspace", "w_1", "ls"]),
            words(&["--workspace=w_1", "ls"]),
        ] {
            let ask = parse(&args).unwrap();
            assert_eq!(ask.workspace_id.as_deref(), Some("w_1"));
            assert_eq!(ask.argv, words(&["ls"]));
        }
    }

    #[test]
    fn an_option_after_the_command_belongs_to_the_command() {
        // Otherwise `genet shell -- git log --workspace` would quietly become a
        // different request than the one that was typed.
        let ask = parse(&words(&["git", "log", "--workspace", "w_1"])).unwrap();
        assert_eq!(ask.workspace_id, None);
        assert_eq!(ask.argv, words(&["git", "log", "--workspace", "w_1"]));
    }

    #[test]
    fn the_first_unrecognized_option_begins_the_child_argv() {
        let args = words(&["--workspace=w_1", "--child=arg", "--timeout", "9"]);
        let ask = parse(&args).unwrap();
        assert_eq!(ask.workspace_id.as_deref(), Some("w_1"));
        assert_eq!(ask.timeout_seconds, None);
        assert_eq!(ask.argv, args[1..]);
    }

    #[test]
    fn the_options_before_the_command_are_read_and_the_command_is_not() {
        let ask = parse(&words(&[
            "--env",
            "CI=1",
            "--env=NO_COLOR=1",
            "--timeout",
            "30",
            "--max-output",
            "4096",
            "cargo",
            "test",
            "--timeout",
            "9",
        ]))
        .unwrap();
        assert_eq!(ask.env.get("CI").map(String::as_str), Some("1"));
        assert_eq!(ask.env.get("NO_COLOR").map(String::as_str), Some("1"));
        assert_eq!(ask.timeout_seconds, Some(30));
        assert_eq!(ask.max_output_bytes, 4096);
        // The command's own `--timeout` is the command's business.
        assert_eq!(ask.argv, words(&["cargo", "test", "--timeout", "9"]));
    }

    #[test]
    fn an_option_that_cannot_mean_what_it_says_is_refused() {
        // Each of these would otherwise become a silently different request:
        // a timeout of zero that never fires, an environment entry with no
        // value, an output limit that is not a number.
        for args in [
            words(&["--timeout", "0", "ls"]),
            words(&["--timeout", "soon", "ls"]),
            words(&["--env", "CI", "ls"]),
            words(&["--env", "=1", "ls"]),
            words(&["--max-output", "lots", "ls"]),
        ] {
            assert_eq!(
                parse(&args).unwrap_err().code,
                "invalidArgs",
                "{args:?} was accepted"
            );
        }
    }

    #[test]
    fn output_past_the_limit_loses_its_middle_and_keeps_its_end() {
        // A failing build says what was run at the beginning and what went
        // wrong at the end; everything between them is progress bars. Keeping
        // the first N bytes alone would throw away the error message, which is
        // the one part anybody wanted.
        // Twenty bytes of head and twenty of tail, in chunks of ten: the first
        // two go out as they arrive, and from then on only the most recent two
        // are still being held.
        let mut budget = Budget::of(40);
        for text in ["the-first!", "the-second"] {
            assert_eq!(
                budget.take("stdout", text.into()),
                Some(Held::Output("stdout", text.into()))
            );
        }
        assert!(budget.take("stdout", "filler-one".into()).is_none());
        assert!(budget.take("stdout", "filler-two".into()).is_none());
        assert!(budget.take("stderr", "the-error!".into()).is_none());

        assert_eq!(
            budget.held_back().collect::<Vec<_>>(),
            vec![
                Held::Truncated(10),
                Held::Output("stdout", "filler-two".into()),
                Held::Output("stderr", "the-error!".into()),
            ],
            "the end of the output was not the part that was kept"
        );
    }

    #[test]
    fn output_within_the_limit_is_not_held_back_or_reordered() {
        let mut budget = Budget::of(DEFAULT_MAX_OUTPUT_BYTES);
        assert_eq!(
            budget.take("stdout", "all of it".into()),
            Some(Held::Output("stdout", "all of it".into()))
        );
        assert!(
            budget.held_back().next().is_none(),
            "output that fitted was delayed to the end anyway"
        );
    }

    #[test]
    fn a_limit_of_zero_means_all_of_it() {
        let mut budget = Budget::of(0);
        for _ in 0..100 {
            assert!(budget.take("stdout", "x".repeat(1000)).is_some());
        }
        assert!(
            budget.held_back().next().is_none(),
            "output was dropped despite the limit being off"
        );
    }

    #[test]
    fn nothing_to_run_is_a_usage_error_rather_than_an_empty_success() {
        for args in [words(&[]), words(&["--workspace", "w_1"])] {
            let error = parse(&args).unwrap_err();
            assert_eq!(error.code, "invalidArgs");
            assert_eq!(error.exit, crate::cli_front::EXIT_INVALID_ARGS);
        }
        assert_eq!(
            parse(&words(&["--workspace"])).unwrap_err().code,
            "invalidArgs"
        );
    }
}
