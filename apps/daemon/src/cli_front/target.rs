//! The two global selectors: which machine runs a command, and in which
//! directory it runs.
//!
//! Both are parsed once, ahead of dispatch, because both are properties of the
//! call rather than of any single command (`genet-remote-execution.md` §5.1 and
//! §5.5). Neither is ever inferred. There is no remembered machine, no name
//! prefix matching, and `--cwd` never falls back to the caller's process
//! directory — an agent that typed a command in `/tmp` must not have it
//! mysteriously act on `/tmp`.

use super::{generic::CommandMetadata, output::CliFailure};

// Parsing `--machine` and `--cwd` is front-door work: it happens before any
// verb exists. The table below — which verbs a selector *means* something for —
// is business, and stays here with the verbs.
pub use genet_frontdoor::selectors::{split, Routing, Selection};

/// Command heads and the retired workflow name are reserved from Agent shorthand.
pub(super) fn reserved() -> &'static std::collections::BTreeSet<&'static str> {
    static HEADS: std::sync::OnceLock<std::collections::BTreeSet<&'static str>> =
        std::sync::OnceLock::new();
    HEADS.get_or_init(|| {
        super::generic::command_names()
            .iter()
            .map(|name| name.split_once('.').map_or(*name, |(head, _)| head))
            .chain(["workflow"])
            .collect()
    })
}

/// Resolve the routing name and the arguments following the recognized path.
///
/// A first token that is neither reserved nor a flag is an agent id, but only
/// when something follows it — `genet <agentId>` with nothing to say is a
/// mistake, not a conversation, and it keeps a plain typo reporting the usage
/// error instead of dialling the daemon.
pub(super) fn invocation(args: &[String]) -> Option<(String, &[String])> {
    let first = args.first()?.as_str();
    if first.starts_with('-') {
        return None;
    }
    let verb = args.get(1).map(String::as_str);
    if !reserved().contains(first) {
        return verb.map(|_| ("agent.run".into(), &args[1..]));
    }
    let (name, consumed) = match (first, verb) {
        ("space", Some(group @ ("component" | "parent" | "lifecycle"))) => {
            (format!("space.{group}.{}", args.get(2)?), 3)
        }
        ("speech", Some("runtime")) => (format!("speech.runtime.{}", args.get(2)?), 3),
        ("preview", Some("feedback")) => ("preview.feedback".into(), 3),
        ("process", None) => ("process.list".into(), 1),
        ("process", Some("kill-all")) => ("process.killAll".into(), 2),
        ("schema" | "context" | "capabilities" | "status" | "update", _) => (first.into(), 1),
        // Everything after `shell` is the command line, so the token following
        // it is not a verb. Reading it as one would make `genet shell ls` a
        // request to route a command called `shell.ls`, which exists nowhere.
        ("shell" | "sync" | "call" | "stream", _) => (first.into(), 1),
        (_, Some(verb)) if !verb.starts_with('-') => (format!("{first}.{verb}"), 2),
        _ => return None,
    };
    Some((name, args.get(consumed..).unwrap_or_default()))
}

#[cfg(test)]
pub(super) fn canonical(args: &[String]) -> Option<String> {
    invocation(args).map(|(name, _)| name)
}

/// The one place that decides what a selector means for a command it does not
/// apply to. Keeping it central is why the classification cannot drift into
/// scattered `if` statements.
pub(super) fn enforce(
    selection: &Selection,
    command: Option<&str>,
    metadata: Option<&CommandMetadata>,
) -> Result<(), CliFailure> {
    genet_frontdoor::selectors::enforce(
        selection,
        command,
        metadata.map_or(Routing::LocalOnly, |entry| entry.routing),
        metadata.is_some_and(|entry| entry.cwd),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enforce(selection: &Selection, command: Option<&str>) -> Result<(), CliFailure> {
        let metadata = command.and_then(super::super::generic::command_metadata);
        super::enforce(selection, command, metadata.as_ref())
    }

    fn words(input: &[&str]) -> Vec<String> {
        input.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn process_aliases_are_reserved_for_machine_processes() {
        for (args, name) in [
            (&["process"][..], "process.list"),
            (&["process", "list"][..], "process.list"),
            (&["process", "kill"][..], "process.kill"),
            (&["process", "kill-all"][..], "process.killAll"),
        ] {
            assert_eq!(canonical(&words(args)).as_deref(), Some(name));
        }
    }

    #[test]
    fn routing_and_alias_dispatch_share_the_consumed_path() {
        for (argv, name, tail) in [
            (&["context"][..], "context", &[][..]),
            (
                &["process", "kill-all", "--session", "s_1"],
                "process.killAll",
                &["--session", "s_1"],
            ),
            (
                &["space", "parent", "set", "--workspace", "w_1"],
                "space.parent.set",
                &["--workspace", "w_1"],
            ),
            (
                &["speech", "runtime", "register", "--command", "/some/file"],
                "speech.runtime.register",
                &["--command", "/some/file"],
            ),
            (
                &["preview", "feedback", "show", "feedback-id"],
                "preview.feedback",
                &["feedback-id"],
            ),
            (&["codex", "work"], "agent.run", &["work"]),
        ] {
            let argv = words(argv);
            let (actual, arguments) = invocation(&argv).unwrap();
            assert_eq!(actual, name);
            assert_eq!(arguments, words(tail));
        }
    }

    #[test]
    fn selectors_are_pulled_out_wherever_they_appear() {
        let (selection, rest) = split(&words(&[
            "session",
            "list",
            "--machine",
            "m_1",
            "--workspace",
            "w_1",
        ]))
        .unwrap();
        assert_eq!(selection.machine.as_deref(), Some("m_1"));
        assert_eq!(rest, words(&["session", "list", "--workspace", "w_1"]));

        let (inline, rest) =
            split(&words(&["context", "--machine=m_2", "--cwd=/srv/app"])).unwrap();
        assert_eq!(inline.machine.as_deref(), Some("m_2"));
        assert_eq!(inline.cwd.as_deref(), Some("/srv/app"));
        assert_eq!(rest, words(&["context"]));
    }

    #[test]
    fn a_double_dash_stops_flag_scanning_so_a_prompt_can_say_anything() {
        let (selection, rest) = split(&words(&[
            "codex",
            "--",
            "explain",
            "--machine",
            "in",
            "git",
        ]))
        .unwrap();
        assert_eq!(selection.machine, None);
        assert_eq!(rest, words(&["codex", "explain", "--machine", "in", "git"]));
    }

    #[test]
    fn malformed_selectors_fail_instead_of_being_guessed() {
        for args in [
            words(&["context", "--machine"]),
            words(&["context", "--machine", "--cwd"]),
            words(&["context", "--machine="]),
            words(&["context", "--machine", "m_1", "--machine", "m_2"]),
            words(&["context", "--cwd", ""]),
        ] {
            assert_eq!(split(&args).unwrap_err().code, "invalidArgs", "{args:?}");
        }
    }

    #[test]
    fn the_device_flag_points_at_the_machine_flag_rather_than_selecting_anything() {
        let error = split(&words(&["session", "list", "--device", "node-a"])).unwrap_err();
        assert_eq!(error.code, "invalidArgs");
        assert!(error.message.contains("--machine"));
        assert!(split(&words(&["session", "list", "--device=node-a"])).is_err());
    }

    #[test]
    fn canonical_names_cover_the_surface_and_treat_unreserved_heads_as_agents() {
        assert_eq!(canonical(&words(&["schema"])).as_deref(), Some("schema"));
        assert_eq!(
            canonical(&words(&["workspace", "list"])).as_deref(),
            Some("workspace.list")
        );
        assert_eq!(
            canonical(&words(&["daemon", "stop"])).as_deref(),
            Some("daemon.stop")
        );
        assert_eq!(
            canonical(&words(&["codex", "fix the build"])).as_deref(),
            Some("agent.run")
        );
        // A bare unknown token stays a usage error rather than becoming a call
        // to an agent nobody named.
        assert_eq!(canonical(&words(&["unknown-command"])), None);
        assert_eq!(canonical(&words(&["--version"])), None);
    }

    #[test]
    fn a_reserved_name_wins_over_an_agent_that_shares_it() {
        // Even with a prompt-shaped tail, `session` is the subcommand.
        assert_eq!(
            canonical(&words(&["session", "list"])).as_deref(),
            Some("session.list")
        );
        assert!(reserved().contains("shell"));
    }

    #[test]
    fn local_only_and_static_commands_refuse_a_machine_with_a_stable_code() {
        let selection = Selection {
            machine: Some("m_1".into()),
            cwd: None,
        };
        for command in ["daemon.stop", "update", "status"] {
            let error = enforce(&selection, Some(command)).unwrap_err();
            assert_eq!(error.code, "commandNotRoutable");
            assert_eq!(error.exit, crate::cli_front::EXIT_INVALID_ARGS);
            assert_eq!(error.details.unwrap()["command"], command);
        }
        let statically_answered = enforce(&selection, Some("schema")).unwrap_err();
        assert_eq!(statically_answered.code, "commandNotRoutable");
    }

    #[test]
    fn a_routable_command_accepts_a_machine_and_leaves_resolving_it_to_dispatch() {
        let selection = Selection {
            machine: Some("m_1".into()),
            cwd: None,
        };
        for command in ["session.list", "agent.run", "device.list", "context"] {
            assert!(
                enforce(&selection, Some(command)).is_ok(),
                "{command} refused a machine it can be routed to"
            );
        }
        // Pairing is about this installation's own credential store, so it has
        // no meaning aimed elsewhere — asking machine A to pair with machine B
        // would store the credential on the wrong one.
        assert_eq!(
            enforce(&selection, Some("machine.pair")).unwrap_err().code,
            "commandNotRoutable"
        );
    }

    #[test]
    fn cwd_is_refused_by_commands_that_do_not_run_anything() {
        let selection = Selection {
            machine: None,
            cwd: Some("/srv/app".into()),
        };
        assert_eq!(
            enforce(&selection, Some("workspace.list"))
                .unwrap_err()
                .code,
            "invalidArgs"
        );
        assert!(enforce(&selection, Some("agent.run")).is_ok());
    }
}
