---
name: genehub
description: GeneHub 通用能力入口与多机协作指南。用于：了解 GeneHub 工作台、机器、workspace、Agent 会话与 CLI；回答平台是什么、架构与原理、数据在哪、安全边界、能否自建，附开源仓 GitHub 链接；多机协作——查看机器目录、配对与授权、用 --machine 远程执行命令（shell）、跨机下载/传输文件（file download）与验收、在其他机器启动或续接 Agent 会话；daemon 启动/停止/重启/离线恢复/环境生效；实时联调页面（网页白屏、DOM、截图、手机复现）；测试、安装或诊断本地语音识别 runtime（Qwen3-ASR）。静态与实时预览读 genehub-preview，会话历史读 genehub-introspect，项目团队、多 Agent 派单接力与团队定制读 genehub-team。不是通用软件开发流程。
---

# GeneHub 使用入口

GeneHub 是端侧多机器 Agent 的 hub：每台机器上的 daemon 持有自己的工作区、进程和会话，工作台与 CLI
只是经授权的操作界面。多机是常态，本机只是延迟最低的一项。浏览器所在设备、对话所在工作区与实际执行机器
可以不同；用户无需因为远程执行而迁移对话。PipeSpace 提供项目角色和流程，不是另一台机器。架构、原理与开源仓链接见 [platform.md](references/platform.md)。

## 完整 Agent 连接的产品权限

经账号/设备认证且获准驱动完整 Agent 的连接，按目标 OS 用户能力操作全部可访问资源；
Agent 已能通过工具执行的事，不应另按项目、设备或角色降权。仅展示分享不是完整连接，
认证、撤销、过期、OS 权限与来源追踪仍保留。详见 [platform.md](references/platform.md) 第 4 节。
完整连接不再有设备 grants 或项目 ACL。旧版本若仍拒绝，保留真实错误，不能换身份或读取 token 绕过。
该定位不扩大当前用户任务范围，也不代替发布、重启、配对等动作授权。

## 身份不能互换

| 身份 | 含义 | 选择方式 |
|---|---|---|
| 机器 | 一台运行 daemon 的电脑 | `--machine <精确 ID>`，取自 `machine list`；省略即本机 daemon；不接受名称或前缀 |
| workspace | 机器上的一个项目目录 | `--workspace <id>` 或 `--cwd <绝对路径>`，均不会被推断 |
| session | 某台机器上的一次 Agent 会话 | 会话 ID，随会话所在机器解析 |
| client | 一个已接入联调的页面实例 | `client list` 返回的 `clientId` |
| 预览文件 | 源机器上的规范绝对路径 | 新设备按机器 ID＋绝对路径定位；有效目录来自已登记项目根与手工补充目录，仍与调用者权限取交集 |

按具体命令返回的字段选择，不用一种身份代替另一种。同一台本机在 `context` 里的 `machineId` 与 Hub 目录里
的 `mch_…` 可能不同；使用目录给出的精确值，规范化由工具完成，不手工改前缀。团队任务交给 genehub-team 的 task，通常不用手选机器或返回路径。

## 多机协作要点

- 先 `context` 确认当前连接到哪台机器；`machine list` 默认合并本机、直连和 Hub 目录；`--reachable`
  是旧别名，`--paired` 只查直连库。**列出、在线都不等于当前身份能到达**：保留失败的真实原因，
  不要换身份或猜别的路径。`machineNotPaired` 表示指定的直连记录不存在，不代表 Hub 目标不可达。
- 跨机失败 `retryable: true` 时，等 `details.retryAfterMs` 后原样重试，不要重新配对、换身份或改派别的机器；
  `details.reconnected: false` 表示这次没有真正重连，只是复述刚才的失败。`routeRefused` 也属于这一类。

- Hub 登录/机器在线、目标连接认证、连接后的 OS 操作能力是三个不同事实。认证失败先按
  [多机排障](references/multi-machine.md#连接失败的判断) 核实，不能直接要求重新配对或追加 grants。
- 可路由到其他机器：`context`、`shell`、`workspace`、`session`、`agent`（含 `agent run`）、`device`、
  `client`、`process`。只能在本机：`machine`、`speech`、`file`、`daemon` 生命周期、`update`。
- 配对、`device invite` 属于授权变更，只在用户明确要求时执行；新邀请提供完整 Agent 访问权，不接受逐能力 grants。不要把包含任意工具执行的连接称作只读隔离，也不要把邀请链接或码贴进聊天以外的地方。旧版行为按实际错误说明，不自行改变既有设备授权。
- 会话控制本机与跨机同规则：完整连接的 Agent 可创建并控制普通会话，来源与真实 Session ID 保留。旧 Workflow 会话仅作历史查看，从 fork 创建普通会话继续；当前命令若拒绝，保留真实错误。Agent 消息按 Agent 来源处理，多会话协作用团队机制（Skill `genehub-team`）。
- 用会话标签（`session label`、`agent run --label`、`session list --workspace <id> --active --include-archived --label <标签>`）标明会话的设备、角色或分工，
  不要把 `[标签]` 写进标题；见 [multi-machine.md](references/multi-machine.md)。
- 数据留在所属机器：不要为了“方便”把工作区或密钥搬到别的机器；把任务派给持有资源的那台机器。
  用户明确要求传文件时，由接收方 `file download --from <源>`，见 [file-transfer.md](references/file-transfer.md)。

细节、命令形态和排障见 [multi-machine.md](references/multi-machine.md)。

工作台界面的会话列表按 Space 分页：根 Space 最近 10 条，子 Space 展开后读取，更多历史需继续翻页。
历史未展开不代表空闲；进行中和计数独立读取全部活动页，未确认完整时保留下限／未知，不显示精确零。
Agent 的 CLI 按目的读取（与工作台的显示页大小无关）：

| 目的 | CLI 与结果 |
|---|---|
| 查已知会话的状态、模型、待答输入 | `session get <id>` → `data.summary`；默认不加载正文，旧 `--summary` 仍可用 |
| 找会话 | `session list [--workspace <id>]` → 默认最近 50 条摘要；`complete: false` 时按 `nextCursor` 续页，不能把这一页当成全部 |
| 查当前工作 | `session list --active --include-archived` → 完整活动集合，含归档中尚未结束的义务 |
| 持续同步项目 | `session list --workspace <id>... --since start`，之后原样使用返回的 cursor；按 reset/removed/complete 更新同一份快照 |
| 读已保存的回复 | `session narrative <id>` → `data.page.items`，Agent 回复是 `type: "assistantMessage"` 条目的 `text`。有 `data.page.nextCursor` 就用 `--cursor` 继续读；轮次与证据见 genehub-introspect |

目录可用 `--limit 1..100` 调整页大小，续页保持原机器、项目、归档和活动条件。`complete: false` 时，未出现在这一页不能证明会话不存在；需要确定未找到时先读完该范围。已知会话 ID 直接 `get`，无需扫描目录。

旧脚本迁移：`get` 的状态从 `data.session.summary` 改读 `data.summary`；正文改用 narrative/rounds，不把结构变化当作空会话。`--lean` 只是兼容字段选项，需配合显式 `--limit`、`--active` 或 `--since`；裸 `--lean` 会报迁移错误，避免旧脚本静默漏掉历史。标签／来源筛选仅用于不带页大小的 `--active` 查询；历史则逐页读取并在脚本内筛选。修改原查询后再运行，保留原任务、会话 ID 和回执。读取失败表示未知，不能据此重新派单。
团队对账不能仅凭页面当前显示的记录数判断。

## 按任务导航

| 任务 | 读什么 |
|---|---|
| 平台是什么、架构与原理、数据去向与安全边界、自建；附 GitHub 正本链接 | [platform.md](references/platform.md) |
| 跨机器执行命令、派发或续接 Agent、配对与授权 | [multi-machine.md](references/multi-machine.md) |
| 跨机上传、下载、GB 文件传输与续传 | [file-transfer.md](references/file-transfer.md) |
| daemon 启动、停止、重启、环境生效、离线恢复 | [daemon.md](references/daemon.md)，重启前必读 [daemon-restart.md](references/daemon-restart.md) |
| 实时联调页面：白屏、DOM、交互、截图、移动端复现 | [client-debug.md](references/client-debug.md) |
| 本地语音识别 runtime：测试、安装、登记、诊断、移除 | [speech-runtime.md](references/speech-runtime.md) |
| 把一棵 Space 树（`agent-space.genet.json`、Skill、定时 hook）生成成 Agent 读的规则与 Skill 文件 | [spacebuilder.md](references/spacebuilder.md) |
| 任务因系统权限（磁盘、网络、被系统拦截运行）卡住或失败：查看缺哪项、能否自动修 | [access.md](references/access.md) |
| 静态 H5、站点、相册，或影视/DCC/引擎的创作过程预览 | Skill `genehub-preview` |
| 入口能读、二级链接或资源失败 | Skill `genehub-preview` 的 `references/static.md`：先分清父页 CSP、路径解析、文件授权与页面错误；不用嵌套 iframe 绕过 |
| 会话历史、转发会话、来源引用 | Skill `genehub-introspect` |
| 项目团队：建团队、定制与重写、派单、并发工位、看板与发版 | Skill `genehub-team` |
| 产品反馈修复或 Beta 发布 | 当前 Space 选中的领域 Skill；没有时说明缺口，不凭本文执行发布 |

## 动手前的门禁

- **用户终止的项目不再运行**：`workspace terminate` 由平台停止项目及成员（含之后加入的成员）的
  会话与定时 hook，排队的消息保持暂停；恢复前拒绝任何来源向其中 Agent 的输入，错误为 `conflict` 且写明
  “已被用户终止”和应恢复的项目。终止记在项目的 `.genethub/terminated.json`，本机已支持终止的各版本都生效，未升级的
  旧版本和其他机器上的成员不受约束；`workspace list/show` 的 `terminatedAtMs` 也能看出。不要直接改动或删除该文件。
  仅移除只停止、不留终止；内置管理员 Space 不能终止。不要重试、换会话或换项目绕过；只有用户本次明确要求恢复时，
  才执行错误里给出的 `workspace resume <项目>`，成员随它一起恢复；否则把终止如实报告给用户。
- **重启 daemon 会切断连接**：解释用法不等于授权重启；重启前必须验证存在独立的恢复连接，并读完
  daemon-restart.md。
- **本地语音 runtime 会改机器**：用户批准确切方案之前，不下载、不安装、不登记、不启动服务。
- **页面联调需要目标页面本地授权**：对话中的同意不能代替页面上的限时授权。

## CLI 发现

所有命令使用 `GENEHUB_CLI` 的绝对路径，沿用渠道；缺绑定就停止，不猜可执行名。先用 `capabilities`、
`schema <命令>` 核对实际语法，`context` 核对目标机器。`--help` 与 schema 只说明语法，不授予权限。
按会话提供的内置 Skill 目录定位文件，不硬编码安装目录；只读取与任务相关的引用，不必一次读完。

## 配置 GeneHub 模型 Provider

这是 GeneHub 机器配置，与 Claude Code/Codex 自己的配置分开。使用绑定的 CLI：

```bash
"$GENEHUB_CLI" context
"$GENEHUB_CLI" provider list
"$GENEHUB_CLI" provider configure <provider-id> --session "$GENEHUB_SESSION_ID" \
  --action <stable-action-id> --base-url <https-url> --dialect anthropic \
  --label <display-name> --model <model-id>
"$GENEHUB_CLI" provider get <stable-action-id> --session "$GENEHUB_SESSION_ID"
"$GENEHUB_CLI" provider verify <stable-action-id> --session "$GENEHUB_SESSION_ID"
```

`--model` 可重复；不指定时先发现模型。同一 action ID 只能对应完全相同草案。configure 保存请求，
工作台呈现具体配置和密钥输入；等待前停止当前执行，Human 提交后恢复原会话。CLI 不接受密钥参数。
当前身份与有效权限看 `context.authority`；当前 Provider 提交流程由 Human 完成；这是业务交互约束，不应解读为普通 Agent 已被 OS 隔离或整个 Settings 都不可用。
不要读取机器 config.json、请求用户把密钥发进对话、修改其他 Agent 配置或轮询等待。
续跑时先读回执：saved 表示配置保存，validation.status=ready 才表示模型调用通过；其余状态按 detail 处理。
stale 需取消旧请求并用新 action ID 重建；unknown 不得重放配置。验证中断可显式 verify；已完成配置不可重复执行。
