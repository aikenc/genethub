# Session history CLI

`genet session` is GeneHub's deterministic, read-only session analysis surface. It reads through the local daemon, never loads provider credentials and never calls an LLM. Agent-specific analysis belongs in a normal Agent session; the CLI supplies bounded facts and durable addresses.

## Commands

```bash
genet session input-receipts <session-id> <message-id>... [--machine <id>]
genet session inspect <session-id> [--through-round <round-id>]
genet session narrative <session-id> [--through-round <round-id>] [--item <item-id> | --cursor <cursor>] [--limit <n>]
genet session rounds <session-id> [--through-round <round-id>] [--cursor <cursor>] [--limit <n>]
genet session trunks <session-id> --round <round-id> [--cursor <cursor>] [--limit <n>]
genet session trunk <session-id> --round <round-id> --index <n>
genet session blob <session-id> --ref <opaque-ref>
genet session context <session-id> [--through-round <round-id>] [--budget-tokens <n>]
```

All results use the `genet.cli/v1` envelope. `genet schema session.context` and the other schema names are available without a running daemon; dynamic reads require the loopback daemon.

## Reading strategy

Find sessions with `genet session list` (one page of 50 by default; `--limit 1..100` changes its size). Each invocation returns one
summary page and `data.nextCursor` / `data.complete`; pass the opaque cursor back
with `--cursor` and keep the machine, workspace, archive and activity choices.
Page mode supports `--workspace`, `--active` and `--include-archived`; label/source
filters remain available on complete `--active` queries. A page limit is not a total
count, and list paging never reads chat bodies. Complete project history is read by following `nextCursor` until `complete: true`; legacy implicit complete-list flags are refused with migration guidance. Complete current work uses
`--active --include-archived` without a page limit.

For task state only, use `genet session get <id>`: `data.summary` comes
from metadata/current state without opening chat or building its history digest.
The existing `session.get` RPC accepts additive `summaryOnly: true` and returns
the existing `session` reply; the target must advertise `session.summary.v1`.
The CLI refuses unsupported targets instead of silently expanding history.
`--summary` remains a compatibility alias. CLI `get` no longer returns `data.session`: callers needing only status migrate to `data.summary`; callers needing messages use the explicit narrative/round commands below. The workbench RPC snapshot contract is unchanged.

For delivery recovery, use `genet session input-receipts` with the original session and 1–32 distinct message IDs. Send remote queries to the receiving machine with `--machine`. The target must advertise `session.input-receipts.v1`. Read `data.items` in request order and `data.paused` for the session pause. `receiving` records reservation, `queued` records admission, `sent` records entry into delivery, and `handled` records the end of a delivery obligation. A `linked` turn is a recorded association. Business results and any decision to retry still require the original task's evidence. `notFound` means the ID was absent from a readable snapshot. Legacy or ambiguous records report `unknown`, retired sessions report `historyOnly`, and unreadable sessions return an error. `turnOutcome` describes that exact turn when a persisted terminal summary is available: `completed`, `failed`, or `canceled`. A null outcome means terminal evidence is unavailable. The snapshot reads the receipt ledger without opening chat or waking an Agent. A raw turn ID left by an older writer or an incomplete handover is reported as unknown. Recovery retains the original message and holds automatic delivery until an explicit resume when the failed attempt or an unconfirmed handover has not already been acknowledged.

For existing JSON readers, replace `reply.data.session.summary` with `reply.data.summary`; do not catch a missing old field and substitute an empty session. `schema session.get` and `schema session.list` describe these output fields, including the two distinct list continuations: `nextCursor` is passed to `--cursor` for history pages; `cursor` is passed to `--since` for incremental sync. Never interchange them. A sync `reset` discards the old scoped snapshot before applying the returned changes.

`--lean` is a legacy field projection, not a scope. With an explicit `--limit`, `--active` or `--since` it remains supported; bare `--lean` is rejected so an old full-list reader cannot silently treat 50 rows as the complete directory. Label/source filters require `--active` without `--limit`/`--cursor`; for history, filter each page locally and drain the scope before claiming no match. A failed query is unknown, not an empty result, and must not trigger duplicate dispatch.

For historical analysis, start with `inspect`, then use `context` or a small narrative/round page. Follow `nextCursor` backward. Open a trunk only when process detail matters; resolve a blob only from an opaque `blobRefs[].ref` returned by `session trunk`. The CLI does not accept paths or caller-constructed blob offsets.

`--through-round` freezes a historical boundary. Each result identifies its source session, boundary, digest and untrusted status. Context projections carry `ghref:item:<session-id>:<item-id>` references; resolve one with:

```bash
genet session narrative <session-id> --item <item-id>
```

`coverage` distinguishes full history from a clipped/imported view and says whether omitted detail is available through GeneHub, an external source, only the native Agent, or nowhere. Callers must not infer unavailable detail.

## Built-in Skill

`genehub-introspect` (formerly `genehub-session-history`) is a GeneHub read-only introspection built-in Skill compiled into the daemon, materialized under the channel-specific daemon data directory, and injected with the other product Skills as a `{name, description, path}` catalog into every Agent session. The catalog also carries the exact bound front-door CLI path. Third-party Agents read the file; they do not need a native Skill loader. The built-in Agent receives the same directory only so `/skill:genehub-introspect` expands that file without injecting a duplicate catalog.

The Skill is a command navigator: discover `genet capabilities` and `genet schema session.inspect` / `session.context`, then inspect, context, narrative/rounds, and only then trunks/blob. Do not treat `GENEHUB_SESSION_ID` as the source session being analysed. When the boundary is historical, pass `--through-round`.

`/compact` is routed to the built-in Agent's compact control command. It obtains the same deterministic context projection, forces the Skill into a private `Session::in_memory` child run with tools disabled, and appends the resulting cited summary as a compaction entry. The child run creates no session file and never appears in GeneHub history. If model analysis is unavailable, the deterministic projection itself is retained as the fallback.
