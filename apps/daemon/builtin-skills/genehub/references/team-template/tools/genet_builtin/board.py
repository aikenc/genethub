#!/usr/bin/env python3
"""Collect team state and publish a static Asset Preview snapshot."""

import argparse
import copy
import hashlib
import json
import os
import subprocess
import time
from pathlib import Path
from urllib.parse import quote

from .team import descriptor, open_env

BOARD_HTML = r"""<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="genehub-board" content="snapshot">
<title>团队看板 · GeneHub</title>
<style>
  :root { color-scheme: dark; font: 15px/1.6 system-ui, sans-serif; background: #101722; color: #eef4fa; }
  body { max-width: 1100px; margin: auto; padding: clamp(16px, 4vw, 48px); }
  header, nav, .row { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
  header { justify-content: space-between; }
  h1, h2, p { margin: 0 0 8px; }
  h1 { font-size: clamp(24px, 4vw, 38px); }
  h2 { font-size: 19px; }
  a { color: #8ae2ef; }
  button { font: inherit; color: inherit; background: #233449; border: 1px solid #45617c; border-radius: 6px; padding: 6px 12px; cursor: pointer; }
  button[aria-selected="true"] { color: #101722; background: #8ae2ef; }
  nav { margin: 20px 0; }
  article, .card, .row { background: #182435; padding: 12px 16px; border-radius: 8px; margin: 8px 0; }
  .muted, time { color: #b1c0d0; }
  .warn { color: #ffd58a; }
  pre { white-space: pre-wrap; overflow-wrap: anywhere; }
  img { max-width: 280px; width: 100%; height: auto; }
  summary { cursor: pointer; }
</style>
</head>
<body>
<header>
  <div><h1 id="team-title">团队看板</h1><p class="muted" id="team-desc"></p></div>
  <div><time id="updated-at"></time>
    <p id="service-text" role="status">正在读取看板数据</p></div>
</header>
<div id="project-sections"></div>
<nav aria-label="看板栏目">
  <button data-tab="overview" aria-selected="true" type="button">团队与工位</button>
  <button data-tab="milestones" aria-selected="false" type="button">里程碑</button>
  <button data-tab="artifacts" aria-selected="false" type="button">版本与报告</button>
  <button data-tab="memory" aria-selected="false" type="button">指令与记忆</button>
</nav>
<section id="overview"></section>
<section id="milestones" hidden></section>
<section id="artifacts" hidden></section>
<section id="memory" hidden></section>
<script id="initial-snapshot" type="application/json">__BOARD_SNAPSHOT__</script>
<script>
const byId = id => document.getElementById(id);
const esc = value => String(value ?? "").replace(/[&<>"']/g, char =>
  ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[char]);
const list = (items, render, empty) => (items ?? []).map(render).join("") || '<p class="muted">' + empty + '</p>';
const card = (title, text, time = "") =>
  '<article><h2>' + esc(title) + '</h2><time>' + esc(time) + '</time><pre>' + esc(text) + '</pre></article>';
const artifactHref = item => /^\.\.\/(releases|reports)\//.test(item.href) ? esc(item.href) : "#";
const status = byId("service-text");

function sessionRow(session, effort) {
  if (!session) return '<p class="muted">暂无活动会话</p>';
  const work = session.coordination;
  const state = session.paused ? "已暂停" : work?.stale || work?.unknown ? "协作状态待核对" :
    session.status === "running" ? "执行中" : work?.pending ? "等待协作 " + work.pending + " 项" :
    work?.ready ? "结果待处理" : work?.active ? "任务待继续" : session.status;
  return '<div class="row"><strong>' + esc(session.description || session.title || session.id) +
    '</strong><span>' + esc(state) + '</span><span>' + esc(session.modelId || "模型未上报") +
    ' · ' + esc(session.effortId || effort) + '</span><code>' + esc(session.id) + '</code>' +
    '<span class="muted">' + esc(session.preview) + '</span></div>';
}

function renderBoard(data) {
  if (!data?.teamName || !Array.isArray(data.members)) throw new Error("Invalid board snapshot");
  const age = data.updatedAtMs > 0 ? Math.max(0, Math.floor((Date.now() - data.updatedAtMs) / 1000)) : null;
  status.classList.toggle("warn", age === null || age > 15);
  status.textContent = (age === null || age > 15 ? "数据已过期 · 快照" : "快照") +
    (age === null ? " · 采集时间未知" : " · " + age + " 秒前采集");
  byId("team-title").textContent = data.teamName + " · 团队看板";
  byId("team-desc").textContent = data.description || "";
  byId("updated-at").textContent = "更新于 " + data.updatedAt;
  byId("project-sections").innerHTML = (data.projectSections ?? []).map(s => card(s.title, s.text)).join("");
  byId("overview").innerHTML = '<p>' + data.members.filter(m => m.onDuty).length + ' / ' + data.members.length +
    ' 在岗 · ' + data.members.reduce((n, m) => n + (m.sessionCount || 0), 0) + ' 个活动会话</p>' +
    list(data.members, m => {
      const sessions = m.sessions ?? (m.activeSession ? [m.activeSession] : []);
      const git = m.git;
      return '<article><h2>' + esc(m.displayRole) + '</h2><p>' + esc(m.roleDesc) + '</p><p>' +
        esc(m.worktreeLabel) + (git ? ' · <code>' + esc(git.branch) + ' @ ' + esc(git.headSha) + '</code> · ' +
        esc(git.headSubject) + ' · ' + esc(git.dirtyCount) + ' 个修改' : '') + '</p>' +
        sessionRow(sessions[0], m.effort) + (sessions.length > 1 ?
          '<details><summary>本岗位其他活动会话</summary>' + sessions.slice(1).map(s => sessionRow(s, m.effort)).join("") +
          '</details>' : '') + '</article>';
    }, "暂无团队成员");
  byId("milestones").innerHTML = list(data.milestones, m => card(m.name, m.content, m.updatedAt), "暂无里程碑");
  const link = item => '<div class="row"><a href="' + artifactHref(item) + '">' +
    esc(item.title || item.version || item.slug) + '</a><time>' + esc(item.time) + '</time></div>';
  byId("artifacts").innerHTML = '<h2>可玩版本</h2>' + list(data.releases, link, "暂无已发布版本") +
    '<h2>报告</h2>' + list(data.reports, link, "暂无报告") + list(data.screenshots, s =>
      '<a href="' + artifactHref(s) + '"><img loading="lazy" src="' + artifactHref(s) + '" alt="' +
      esc(s.report + " · " + s.name) + '"></a>', "暂无 QA 截图");
  byId("memory").innerHTML = '<h2>团队指令</h2>' +
    list(data.guidance, g => card("[" + g.kind + "] " + g.name, g.content, g.time), "暂无指令") +
    card("团队记忆", data.memory?.rootContent) +
    (data.memory?.roles ?? []).map(r => card(r.role + " · 岗位记忆", r.content)).join("");
}

async function loadBoard() {
  const snapshot = JSON.parse(byId("initial-snapshot").textContent);
  if (snapshot) renderBoard(snapshot);
  if (location.protocol === "file:") {
    if (!snapshot) status.textContent = "尚未生成看板快照，请从团队打开看板";
    return;
  }
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), 10000);
  try {
    const response = await fetch("./live.json", { cache: "no-store", signal: abort.signal });
    if (response.status === 404 && !snapshot) {
      status.textContent = "尚未生成看板快照，请从团队打开看板";
      return;
    }
    if (!response.ok) throw new Error("Board snapshot unavailable");
    renderBoard(await response.json());
  } catch {
    status.textContent = snapshot ? "读取失败 · 显示上次快照，请核对采集时间" : "读取失败 · 暂无可用快照";
    status.classList.add("warn");
  } finally {
    clearTimeout(timeout);
  }
}

const tabs = [...document.querySelectorAll("[data-tab]")];
for (const button of tabs) button.onclick = () => {
  for (const tab of tabs) {
    tab.setAttribute("aria-selected", String(tab === button));
    byId(tab.dataset.tab).hidden = tab !== button;
  }
};
loadBoard();
</script>
</body>
</html>
"""


def write_atomic(path, content):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = "%s.%d.tmp" % (path, os.getpid())
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(content)
    os.replace(tmp, path)


def read_text(path, max_chars=8000):
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as handle:
            return handle.read(max_chars)
    except OSError:
        return ""


def inspect_git_worktree(wt_dir):
    if not wt_dir or not os.path.isdir(wt_dir):
        return None
    def git(*args):
        return subprocess.run(["git", "-C", wt_dir, *args], capture_output=True, text=True, timeout=5).stdout

    branch = git("rev-parse", "--abbrev-ref", "HEAD").strip()
    if not branch:
        return None
    sha, _, subject = git("log", "-1", "--format=%h|%s").strip().partition("|")
    return {"branch": branch, "headSha": sha, "headSubject": subject,
            "dirtyCount": len(git("status", "--porcelain").splitlines())}


def query_daemon_spaces_and_sessions(team_root):
    """Use the caller's bound CLI and identity for both public summaries."""
    cli = os.environ.get("GENEHUB_CLI")
    if not cli or not os.path.isabs(cli) or not os.path.isfile(cli):
        raise RuntimeError("GENEHUB_CLI 未绑定；无法核对会话，保留上次看板数据")
    def read(*args):
        result = subprocess.run([cli, *args], capture_output=True, text=True, check=True, timeout=30)
        return json.loads(result.stdout)["data"]

    try:
        workspaces = read("workspace", "list")["workspaces"]
        sessions = read("session", "list", "--lean", "--active", "--include-archived")["sessions"]
    except (subprocess.SubprocessError, OSError, ValueError, KeyError) as error:
        raise RuntimeError("看板会话来源无法核对，保留上次看板数据") from error
    real_root = os.path.realpath(team_root)
    spaces_by_role = {}
    for w in workspaces:
        # workspace 只有 root 字段，没有 location.kind/path。
        folders = w.get("folders") or []
        first_root = folders[0].get("root") if folders and isinstance(folders[0], dict) else None
        declared = w.get("root") or first_root
        if not isinstance(declared, str) or not os.path.isabs(declared):
            continue
        p = os.path.realpath(declared)
        if p == real_root:
            spaces_by_role["root"] = w
        elif p.startswith(real_root + os.sep):
            rel = os.path.relpath(p, real_root).replace(os.sep, "/")
            if rel.startswith("spaces/") and "/" not in rel[7:]:
                spaces_by_role[rel[7:]] = w
    sessions_by_ws = {}
    for s in sessions:
        if s.get("archived"):
            continue
        wid = s.get("workspaceId") or ""
        sessions_by_ws.setdefault(wid, []).append(s)
    return spaces_by_role, sessions_by_ws


ROLE_DISPLAY_ORDER = {
    "root": (0, "📌 前台 (front)"),
    "leader": (1, "🧭 研发组长 (leader)"),
    "skill-lead": (2, "⚔️ 功法技能管线 (skill-lead)"),
    "monster-lead": (3, "👹 妖兽与战斗管线 (monster-lead)"),
    "map-lead": (4, "🗺️ 秘境地图管线 (map-lead)"),
    "qa": (10, "🧪 QA 验收专家 (qa)"),
    "research": (11, "📐 数值与玩法研究 (research)"),
    "team-reflect": (12, "🧠 团队反思 (team-reflect)"),
    "reflect": (13, "🧠 反思 (reflect)"),
}


def file_time(path, mtime=None):
    return time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(path.stat().st_mtime if mtime is None else mtime))


def build_board_live_data(team_root):
    team_root = os.path.realpath(team_root)
    desc = descriptor(team_root) or {}
    team_name = desc.get("name") or os.path.basename(team_root)
    team_desc = desc.get("description") or ""

    spaces_by_role, sessions_by_ws = query_daemon_spaces_and_sessions(team_root)

    # Discover roles from filesystem + daemon
    role_names = ["root"]
    spaces_dir = os.path.join(team_root, "spaces")
    if os.path.isdir(spaces_dir):
        for entry in sorted(os.listdir(spaces_dir)):
            if os.path.isfile(os.path.join(spaces_dir, entry, "agent-space.genet.json")):
                role_names.append(entry)
    role_names.sort(key=lambda r: (ROLE_DISPLAY_ORDER.get(r, (5, r))[0], r))

    members = []
    role_memories = []
    for role in role_names:
        role_dir = team_root if role == "root" else os.path.join(team_root, "spaces", role)
        env_dir = os.path.join(team_root, "front") if role == "root" and os.path.isdir(os.path.join(team_root, "front")) else role_dir
        role_desc_json = descriptor(role_dir) or {}
        env = open_env(env_dir)
        wt_dir = None if role == "root" else env.get("WORKTREE_DIR")
        effort = env.get("TEAM_EFFORT") or "high"
        ws_info = spaces_by_role.get(role) or {}
        wid = ws_info.get("id") or ""
        sess_list = sorted(sessions_by_ws.get(wid, []), key=lambda s: (
            not (s.get("status") in ("running", "waiting") or (s.get("coordination") or {}).get("active")), -s.get("updatedAtMs", 0)))
        session_rows = []
        for top in sess_list:
            preview_obj = top.get("messagePreview") or {}
            session_rows.append({
                "id": top.get("id"),
                "title": top.get("title") or top.get("description") or "",
                "description": top.get("description") or "",
                "status": top.get("status") or "idle",
                "coordination": top.get("coordination"),
                "paused": (top.get("inputSummary") or {}).get("paused", False),
                "modelId": top.get("modelId") or "",
                "effortId": top.get("effortId") or effort,
                "updatedAtMs": top.get("updatedAtMs") or 0,
                "preview": preview_obj.get("text") or "",
            })
        active_sess = session_rows[0] if session_rows else None
        git_info = inspect_git_worktree(wt_dir) if wt_dir and role != "root" else None
        on_duty = bool(
            role in ("root", "leader", "qa", "research", "team-reflect")
            or (wt_dir and os.path.isdir(wt_dir))
            or sess_list
        )
        disp = ROLE_DISPLAY_ORDER.get(role, (5, "🔧 %s" % role))[1]
        members.append({
            "role": role,
            "sessions": session_rows,
            "displayRole": disp,
            "roleDesc": role_desc_json.get("description") or "",
            "workspaceId": wid,
            "worktreeDir": wt_dir,
            "worktreeLabel": "前台" if role == "root" else (os.path.basename(wt_dir) if wt_dir else "未绑工位 (待岗)"),
            "onDuty": on_duty,
            "effort": effort,
            "git": git_info,
            "activeSession": active_sess,
            "sessionCount": len(sess_list),
        })
        idx_file = os.path.join(env_dir, "index.md")
        if os.path.isfile(idx_file):
            content = read_text(idx_file, 4000).strip()
            entries = [ln for ln in content.splitlines() if ln.strip() and not ln.strip().startswith("#")]
            role_memories.append({
                "role": "front" if role == "root" else role,
                "content": content,
                "entries": entries,
            })

    root = Path(team_root)
    trunk = root / ".pm/trunk"
    milestones = [
        {"name": path.name, "updatedAt": file_time(path), "content": read_text(path, 6000).strip()}
        for path in sorted(trunk.glob("*.md")) if path.is_file() and path.name != "status-live.md"
    ]
    releases, reports, screenshots, seen = [], [], [], set()
    for kind in ("releases", "reports"):
        for entry in sorted((root / "datas" / kind).glob("*/index.html"), reverse=True):
            name = entry.parent.name
            if not entry.is_file() or kind == "releases" and name == "latest":
                continue
            mtime = entry.stat().st_mtime
            relative = "%s/%s/index.html" % (kind, name)
            artifact = {"time": file_time(entry, mtime), "mtime": mtime, "href": "../" + quote(relative),
                        "workspacePath": "datas/" + relative}
            if kind == "releases":
                releases.append({**artifact, "version": name})
                continue
            head = read_text(entry, 2000)
            _, opener, remainder = head.partition("<title>")
            title, closer, _ = remainder.partition("</title>")
            title = title.strip() if opener and closer else name
            if title not in seen:
                seen.add(title)
                reports.append({**artifact, "slug": name, "title": title})
            if len(screenshots) < 12:
                for shot in sorted(entry.parent.iterdir()):
                    if shot.suffix.lower() in (".png", ".jpg", ".jpeg", ".webp"):
                        screenshots.append({"report": name, "name": shot.name,
                                            "href": "../reports/" + quote(name + "/" + shot.name)})
    releases.sort(key=lambda row: -row["mtime"])
    guidance = [
        {"kind": kind, "name": path.name, "time": file_time(path), "content": read_text(path, 2500).strip()}
        for kind in ("human", "patrol")
        for path in sorted((root / ".pm/guidance" / kind).glob("*"), reverse=True)[:12] if path.is_file()
    ]

    from .runtime import get_runtime, json_value
    runtime = get_runtime(team_root)
    result = {
        "teamName": team_name,
        "description": team_desc,
        "teamRoot": team_root,
        "updatedAt": time.strftime("%Y-%m-%d %H:%M:%S"),
        "updatedAtMs": int(time.time() * 1000),
        "service": {"running": False, "pid": None, "port": None, "entry": "datas/board/index.html"},
        "members": members,
        "milestones": milestones,
        "releases": releases,
        "reports": reports,
        "screenshots": screenshots[:12],
        "guidance": guidance,
        "memory": {
            "rootContent": read_text(os.path.join(team_root, "memory.md"), 4000).strip(),
            "roles": role_memories,
        },
    }

    sections = json_value(runtime.board.sections(runtime.context, copy.deepcopy(result)))
    if not isinstance(sections, list) or any(
            not isinstance(section, dict) or not isinstance(section.get("title"), str)
            or not isinstance(section.get("text", ""), str) for section in sections):
        from .api import TeamConfigurationError
        raise TeamConfigurationError("BoardPresenter.sections must return [{title: string, text?: string}]")
    result["projectSections"] = sections
    return result


LEGACY_ENTRIES = {
    "0a75f6f4dae19db1f149ca7feca48896536d7b59e7d67a3a5e2a2440ed100adc",
    "5ec6df303b5d834bb7fb657384b95acbab29e9b31cd496a45433ebffbb9e4205",
    "f779ca3f00c5eb8cc9de01352278eb63c6249af9fe9b81165e8bce9665871bd3",
}


def prepare_team_board(team_root, *, snapshot=None):
    """Install the default entry without querying the daemon or running a service."""
    board_dir = os.path.join(os.path.realpath(team_root), "datas", "board")
    index_path = os.path.join(board_dir, "index.html")
    if os.path.lexists(index_path):
        if os.path.islink(index_path):
            return index_path
        with open(index_path, "rb") as handle:
            entry = handle.read(64 * 1024 + 1)
        is_snapshot = b'<meta name="genehub-board" content="snapshot">' in entry
        is_legacy = hashlib.sha256(entry).hexdigest() in LEGACY_ENTRIES
        if not (is_snapshot or is_legacy):
            return index_path
        if is_snapshot and snapshot is None and b'id="refresh"' not in entry:
            return index_path
    if snapshot is None:
        try:
            saved = json.loads(read_text(os.path.join(board_dir, "live.json"), 1024 * 1024))
            if isinstance(saved, dict) and saved.get("teamName") and isinstance(saved.get("members"), list):
                snapshot = saved
        except ValueError:
            pass
    payload = json.dumps(snapshot, ensure_ascii=False).replace("<", "\\u003c")
    write_atomic(index_path, BOARD_HTML.replace("__BOARD_SNAPSHOT__", payload))
    return index_path


def ensure_team_board(team_root):
    """Refresh both files atomically per file, preserving the last successful snapshot on failure."""
    board_dir = os.path.join(os.path.realpath(team_root), "datas", "board")
    live_path = os.path.join(board_dir, "live.json")
    live = build_board_live_data(team_root)
    write_atomic(live_path, json.dumps(live, ensure_ascii=False, indent=2))
    return prepare_team_board(team_root, snapshot=live), live


def main(argv=None):
    parser = argparse.ArgumentParser(description="Generate the GeneHub Team Board snapshot")
    parser.add_argument("--team-root", required=True)
    parser.add_argument("--serve", action="store_true", help="Refresh the static board and exit")
    parser.add_argument("--once", action="store_true", help="Refresh the static board and exit")
    parser.add_argument("command", nargs="?", choices=("ensure", "sync", "serve"))
    args = parser.parse_args(argv)
    if args.command == "ensure" and not (args.serve or args.once):
        index = prepare_team_board(args.team_root)
    else:
        index, _ = ensure_team_board(args.team_root)
    print(index)


if __name__ == "__main__":
    main()
