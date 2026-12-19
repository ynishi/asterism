# asterism-infra::jobs

Job engine — the apalis worker over `apalis-sqlite`'s queue.

## Contents

- [`AsterismJob`] — the queue payload. A single typed queue holds every
  kind of job; the kind is carried in a slug field.
- [`SqliteJobQueue`] — implementation of the `JobQueue` port from
  `asterism-core`.
- [`start`] — runs apalis' migrations and spawns the worker on a
  tokio task.

## Coexistence with `rusqlite-isle`

`apalis-sqlite` reaches SQLite through `sqlx 0.9`, and the domain
tables are reached through `rusqlite`. The workspace holds the two on
versions that agree on `libsqlite3-sys`, so both stacks link against
a single copy of `sqlite3`. Job persistence tables (`Jobs`, and so
on) are created by `apalis-sqlite`'s migrations inside the same DB
file as the domain tables — they are owned by apalis, and the domain
never mirrors them.

## What is apalis' and what is ours

The schema, the claim / ack / heartbeat / orphan queries and the
worker loop are apalis'. The piece that decides *when* those queries
run, and what happens when one fails, is `JobPoll`: see there for
why `SqliteStorage` is not used as the worker's backend.

## Handlers

[`handlers`] holds the per-kind implementations: `cover_gen`
(modality-specific heuristic), `auto_tag` (keyword extraction + tag
materialisation), and `edge_rebuild` (windowed incremental rebuild via
`plan_edges`). `asset_add`, `persona_import`, and `index_rebuild` are
future work.

## Functions

- `jobs_depth` — Reads [`JobsDepth`] off the apalis `Jobs` table.
- `jobs_snapshot` — Returns a compact snapshot of the apalis `Jobs` table. Groups by
- `open_job_pool` — Opens the sqlx pool used by the job engine. Provided as a helper so
- `open_queue` — Opens the job queue: runs apalis' migrations, creates the
- `start` — Starts the job engine: opens the queue ([`open_queue`]) and spawns a
- `start_workers` — Spawns the worker for an already-opened queue on a tokio task. It

## Types

- `AsterismJob` — Queue payload — the job-kind slug (see [`JobKind::as_str`]) plus a
- `JobDeps` — Dependencies passed in by the caller (`asterism-ui` /
- `JobEnv` — Execution environment handed to worker handlers via apalis' `Data`
- `JobKindSnapshot` — Per-kind slice of the apalis `Jobs` table.
- `JobsDepth` — Queue depth by status — the poll-cheap half of [`jobs_snapshot`].
- `JobsSnapshot` — Snapshot of the apalis `Jobs` table used by the UI progress banner.
- `SqliteJobQueue` — Implementation of `JobQueue` on top of apalis' `Jobs` table.

## Constants

- `JOB_POOL_BUSY_TIMEOUT` — How long a job-pool connection waits on a locked database before

