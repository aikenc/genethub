//! OS access probes and setup actions for the local daemon.
//! Setup always probes again before reporting a grant.
use crate::dataplane::file_table::FileTableAdapter;
use crate::os_process::Command;
use crate::state::Shared;
use anyhow::{anyhow, Result};
use genehub_proto::{
    AccessAction, AccessItem, AccessOutcome, AccessOutcomeKind, AccessReport, AccessRequestArgs,
    AccessSetupResult, AccessState, ProtocolError,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

const IDENTITY_SCRIPT: &str = include_str!("access/macos_identity.py");
const QUICK: Duration = Duration::from_secs(20);
/// A system dialog nobody answers must not hold the daemon: the earlier
/// removable-volume incident blocked `open()` for good behind an unseen prompt.
const DIALOG: Duration = Duration::from_secs(60);
const SETTLE: Duration = Duration::from_secs(130);
const MOST_OUTPUT: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Platform {
    Mac,
    Windows,
    Wsl,
    Linux,
}

impl Platform {
    fn name(self) -> &'static str {
        match self {
            Platform::Mac => "macos",
            Platform::Windows => "windows",
            Platform::Wsl => "wsl",
            Platform::Linux => "linux",
        }
    }
}

pub struct Out {
    pub code: Option<i32>,
    pub text: String,
    pub timed_out: bool,
}

impl Out {
    fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }
}

async fn bounded(mut input: impl AsyncRead + Unpin) -> String {
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    while let Ok(count) = input.read(&mut buffer).await {
        if count == 0 || data.len() + count > MOST_OUTPUT {
            break;
        }
        data.extend_from_slice(&buffer[..count]);
    }
    String::from_utf8_lossy(&data).into_owned()
}

/// stdout and stderr together, and never longer than `limit`: the child is
/// killed when the timeout elapses, so a pending dialog cannot hang us.
pub async fn run(program: &str, args: &[&str], limit: Duration) -> Out {
    let spawned = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let failed = |text| Out {
        code: None,
        text,
        timed_out: false,
    };
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => return failed(format!("{program}: {error}")),
    };
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return failed("no output pipes".into());
    };
    let finished = tokio::time::timeout(limit, async {
        let (out, err, status) = tokio::join!(bounded(stdout), bounded(stderr), child.wait());
        (out, err, status)
    })
    .await;
    let Ok((out, err, status)) = finished else {
        return Out {
            timed_out: true,
            ..failed(String::new())
        };
    };
    Out {
        code: status.ok().and_then(|status| status.code()),
        ..failed(format!("{out}{err}"))
    }
}

pub async fn platform() -> Platform {
    static PLATFORM: tokio::sync::OnceCell<Platform> = tokio::sync::OnceCell::const_new();
    *PLATFORM
        .get_or_init(|| async {
            if crate::guest_paths::windows_host() || cfg!(windows) {
                return Platform::Windows;
            }
            let kernel = run("/usr/bin/uname", &["-s"], QUICK).await;
            let kernel = if kernel.ok() {
                kernel.text
            } else {
                run("uname", &["-s"], QUICK).await.text
            };
            if kernel.trim() == "Darwin" {
                return Platform::Mac;
            }
            // Through a command: the guest only sees what the host preopened.
            let version = shell("cat /proc/version").await;
            if version.text.to_ascii_lowercase().contains("microsoft") {
                Platform::Wsl
            } else {
                Platform::Linux
            }
        })
        .await
}

// ---- persisted facts --------------------------------------------------------

/// Small, rebuildable record: what the system will not tell us afterwards.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Record {
    /// The requirement each program had when we last looked, to notice an
    /// identity change that silently invalidates earlier grants.
    requirements: BTreeMap<String, String>,
    /// Results of per-folder requests; macOS gives no silent way to read them.
    results: BTreeMap<String, String>,
    /// Set when programs were re-signed; cleared by the next daemon start.
    signed_before_boot: Option<String>,
}

fn boot() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| chrono::Utc::now().to_rfc3339())
}

fn record_path(state: &Shared) -> PathBuf {
    state.paths.root.join("access").join("state.json")
}

fn load(state: &Shared) -> Record {
    FileTableAdapter(&record_path(state))
        .read()
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn update_record(state: &Shared, edit: impl FnOnce(&mut Record)) {
    let path = record_path(state);
    if let Err(error) = FileTableAdapter(&path).try_merge(
        &path.with_extension("lock"),
        |prior: Result<Option<Record>>| {
            let mut record = prior?.unwrap_or_default();
            edit(&mut record);
            Ok(record)
        },
        |_, commit| commit(),
    ) {
        tracing::warn!(%error, "could not record the system access observation");
    }
}

// ---- macOS -----------------------------------------------------------------

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

async fn shell(script: &str) -> Out {
    run("/bin/sh", &["-c", script], QUICK).await
}

async fn mac_locked() -> bool {
    let out =
        shell("/usr/sbin/ioreg -n Root -d1 -a | /usr/bin/grep -A1 CGSSessionScreenIsLocked").await;
    out.text.contains("<true/>")
}

/// The programs macOS attributes this daemon's file and network access to: the
/// command-line front door (the launchd job's program, which stays the
/// *responsible process* even after it execs the host) and the host itself.
async fn mac_programs() -> Vec<String> {
    let mut found = Vec::new();
    let cli = std::env::var("GENEHUB_CLI").ok();
    if let Some(dir) = cli.as_deref().and_then(|cli| Path::new(cli).parent()) {
        let listing = run("/bin/ls", &["-1", &dir.to_string_lossy()], QUICK).await;
        found.extend(
            listing
                .text
                .lines()
                .map(str::trim)
                .filter(|name| {
                    (name.starts_with("genet") || name.starts_with("genehub-host"))
                        && !name.ends_with(".wasm")
                        && !name.contains(".sign-")
                })
                .map(|name| dir.join(name).to_string_lossy().into_owned()),
        );
    }
    let capture = capture_executable(&capture_app());
    if run("/bin/test", &["-f", &capture], QUICK).await.ok() {
        found.push(capture);
    }
    found
}

fn script_path(state: &Shared) -> Result<PathBuf> {
    let path = state.paths.root.join("access").join("macos_identity.py");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::read_to_string(&path).ok().as_deref() != Some(IDENTITY_SCRIPT) {
        std::fs::write(&path, IDENTITY_SCRIPT)?;
    }
    Ok(crate::guest_paths::host_path(&path))
}

async fn mac_identity(
    state: &Shared,
    operation: &str,
    programs: &[String],
    limit: Duration,
) -> Result<(Option<i32>, serde_json::Value)> {
    let script = script_path(state)?;
    let script = script.to_string_lossy();
    let all: Vec<_> = [script.as_ref(), operation]
        .into_iter()
        .chain(programs.iter().map(String::as_str))
        .collect();
    let out = run("/usr/bin/python3", &all, limit).await;
    anyhow::ensure!(!out.timed_out, "the signing helper did not finish in time");
    let value = out
        .text
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .ok_or_else(|| {
            anyhow!(
                "the signing helper printed nothing usable: {}",
                out.text.trim()
            )
        })?;
    Ok((out.code, value))
}

fn native_programs(status: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    status["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|file| file["macho"] == true)
}

struct Observation(AccessState, String);

impl Observation {
    fn granted(detail: impl Into<String>) -> Self {
        Self(AccessState::Granted, detail.into())
    }

    fn denied(detail: impl Into<String>) -> Self {
        Self(AccessState::Denied, detail.into())
    }

    fn unknown(detail: impl Into<String>) -> Self {
        Self(AccessState::Unknown, detail.into())
    }

    fn recheck(detail: &str) -> Self {
        Self(AccessState::NeedsRecheck, detail.into())
    }

    fn observed(granted: bool, yes: &str, no: &str) -> Self {
        Self(grant_state(granted), if granted { yes } else { no }.into())
    }
}

// One flat constructor for the fixed description of a permission row; every argument is a distinct
// field of the row and a builder would only restate them.
#[allow(clippy::too_many_arguments)]
fn item(
    id: &str,
    group: &str,
    label: &str,
    purpose: &str,
    Observation(state, detail): Observation,
    action: AccessAction,
    recommended: bool,
) -> AccessItem {
    AccessItem {
        id: id.into(),
        group: group.into(),
        label: label.into(),
        purpose: purpose.into(),
        state,
        detail: Some(detail),
        holders: Vec::new(),
        action,
        recommended,
        command: None,
    }
}

async fn mac_items(state: &Shared) -> Vec<AccessItem> {
    let record = load(state);
    let programs = mac_programs().await;
    let mut items = Vec::new();

    // 1. Stable code identity: what lets every later grant survive an update.
    let mut identity_item = item(
        "mac.code-identity",
        "identity",
        "稳定的程序身份",
        "更新后保留已授予的权限；否则系统把新版本当成另一个程序，要重新授权。",
        Observation::unknown("没有找到 GeneHub 的原生程序"),
        AccessAction::Fix,
        true,
    );
    let mut quarantined = Vec::new();
    let mut native = Vec::new();
    if !programs.is_empty() {
        match mac_identity(state, "status", &programs, QUICK).await {
            Ok((_, status)) => {
                let mut requirements = BTreeMap::new();
                let mut unstable = 0;
                for file in native_programs(&status) {
                    let path = file["path"].as_str();
                    native.extend(path.map(str::to_owned));
                    if file["quarantined"] == true {
                        quarantined.extend(path.map(str::to_owned));
                    }
                    if file["stable"] != true {
                        unstable += usize::from(path.is_some());
                    } else if let (Some(path), Some(requirement)) =
                        (path, file["requirement"].as_str())
                    {
                        requirements.insert(path.to_owned(), requirement.to_owned());
                    }
                }
                let changed = requirements.iter().any(|(path, value)| {
                    record
                        .requirements
                        .get(path)
                        .is_some_and(|before| before != value)
                });
                if requirements
                    .iter()
                    .any(|(path, value)| record.requirements.get(path) != Some(value))
                {
                    update_record(state, |record| record.requirements.extend(requirements));
                }
                let Observation(status, detail) = if native_programs(&status).next().is_none() {
                    Observation::unknown("没有找到 GeneHub 的原生程序")
                } else if unstable > 0 {
                    Observation::denied(format!("{unstable} 个程序用临时签名，每次更新都会被系统当成新程序。点“申请”会用本机生成的证书签名（不需要 Apple ID）。"))
                } else if changed {
                    Observation::recheck(
                        "程序身份发生过变化，之前授予的权限可能已失效，请重新检查下面的权限。",
                    )
                } else if record
                    .signed_before_boot
                    .as_deref()
                    .is_some_and(|signed| signed == boot())
                {
                    Observation::recheck("已签名，重启 daemon 后新身份才生效。")
                } else {
                    Observation::granted("所有程序使用同一个本机证书；更新后系统仍认作同一个程序。")
                };
                identity_item.state = status;
                identity_item.detail = Some(detail);
                identity_item.holders.clone_from(&native);
            }
            Err(error) => identity_item.detail = Some(format!("无法检查：{error}")),
        }
    }
    items.push(identity_item);

    // 2. Executable: nothing the system quarantined for being downloaded.
    let mut executable = item(
        "mac.executable",
        "identity",
        "允许运行",
        "从浏览器下载的程序带有隔离标记，首次运行会被系统拦下。",
        if quarantined.is_empty() {
            Observation::granted("没有被隔离的程序。")
        } else {
            Observation::denied(format!("{} 个程序带有隔离标记。", quarantined.len()))
        },
        AccessAction::Fix,
        true,
    );
    executable.holders = quarantined;
    items.push(executable);

    // 3. Full Disk Access: the one switch that covers every folder prompt.
    let probe = shell(r#"/bin/dd if="$HOME/Library/Application Support/com.apple.TCC/TCC.db" of=/dev/null bs=1 count=1 2>&1"#).await;
    let disk = if probe.ok() {
        Observation::granted("已授予：访问桌面、文稿、下载、外接盘等位置不再单独询问。")
    } else if probe.text.contains("Operation not permitted") {
        Observation::denied("未授予。授予后下面的文件夹授权都不用再点。")
    } else {
        Observation::unknown(format!("无法判断：{}", probe.text.trim()))
    };
    let covered = disk.0 == AccessState::Granted;
    let mut full_disk = item(
        "mac.full-disk-access",
        "disk",
        "完全磁盘访问（推荐）",
        "Agent 读写桌面、文稿、下载、外接盘与其他 App 的数据时不再弹窗；锁屏时也不会卡住。",
        disk,
        AccessAction::Settings,
        true,
    );
    full_disk.holders = native
        .iter()
        .filter(|path| !path.contains(".app/"))
        .cloned()
        .collect();
    items.push(full_disk);

    // 4. Finer-grained alternatives; all covered by Full Disk Access.
    let record = load(state);
    items.extend(
        MAC_FOLDERS
            .iter()
            .map(|folder| fine_grained(&record, folder.id, folder.label, covered)),
    );

    // 5. Network: the application firewall, which is what can stop inbound use.
    let cli = std::env::var("GENEHUB_CLI").unwrap_or_default();
    let firewall = run(
        "/usr/libexec/ApplicationFirewall/socketfilterfw",
        &["--getglobalstate"],
        QUICK,
    )
    .await;
    let mut command = None;
    let firewall = if firewall.text.contains("disabled") {
        Observation::granted("系统防火墙已关闭，不会拦截入站连接。")
    } else if firewall.text.contains("enabled") {
        let blocked = run(
            "/usr/libexec/ApplicationFirewall/socketfilterfw",
            &["--getappblocked", &cli],
            QUICK,
        )
        .await;
        if blocked.text.contains("permitted") {
            Observation::granted("系统防火墙已开启，GeneHub 已被允许接受入站连接。")
        } else {
            command = Some(format!("sudo /usr/libexec/ApplicationFirewall/socketfilterfw --add '{cli}' --unblockapp '{cli}'"));
            Observation::denied(
                "系统防火墙已开启，GeneHub 尚未被允许接受入站连接（局域网直连可能失败）。",
            )
        }
    } else {
        Observation::unknown("无法读取防火墙状态。")
    };
    items.push(command_item(
        "mac.firewall",
        "network",
        "网络：系统防火墙",
        "手机和其他设备直连这台电脑时需要接受入站连接；只主动连出去不受影响。",
        firewall,
        command,
        false,
    ));

    // 6. Optional: remote desktop (not part of the default set).
    items.extend(mac_capture_items().await);
    items
}

struct MacFolder {
    id: &'static str,
    label: &'static str,
    path: &'static str,
    listing: Option<(&'static str, &'static str)>,
}

impl MacFolder {
    const fn home(id: &'static str, label: &'static str, path: &'static str) -> Self {
        Self {
            id,
            label,
            path,
            listing: None,
        }
    }
}

const MAC_FOLDERS: &[MacFolder] = &[
    MacFolder::home("mac.folder.desktop", "桌面文件夹", "Desktop"),
    MacFolder::home("mac.folder.documents", "文稿文件夹", "Documents"),
    MacFolder::home("mac.folder.downloads", "下载文件夹", "Downloads"),
    MacFolder {
        id: "mac.removable-volumes",
        label: "外接盘与网络卷",
        path: "/Volumes/",
        listing: Some((
            "/bin/ls -1 /Volumes | /usr/bin/grep -v '^Macintosh HD' | /usr/bin/head -1",
            "没有外接盘可用来申请。",
        )),
    },
    MacFolder {
        id: "mac.app-data",
        label: "其他 App 的数据",
        path: "Library/Containers/",
        listing: Some((
            "/bin/ls -1 \"$HOME/Library/Containers\" | /usr/bin/head -1",
            "没有其他 App 的数据可用来申请。",
        )),
    },
];

fn fine_grained(record: &Record, id: &str, label: &str, covered: bool) -> AccessItem {
    let observation = match (covered, record.results.get(id).map(String::as_str)) {
        (true, _) => Observation::granted("已由“完全磁盘访问”覆盖。"),
        (_, Some("granted")) => Observation::granted("上次申请时已允许。"),
        (_, Some("denied")) => Observation::denied("上次申请被拒绝；到系统设置里重新开启。"),
        _ => Observation(
            AccessState::NotDetermined,
            "系统不提供静默查询；点“申请”会在这台电脑上弹一次系统对话框。".into(),
        ),
    };
    item(
        id,
        "disk",
        label,
        "只想按位置授权时用；一次授予“完全磁盘访问”就不需要这些。",
        observation,
        AccessAction::Prompt,
        false,
    )
}

fn capture_app() -> String {
    format!("{}/Applications/GeneHub Capture.app", home())
}

fn capture_executable(app: &str) -> String {
    format!("{app}/Contents/MacOS/genehub-capture")
}

async fn mac_capture_items() -> Vec<AccessItem> {
    let app = capture_app();
    if !run("/bin/test", &["-d", &app], QUICK).await.ok() {
        return capture_items(
            [AccessState::NotApplicable; 2],
            "未安装远程桌面组件（可选）。",
            None,
        );
    }
    // Only a launch through LaunchServices is judged as Capture itself; running
    // the binary from a shell would be judged as whoever started the shell.
    let probe = shell(r#"f=$(/usr/bin/mktemp /tmp/gh-capture.XXXXXX); /usr/bin/open -n -W --stdout "$f" --stderr /dev/null "$HOME/Applications/GeneHub Capture.app" --args --probe; /bin/cat "$f"; /bin/rm -f "$f""#).await;
    let json: Option<serde_json::Value> = probe
        .text
        .lines()
        .find_map(|line| serde_json::from_str(line).ok());
    let (states, detail) = match json {
        Some(json) => {
            let granted = json["available"] == true;
            let denied = json["reason"].as_str().is_some_and(|reason| reason.contains("Screen Recording"));
            if granted || denied {
                ([grant_state(granted), grant_state(json["inputPermission"] == true)], "")
            } else {
                ([AccessState::Unknown; 2], "屏幕锁定或没有图形会话，暂时无法判断。")
            }
        }
        None => ([AccessState::Unknown; 2], "无法运行远程桌面组件的检查。"),
    };
    capture_items(states, detail, Some(capture_executable(&app)))
}

fn grant_state(granted: bool) -> AccessState {
    if granted {
        AccessState::Granted
    } else {
        AccessState::Denied
    }
}

const CAPTURE_PERMISSIONS: [(&str, &str, &str, &str); 2] = [
    (
        "mac.screen-recording",
        "屏幕录制（远程桌面，可选）",
        "远程桌面观看：采集这台电脑的屏幕。",
        "screen",
    ),
    (
        "mac.accessibility",
        "辅助功能（远程桌面，可选）",
        "远程桌面接管：向这台电脑发送键盘和鼠标。",
        "input",
    ),
];

fn capture_items(
    states: [AccessState; 2],
    detail: &str,
    holder: Option<String>,
) -> Vec<AccessItem> {
    CAPTURE_PERMISSIONS
        .into_iter()
        .zip(states)
        .map(|((id, label, purpose, _), state)| {
            let action = if holder.is_some() {
                AccessAction::Prompt
            } else {
                AccessAction::None
            };
            let mut row = item(
                id,
                "desktop",
                label,
                purpose,
                Observation(state, detail.into()),
                action,
                false,
            );
            row.holders.extend(holder.clone());
            row
        })
        .collect()
}

fn request_outcome(id: &str, kind: AccessOutcomeKind, message: &str) -> AccessOutcome {
    AccessOutcome { id: id.into(), kind, message: message.into() }
}

async fn mac_request(state: &Shared, id: &str, locked: bool) -> AccessOutcome {
    let outcome = |kind, message: &str| request_outcome(id, kind, message);
    let programs = mac_programs().await;
    if let Some(folder) = MAC_FOLDERS.iter().find(|folder| folder.id == id) {
        if locked {
            return outcome(
                AccessOutcomeKind::Skipped,
                "这台电脑已锁屏，系统对话框没有人能点；解锁后再申请。",
            );
        }
        let mut target = if folder.path.starts_with('/') {
            folder.path.into()
        } else {
            format!("{}/{}", home(), folder.path)
        };
        if let Some((script, missing)) = folder.listing {
            let listed = shell(script).await;
            let name = listed.text.trim();
            if name.is_empty() {
                return outcome(AccessOutcomeKind::Skipped, missing);
            }
            target.push_str(name);
        }
        let touch = run("/bin/ls", &[&target], DIALOG).await;
        let (result, kind, detail) = if touch.timed_out {
            (
                None,
                AccessOutcomeKind::NeedsUser,
                "系统对话框还在等你点“允许”；点完后再检查一次。",
            )
        } else if touch.ok() {
            (Some("granted"), AccessOutcomeKind::Done, "已允许。")
        } else if touch.text.contains("Operation not permitted") {
            (
                Some("denied"),
                AccessOutcomeKind::Denied,
                "被拒绝；到系统设置“隐私与安全性”里重新开启。",
            )
        } else {
            (None, AccessOutcomeKind::Failed, touch.text.trim())
        };
        if let Some(result) = result {
            update_record(state, |record| {
                record.results.insert(id.into(), result.into());
            });
        }
        return outcome(kind, detail);
    }
    match id {
        "mac.code-identity" => {
            if programs.is_empty() {
                return outcome(AccessOutcomeKind::Failed, "没有找到需要签名的程序。");
            }
            match mac_identity(state, "sign", &programs, Duration::from_secs(120)).await {
                Ok((Some(0), result)) => {
                    let signed = result["files"]
                        .as_array()
                        .map(|files| {
                            files
                                .iter()
                                .filter(|file| file["action"] == "signed")
                                .count()
                        })
                        .unwrap_or(0);
                    if signed > 0 {
                        update_record(state, |record| {
                            record.signed_before_boot = Some(boot().into())
                        });
                        outcome(AccessOutcomeKind::NeedsUser, &format!("已签名 {signed} 个程序。请先重启 daemon（桌面 App 退出再打开，或运行 genet daemon restart），新身份才生效；之后再授予磁盘权限，往后的更新就不会让它失效。"))
                    } else {
                        outcome(AccessOutcomeKind::Done, "程序身份已经是稳定的。")
                    }
                }
                Ok((Some(3), result)) => outcome(
                    AccessOutcomeKind::NeedsUser,
                    result["error"].as_str().unwrap_or(
                        "需要在这台电脑上确认一次系统提示（用于信任本机生成的签名证书）。",
                    ),
                ),
                Ok((_, result)) => outcome(
                    AccessOutcomeKind::Failed,
                    result["error"].as_str().unwrap_or("签名失败。"),
                ),
                Err(error) => outcome(AccessOutcomeKind::Failed, &error.to_string()),
            }
        }
        "mac.executable" => {
            let mut cleared = 0;
            for path in programs {
                if run(
                    "/usr/bin/xattr",
                    &["-d", "com.apple.quarantine", &path],
                    QUICK,
                )
                .await
                .ok()
                {
                    cleared += 1;
                }
            }
            outcome(
                AccessOutcomeKind::Done,
                &format!("已清除 {cleared} 个程序的隔离标记。"),
            )
        }
        "mac.full-disk-access" => {
            if locked {
                return outcome(
                    AccessOutcomeKind::Skipped,
                    "这台电脑已锁屏；请解锁后在系统设置里打开。",
                );
            }
            let pane = run(
                "/usr/bin/open",
                &["x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"],
                QUICK,
            )
            .await;
            if !pane.ok() {
                return outcome(
                    AccessOutcomeKind::Failed,
                    &format!("无法打开系统设置：{}", pane.text.trim()),
                );
            }
            // Only a program the system can attribute the grant to is worth showing.
            let first = match mac_identity(state, "status", &programs, QUICK).await {
                Ok((_, status)) => native_programs(&status)
                    .filter_map(|file| file["path"].as_str())
                    .find(|path| !path.contains(".app/"))
                    .map(str::to_owned),
                Err(_) => programs.into_iter().find(|path| !path.contains(".app/")),
            };
            if let Some(first) = &first {
                let _ = run("/usr/bin/open", &["-R", first], QUICK).await;
            }
            outcome(AccessOutcomeKind::NeedsUser, "已打开“完全磁盘访问”并在访达里选中程序：把它拖进列表并打开开关（列表里的每个 genet / genehub-host 都加上更稳妥）。")
        }
        "mac.screen-recording" | "mac.accessibility" => {
            if locked {
                return outcome(AccessOutcomeKind::Skipped, "这台电脑已锁屏；解锁后再申请。");
            }
            let kind = CAPTURE_PERMISSIONS
                .iter()
                .find(|row| row.0 == id)
                .unwrap()
                .3;
            let app = capture_app();
            let asked = run(
                "/usr/bin/open",
                &["-n", "-W", &app, "--args", "--request-permission", kind],
                SETTLE,
            )
            .await;
            let guidance = if asked.timed_out {
                "系统设置已打开，等待你在里面允许。"
            } else if asked.ok() {
                "已发起申请；在系统设置里允许后，再点检查。"
            } else {
                return outcome(AccessOutcomeKind::Failed, asked.text.trim());
            };
            outcome(AccessOutcomeKind::NeedsUser, guidance)
        }
        _ => outcome(
            AccessOutcomeKind::Skipped,
            "这一项在 macOS 上不能由这里申请。",
        ),
    }
}

// ---- Windows and WSL ---------------------------------------------------------

const POWERSHELL_WSL: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";

async fn powershell(platform: Platform, script: &str, limit: Duration) -> Out {
    let program = if platform == Platform::Wsl {
        POWERSHELL_WSL
    } else {
        "powershell.exe"
    };
    run(
        program,
        &["-NoProfile", "-NonInteractive", "-Command", script],
        limit,
    )
    .await
}

fn cli_host_form() -> String {
    let cli = std::env::var("GENEHUB_CLI").unwrap_or_default();
    crate::guest_paths::host_form(&cli).into_owned()
}

fn windows_program_dir() -> String {
    Path::new(&cli_host_form())
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn windows_programs(dir: &str) -> String {
    format!("Get-ChildItem -LiteralPath '{dir}' -File | Where-Object {{ $_.Name -match '^(genet|genehub-host).*\\.exe$' }}")
}

async fn windows_items(platform: Platform) -> Vec<AccessItem> {
    let mut items = Vec::new();
    let dir = windows_program_dir();
    let programs = windows_programs(&dir);

    // Executable: Authenticode and the download mark (what SmartScreen reads).
    let signature = powershell(platform, &format!("{programs} | ForEach-Object {{ (Get-AuthenticodeSignature $_.FullName).Status.ToString() + '|' + $_.Name }}"), QUICK).await;
    let unsigned: Vec<_> = signature
        .text
        .lines()
        .filter_map(|line| line.trim().split_once('|'))
        .filter_map(|(status, name)| (status != "Valid").then_some(name))
        .collect();
    items.push(item(
        "win.signature",
        "identity",
        "程序签名",
        "未签名的新版本会被 SmartScreen 和杀毒软件反复拦截、扫描。",
        if !signature.ok() {
            Observation::unknown(format!("无法检查：{}", signature.text.trim()))
        } else if unsigned.is_empty() {
            Observation::granted("所有程序签名有效。")
        } else {
            Observation::denied(format!(
                "未签名或签名无效：{}。需要使用官方发布的已签名安装包。",
                unsigned.join("、")
            ))
        },
        AccessAction::None,
        false,
    ));
    let marked = powershell(platform, &format!("{programs} | Where-Object {{ Get-Content -LiteralPath $_.FullName -Stream Zone.Identifier -ErrorAction SilentlyContinue }} | ForEach-Object {{ $_.Name }}"), QUICK).await;
    let marked_names: Vec<&str> = marked
        .text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    items.push(item(
        "win.executable",
        "identity",
        "允许运行",
        "从网上下载的程序带有“来自互联网”标记，首次运行会被系统拦下。",
        Observation(
            if marked.ok() {
                grant_state(marked_names.is_empty())
            } else {
                AccessState::Unknown
            },
            if marked_names.is_empty() {
                "没有带下载标记的程序。".into()
            } else {
                format!("带标记：{}。", marked_names.join("、"))
            },
        ),
        AccessAction::Fix,
        true,
    ));

    // Network: an inbound allow rule for the daemon's host, per program path.
    let host = format!("{dir}\\genehub-host.exe");
    let rule = powershell(platform, &format!(
        "$p=(Get-NetFirewallProfile | Where-Object Enabled -eq True).Count; if ($p -eq 0) {{ 'off' }} else {{ $r = Get-NetFirewallApplicationFilter | Where-Object {{ $_.Program -like '{dir}\\genehub-host*' }} | Get-NetFirewallRule | Where-Object {{ $_.Direction -eq 'Inbound' -and $_.Action -eq 'Allow' -and $_.Enabled -eq 'True' }}; if ($r) {{ 'allowed' }} else {{ 'missing' }} }}"
    ), QUICK).await;
    let answer = rule.text.trim();
    let command = (answer == "missing").then(|| format!("New-NetFirewallRule -DisplayName 'GeneHub' -Direction Inbound -Program '{host}' -Action Allow -Profile Private"));
    let observation = match answer {
        "off" => Observation::granted("防火墙已关闭。"),
        "allowed" => Observation::granted("已有允许入站的规则。"),
        "missing" => Observation::denied(
            "防火墙已开启且没有 GeneHub 的入站规则。需要管理员在 PowerShell 中运行下面的命令。",
        ),
        other => Observation::unknown(format!("无法检查：{other}")),
    };
    items.push(command_item(
        "win.firewall",
        "network",
        "网络：Windows 防火墙",
        "手机和其他设备直连这台电脑需要接受入站连接；只主动连出去不受影响。",
        observation,
        command,
        false,
    ));

    let folder = powershell(
        platform,
        "(Get-MpPreference).EnableControlledFolderAccess",
        QUICK,
    )
    .await;
    let (probe, command) = match folder.text.trim() {
        "0" => (Observation::granted("未开启，不会拦截写入。"), None),
        "1" | "2" => (
            Observation::denied(
                "已开启：对受保护文件夹的写入可能被拦截。把 GeneHub 加入允许列表（需要管理员）。",
            ),
            Some(format!(
                "Add-MpPreference -ControlledFolderAccessAllowedApplications '{host}'"
            )),
        ),
        _ => (
            Observation::unknown("无法读取（可能需要管理员权限）。"),
            None,
        ),
    };
    items.push(command_item(
        "win.controlled-folder-access",
        "disk",
        "磁盘：受控文件夹访问",
        "Windows 安全中心开启该功能后，会无提示拦截对文档、桌面等位置的写入。",
        probe,
        command,
        true,
    ));
    items
}

fn command_item(
    id: &str,
    group: &str,
    label: &str,
    purpose: &str,
    observation: Observation,
    command: Option<String>,
    recommended: bool,
) -> AccessItem {
    let action = if command.is_some() {
        AccessAction::Command
    } else {
        AccessAction::None
    };
    let mut row = item(id, group, label, purpose, observation, action, recommended);
    row.command = command;
    row
}

async fn wsl_items() -> Vec<AccessItem> {
    let mut items = Vec::new();
    // What really makes a WSL machine drop off: nothing keeps the daemon alive.
    let supervised = shell("systemctl --user list-unit-files 'genehub*.service' --no-legend 2>/dev/null | grep -c enabled").await;
    let count = supervised.text.trim().parse::<u32>().unwrap_or(0);
    items.push(item(
        "wsl.keep-alive",
        "identity",
        "常驻运行",
        "WSL 在没有进程时会被回收；由 systemd 托管 daemon，这台机器才能一直在线。",
        Observation::observed(count > 0, "daemon 已由 systemd 用户服务托管并设为自启。",
            "没有找到已启用的 genehub 用户服务；手动启动的 daemon 会在 WSL 回收后离线。重新运行安装脚本（不要设置 GENEHUB_NO_SERVICE）即可注册。"),
        AccessAction::None,
        true,
    ));
    // Windows side, seen through interop: this is where WSL's network is decided.
    let hyperv = powershell(Platform::Wsl, "Get-NetFirewallHyperVVMSetting -PolicyStore ActiveStore | Select-Object -First 1 | ForEach-Object { $_.DefaultInboundAction.ToString() }", QUICK).await;
    let observation = match hyperv.text.trim() {
        "Allow" => Observation::granted("Windows 允许入站到 WSL。"),
        "Block" => Observation::denied(
            "Windows 默认阻止入站到 WSL：出站连接正常，局域网直连需要在 Windows 上放行（管理员）。",
        ),
        _ => Observation::unknown("无法读取 Windows 防火墙设置。"),
    };
    items.push(item(
        "wsl.windows-firewall",
        "network",
        "网络：Windows 对 WSL 的入站策略",
        "只主动连出去不受影响；手机或其他设备直连 WSL 里的服务时，需要 Windows 放行。",
        observation,
        AccessAction::None,
        false,
    ));
    let mnt = shell("ls /mnt/c/Users >/dev/null 2>&1 && echo ok").await;
    items.push(item(
        "wsl.windows-disk",
        "disk",
        "磁盘：访问 Windows 盘（/mnt/c）",
        "Agent 读写 Windows 一侧的文件需要它。",
        Observation::observed(
            mnt.text.contains("ok"),
            "可以访问。",
            "/mnt/c 不可访问；检查 /etc/wsl.conf 的 automount 设置。",
        ),
        AccessAction::None,
        false,
    ));
    items
}

async fn windows_request(platform: Platform, id: &str) -> AccessOutcome {
    let outcome = |kind, message: &str| request_outcome(id, kind, message);
    if id == "win.executable" {
        let script = format!(
            "{} | Unblock-File",
            windows_programs(&windows_program_dir())
        );
        let done = powershell(platform, &script, QUICK).await;
        return if done.ok() {
            outcome(AccessOutcomeKind::Done, "已清除下载标记。")
        } else {
            outcome(AccessOutcomeKind::Failed, done.text.trim())
        };
    }
    outcome(
        AccessOutcomeKind::Skipped,
        "这一项需要管理员在本机执行页面上给出的命令。",
    )
}

// ---- entry points -----------------------------------------------------------

pub async fn report(state: &Shared) -> AccessReport {
    let platform = platform().await;
    let (locked, items) = match platform {
        Platform::Mac => (Some(mac_locked().await), mac_items(state).await),
        Platform::Windows => (None, windows_items(platform).await),
        Platform::Wsl => (None, wsl_items().await),
        Platform::Linux => (None, Vec::new()),
    };
    AccessReport {
        platform: platform.name().into(),
        locked,
        items,
        checked_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }
}

/// Ask for `ids` (every recommended item that is not yet fine when absent),
/// one at a time and in a fixed order, then read the state back.
pub(crate) async fn request(
    state: &Shared,
    _: &crate::authz::Principal,
    AccessRequestArgs { ids }: AccessRequestArgs,
) -> Result<AccessSetupResult, ProtocolError> {
    let platform = platform().await;
    let before = report(state).await;
    let wanted = ids.unwrap_or_else(|| {
        before
            .items
            .iter()
            .filter(|item| {
                item.recommended
                    && !matches!(
                        item.state,
                        AccessState::Granted | AccessState::NotApplicable
                    )
            })
            .map(|item| item.id.clone())
            .collect()
    });
    let locked = before.locked.unwrap_or(false);
    let mut outcomes = Vec::new();
    for id in wanted {
        use AccessOutcomeKind::*;
        let outcome = |kind, message| request_outcome(&id, kind, message);
        outcomes.push(match before.items.iter().find(|item| item.id == id) {
            None => outcome(Skipped, "这台机器上没有这一项。"),
            Some(item) if item.state == AccessState::Granted && item.id != "mac.code-identity" => {
                outcome(Done, "已经允许，无需再申请。")
            }
            Some(item) if item.action == AccessAction::Command => {
                outcome(NeedsUser, "需要管理员运行页面上给出的命令。")
            }
            Some(_) if platform == Platform::Linux => {
                outcome(Skipped, "这个系统没有需要配置的项目。")
            }
            Some(_) if platform == Platform::Mac => mac_request(state, &id, locked).await,
            Some(_) => windows_request(platform, &id).await,
        });
    }
    // Read it back: "asked" must never be shown as "granted".
    let report = report(state).await;
    for outcome in outcomes.iter_mut().filter(|outcome| outcome.kind == AccessOutcomeKind::Done) {
        if report.items.iter().any(|item| {
            item.id == outcome.id
                && matches!(item.state, AccessState::Denied | AccessState::NeedsRecheck)
        }) {
            outcome.kind = AccessOutcomeKind::NeedsUser;
        }
    }
    Ok(AccessSetupResult { outcomes, report })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signing_helper_is_embedded() {
        assert!(IDENTITY_SCRIPT.contains("designated"));
        assert!(IDENTITY_SCRIPT.contains("sign-"));
    }

    #[test]
    fn a_stable_requirement_does_not_depend_on_the_binary_hash() {
        // The helper refuses to call a requirement stable if it names a cdhash.
        assert!(IDENTITY_SCRIPT.contains("\"cdhash\" not in info[\"requirement\"]"));
    }

    #[test]
    fn identifiers_are_derived_from_the_installed_name() {
        // Mirrors macos_identity.identifier_for: no content hash in the name.
        assert!(IDENTITY_SCRIPT.contains("def identifier_for(name)"));
    }
}
