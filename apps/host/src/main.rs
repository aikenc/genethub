//! Native shell for GeneHub Wasm v2.
//!
//! This binary is the OS entry. It must not grow Session / Agent / Hub /
//! workspace / provider types. `CHANNEL` is compile-time `dev`: no verify.

mod abi;
mod agent_env;
mod artifact;
mod artifact_cli;
mod bindings;
mod channel;
mod data_dir;
mod derived;
mod error;
mod file_lock;
mod fs_perms;
mod fs_watch;
mod guest_paths;
mod http_hooks;
mod image_cache;
mod image_preview;
mod isolation;
mod keys;
mod load;
mod process;
mod process_exit;
mod pty;
mod rtc;
mod scoped_fs;
mod store;
mod tls_server;
mod update;
mod version;
mod worker;

use std::env;
use std::path::PathBuf;

/// Let the shell installer know that a replacement Host may have opened its
/// data. Keep this receipt outside the data store it protects from downgrade.
fn note_installer_start() -> anyhow::Result<()> {
    let executable = env::current_exe()?;
    let Some(parent) = executable.parent() else {
        return Ok(());
    };
    let transaction = genet_frontdoor::managed_update::installer_transaction(parent);
    if transaction.join("activation-pending").try_exists()? {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(transaction.join("startup-observed"))?
            .sync_all()?;
    }
    Ok(())
}

fn main() {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("run") => {
            let (component, entry, guest_args) = parse_run(args).unwrap_or_else(|error| {
                eprintln!("{error}");
                std::process::exit(2);
            });
            if matches!(entry, load::Entry::Daemon) {
                forget_launching_session();
                if let Err(error) =
                    update::note_daemon_start().and_then(|()| note_installer_start())
                {
                    eprintln!("cannot record App startup before opening data: {error:#}");
                    std::process::exit(4);
                }
            }
            run_and_exit(&component, &guest_args, entry);
        }
        Some("component-update") => {
            let rest: Vec<String> = args.collect();
            match update::native_cli(&rest) {
                Ok(value) => println!("{value}"),
                Err(error) => {
                    eprintln!("{error:#}");
                    std::process::exit(1);
                }
            }
        }
        Some("thumbnail") => {
            if let Err(error) = image_preview::thumbnail_cli(args) {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        }
        Some(command @ ("pack" | "inspect")) => {
            let mut artifact_args = vec![command.to_string()];
            artifact_args.extend(args);
            if let Err(error) = artifact_cli::run(&artifact_args) {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        }
        Some("--version" | "-V") => println!("{}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

/// What an Agent session hands each of its own processes. A daemon is often
/// started or restarted from inside one, and everything this process inherits
/// reaches every terminal, remote command and script the daemon starts, which
/// would then speak for a session they are not part of, possibly on another
/// channel's daemon. The daemon sets them again for its own sessions' agents.
use genet_frontdoor::launch_env::SESSION_SCOPED;

/// What the platform itself knows about a launching shell: the endpoint a CLI
/// binds and the trace context it hands out. Which *Agent* set them, and which
/// other names that Agent exports, is declared by the Agent and read from the
/// materialised Agent tree (`agent_env`).
fn forgotten_names() -> Vec<String> {
    let mut names: Vec<String> = SESSION_SCOPED.iter().map(|name| name.to_string()).collect();
    for name in agent_env::forgotten() {
        if !names.iter().any(|seen| seen == &name) {
            names.push(name);
        }
    }
    names
}

/// Must run while this process still has one thread.
fn forget_launching_session() {
    for name in forgotten_names() {
        env::remove_var(name);
    }
    // The session's front door, too. Whatever this daemon starts should reach
    // this daemon's own CLI, as its launcher named it under the channel's
    // variable — on Stable that variable is this very name.
    match env::var(channel::ENV_CLI)
        .ok()
        .filter(|cli| !cli.is_empty())
    {
        Some(cli) => env::set_var("GENEHUB_CLI", cli),
        None => env::remove_var("GENEHUB_CLI"),
    }
}

fn run_and_exit(component: &std::path::Path, guest_args: &[String], entry: load::Entry) -> ! {
    let code = match load::run_component(component, guest_args, entry) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error:#}");
            if crate::abi::is_pairing_failure(&error) {
                crate::abi::EXIT_PAIRING
            } else {
                4
            }
        }
    };
    // Leave the moment the guest is done. Everything it held — the
    // listener, the single-instance lock — is already released, and a
    // client that just watched the lock drop will look for this pid
    // next. Dropping a Store and a tokio runtime first would keep the
    // process visible for a few hundred milliseconds after it has
    // stopped being the daemon, which on native is not a state that
    // exists: there the lock and the process end together.
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let _ = std::io::Write::flush(&mut std::io::stdout());
    std::process::exit(code);
}

const USAGE: &str = "usage: genehub-host-local run --component <path.wasm> [--entry daemon|agent] [-- <guest args>]\n       genehub-host-local thumbnail --input <image> --output <file> --max-edge <pixels>";

/// Anything after `--` belongs to the guest, which reads it as its own argv.
fn parse_run(
    mut args: impl Iterator<Item = String>,
) -> Result<(PathBuf, load::Entry, Vec<String>), String> {
    let path = match (args.next().as_deref(), args.next()) {
        (Some("--component"), Some(path)) => PathBuf::from(path),
        _ => return Err(USAGE.into()),
    };
    let mut entry = load::Entry::Daemon;
    let guest: Vec<String> = loop {
        match args.next().as_deref() {
            None => break Vec::new(),
            Some("--") => break args.collect(),
            Some("--entry") => {
                entry = match args.next().as_deref() {
                    Some("daemon") => load::Entry::Daemon,
                    Some("agent") => load::Entry::Agent,
                    other => {
                        return Err(format!(
                            "--entry wants daemon or agent, got {}\n{USAGE}",
                            other.unwrap_or("nothing")
                        ))
                    }
                };
            }
            Some(other) => return Err(format!("unexpected argument {other:?}\n{USAGE}")),
        }
    };
    Ok((path, entry, guest))
}

#[cfg(test)]
mod launching_session_tests {
    use super::*;

    #[test]
    fn a_launching_cbcs_endpoint_is_forgotten() {
        // The variable that made every CodeBuddy session of a daemon started
        // from a CodeBuddy session hang (fb_dsnk7EPzireY, fb_6z8pp5UaLaxg).
        let names = forgotten_names();
        assert!(names.contains(&"SERVER__PORT".to_string()));
        assert!(names.contains(&"SERVER__HOST".to_string()));
        assert!(names.contains(&"GENEHUB_SESSION_ID".to_string()));
    }

    #[test]
    fn settings_a_person_chose_are_kept() {
        let names = forgotten_names();
        for kept in [
            "CODEBUDDY_API_KEY",
            "CODEBUDDY_INTERNET_ENVIRONMENT",
            "CODEBUDDY_CONFIG_DIR",
            "ANTHROPIC_API_KEY",
            "CODEX_HOME",
            "HTTPS_PROXY",
            "PATH",
            "HOME",
        ] {
            assert!(
                !names.iter().any(|name| name == kept),
                "{kept} is configuration, not a launching session"
            );
        }
    }

    #[test]
    fn no_name_is_listed_twice() {
        let mut names = forgotten_names();
        let before = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), before);
    }

    /// What an Agent declares reaches the same list the shell scrubs, so a
    /// daemon started from inside a CodeBuddy session does not hand that
    /// session's identity to everything it starts afterwards.
    #[test]
    fn an_agents_declared_environment_is_forgotten() {
        let tree = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../daemon/builtin-agents/agents");
        let declared = agent_env::launching_env_in(&tree);
        assert!(
            declared
                .iter()
                .any(|name| name == "CODEBUDDY_SERVICE_PROXY_URL"),
            "the built-in CodeBuddy Agent declares its own session environment"
        );
        let names = agent_env::forgotten_in(&tree);
        for name in declared {
            assert!(
                names.contains(&name),
                "{name} is declared but not forgotten"
            );
        }
    }
}
