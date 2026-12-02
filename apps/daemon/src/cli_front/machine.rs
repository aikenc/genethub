//! CLI commands for outgoing machine pairings and discovery.

use genehub_proto::HubStatus;
use serde_json::{json, Value};

use super::generic::reject_args;
use super::machines::{self, PairedMachine};
use super::output::{self, CliFailure};
use super::rpc::{Pairing, Rpc};

/// Machines this installation can reach. Never routed: pairing and the local
/// credential store are properties of the machine the command runs on.
pub async fn machine(args: &[String]) -> i32 {
    let verb = args.first().map(String::as_str);
    let outcome = match verb {
        Some("list") => list(&args[1..]).await,
        Some("pair") => pair(&args[1..]).await,
        Some("forget") => forget(&args[1..]),
        Some("show") => show(&args[1..]).await,
        other => Err(unknown(other)),
    };
    outcome.map_or_else(output::fail, |value| {
        output::succeed(&format!("machine.{}", verb.unwrap_or_default()), value)
    })
}

fn unknown(given: Option<&str>) -> CliFailure {
    let expected = "list, pair, forget, show";
    CliFailure::invalid_args(match given {
        Some(word) => format!("`machine {word}` is not a command; expected one of {expected}"),
        None => format!("`machine` needs a subcommand; expected one of {expected}"),
    })
}

async fn list(args: &[String]) -> Result<Value, CliFailure> {
    match args {
        [flag] if flag == "--paired" => {
            let store = machines::file()?;
            Ok(list_json(&machines::load_file(&store)?, &store))
        }
        args if args.is_empty() || args == ["--reachable"] => {
            Ok(json!({"scope": "reachable", "complete": true, "machines": reachable().await?}))
        }
        _ => Err(CliFailure::invalid_args(
            "machine list accepts --paired or --reachable, not both",
        )),
    }
}

/// What `machine list` prints for the direct-pairing store.
///
/// This is the explicit `--paired` view, not the default machine directory.
fn list_json(machines: &[PairedMachine], store: &std::path::Path) -> Value {
    let mut value = json!({
        "scope": "paired",
        "complete": true,
        "machines": machines.iter().map(PairedMachine::public).collect::<Vec<_>>(),
        "store": store.display().to_string(),
    });
    if machines.is_empty() {
        value["hint"] = json!(
            "this store lists machines paired directly with this one; \
             `genet machine list` includes this machine and the current identity's Hub directory"
        );
    }
    value
}

/// Default discovery: self + direct credentials + this identity's Hub directory.
/// An unavailable Hub is an error, never a partial directory presented as complete.
async fn reachable() -> Result<Vec<Value>, CliFailure> {
    let direct: Vec<_> = machines::load()?
        .iter()
        .map(|machine| {
            let mut row = machine.public();
            row["online"] = Value::Null;
            row["source"] = json!("paired");
            row
        })
        .collect();
    let rpc = Rpc::connect()
        .await
        .map_err(|error| directory_error(super::query::connect_error(error), "daemon", &direct))?;
    let hello = rpc.hello();
    let (local_id, local_name) = (&hello.machine_id, &hello.machine_name);
    let known = || merge_directory(local_id, local_name, direct.clone(), []);
    let directory_failure = |source, error| directory_error(error, source, &known());
    let hub_status = super::hub::status(&rpc)
        .await
        .map_err(|error| directory_failure("hubStatus", error.into()))?;
    let hub_machines: Vec<genehub_proto::HubMachine> = match hub_status {
        HubStatus::Unpaired => Vec::new(),
        HubStatus::Paired { .. } => rpc
            .read_data("hub-machines", None)
            .await
            .map_err(|error| directory_failure("hub", error.into()))?,
        _ => {
            return Err(directory_failure(
                "hubStatus",
                CliFailure::business(
                    "machineDirectoryUnavailable",
                    "Hub pairing is not ready; retry after it settles",
                    None,
                ),
            ))
        }
    };
    let hub = hub_machines.into_iter().map(|m| {
        json!({
            "machineId": m.id, "deviceHandle": m.device_handle, "name": m.name, "online": m.online, "source": "hub"
        })
    });
    Ok(merge_directory(local_id, local_name, direct, hub))
}

fn directory_error(mut error: CliFailure, source: &str, known: &[Value]) -> CliFailure {
    error.details = Some(json!({
        "complete": false, "source": source, "machines": known,
        "upstream": {"code": error.code, "details": error.details},
        "hint": "use `genet machine list --paired` to inspect direct records without querying the Hub",
    }));
    error
}

fn merge_directory(
    local_id: &str,
    local_name: &str,
    direct: Vec<Value>,
    hub: impl IntoIterator<Item = Value>,
) -> Vec<Value> {
    let mut entries = std::collections::BTreeMap::from([(
        local_id.to_string(),
        json!({
            "machineId": local_id, "name": local_name, "online": true, "source": "local",
            "local": true, "sources": ["local"],
        }),
    )]);
    // Hub display names are current; direct credential names may predate a rename.
    for entry in direct.into_iter().chain(hub) {
        let id = entry
            .get("deviceHandle")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| entry["machineId"].as_str().expect("machine id"))
            .to_string();
        let local = id == local_id;
        let previous = entries
            .entry(id)
            .or_insert_with(|| json!({"local":false,"sources":[]}));
        let sources = previous["sources"].as_array_mut().expect("source list");
        if let Some(source) = entry
            .get("source")
            .filter(|source| !sources.contains(source))
        {
            sources.push(source.clone());
        }
        let Value::Object(fields) = entry else {
            unreachable!("machine entry");
        };
        previous
            .as_object_mut()
            .expect("machine entry")
            .extend(fields);
        if local {
            previous["online"] = json!(true);
        }
    }
    entries.into_values().collect()
}

async fn show(args: &[String]) -> Result<Value, CliFailure> {
    let id = args
        .first()
        .ok_or_else(|| CliFailure::invalid_args("machine show needs a machine id"))?;
    reject_args!(id.starts_with('-') || (args.len() != 1 && !(args.len() == 2 && args[1] == "--paired")) => "machine show needs <machineId> [--paired]");
    if args.len() == 2 {
        return machines::show_paired(id);
    }
    let rows = reachable().await?;
    if let Some(row) = rows.iter().find(|row| row["machineId"] == id.as_str() || row["deviceHandle"] == id.as_str()) {
        return Ok(row.clone());
    }
    crate::hub::unique_machine_handle(rows, id, |row| {
        row["deviceHandle"].as_str().or_else(|| row["machineId"].as_str()).unwrap_or("")
    })
    .map_err(|()| {
        CliFailure::business(
            "ambiguousMachine",
            "machine locator matches multiple directory entries",
            None,
        )
    })?
    .ok_or_else(|| CliFailure::target_not_found("machine", id))
}

fn forget(args: &[String]) -> Result<Value, CliFailure> {
    let id = args
        .first()
        .ok_or_else(|| CliFailure::invalid_args("machine forget needs a machine id"))?;
    let removed = machines::forget(id)?;
    // Only the peer can revoke the authorization.
    Ok(json!({
        "machineId": id,
        "forgotten": removed,
        "note": "this only drops the local credential; run `genet device revoke` \
                 on that machine to withdraw the authorization; Hub directory entries are unaffected",
    }))
}

async fn pair(args: &[String]) -> Result<Value, CliFailure> {
    #[derive(serde::Deserialize)]
    struct Arguments {
        code: String,
        endpoint: String,
        name: Option<String>,
    }
    let Arguments {
        code,
        endpoint,
        name,
    } = super::generic::command_arguments("machine.pair", args)?;
    let name = name.unwrap_or_else(default_device_name);
    let (invite_id, invite_secret) = code.split_once('.').ok_or_else(|| {
        CliFailure::invalid_args("that pairing code is not in the form the machine issues")
    })?;
    let pairing = Pairing::open(&endpoint, invite_id, invite_secret)
        .await
        .map_err(|error| {
            let endpoint = machines::endpoint_without_ticket(&endpoint);
            CliFailure::business(
                "pairingRefused",
                format!("{endpoint}: {error}"),
                Some(json!({"endpoint": endpoint})),
            )
        })?;

    let credential = pairing.claim(invite_id, &name).await.map_err(|error| {
        CliFailure::business(
            "pairingRefused",
            format!("the machine refused the claim: {error}"),
            None,
        )
    })?;

    let name_on_peer = if credential.machine_name.is_empty() {
        credential.machine_id.clone()
    } else {
        credential.machine_name
    };
    let machine = PairedMachine {
        machine_id: credential.machine_id,
        name: name_on_peer,
        fingerprint: credential.fingerprint,
        endpoint,
        device_id: credential.device_id,
        secret: credential.secret,
        paired_at: chrono::Utc::now().to_rfc3339(),
    };
    let public = machine.public();
    machines::remember(machine)?;
    Ok(json!({
        "machine": public,
        "deviceName": name,
        "storedIn": machines::file()?.display().to_string(),
    }))
}

/// Human-readable name shown in the peer’s authorized-device list.
fn default_device_name() -> String {
    let host = std::env::var("HOSTNAME")
        .ok()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "unknown host".into());
    format!("{host} (genet CLI)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reachable_directory_deduplicates_ids_but_preserves_name_collisions() {
        let rows = merge_directory(
            "self",
            "old",
            vec![json!({"machineId":"remote", "name":"stale", "source":"paired", "online":null})],
            vec![
                json!({"machineId":"self", "name":"genethub-server-beta", "source":"hub", "online":false}),
                json!({"machineId":"remote", "name":"genethub-server-beta", "source":"hub", "online":true}),
            ],
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter()
                .filter(|r| r["name"] == "genethub-server-beta")
                .count(),
            2
        );
        let local = rows.iter().find(|r| r["machineId"] == "self").unwrap();
        assert_eq!(local["local"], true);
        assert_eq!(local["online"], true);
        assert!(!rows.iter().any(|r| r.get("secret").is_some()));
    }

    #[test]
    fn local_and_direct_pairing_appear_together() {
        let direct =
            json!({"machineId": "m_paired", "name": "工作机", "source": "paired", "online": null});
        let rows = merge_directory("m_self", "这台电脑", vec![direct], vec![]);
        assert_eq!(rows.len(), 2);
        let local = rows.iter().find(|row| row["local"] == true).unwrap();
        assert_eq!(local["machineId"], "m_self");
        assert_eq!(local["online"], true);
        let paired = rows
            .iter()
            .find(|row| row["machineId"] == "m_paired")
            .unwrap();
        assert_eq!(paired["name"], "工作机");
        assert_eq!(paired["sources"], json!(["paired"]));
        assert!(paired["online"].is_null());
    }

    #[test]
    fn hub_handles_merge_direct_credentials_and_the_local_machine() {
        let direct = json!({"machineId": "m_paired", "name": "旧名称", "source": "paired"});
        let hub = vec![
            json!({"machineId": "mch_here", "deviceHandle": "m_self", "name": "本机", "source": "hub", "online": false}),
            json!({"machineId": "mch_far", "deviceHandle": "m_paired", "name": "工作机", "source": "hub", "online": false}),
        ];
        let rows = merge_directory("m_self", "本机", vec![direct], hub);
        assert_eq!(rows.len(), 2);
        let local = rows.iter().find(|row| row["local"] == true).unwrap();
        assert_eq!(local["deviceHandle"], "m_self");
        assert_eq!(local["sources"], json!(["local", "hub"]));
        assert_eq!(local["online"], true);
        let paired = rows
            .iter()
            .find(|row| row["deviceHandle"] == "m_paired")
            .unwrap();
        assert_eq!(paired["sources"], json!(["paired", "hub"]));
        assert_eq!(paired["name"], "工作机");
        assert_eq!(paired["online"], false);
    }

    #[test]
    fn unpaired_local_installation_still_has_a_local_target() {
        let rows = merge_directory("self", "genethub-server-beta", vec![], vec![]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["local"], true);
    }

    #[test]
    fn an_empty_direct_store_says_which_command_asks_the_hub() {
        let value = list_json(&[], std::path::Path::new("/home/a/.local/share/GeneHub/machines.json"));
        assert_eq!(value["machines"], json!([]));
        let hint = value["hint"].as_str().expect("no hint on an empty list");
        assert!(hint.contains("genet machine list"), "{hint}");
        assert!(hint.contains("paired directly"), "{hint}");
    }

    #[test]
    fn a_non_empty_direct_store_does_not_need_the_hint() {
        let machine = PairedMachine {
            machine_id: "mch_1".into(),
            name: "laptop".into(),
            fingerprint: "AA-BB".into(),
            endpoint: "wss://relay.example/forward/client".into(),
            device_id: "dev_1".into(),
            secret: "never printed".into(),
            paired_at: "2026-10-24T00:00:00Z".into(),
        };
        let value = list_json(&[machine], std::path::Path::new("/tmp/machines.json"));
        assert_eq!(value["machines"].as_array().unwrap().len(), 1);
        assert!(value.get("hint").is_none(), "{value}");
    }

    #[test]
    fn a_pairing_error_never_echoes_the_ticket_that_reached_the_machine() {
        let endpoint = "wss://relay.example/forward/client?ticket=SECRET";
        assert_eq!(
            machines::endpoint_without_ticket(endpoint),
            "wss://relay.example/forward/client?…"
        );
        assert!(!machines::endpoint_without_ticket(endpoint).contains("SECRET"));
    }

    #[test]
    fn a_device_names_itself_after_the_machine_a_person_would_recognise() {
        let name = default_device_name();
        assert!(name.contains("genet CLI"), "{name}");
        assert!(!name.is_empty());
    }
}
