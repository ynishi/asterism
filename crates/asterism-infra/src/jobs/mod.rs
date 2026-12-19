//! Job engine — the apalis worker over `apalis-sqlite`'s queue.
//!
//! ## Contents
//!
//! - [`AsterismJob`] — the queue payload. A single typed queue holds every
//!   kind of job; the kind is carried in a slug field.
//! - [`SqliteJobQueue`] — implementation of the `JobQueue` port from
//!   `asterism-core`.
//! - [`start`] — runs apalis' migrations and spawns the worker on a
//!   tokio task.
//!
//! ## Coexistence with `rusqlite-isle`
//!
//! `apalis-sqlite` reaches SQLite through `sqlx 0.9`, and the domain
//! tables are reached through `rusqlite`. The workspace holds the two on
//! versions that agree on `libsqlite3-sys`, so both stacks link against
//! a single copy of `sqlite3`. Job persistence tables (`Jobs`, and so
//! on) are created by `apalis-sqlite`'s migrations inside the same DB
//! file as the domain tables — they are owned by apalis, and the domain
//! never mirrors them.
//!
//! ## What is apalis' and what is ours
//!
//! The schema, the claim / ack / heartbeat / orphan queries and the
//! worker loop are apalis'. The piece that decides *when* those queries
//! run, and what happens when one fails, is `JobPoll`: see there for
//! why `SqliteStorage` is not used as the worker's backend.
//!
//! ## Handlers
//!
//! [`handlers`] holds the per-kind implementations: `cover_gen`
//! (modality-specific heuristic), `auto_tag` (keyword extraction + tag
//! materialisation), and `edge_rebuild` (windowed incremental rebuild via
//! `plan_edges`). `asset_add`, `persona_import`, and `index_rebuild` are
//! future work.

pub mod chapter_ffmetadata;
pub mod handlers;
pub mod preview_ffmpeg;
pub mod thumb_ffmpeg;
#[cfg(target_os = "macos")]
pub mod thumb_macos;
#[cfg(target_os = "macos")]
pub mod thumb_video;

use std::sync::Arc;
use std::task::{Context, Poll};

use apalis::prelude::*;
use apalis_core::backend::{BackendConfig, WorkerFilter, finalize::Ephemeral};
use apalis_sqlite::queries;
use tower_layer::Identity;

/// Re-export the sqlx-side pool type so downstream crates (server /
/// Tauri UI) can carry a handle without depending on sqlx themselves.
pub use apalis_sqlite::SqlitePool;
use asterism_core::domain::job::JobKind;
use asterism_core::domain::repository::{JobQueue, ProgressEmitter};
use asterism_core::domain::value::Progress;
use asterism_core::error::DomainError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::dispatch::run_dispatch_run;
use crate::sqlite::repo::{
    SqliteAssetBodyRepository, SqliteAssetCommentRepository, SqliteAssetRepository,
    SqliteEdgeRepository, SqliteModalityRepository, SqliteTagRepository, SqliteThumbRepository,
};

/// Queue payload — the job-kind slug (see [`JobKind::as_str`]) plus a
/// kind-specific JSON payload.
///
/// Apalis' typed storage holds one Rust type per queue, so the kind is a
/// slug field rather than an enum variant. This maps 1:1 to the
/// `(JobKind, Value)` input of the [`JobQueue`] port.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsterismJob {
    /// Job-kind slug (`asset_add`, and so on).
    pub kind: String,
    /// Kind-specific parameters (handlers know how to interpret them).
    pub payload: serde_json::Value,
}

/// Dependencies passed in by the caller (`asterism-ui` /
/// `asterism-server`).
pub struct JobDeps {
    /// Progress emitter — a Tauri emitter in the UI, or a log emitter
    /// where there is no event bus to emit onto.
    pub emitter: Arc<dyn ProgressEmitter>,
    /// Asset repository. Held by concrete type because handlers use the
    /// non-port helpers (`candidates_near`, `set_cover`, `set_keywords`).
    pub assets: SqliteAssetRepository,
    /// Tag repository (used to materialise keywords into channel tags).
    pub tags: SqliteTagRepository,
    /// Edge repository (used to replace constellation edges).
    pub edges: SqliteEdgeRepository,
    /// Thumb cache repository — `thumb_gen` writes resized JPEG
    /// bytes here for a given (asset_id, size_px).
    pub thumbs: SqliteThumbRepository,
    /// Modality master repository — `thumb_gen` / `cover_gen` resolve
    /// `asset.modality` → the master row → its `ContentKind` to decide
    /// thumbnail eligibility and the cover template (kind-driven, no
    /// slug-literal branching).
    pub modalities: SqliteModalityRepository,
    /// Body cache repository (SQLite `asset_body` table) — write
    /// target of the `index_rebuild` handler; source of truth for
    /// the Tantivy projection.
    pub asset_bodies: SqliteAssetBodyRepository,
    /// Comment thread repository — read by `index_rebuild`, which
    /// composes the thread into the asset's derived text (a note left
    /// on a picture is one of the few sentences the library holds
    /// about it). Read-only from here: the write verbs belong to
    /// `AssetCommentService`, which enqueues this job after each one.
    pub comments: SqliteAssetCommentRepository,
    /// Write side of every text index an asset's body feeds — the SQL
    /// trigram index behind the Query-side `text_match` predicate and
    /// the Tantivy index behind Retrieval. Held as the port, not as
    /// `TantivyIndex`, so `index_rebuild` maintains both through one
    /// call and a new index is added at the composition root rather
    /// than in this handler (see `search::fan_out`).
    pub search_index: Arc<dyn asterism_core::domain::repository::AssetIndexer>,
    /// Source-text reader used by `index_rebuild` to resolve the
    /// full body from an asset locator (`<path>` or `<path>#<frag>`).
    pub source_texts: Arc<crate::source_text::FsSourceTextReader>,
    /// Late-bound dispatch runtime — carries the exporter registry
    /// and the `DispatchService`. The cell is initialised **after**
    /// [`start`] returns the queue handle, because the runtime needs
    /// the queue as its re-enqueue port (chicken-and-egg: the queue
    /// exists only after `start`, but `start` needs `JobDeps`). Until
    /// the cell is set, `DispatchRun` jobs skip with a "no runtime"
    /// message. Tests / preview tooling can leave the cell empty.
    pub dispatch: Arc<std::sync::OnceLock<Arc<crate::dispatch::DispatchRunEnv>>>,
    /// Query Group bulk-refresh service — the `query_group_refresh`
    /// handler calls `refresh_for_persona` on it (W4 invalidation).
    /// A support service: the per-group evaluator it drives is
    /// transport-fronted, the sweep is not, so this handle exists here
    /// and on `CoreCtx` and nowhere a request handler can see it.
    pub query_group_refresh: Arc<asterism_core::application_support::QueryGroupRefreshService>,
    /// Query Group invalidator cell — late-bound like [`dispatch`]
    /// (chicken-and-egg: the invalidator enqueues into the queue that
    /// only exists once [`start`] returns). Handlers whose writes
    /// change rule inputs (`auto_tag` / `cover_gen` / `index_rebuild`,
    /// W4-a) notify through it; an empty cell (tests / preview
    /// tooling) degrades to "no refresh", the pre-W4-a behaviour.
    /// The `query_group_refresh` handler itself must NOT notify —
    /// its materialise write is the "job-derived writes are excluded
    /// from the hook" case and notifying would self-trigger a
    /// refresh loop.
    pub query_group_invalidator: Arc<
        std::sync::OnceLock<
            asterism_core::application::query_group_invalidation::QueryGroupInvalidator,
        >,
    >,
    /// Retention sweep cell — the `trash_purge` handler drives
    /// `purge_expired` through it rather than reimplementing the sweep
    /// on the raw repositories, so the retention period and the
    /// search-document lifecycle stay in one place. A support service:
    /// scheduled destruction of aged rows has no wire surface, and the
    /// user-facing single-row `AssetService::purge` (which refuses
    /// anything not already trashed) is the verb the transports get
    /// instead. Still a cell so a test / preview harness can leave it
    /// unbound, which degrades to "no sweep" — the queue dependency
    /// that originally forced the late binding is gone.
    pub retention_service:
        Arc<std::sync::OnceLock<Arc<asterism_core::application_support::RetentionService>>>,
    /// Series axis — the registered rules and the keys derived under
    /// them. `series_derive` reads both halves through this and writes
    /// one; nothing else in the job engine touches it.
    ///
    /// Held by concrete type like the repositories above rather than as
    /// `Arc<dyn SeriesRepository>`: the handler needs no other
    /// implementation, and the port exists for the direction of the
    /// dependency, not to make this field polymorphic.
    pub series: crate::sqlite::repo::SqliteSeriesRepository,
    /// Observation streams — the `observation_sweep` handler expires
    /// rows past their stream's retention through this. Not a cell:
    /// unlike the services above it needs nothing but the isle, which
    /// exists before the queue does.
    pub observations: crate::observe::ObservationStore,
    /// The bands of marks over a material, and the chapters inside one
    /// — the two ports `chapter_scan` hands to
    /// `application_support::replace_imported_chapters`.
    ///
    /// Both, because that function resolves the imported band through
    /// the first and replaces its contents through the second, and
    /// splitting the pair would let a caller hold one without the other
    /// — which is a caller that can name a band it cannot fill.
    ///
    /// Held by concrete type like the repositories above, for the same
    /// reason: no other implementation is wanted here, and the port
    /// exists for the direction of the dependency rather than to make
    /// this field polymorphic.
    pub material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository,
    /// See [`material_layers`](Self::material_layers).
    pub chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository,
    /// Where `preview_gen` writes video preview renditions
    /// (`<profile>/previews/`). Passed explicitly rather than resolved
    /// from the active profile so a test that sandboxes the database
    /// sandboxes the renditions with it (the same reasoning as the
    /// Tantivy index override).
    pub previews_dir: std::path::PathBuf,
    /// Writes the AI disclosure into a file this library produced — the
    /// one thing `disclosure_stamp` does.
    ///
    /// A cell, and empty is a supported state: a build that has not
    /// decided whether it wants its exports rewritten leaves it unset,
    /// and the handler skips with a message rather than failing. That
    /// is the same shape [`dispatch`](Self::dispatch) uses, for a
    /// different reason — this one is not late-bound, it is optional.
    pub disclosure: Arc<
        std::sync::OnceLock<Arc<asterism_core::application::disclosure_service::DisclosureService>>,
    >,
    /// Stored feature vectors (#112) — write target of `visual_feature`,
    /// scan source of `visual_edge_rebuild`. Held by concrete type like
    /// the repositories above.
    pub visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository,
    /// Scored tag suggestions (#112, P3) — `visual_tag_suggest` writes
    /// the `suggested` rows; a person's rulings arrive through the
    /// application service, never through a job.
    pub tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository,
    /// The Tag-name embedding cache (#112, P3), filled lazily by
    /// `visual_tag_suggest`.
    pub tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository,
    /// The encoder cell — empty is the supported no-model state, the
    /// same shape as [`disclosure`](Self::disclosure): a profile with no
    /// model package placed leaves it unset, the two visual jobs skip
    /// with a message, and everything else behaves as before the
    /// feature existed. Bound at startup (or after a model install) by
    /// the composition root.
    pub visual_encoder:
        Arc<std::sync::OnceLock<Arc<dyn asterism_core::domain::visual::VisualEncoder>>>,
    /// The promoted trained head (#132), bound once at startup beside
    /// the encoder from the `heads/` pointer. Unset means the
    /// zero-shot pass scores — no package, no promotion, or a
    /// promoted head that failed verification (which the composition
    /// root warns about rather than failing startup over).
    pub tag_head: Arc<std::sync::OnceLock<Arc<asterism_core::domain::tag_head::BoundTagHead>>>,
}

/// Execution environment handed to worker handlers via apalis' `Data`
/// extractor. Built by [`start`] from the caller-supplied [`JobDeps`] and
/// a queue handle used for chain-enqueue.
pub struct JobEnv {
    /// Caller-supplied dependencies.
    pub deps: JobDeps,
    /// Queue handle used to chain jobs (for example `auto_tag` enqueues
    /// `edge_rebuild` after its keywords land).
    pub queue: SqliteJobQueue,
}

/// The `Jobs.job_type` every row of this queue carries.
///
/// The type's name because that is what apalis derived for a typed
/// storage, so the rows a profile already holds stay in this queue.
fn queue_name() -> &'static str {
    std::any::type_name::<AsterismJob>()
}

/// Implementation of `JobQueue` on top of apalis' `Jobs` table.
#[derive(Clone)]
pub struct SqliteJobQueue {
    pool: SqlitePool,
}

#[async_trait]
impl JobQueue for SqliteJobQueue {
    async fn enqueue(
        &self,
        kind: JobKind,
        payload: serde_json::Value,
    ) -> Result<String, DomainError> {
        self.enqueue_with_priority(kind, payload, 0).await
    }

    async fn enqueue_with_priority(
        &self,
        kind: JobKind,
        payload: serde_json::Value,
        priority: i32,
    ) -> Result<String, DomainError> {
        let infra =
            |e: &dyn std::fmt::Display| DomainError::Infra(anyhow::anyhow!("job push failed: {e}"));
        let job = serde_json::to_vec(&AsterismJob {
            kind: kind.as_str().to_string(),
            payload,
        })
        .map_err(|e| infra(&e))?;
        // Named here rather than left to `push_tasks`, which generates
        // one and does not say which.
        let task_id = ulid::Ulid::generate();
        // Higher = claimed first. apalis' priority is unsigned; nothing
        // asks for below-normal, and a caller that did gets normal.
        let task = TaskBuilder::new(job)
            .task_id(TaskId::from_ulid(task_id))
            .priority(usize::try_from(priority).unwrap_or(0))
            .build();
        let mut conn = self.pool.acquire().await.map_err(|e| infra(&e))?;
        queries::push_tasks(&mut *conn, queue_name(), &[task])
            .await
            .map_err(|e| infra(&e))?;
        Ok(task_id.to_string())
    }

    async fn has_pending_batch(&self, kind: JobKind) -> Result<bool, DomainError> {
        // `Pending` only, per the trait contract: a claimed row may be
        // one a crash left behind, and counting it would suppress the
        // startup backfill until the orphan sweep hands it back (see
        // [`ORPHANED_AFTER`]). Served by `idx_jobs_kind_status`
        // (kind-expression prefix).
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM Jobs \
              WHERE json_extract(CAST(job AS TEXT), '$.kind') = ? \
                AND status = 'Pending' \
                AND json_extract(CAST(job AS TEXT), '$.payload.batch') = 1",
        )
        .bind(kind.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Infra(anyhow::anyhow!("pending batch probe failed: {e}")))?;
        Ok(count > 0)
    }
}

/// How a run ended. Four outcomes, not two: a kind with no handler
/// neither succeeded nor failed, and a run that unwound produced no
/// verdict at all. Collapsing either into success or failure would
/// make "how often does this fail" unanswerable — the question
/// `JobLog` exists to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobOutcome {
    /// The handler ran and returned.
    Completed,
    /// The handler ran and returned an error.
    Failed,
    /// No handler ran: the kind is unimplemented, unknown, or its
    /// runtime was not configured.
    Skipped,
    /// The run did not reach its verdict — the handler panicked, or
    /// the task was dropped mid-flight. Recorded by [`RunRecord`]'s
    /// `Drop`, which is the only path that survives an unwind.
    Panicked,
}

impl JobOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            JobOutcome::Completed => "completed",
            JobOutcome::Failed => "failed",
            JobOutcome::Skipped => "skipped",
            JobOutcome::Panicked => "panicked",
        }
    }

    /// Classifies one run that reached its end.
    ///
    /// `skipped` is decided by the dispatch arm rather than inferred
    /// from the returned message: the no-handler arms return `Ok` so
    /// the queue row settles, and reading their prose to tell them
    /// apart would make the classification a function of wording.
    const fn of(handler_failed: bool, skipped: bool) -> Self {
        match (skipped, handler_failed) {
            (true, _) => JobOutcome::Skipped,
            (false, true) => JobOutcome::Failed,
            (false, false) => JobOutcome::Completed,
        }
    }
}

/// Emits the `JobLog` row for one run, from `Drop`.
///
/// A plain call after the handler would miss exactly the runs most
/// worth recording: a panicking handler unwinds past it, leaving no
/// trace of which job it was or how long it ran. `Drop` runs on the
/// unwind, so the row exists either way. The panic itself is not
/// swallowed here: it carries on to [`run_job`], which settles the
/// queue row and reports it.
struct RunRecord {
    task_id: String,
    job_kind: String,
    attempt: i64,
    started: std::time::Instant,
    /// Set on the normal path. Still `None` at drop time means the run
    /// never reached a verdict.
    outcome: Option<JobOutcome>,
    detail: String,
}

impl Drop for RunRecord {
    fn drop(&mut self) {
        let outcome = self.outcome.unwrap_or(JobOutcome::Panicked);
        // `{stream}.{object}.{action}` — the name identifies the
        // record's type, and the columns beside it are what queries
        // group by. Both come from these two fields, so the name and
        // the columns cannot disagree.
        let event = format!("job.{}.{}", self.job_kind, outcome.as_str());
        tracing::info!(
            event = %event,
            task_id = %self.task_id,
            job_kind = %self.job_kind,
            outcome = outcome.as_str(),
            attempt = self.attempt,
            duration_ms = self.started.elapsed().as_millis() as i64,
            detail = %self.detail,
            "job run finished"
        );
    }
}

/// Worker entry point — dispatches on the kind slug to the matching
/// handler in [`handlers`].
///
/// Handler failures surface as a progress message; the job itself is
/// still reported as complete. v1 has no retry policy; every handler is
/// designed to be recoverable from persisted state (for example, a null
/// cover can be re-enqueued).
///
/// Every run that reaches this function appends one `JobLog` row (see
/// [`RunRecord`], which emits from `Drop` so an unwinding run is still
/// recorded). This is the only place every job passes through, and
/// apalis' `Jobs` table keeps state rather than history — so without
/// this row, "how long did `cover_gen` take yesterday" and "how often
/// does `auto_tag` fail" have no answer.
///
/// Two limits on that coverage, stated plainly because a log people
/// trust to be complete is worse than one they know the edges of:
///
/// - A run whose process is killed mid-flight leaves no row. `Drop`
///   needs an unwind, and `SIGKILL` does not give one.
/// - A handler that returns `Ok` after doing nothing (its subject was
///   already gone, its cell was unbound) is recorded as `completed`,
///   because that is what it reported. Distinguishing those would mean
///   handlers returning an outcome rather than a message.
///
/// The record goes out through `tracing`. That keeps the durable write
/// off this task, though the stderr layer on the same event is still a
/// synchronous write here.
async fn handle_asterism_job(job: AsterismJob, task_id: &TaskId, attempt: usize, env: &JobEnv) {
    // Emits on the way out, whichever way that is.
    let mut record = RunRecord {
        task_id: task_id.to_string(),
        job_kind: job.kind.clone(),
        // apalis increments before calling us, so this is 1 on a first
        // run. It counts *claims*, not retries: nothing here re-queues
        // on failure, so a value above 1 means an earlier claim was
        // handed back by the orphan sweep — the one trace an
        // interrupted run leaves behind.
        attempt: attempt as i64,
        started: std::time::Instant::now(),
        outcome: None,
        detail: String::new(),
    };
    // `Skipped` is decided here rather than inferred from the message:
    // these arms return `Ok` so the queue row settles, but nothing ran.
    let (result, skipped) = match JobKind::parse(&job.kind) {
        Ok(JobKind::CoverGen) => (handlers::cover_gen(env, &job.payload).await, false),
        Ok(JobKind::ThumbGen) => (handlers::thumb_gen(env, &job.payload).await, false),
        Ok(JobKind::AutoTag) => (handlers::auto_tag(env, &job.payload).await, false),
        Ok(JobKind::EdgeRebuild) => (handlers::edge_rebuild(env, &job.payload).await, false),
        Ok(JobKind::SessionRebuild) => (handlers::session_rebuild(env, &job.payload).await, false),
        Ok(JobKind::IndexRebuild) => (handlers::index_rebuild(env, &job.payload).await, false),
        Ok(JobKind::MaterialText) => (handlers::material_text(env, &job.payload).await, false),
        Ok(JobKind::DispatchRun) => match env.deps.dispatch.get() {
            Some(rt) => (run_dispatch_run(rt, &job.payload).await, false),
            None => (
                Ok("dispatch_run skipped: no runtime configured".to_string()),
                true,
            ),
        },
        Ok(JobKind::QueryGroupRefresh) => (
            handlers::query_group_refresh(env, &job.payload).await,
            false,
        ),
        Ok(JobKind::ObservationSweep) => {
            (handlers::observation_sweep(env, &job.payload).await, false)
        }
        Ok(JobKind::MaterialHash) => (handlers::material_hash(env, &job.payload).await, false),
        Ok(JobKind::AssetDims) => (handlers::asset_dims(env, &job.payload).await, false),
        Ok(JobKind::DuplicateScan) => (handlers::duplicate_scan(env, &job.payload).await, false),
        Ok(JobKind::SeriesDerive) => (handlers::series_derive(env, &job.payload).await, false),
        Ok(JobKind::AssetFold) => (handlers::asset_fold(env, &job.payload).await, false),
        Ok(JobKind::PreviewGen) => (handlers::preview_gen(env, &job.payload).await, false),
        Ok(JobKind::ChapterScan) => (handlers::chapter_scan(env, &job.payload).await, false),
        Ok(JobKind::DisclosureStamp) => match env.deps.disclosure.get() {
            Some(_) => (handlers::disclosure_stamp(env, &job.payload).await, false),
            // Same shape as `DispatchRun` above: an unbound cell means
            // nothing was stamped, so it classifies as skipped rather
            // than as a run that did its work.
            None => (
                Ok("disclosure_stamp skipped: no writer configured".to_string()),
                true,
            ),
        },
        Ok(JobKind::TrashPurge) => match env.deps.retention_service.get() {
            Some(_) => (handlers::trash_purge(env, &job.payload).await, false),
            // Same shape as `DispatchRun` above — an unbound cell means
            // no sweep ran, so it must classify the same way.
            None => (handlers::trash_purge(env, &job.payload).await, true),
        },
        // Ungated, unlike the visual jobs below: a perceptual
        // fingerprint is pixels and arithmetic, so a profile that binds
        // no model still has its copies recognised.
        Ok(JobKind::PerceptualHash) => (handlers::perceptual_hash(env, &job.payload).await, false),
        Ok(JobKind::NearDuplicateRebuild) => (
            handlers::near_duplicate_rebuild(env, &job.payload).await,
            false,
        ),
        // The jobs below all need a configured encoder — for the
        // vectors, and for knowing *which* model's vectors to scan. An
        // unbound cell classifies as skipped, the `DisclosureStamp`
        // shape. The first of them encodes text rather than pixels and
        // is gated for the same reason: there is nothing to encode
        // with until a model is bound.
        Ok(JobKind::WordsFeature) => match env.deps.visual_encoder.get() {
            Some(_) => (handlers::words_feature(env, &job.payload).await, false),
            None => (
                Ok("words_feature skipped: no model configured".to_string()),
                true,
            ),
        },
        Ok(JobKind::VisualFeature) => match env.deps.visual_encoder.get() {
            Some(_) => (handlers::visual_feature(env, &job.payload).await, false),
            None => (
                Ok("visual_feature skipped: no model configured".to_string()),
                true,
            ),
        },
        Ok(JobKind::VisualEdgeRebuild) => match env.deps.visual_encoder.get() {
            Some(_) => (
                handlers::visual_edge_rebuild(env, &job.payload).await,
                false,
            ),
            None => (
                Ok("visual_edge_rebuild skipped: no model configured".to_string()),
                true,
            ),
        },
        // Gated like the visual jobs: the trainer's corpus is the
        // vectors and rulings under the bound encoder's identity.
        Ok(JobKind::HeadTrain) => match env.deps.visual_encoder.get() {
            Some(_) => (handlers::head_train(env, &job.payload).await, false),
            None => (
                Ok("head_train skipped: no model configured".to_string()),
                true,
            ),
        },
        // Gated the same way: a pulled head is verified against the
        // bound encoder's identity, and with none bound there is
        // nothing to verify against.
        Ok(JobKind::HeadPull) => match env.deps.visual_encoder.get() {
            Some(_) => (handlers::head_pull(env, &job.payload).await, false),
            None => (
                Ok("head_pull skipped: no model configured".to_string()),
                true,
            ),
        },
        Ok(JobKind::VisualTagSuggest) => match env.deps.visual_encoder.get() {
            Some(_) => (handlers::visual_tag_suggest(env, &job.payload).await, false),
            None => (
                Ok("visual_tag_suggest skipped: no model configured".to_string()),
                true,
            ),
        },
        // Batched `asset_add` and `persona_import` are future work.
        Ok(other) => (
            Ok(format!("{} handler not implemented yet", other.as_str())),
            true,
        ),
        Err(_) => (Ok(format!("unknown job kind skipped: {}", job.kind)), true),
    };
    let ok = result.is_ok();
    record.outcome = Some(JobOutcome::of(result.is_err(), skipped));
    record.detail = match &result {
        Ok(message) => message.clone(),
        Err(err) => err.to_string(),
    };
    let message = match result {
        Ok(message) => format!("{}: {message}", job.kind),
        Err(err) => format!("{} failed: {err}", job.kind),
    };
    // Emitter failures must not tear the job down — progress delivery is
    // best-effort (see the `ProgressEmitter` doc).
    let _ = env
        .deps
        .emitter
        .emit(
            &task_id.to_string(),
            Progress {
                current: 1,
                total: Some(1),
                message: Some(message),
            },
        )
        .await;
    // Also fire a compact per-kind broadcast so the UI can drive a
    // live "N cover_gen done, M edge_rebuild done" ticker without
    // subscribing to every individual task id. Silent on emit
    // failure — the per-job event above already ran.
    let _ = env
        .deps
        .emitter
        .broadcast(
            "jobs:tick",
            serde_json::json!({
                "kind": job.kind,
                "ok": ok,
            }),
        )
        .await;
}

/// Per-kind slice of the apalis `Jobs` table.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct JobKindSnapshot {
    /// Every persisted row for this kind.
    pub total: u64,
    /// Rows in `Done` state.
    pub done: u64,
    /// Rows in `Pending` state (queued, not picked up yet).
    pub pending: u64,
    /// Rows a worker has claimed (`Queued` or `Running`).
    pub running: u64,
    /// Rows in `Failed` state.
    pub failed: u64,
}

/// Snapshot of the apalis `Jobs` table used by the UI progress banner.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct JobsSnapshot {
    /// Every persisted row, regardless of status.
    pub total: u64,
    /// Rows in `Done` state.
    pub done: u64,
    /// Rows in `Pending` state (queued, not picked up yet).
    pub pending: u64,
    /// Rows a worker has claimed (`Queued` or `Running`).
    pub running: u64,
    /// Rows in `Failed` state (retry / dead-letter path).
    pub failed: u64,
    /// Per-kind breakdown so the banner can show
    /// `cover_gen 512/512, edge_rebuild 200/500 pending 300`.
    pub by_kind: std::collections::BTreeMap<String, JobKindSnapshot>,
}

/// Queue depth by status — the poll-cheap half of [`jobs_snapshot`].
///
/// No `by_kind`, and so no `json_extract` over every row: this is one
/// indexed `GROUP BY status` (`idx_jobs_status`) and nothing else.
/// [`jobs_snapshot`] pays for the kind × status pass whenever anything
/// is in flight, which is 1.15-1.27 s per call at 368 k accumulated
/// rows [measured 2026-07-21, sqlx slow-statement WARN] — affordable for a
/// 3-second banner poll that only runs while a person is watching, and
/// not affordable for a bench driver polling a 5,000-file import to
/// completion. Kept as a second function
/// rather than as a flag on the first so the expensive path cannot be
/// reached by forgetting an argument.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct JobsDepth {
    /// Rows in `Pending` state (queued, not picked up yet).
    pub pending: u64,
    /// Rows a worker has claimed (`Queued` or `Running`).
    pub running: u64,
    /// Rows in `Done` state.
    pub done: u64,
    /// Rows in `Failed` state (retry / dead-letter path).
    pub failed: u64,
}

/// Reads [`JobsDepth`] off the apalis `Jobs` table.
///
/// A claim writes `Queued`, and that is where a row stays until its run
/// ends: `JobPoll` claims one job when a worker slot is free, so
/// there is no claimed-but-waiting state worth a second write. Both
/// `Queued` and `Running` therefore count as running.
///
/// `Killed` rows count towards none of the four fields, the
/// same way [`jobs_snapshot`] leaves them out of its four counters. A
/// drain check therefore asks `pending + running == 0`: those are the
/// two states that still owe work.
pub async fn jobs_depth(pool: &SqlitePool) -> Result<JobsDepth, DomainError> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as::<_, (String, i64)>("SELECT status, COUNT(*) FROM Jobs GROUP BY status")
            .fetch_all(pool)
            .await
            .map_err(|e| DomainError::Infra(anyhow::anyhow!("jobs_depth: {e}")))?;
    let mut depth = JobsDepth::default();
    for (status, count) in rows {
        let n = count.max(0) as u64;
        match status.as_str() {
            "Pending" => depth.pending += n,
            "Queued" | "Running" => depth.running += n,
            "Done" => depth.done += n,
            "Failed" => depth.failed += n,
            _ => {}
        }
    }
    Ok(depth)
}

/// Returns a compact snapshot of the apalis `Jobs` table. Groups by
/// status and by kind so the UI banner can render a "N total, K
/// done" gauge and — if space allows — per-kind chips.
pub async fn jobs_snapshot(pool: &SqlitePool) -> Result<JobsSnapshot, DomainError> {
    let mut snap = JobsSnapshot::default();

    // Status roll-up. `Jobs.status` is a text column; the values
    // apalis writes are `Pending`, `Queued`, `Running`, `Done`,
    // `Failed` and `Killed`. `Killed` falls into `total` only.
    let rows: Vec<(String, i64)> =
        sqlx::query_as::<_, (String, i64)>("SELECT status, COUNT(*) FROM Jobs GROUP BY status")
            .fetch_all(pool)
            .await
            .map_err(|e| DomainError::Infra(anyhow::anyhow!("jobs_snapshot status: {e}")))?;
    for (status, count) in rows {
        let n = count.max(0) as u64;
        snap.total += n;
        match status.as_str() {
            "Done" => snap.done += n,
            "Pending" => snap.pending += n,
            "Queued" | "Running" => snap.running += n,
            "Failed" => snap.failed += n,
            _ => {}
        }
    }

    // Idle fast-path: with no pending / running / failed rows there is
    // no active kind for the UI banner to render (its gauge filter is
    // exactly `pending + running + failed > 0`), so skip the kind ×
    // status pass entirely. This is the steady state outside import
    // bursts — the poll then costs one indexed status roll-up only.
    if snap.pending + snap.running + snap.failed == 0 {
        return Ok(snap);
    }

    // Kind × status roll-up. `Jobs.job` is a JSON blob whose top-
    // level `kind` field carries the slug (`cover_gen`, `thumb_gen`,
    // …). Grouping by both dims once here saves the UI from
    // building the picture out of the flat status roll-up. Served
    // index-only by `idx_jobs_kind_status` (created in [`start`]).
    let kind_rows: Vec<(Option<String>, String, i64)> =
        sqlx::query_as::<_, (Option<String>, String, i64)>(
            "SELECT json_extract(CAST(job AS TEXT), '$.kind'), status, COUNT(*) \
             FROM Jobs GROUP BY json_extract(CAST(job AS TEXT), '$.kind'), status",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| DomainError::Infra(anyhow::anyhow!("jobs_snapshot kind: {e}")))?;
    for (kind, status, count) in kind_rows {
        let Some(k) = kind else { continue };
        let entry = snap.by_kind.entry(k).or_default();
        let n = count.max(0) as u64;
        entry.total += n;
        match status.as_str() {
            "Done" => entry.done += n,
            "Pending" => entry.pending += n,
            "Queued" | "Running" => entry.running += n,
            "Failed" => entry.failed += n,
            _ => {}
        }
    }
    Ok(snap)
}

/// How long a job-pool connection waits on a locked database before
/// its statement fails with `SQLITE_BUSY`.
///
/// Longer than the catalogue connections' timeout (`sqlite::open`)
/// because the two share one file, and SQLite has one write lock per
/// file: every claim, ack and enqueue here queues behind whatever
/// catalogue transaction a handler or a request is holding, and behind
/// the other process's writes too. This pool used to take sqlx's
/// default of 5 s, and a Windows CI runner exceeded it — a claim waited
/// 5.5 s and failed (#309, run 36533184789). A statement that fails is
/// run again (`JobPoll`, `run_job`), so this does not decide whether
/// the queue survives a held lock. It decides how often one is reported.
///
/// Giving the queue a file of its own would remove the contention
/// rather than wait it out, but it moves `Jobs` out from under every
/// profile that already has rows in it, which is a migration and not a
/// timeout.
pub const JOB_POOL_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Opens the sqlx pool used by the job engine. Provided as a helper so
/// consumers (the Tauri UI, and the tests that build a core) do not
/// need to import sqlx directly. The pool shares the on-disk file with the isle backend
/// (they run on separate connection stacks under WAL), and waits
/// [`JOB_POOL_BUSY_TIMEOUT`] on a locked database.
pub async fn open_job_pool(db_path: &std::path::Path) -> Result<SqlitePool, DomainError> {
    connect_job_pool(db_path, JOB_POOL_BUSY_TIMEOUT).await
}

/// [`open_job_pool`] with the busy timeout named, so a test can make a
/// held lock outlast it in milliseconds rather than half a minute.
async fn connect_job_pool(
    db_path: &std::path::Path,
    busy_timeout: std::time::Duration,
) -> Result<SqlitePool, DomainError> {
    use std::str::FromStr;
    let options =
        sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", db_path.display()))
            .map_err(|e| DomainError::Infra(anyhow::anyhow!("job pool path invalid: {e}")))?
            .create_if_missing(true)
            // What the catalogue's own connections run under. Set on the
            // connection rather than by `SqliteStorage::setup`, which
            // turns `synchronous` off for the file they share.
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(busy_timeout);
    SqlitePool::connect_with(options)
        .await
        .map_err(|e| DomainError::Infra(anyhow::anyhow!("job pool open failed: {e}")))
}

/// Opens the job queue: runs apalis' migrations, creates the
/// snapshot-poll indexes, and wraps the pool in a [`SqliteJobQueue`].
///
/// The migrations are run directly rather than through
/// `SqliteStorage::setup`, which first sets `synchronous = OFF` on the
/// pool it is given. This pool's file is the catalogue, where a power
/// cut under that setting can corrupt the database.
///
/// This is the enqueue-only half of [`start`] — no worker is
/// spawned, so the returned queue can push jobs but nothing in this
/// process consumes them. Used by read-only consumers (the standalone
/// server) that share the apalis DB with a worker-running process (the
/// Tauri UI) which drains the queue.
pub async fn open_queue(pool: SqlitePool) -> Result<SqliteJobQueue, DomainError> {
    apalis_sqlite::SqliteStorage::<()>::migrations()
        // The migration table is per file, not per crate, so a version
        // in it this list does not know is not evidence of a problem.
        .set_ignore_missing(true)
        .run(&pool)
        .await
        .map_err(|e| DomainError::Infra(anyhow::anyhow!("job storage setup failed: {e}")))?;
    // Snapshot-poll indexes on the apalis-owned `Jobs` table (see
    // [`jobs_snapshot`]): a plain status index for the roll-up and an
    // expression index matching the exact expression the kind×status
    // GROUP BY uses. The cast is part of it: the column is a BLOB, and
    // SQLite reads a BLOB handed to a JSON function as JSONB. Without them the 3-second UI poll
    // full-scanned the table — 1.15-1.27 s/poll at 368 k accumulated
    // Done rows [measured 2026-07-21, sqlx slow-statement WARN]. Created
    // here every boot (idempotent) rather than in the schema migration
    // chain: `Jobs` only exists after the migrations above, and
    // an apalis upgrade that recreates the table would silently drop
    // migration-made indexes. The claim query needs none from here;
    // apalis' migrations bring `idx_jobs_pending` and
    // `idx_jobs_failed`, one per branch of it.
    for ddl in [
        "CREATE INDEX IF NOT EXISTS idx_jobs_status ON Jobs(status)",
        "CREATE INDEX IF NOT EXISTS idx_jobs_kind_status \
             ON Jobs(json_extract(CAST(job AS TEXT), '$.kind'), status)",
    ] {
        sqlx::query(ddl)
            .execute(&pool)
            .await
            .map_err(|e| DomainError::Infra(anyhow::anyhow!("jobs index setup failed: {e}")))?;
    }
    Ok(SqliteJobQueue { pool })
}

/// Spawns the worker for an already-opened queue on a tokio task. It
/// runs for the lifetime of the process; graceful
/// shutdown is a future addition.
///
/// Split out of [`start`] so consumers can choose enqueue-only
/// ([`open_queue`] alone) versus enqueue + consume ([`open_queue`] +
/// this).
pub fn start_workers(queue: SqliteJobQueue, deps: JobDeps, concurrency: Option<usize>) {
    let pool = queue.pool.clone();
    let env = JobEnv { deps, queue };
    // Parallelism: the caller resolves the requested worker count (the
    // `jobs.concurrency` setting, whose layer stack the settings
    // service owns). `None` means "you decide" — pick
    // `available_parallelism`, falling back to 4 when the OS refuses to
    // answer.
    //
    // Reading the environment here directly is deliberately gone: two
    // layers reading the same knob would disagree the moment a value
    // was stored in the database.
    let concurrency = concurrency.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    });
    // A name of its own per start. The worker's row is what an orphan
    // sweep reads to tell a live claim from a dead one, and apalis
    // refuses to register a name that was seen within the last
    // heartbeat — which a fixed one would be on every quick restart.
    let name = format!("asterism-jobs-{}", ulid::Ulid::generate());
    let run = RunEnv {
        env: Arc::new(env),
        worker: Arc::from(name.as_str()),
    };
    let worker = WorkerBuilder::new(name.as_str())
        .backend(JobPoll::new(pool))
        .concurrency(concurrency)
        .data(run)
        .on_event(log_worker_event)
        .build(run_job);
    tokio::spawn(async move {
        let ended = worker.run().await;
        // Nothing asks this worker to stop and its backend never ends,
        // so this line means the queue is no longer being worked.
        tracing::error!(
            event = "diag.jobs.worker_stopped",
            worker = %name,
            error = ended.err().map(|e| e.to_string()).unwrap_or_default(),
            "job worker stopped; queued jobs wait for the next start"
        );
    });
}

/// How long an idle worker waits before asking for a job again.
const CLAIM_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a claim or an ack that failed waits before it is run again.
/// It paces a failure that recurs at once — a database that stays
/// unreachable — so that retrying is not all the process does. Waiting
/// for a held lock is [`JOB_POOL_BUSY_TIMEOUT`]'s job.
const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// How often the worker's row is marked as seen.
const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a worker goes unseen before its claims are handed back to
/// the queue. Two heartbeats, so one late beat is not a death.
const ORPHANED_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// The worker's backend: claims jobs, and keeps claiming when a claim
/// fails.
///
/// `SqliteStorage` is itself a backend, and is not used as one. Its
/// claims, acks and heartbeats share one poller, and a failure of any —
/// one statement that met a locked database past the busy timeout — ends
/// it for good: the worker returns an error and stops, the handlers
/// still running are dropped where they stand, and acks not yet written
/// are lost (apalis-core 1.4.0, `backend/persistence`). Restarting the
/// worker from outside brings the queue back but not those runs, which
/// the orphan sweep hands out a second time. The catalogue shares this
/// file, so a locked database is a thing that happens rather than a
/// fault (#309), and a `dispatch_run` cut off halfway and run again is
/// not a price for it.
///
/// So the queries are apalis' and their failures are handled here. A
/// failed claim changed nothing, being one `UPDATE … RETURNING`, and is
/// run again after [`RETRY_DELAY`]. A failed heartbeat is logged and the
/// next one is on its way. A failed ack is retried by [`run_job`]. None
/// of the three reaches the worker, so this backend has no error to
/// report and its stream does not end.
///
/// One job is claimed at a time, and only when the concurrency limit
/// has a free slot, so a claimed row is a running one and nothing waits
/// in memory for a crash to lose.
struct JobPoll {
    pool: SqlitePool,
    config: apalis_sqlite::Config,
    /// Opened on the first poll, which is the first time the worker's
    /// own context is in reach.
    claims: Option<futures::stream::BoxStream<'static, Task<AsterismJob>>>,
}

impl JobPoll {
    fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            config: apalis_sqlite::Config::default()
                .queue(queue_name())
                .batch_size(1)
                .heartbeat_interval(HEARTBEAT_INTERVAL),
            claims: None,
        }
    }
}

impl Backend for JobPoll {
    type Task = Task<AsterismJob>;
    type Error = std::convert::Infallible;

    fn poll_ready(
        &mut self,
        _cx: &mut Context<'_>,
        _worker: &WorkerContext,
    ) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_next(
        &mut self,
        cx: &mut Context<'_>,
        worker: &WorkerContext,
    ) -> Poll<Option<Result<Self::Task, Self::Error>>> {
        use futures::StreamExt as _;

        let claims = self.claims.get_or_insert_with(|| {
            let claimer = Claimer {
                pool: self.pool.clone(),
                config: self.config.clone(),
                worker: worker.clone(),
                heartbeat: None,
            };
            futures::stream::unfold(claimer, |mut claimer| async move {
                let task = claimer.next().await;
                Some((task, claimer))
            })
            .boxed()
        });
        claims.poll_next_unpin(cx).map(|task| task.map(Ok))
    }

    fn poll_close(
        &mut self,
        _cx: &mut Context<'_>,
        _worker: &WorkerContext,
    ) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

impl BackendConfig for JobPoll {
    type Args = AsterismJob;
    type Id = ulid::Ulid;
    /// The task carries the job itself rather than bytes for a codec;
    /// [`Claimer`] decodes.
    type Kind = Ephemeral;
    type Config = apalis_sqlite::Config;
    /// None: the ack belongs to [`run_job`], which can retry it.
    type Layer = Identity;

    fn config(&self) -> &Self::Config {
        &self.config
    }

    fn middleware(&mut self, _worker: &mut WorkerContext) -> Self::Layer {
        Identity::new()
    }
}

/// The state behind [`JobPoll`]'s stream.
struct Claimer {
    pool: SqlitePool,
    config: apalis_sqlite::Config,
    worker: WorkerContext,
    /// `None` until the worker's row exists. A claim writes `lock_by`,
    /// a foreign key onto that row, so there is no claiming before it.
    /// A `JoinSet` because dropping it ends the heartbeat with the
    /// stream.
    heartbeat: Option<tokio::task::JoinSet<()>>,
}

impl Claimer {
    /// The next job, however long that takes and whatever fails on the
    /// way to it.
    async fn next(&mut self) -> Task<AsterismJob> {
        loop {
            match self.claim().await {
                Ok(Some(task)) => return task,
                Ok(None) => tokio::time::sleep(CLAIM_INTERVAL).await,
                Err(error) => {
                    tracing::warn!(
                        event = "diag.jobs.claim_failed",
                        worker = self.worker.name(),
                        error = %error,
                        cause = %error_causes(&error),
                        "could not claim a job; trying again"
                    );
                    tokio::time::sleep(RETRY_DELAY).await;
                }
            }
        }
    }

    async fn claim(&mut self) -> Result<Option<Task<AsterismJob>>, apalis_sqlite::Error> {
        if self.heartbeat.is_none() {
            queries::register_worker(&self.pool, &self.config, &self.worker, "asterism").await?;
            let mut heartbeat = tokio::task::JoinSet::new();
            heartbeat.spawn(keep_alive(
                self.pool.clone(),
                self.config.clone(),
                self.worker.clone(),
            ));
            self.heartbeat = Some(heartbeat);
        }
        let claimed = queries::fetch_next(&self.pool, &self.config, &self.worker).await?;
        let Some(task) = claimed.into_iter().next() else {
            return Ok(None);
        };
        let (job, ctx) = task.take();
        match serde_json::from_slice(&job) {
            Ok(job) => Ok(Some(Task::new_with_ctx(job, ctx))),
            Err(error) => {
                // `Killed`, because `Failed` with attempts to spare is
                // claimed again and would not decode then either.
                if let Some(task_id) = ctx.task_id() {
                    ack(
                        &self.pool,
                        self.worker.name(),
                        TaskResult {
                            task_id: task_id.clone(),
                            attempt: ctx.attempt(),
                            status: Status::Killed,
                            result: Err(format!("not a job: {error}")),
                        },
                    )
                    .await;
                }
                Ok(None)
            }
        }
    }
}

/// Marks the worker as alive every [`HEARTBEAT_INTERVAL`], and hands
/// back the claims of workers that have not been for [`ORPHANED_AFTER`]
/// — what a process that was killed leaves behind.
///
/// On a task of its own rather than beside the claims, because claiming
/// pauses while every slot is taken and a worker that is busy is not
/// dead.
async fn keep_alive(pool: SqlitePool, config: apalis_sqlite::Config, worker: WorkerContext) {
    let others = WorkerFilter::AllExcept(worker.name().to_owned());
    loop {
        let beat = async {
            queries::keep_alive(&pool, &config, &worker).await?;
            queries::reenqueue_orphaned(
                &pool,
                ORPHANED_AFTER.as_secs() as i64,
                config.queue.as_ref(),
                &others,
            )
            .await
        };
        match beat.await {
            Ok(0) => {}
            Ok(jobs) => tracing::info!(
                event = "diag.jobs.orphans_requeued",
                worker = worker.name(),
                jobs,
                "put back jobs an earlier worker had claimed and not finished"
            ),
            Err(error) => tracing::warn!(
                event = "diag.jobs.heartbeat_failed",
                worker = worker.name(),
                error = %error,
                "could not record the job worker as alive"
            ),
        }
        tokio::time::sleep(HEARTBEAT_INTERVAL).await;
    }
}

/// What the worker hands [`run_job`] beside the job.
#[derive(Clone)]
struct RunEnv {
    env: Arc<JobEnv>,
    /// The name the claim was made under; an ack names it so that a run
    /// whose claim was handed to someone else cannot settle the row.
    worker: Arc<str>,
}

/// Worker entry point — runs the job and writes down that it ended.
///
/// A panicking handler is caught here and its row settled as `Killed`.
/// Uncaught it would unwind through the worker, taking every other run
/// in progress and all claiming with it, and the row would come back
/// from the orphan sweep at the next start to do it again.
async fn run_job(job: AsterismJob, task_id: TaskId, attempt: Attempt, run: Data<RunEnv>) {
    use futures::FutureExt as _;

    let attempt = attempt.current();
    let ended = std::panic::AssertUnwindSafe(handle_asterism_job(job, &task_id, attempt, &run.env))
        .catch_unwind()
        .await;
    let (status, result) = match ended {
        Ok(()) => (Status::Done, Ok(serde_json::Value::Null)),
        Err(panic) => {
            let message = panic
                .downcast_ref::<&str>()
                .map(|m| (*m).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "no message".to_owned());
            tracing::error!(
                event = "diag.jobs.handler_panicked",
                task_id = %task_id,
                error = %message,
                "a job handler panicked"
            );
            (Status::Killed, Err(format!("panicked: {message}")))
        }
    };
    ack(
        &run.env.queue.pool,
        &run.worker,
        TaskResult {
            task_id,
            attempt,
            status,
            result,
        },
    )
    .await;
}

/// Writes a job's end to its row, trying until it is written.
///
/// The run keeps its worker slot meanwhile. That is the point: the work
/// is done, and a row left claimed under a live worker would be neither
/// run again nor ever finished.
async fn ack(pool: &SqlitePool, worker: &str, result: queries::AckPayload) {
    loop {
        match queries::ack_tasks(pool, &[&result], worker).await {
            Ok(0) => {
                tracing::warn!(
                    event = "diag.jobs.ack_refused",
                    worker,
                    task_id = %result.task_id,
                    "a finished job was no longer this worker's to settle"
                );
                return;
            }
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(
                    event = "diag.jobs.ack_failed",
                    worker,
                    task_id = %result.task_id,
                    error = %error,
                    "could not record a finished job; trying again"
                );
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
    }
}

/// Says out loud what the worker otherwise tells nobody.
///
/// A failed claim, heartbeat or ack is logged where it is handled and
/// never reaches the worker, so an error here is one of the worker's
/// own. The rest of its events are the ordinary course of things.
fn log_worker_event(worker: &WorkerContext, event: &Event) {
    if let Event::Error(error) = event {
        tracing::warn!(
            event = "diag.jobs.worker_error",
            worker = worker.name(),
            error = %error,
            cause = %error_causes(error.as_ref().as_ref()),
            "job worker reported an error"
        );
    }
}

/// The messages of `error`'s sources, outermost first, joined with
/// `": "` — empty when it has none.
fn error_causes(error: &(dyn std::error::Error + 'static)) -> String {
    let mut causes = Vec::new();
    let mut next = error.source();
    while let Some(cause) = next {
        causes.push(cause.to_string());
        next = cause.source();
    }
    causes.join(": ")
}

/// Starts the job engine: opens the queue ([`open_queue`]) and spawns a
/// worker ([`start_workers`]).
///
/// `concurrency` is the caller-resolved worker count; `None` defers to
/// `available_parallelism`. The composition root reads it from the
/// `jobs.concurrency` setting, so the value survives a restart and
/// `ASTERISM_JOB_CONCURRENCY` still applies while nothing is stored —
/// both arrive through the one resolution stack rather than through a
/// second env read here.
///
/// The returned [`SqliteJobQueue`] is what application services hold on
/// to for enqueueing. The worker runs for the lifetime of the process;
/// graceful shutdown is a future addition.
pub async fn start(
    pool: SqlitePool,
    deps: JobDeps,
    concurrency: Option<usize>,
) -> Result<SqliteJobQueue, DomainError> {
    let queue = open_queue(pool).await?;
    start_workers(queue.clone(), deps, concurrency);
    Ok(queue)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    // The two layer ports, in scope so the chapter tests can read back
    // what a handler wrote through them.
    use asterism_core::domain::repository::{ChapterMarkRepository, MaterialLayerRepository};

    /// Test emitter that records every payload it sees.
    struct RecordingEmitter {
        records: Mutex<Vec<(String, Progress)>>,
        notify: tokio::sync::Notify,
    }

    #[async_trait]
    impl ProgressEmitter for RecordingEmitter {
        async fn emit(&self, job_id: &str, progress: Progress) -> Result<(), DomainError> {
            self.records
                .lock()
                .unwrap()
                .push((job_id.to_string(), progress));
            self.notify.notify_one();
            Ok(())
        }
    }

    /// A 1×1 PNG, built here so the fixture depends on no other
    /// crate's test module.
    fn png_bytes() -> Vec<u8> {
        fn chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(kind);
            hasher.update(payload);
            out.extend_from_slice(&hasher.finalize().to_be_bytes());
            out
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0]));
        png.extend_from_slice(&chunk(b"IDAT", &[0x78, 0x9c, 0x63, 0x00, 0x00, 0x00, 0x02]));
        png.extend_from_slice(&chunk(b"IEND", &[]));
        png
    }

    /// The XMP packet a file on disk carries, if any.
    fn packet_of(path: &std::path::Path) -> Option<String> {
        asterism_disclosure_format::embed::read_xmp(&std::fs::read(path).unwrap()).unwrap()
    }

    /// **A dispatch's output comes back marked.**
    ///
    /// The acceptance criterion, asserted where it actually happens.
    /// The chain is `reify` → `material_hash` → `disclosure_stamp`, and
    /// this drives the last link over the row state the middle one
    /// leaves behind: an artefact carrying the dispatch trace, a
    /// material whose `meta_kv` names a generator, and a real file on
    /// disk.
    ///
    /// It is the last link that had to be proven separately, because
    /// the first attempt at this feature stamped at export time —
    /// before any fingerprint existed — where the evidence set is empty
    /// and the writer correctly does nothing. A test that only checked
    /// "the export succeeded" was green for a build that marked no file
    /// at all.
    #[tokio::test]
    async fn a_dispatch_output_comes_back_marked() {
        use asterism_core::domain::asset::Asset;
        use asterism_core::domain::attribution::AttributionContext;
        use asterism_core::domain::disclosure::PromptDisclosure;
        use asterism_core::domain::material::Material;
        use asterism_core::domain::measurement::{Measurement, MeasurementStatus};
        use asterism_core::domain::persona::Persona;
        use asterism_core::domain::repository::{
            AssetRepository, MaterialFingerprint, PersonaRepository,
        };
        use asterism_core::domain::value::{Modality, SourceKind, SourceRef};

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let assets = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let edges = Arc::new(SqliteEdgeRepository::new(isle.clone()));
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));

        let unattributed = AttributionContext::asserted(None, None).unwrap();
        let persona = Persona::new("P", None).unwrap();
        personas.save(&persona).await.unwrap();

        // The file a dispatch left in its outbox.
        let dir = tempfile::tempdir().unwrap();
        let exported = dir.path().join("out.png");
        std::fs::write(&exported, png_bytes()).unwrap();
        assert_eq!(
            packet_of(&exported),
            None,
            "the fixture starts with nothing to read"
        );

        let source = SourceRef::new(
            SourceKind::new(SourceKind::FS).unwrap(),
            exported.to_string_lossy(),
        )
        .unwrap();
        let mut asset = Asset::new(
            persona.id,
            source.clone(),
            Some(Modality::new("image").unwrap()),
            chrono::Utc::now(),
            &unattributed,
        );
        asset
            .attach_material(Material::primary(
                asset.source.locator.clone(),
                None,
                asset.created_at,
            ))
            .unwrap();
        // What `reify_one` writes, and the only thing that lets this
        // artefact be stamped at all.
        asset.extra = serde_json::json!({
            "_dispatch": {
                "selection_id": "01930000-0000-7000-8000-000000000001",
                "dispatch_id": "01930000-0000-7000-8000-000000000002",
                "exporter_slug": "file",
            }
        });
        assets.save(&asset).await.unwrap();
        // What `material_hash` writes, and the reason the stamp cannot
        // happen before it: without this the evidence set is empty and
        // the mapping establishes nothing.
        assets
            .set_material_fingerprint(
                &asset.id,
                0,
                &MaterialFingerprint {
                    file: Measurement::bare(MeasurementStatus::NoBytes),
                    content: Measurement::bare(MeasurementStatus::NoBytes),
                    meta: Measurement::computed("m1-sha256:0".into()),
                    meta_kv: Some(
                        serde_json::json!({ "Software": "ComfyUI", "workflow": "{}" }).to_string(),
                    ),
                    meta_raw: None,
                    meta_text: None,
                },
            )
            .await
            .unwrap();

        let disclosure = Arc::new(std::sync::OnceLock::new());
        let _ = disclosure.set(Arc::new(
            asterism_core::application::disclosure_service::DisclosureService::new(
                assets.clone(),
                edges.clone(),
                Arc::new(crate::disclosure::DisclosureWriter::unsigned()),
                Arc::new(crate::generator_params::StoredParamExtractor),
                // The composition root's answer, so the fixture exercises
                // what a deployment runs rather than a friendlier setting.
                PromptDisclosure::Withhold,
            ),
        ));

        let env = JobEnv {
            deps: test_deps(&isle, disclosure.clone()).await,
            queue: open_queue(pool).await.unwrap(),
        };
        let outcome = handlers::disclosure_stamp(
            &env,
            &serde_json::json!({ "asset_id": asset.id.to_string() }),
        )
        .await
        .expect("a stamp is never a failed job");
        assert_eq!(outcome, "disclosed=true failures=0", "{outcome}");

        let packet =
            packet_of(&exported).expect("the file carries a packet it did not have before");
        assert!(
            packet.contains("trainedAlgorithmicMedia"),
            "and the packet says what the row established: {packet}"
        );

        // And the row says so. A mark lives in the file's bytes, which
        // a downstream conversion can strip; without this note there is
        // nothing to ask about what happened and nothing to re-apply
        // from.
        let stored = assets.find(&asset.id).await.unwrap().unwrap();
        let note = stored.extra["_trace"]["disclosure"].clone();
        assert_eq!(note["discloses"], serde_json::json!(true), "{note}");
        assert_eq!(
            note["xmp"],
            serde_json::json!({ "state": "written" }),
            "{note}"
        );
        assert_eq!(
            note["manifest"],
            serde_json::json!({ "state": "skipped", "reason": "no_signing_identity" }),
            "an unsigned build says why, rather than reporting a failure: {note}"
        );
        assert!(note["at"].is_i64(), "{note}");

        // The dispatch trace it was written beside is still there: the
        // narrow write replaces one field of a shared bag, and the key
        // that decides whether this artefact may be stamped at all is
        // one of its neighbours.
        assert!(
            stored.extra["_dispatch"]["dispatch_id"].is_string(),
            "{}",
            stored.extra
        );
    }

    /// **Two writers of `_trace` do not evict each other.**
    ///
    /// The property the narrow write acquired when it stopped being
    /// about one key. `_trace` is a shared bag whose writers do not
    /// know about each other — the declared-hash verdict, the
    /// disclosure note, a fold, an absorption — and the whole reason
    /// the merge reads before it writes is that each of them must find
    /// its neighbours intact afterwards. Nothing asserted that until
    /// there were two keys to assert it with.
    #[tokio::test]
    async fn one_trace_writer_does_not_evict_another() {
        use asterism_core::domain::asset::Asset;
        use asterism_core::domain::attribution::AttributionContext;
        use asterism_core::domain::content_hash::DECLARED_HASH_NOTE_KEY;
        use asterism_core::domain::disclosure::DISCLOSURE_NOTE_KEY;
        use asterism_core::domain::persona::Persona;
        use asterism_core::domain::repository::{AssetRepository, PersonaRepository};
        use asterism_core::domain::value::{SourceKind, SourceRef};

        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let assets = SqliteAssetRepository::new(isle.clone());
        let personas = crate::sqlite::repo::SqlitePersonaRepository::new(isle.clone());

        let persona = Persona::new("P", None).unwrap();
        personas.save(&persona).await.unwrap();
        let asset = Asset::new(
            persona.id,
            SourceRef::new(SourceKind::new(SourceKind::FS).unwrap(), "/tmp/x.png").unwrap(),
            None,
            chrono::Utc::now(),
            &AttributionContext::asserted(None, None).unwrap(),
        );
        assets.save(&asset).await.unwrap();

        assert!(
            assets
                .note_trace_field(
                    &asset.id,
                    DECLARED_HASH_NOTE_KEY,
                    serde_json::json!({ "agreed": true }),
                )
                .await
                .unwrap()
        );
        assert!(
            assets
                .note_trace_field(
                    &asset.id,
                    DISCLOSURE_NOTE_KEY,
                    serde_json::json!({ "discloses": true }),
                )
                .await
                .unwrap()
        );

        let stored = assets.find(&asset.id).await.unwrap().unwrap();
        assert_eq!(
            stored.extra["_trace"][DECLARED_HASH_NOTE_KEY],
            serde_json::json!({ "agreed": true }),
            "the first writer's key survived the second: {}",
            stored.extra
        );
        assert_eq!(
            stored.extra["_trace"][DISCLOSURE_NOTE_KEY],
            serde_json::json!({ "discloses": true }),
            "{}",
            stored.extra
        );
    }

    /// With no writer configured the handler skips, and the file it
    /// would have rewritten is left exactly as it was.
    #[tokio::test]
    async fn an_unconfigured_build_stamps_nothing() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let env = JobEnv {
            deps: test_deps(&isle, Arc::new(std::sync::OnceLock::new())).await,
            queue: open_queue(pool).await.unwrap(),
        };
        let outcome = handlers::disclosure_stamp(
            &env,
            &serde_json::json!({ "asset_id": uuid::Uuid::now_v7().to_string() }),
        )
        .await
        .unwrap();
        assert_eq!(outcome, "no writer configured, skipped");
    }

    /// The dependency bundle these two fixtures need, with everything
    /// they do not touch left inert.
    async fn test_deps(
        isle: &rusqlite_isle::AsyncIsle,
        disclosure: Arc<
            std::sync::OnceLock<
                Arc<asterism_core::application::disclosure_service::DisclosureService>,
            >,
        >,
    ) -> JobDeps {
        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        std::mem::forget(tantivy_dir);
        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let query_group_service = Arc::new(asterism_core::application::QueryGroupService::new(
            query_groups.clone(),
            personas.clone(),
            assets_shared.clone(),
            groups_shared.clone(),
        ));
        JobDeps {
            emitter: Arc::new(RecordingEmitter {
                records: Mutex::new(Vec::new()),
                notify: tokio::sync::Notify::new(),
            }),
            assets: SqliteAssetRepository::new(isle.clone()),
            tags: SqliteTagRepository::new(isle.clone()),
            edges: SqliteEdgeRepository::new(isle.clone()),
            thumbs: SqliteThumbRepository::new(isle.clone()),
            modalities: SqliteModalityRepository::new(isle.clone()),
            asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
            comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
            search_index,
            source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
            dispatch: Arc::new(std::sync::OnceLock::new()),
            query_group_refresh: Arc::new(
                asterism_core::application_support::QueryGroupRefreshService::new(
                    query_groups.clone(),
                    query_group_service,
                ),
            ),
            query_group_invalidator: Arc::new(std::sync::OnceLock::new()),
            retention_service: Arc::new(std::sync::OnceLock::new()),
            series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
            observations: crate::observe::ObservationStore::new(isle.clone()),
            material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(isle.clone()),
            chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
            previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
            disclosure,
            visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(isle.clone()),
            visual_encoder: Arc::new(std::sync::OnceLock::new()),
            tag_head: Arc::new(std::sync::OnceLock::new()),
            tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
            tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
        }
    }

    #[tokio::test]
    async fn enqueue_runs_handler_and_emits_progress() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let emitter = Arc::new(RecordingEmitter {
            records: Mutex::new(Vec::new()),
            notify: tokio::sync::Notify::new(),
        });
        // Full-text search stubs — tantivy index goes in a temp
        // dir so the harness never touches the real
        // `~/.asterism/tantivy/` state.
        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        // Query-Group refresh service — the CoverGen path this test
        // exercises never touches it, but JobDeps requires the field.
        // Wire it against the same isle so a future test can enqueue a
        // `query_group_refresh` without extra scaffolding.
        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let query_group_service = Arc::new(asterism_core::application::QueryGroupService::new(
            query_groups.clone(),
            personas.clone(),
            assets_shared.clone(),
            groups_shared.clone(),
        ));
        let query_group_refresh = Arc::new(
            asterism_core::application_support::QueryGroupRefreshService::new(
                query_groups.clone(),
                query_group_service,
            ),
        );
        let queue = start(
            pool,
            JobDeps {
                emitter: emitter.clone(),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index,
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh,
                query_group_invalidator: Arc::new(std::sync::OnceLock::new()),
                // Left empty: these tests never exercise the retention
                // sweep, and an unbound cell degrades to "no sweep".
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                // Inert here — no preview job runs in this test.
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle),
            },
            None,
        )
        .await
        .unwrap();

        let task_id = queue
            .enqueue(JobKind::CoverGen, serde_json::json!({"asset_id": "x"}))
            .await
            .unwrap();
        assert!(!task_id.is_empty());

        // Wait for the worker to poll, dispatch the handler, and emit.
        tokio::time::timeout(Duration::from_secs(10), emitter.notify.notified())
            .await
            .expect("handler should emit progress within 10s");
        let records = emitter.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1.current, 1);
    }

    /// **A poll that meets a locked database does not stall the queue.**
    ///
    /// The failure #309 found on a Windows runner, forced here on any
    /// platform: a second connection takes the queue file's write lock
    /// (`BEGIN IMMEDIATE`) before the worker starts and holds it past
    /// the pool's busy timeout, so the worker's first claim fails with
    /// `SQLITE_BUSY`. The file is on
    /// disk because an in-memory database has no second connection to
    /// lock it from, and the pool's busy timeout is 200 ms so the lock
    /// needs holding for a fraction of a second rather than half a
    /// minute.
    ///
    /// The lock is held until the log says a claim failed, so the
    /// failure is witnessed, not assumed from a sleep. Then the lock
    /// goes and every job has to finish. The statement that fails first
    /// is the one registering the worker, which a claim's foreign key
    /// depends on, so the drain covers that being retried too. On
    /// `SqliteStorage` as the backend the worker would have ended with
    /// every job still `Pending`.
    #[tokio::test]
    async fn the_worker_keeps_claiming_after_a_poll_meets_a_locked_database() {
        use tracing_subscriber::layer::SubscriberExt as _;

        // Thread-local, and enough: the test runtime is single-threaded,
        // so the monitor's tasks log from this thread.
        let log = crate::test_log::EventNames::default();
        let _subscriber =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(log.clone()));

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("jobs.db");
        let pool = connect_job_pool(&db, Duration::from_millis(200))
            .await
            .unwrap();
        let queue = open_queue(pool.clone()).await.unwrap();
        // `DispatchRun` with no runtime bound skips at once and settles
        // `Done`, so the only thing between a job and done is a claim.
        for _ in 0..3 {
            queue
                .enqueue(JobKind::DispatchRun, serde_json::json!({}))
                .await
                .unwrap();
        }

        let locker = rusqlite::Connection::open(&db).unwrap();
        locker.execute_batch("BEGIN IMMEDIATE").unwrap();

        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        start_workers(
            queue.clone(),
            test_deps(&isle, Arc::new(std::sync::OnceLock::new())).await,
            Some(1),
        );

        tokio::time::timeout(Duration::from_secs(20), async {
            while !log.seen().iter().any(|e| e == "diag.jobs.claim_failed") {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "no claim was reported as failed while the lock was held; seen: {:?}",
                log.seen()
            )
        });
        // WAL lets this read past the held write lock.
        let held = jobs_depth(&pool).await.unwrap();
        assert_eq!(
            (held.pending, held.done),
            (3, 0),
            "nothing is claimed while the lock is held: {held:?}"
        );

        locker.execute_batch("COMMIT").unwrap();
        drop(locker);

        let drained = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let depth = jobs_depth(&pool).await.unwrap();
                if depth.done == 3 {
                    return depth;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(
            drained.is_ok(),
            "every job finishes once the lock is gone: {:?}; seen: {:?}",
            jobs_depth(&pool).await.unwrap(),
            log.seen()
        );
    }

    /// Runs its hook on each emit, which every handled job does once, as
    /// the last thing before its row is settled.
    struct HookEmitter<F>(F);

    #[async_trait]
    impl<F: Fn() + Send + Sync> ProgressEmitter for HookEmitter<F> {
        async fn emit(&self, _job_id: &str, _progress: Progress) -> Result<(), DomainError> {
            (self.0)();
            Ok(())
        }
    }

    /// Waits for `done` to hold of the queue's depth.
    async fn wait_for_depth(pool: &SqlitePool, done: impl Fn(&JobsDepth) -> bool) -> JobsDepth {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let depth = jobs_depth(pool).await.unwrap();
                if done(&depth) {
                    return depth;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the queue did not get there in 20s")
    }

    /// **A job that finished while the database was locked is settled
    /// once, and not run again.**
    ///
    /// The lock is taken from inside the run, after its claim, so the
    /// first statement it fails is the ack. It is let go once the log
    /// says so.
    #[tokio::test]
    async fn a_finished_job_is_settled_after_the_database_unlocks() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let log = crate::test_log::EventNames::default();
        let _subscriber =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(log.clone()));

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("jobs.db");
        let pool = connect_job_pool(&db, Duration::from_millis(200))
            .await
            .unwrap();
        let queue = open_queue(pool.clone()).await.unwrap();
        queue
            .enqueue(JobKind::DispatchRun, serde_json::json!({}))
            .await
            .unwrap();

        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let locker = Arc::new(std::sync::Mutex::new(None));
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let mut deps = test_deps(&isle, Arc::new(std::sync::OnceLock::new())).await;
        deps.emitter = Arc::new(HookEmitter({
            let (runs, locker) = (runs.clone(), locker.clone());
            move || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let conn = rusqlite::Connection::open(&db).unwrap();
                conn.busy_timeout(Duration::from_secs(5)).unwrap();
                conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                *locker.lock().unwrap() = Some(conn);
            }
        }));
        start_workers(queue, deps, Some(1));

        tokio::time::timeout(Duration::from_secs(20), async {
            while !log.seen().iter().any(|e| e == "diag.jobs.ack_failed") {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the ack never failed; seen: {:?}", log.seen()));
        let held = jobs_depth(&pool).await.unwrap();
        assert_eq!((held.running, held.done), (1, 0), "{held:?}");

        drop(locker.lock().unwrap().take());
        wait_for_depth(&pool, |depth| depth.done == 1).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A handler that panics settles its own row and takes nothing else
    /// with it: the next job is claimed by the same worker and finishes.
    #[tokio::test]
    async fn a_panicking_job_is_settled_and_the_next_one_runs() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let queue = open_queue(pool.clone()).await.unwrap();
        for _ in 0..2 {
            queue
                .enqueue(JobKind::DispatchRun, serde_json::json!({}))
                .await
                .unwrap();
        }
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let mut deps = test_deps(&isle, Arc::new(std::sync::OnceLock::new())).await;
        deps.emitter = Arc::new(HookEmitter(move || {
            if runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                panic!("the first run fails loudly");
            }
        }));
        start_workers(queue, deps, Some(1));

        let depth = wait_for_depth(&pool, |depth| depth.pending + depth.running == 0).await;
        assert_eq!(depth.done, 1);
        let killed: String =
            sqlx::query_scalar("SELECT last_result FROM Jobs WHERE status = 'Killed'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(killed.contains("the first run fails loudly"), "{killed}");
    }

    /// What a killed process leaves behind — a claim under a worker that
    /// is no longer seen — goes back to the queue and runs.
    #[tokio::test]
    async fn a_claim_left_by_a_dead_worker_runs_again() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let queue = open_queue(pool.clone()).await.unwrap();
        queue
            .enqueue(JobKind::DispatchRun, serde_json::json!({}))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO Workers (id, worker_type, storage_name, last_seen) \
             VALUES ('dead', ?, 'asterism', 0)",
        )
        .bind(queue_name())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE Jobs SET status = 'Queued', lock_by = 'dead', lock_at = 0")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(jobs_depth(&pool).await.unwrap().running, 1);

        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        start_workers(
            queue,
            test_deps(&isle, Arc::new(std::sync::OnceLock::new())).await,
            Some(1),
        );
        wait_for_depth(&pool, |depth| depth.done == 1).await;
        let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM Jobs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(attempts, 2, "the claim that was lost is counted");
    }

    /// A queue apalis 0.7 wrote opens, reads and runs. Its schema is the
    /// first two of the migrations `open_queue` runs, so stopping there
    /// is the file an earlier release left.
    #[tokio::test]
    async fn a_queue_written_by_apalis_0_7_still_opens() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let mut earlier = apalis_sqlite::SqliteStorage::<()>::migrations();
        earlier.migrations.to_mut().truncate(2);
        earlier.run(&pool).await.unwrap();
        let id = ulid::Ulid::generate().to_string();
        sqlx::query("INSERT INTO Jobs (job, id, job_type) VALUES (?, ?, ?)")
            .bind(r#"{"kind":"dispatch_run","payload":{"batch":true}}"#)
            .bind(&id)
            .bind(queue_name())
            .execute(&pool)
            .await
            .unwrap();

        let queue = open_queue(pool.clone()).await.unwrap();
        assert!(queue.has_pending_batch(JobKind::DispatchRun).await.unwrap());
        assert_eq!(
            jobs_snapshot(&pool).await.unwrap().by_kind["dispatch_run"].pending,
            1
        );

        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        start_workers(
            queue,
            test_deps(&isle, Arc::new(std::sync::OnceLock::new())).await,
            Some(1),
        );
        wait_for_depth(&pool, |depth| depth.done == 1).await;
    }

    /// The startup dedupe probe distinguishes a queued backfill walk
    /// (`batch: true`) from single-asset jobs of the same kind and
    /// from other kinds' walks. `open_queue` spawns no workers, so
    /// everything enqueued here stays `Pending` — exactly the state
    /// the probe is defined over.
    #[tokio::test]
    async fn pending_batch_probe_sees_only_queued_batch_walks_of_its_kind() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let queue = open_queue(pool).await.unwrap();

        assert!(
            !queue
                .has_pending_batch(JobKind::MaterialHash)
                .await
                .unwrap(),
            "an empty queue has no walk"
        );

        // The ingest fan-out shape: same kind, no `batch` flag.
        queue
            .enqueue(JobKind::MaterialHash, serde_json::json!({"asset_id": "x"}))
            .await
            .unwrap();
        assert!(
            !queue
                .has_pending_batch(JobKind::MaterialHash)
                .await
                .unwrap(),
            "a single-asset job is not a walk"
        );

        queue
            .enqueue(
                JobKind::MaterialHash,
                serde_json::json!({"batch": true, "cursor": null}),
            )
            .await
            .unwrap();
        assert!(
            queue
                .has_pending_batch(JobKind::MaterialHash)
                .await
                .unwrap(),
            "a queued walk page is seen"
        );
        assert!(
            !queue.has_pending_batch(JobKind::CoverGen).await.unwrap(),
            "kinds do not bleed into each other"
        );
    }

    /// The bench driver's drain poll reads this, so what it has to get
    /// right is the counting: an empty queue must read as drained, and
    /// queued work must read as pending rather than as nothing.
    /// `open_queue` spawns no workers, so everything enqueued here
    /// stays `Pending` — the state a mid-import poll is defined over.
    #[tokio::test]
    async fn depth_counts_queued_work_by_status() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let queue = open_queue(pool.clone()).await.unwrap();

        let empty = jobs_depth(&pool).await.unwrap();
        assert_eq!(empty, JobsDepth::default());
        assert_eq!(
            empty.pending + empty.running,
            0,
            "an empty queue is drained"
        );

        for asset in ["x", "y", "z"] {
            queue
                .enqueue(
                    JobKind::ThumbGen,
                    serde_json::json!({"asset_id": asset, "size_px": 256}),
                )
                .await
                .unwrap();
        }
        queue
            .enqueue(JobKind::MaterialHash, serde_json::json!({"asset_id": "x"}))
            .await
            .unwrap();

        let depth = jobs_depth(&pool).await.unwrap();
        // Kinds are deliberately not a dimension here — that is the
        // `json_extract` pass this endpoint exists to avoid.
        assert_eq!(depth.pending, 4);
        assert_eq!(depth.running, 0);
        assert_eq!(depth.done, 0);
        assert_eq!(depth.failed, 0);

        // A row apalis finished leaves `pending` and lands in `done`,
        // which is what makes the poll terminate.
        sqlx::query("UPDATE Jobs SET status = 'Done' WHERE id = (SELECT id FROM Jobs LIMIT 1)")
            .execute(&pool)
            .await
            .unwrap();
        let depth = jobs_depth(&pool).await.unwrap();
        assert_eq!((depth.pending, depth.done), (3, 1));
    }

    /// Captures what `RunRecord` emits, without a global subscriber.
    fn recorded_outcome(f: impl FnOnce(&mut RunRecord) + std::panic::UnwindSafe) -> String {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::SubscriberExt;

        #[derive(Default)]
        struct Capture(Arc<Mutex<Vec<String>>>);
        impl tracing::field::Visit for Capture {
            fn record_debug(&mut self, _f: &tracing::field::Field, _v: &dyn std::fmt::Debug) {}
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "outcome" {
                    self.0.lock().unwrap().push(value.to_string());
                }
            }
        }
        struct L(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for L {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                event.record(&mut Capture(self.0.clone()));
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(L(seen.clone()));
        tracing::subscriber::with_default(subscriber, || {
            // The panic is swallowed here only so the test can assert
            // on what was recorded; production lets it propagate.
            let _ = std::panic::catch_unwind(|| {
                let mut record = RunRecord {
                    task_id: "t-1".into(),
                    job_kind: "cover_gen".into(),
                    attempt: 1,
                    started: std::time::Instant::now(),
                    outcome: None,
                    detail: String::new(),
                };
                f(&mut record);
            });
        });
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one row per run");
        seen[0].clone()
    }

    #[test]
    fn a_run_that_unwinds_is_still_recorded() {
        // The runs most worth having are the ones that did not reach a
        // verdict. `run_job` settles the row of a handler that panics,
        // and knows neither its kind nor how long it ran; without the
        // `Drop` emit nothing would say.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let outcome = recorded_outcome(|_record| panic!("handler exploded"));
        std::panic::set_hook(previous);
        assert_eq!(outcome, "panicked");
    }

    #[test]
    fn a_run_that_reaches_its_verdict_records_that_verdict() {
        let outcome = recorded_outcome(|record| {
            record.outcome = Some(JobOutcome::Failed);
            record.detail = "boom".into();
        });
        assert_eq!(outcome, "failed");
    }

    #[test]
    fn a_kind_with_no_handler_is_skipped_rather_than_completed() {
        // The no-handler arms return `Ok` so the queue row settles.
        // Recording that as success would make "how often does this
        // fail" — and "did this ever actually run" — unanswerable,
        // which is the question `JobLog` exists for.
        assert_eq!(JobOutcome::of(false, true), JobOutcome::Skipped);
        assert_eq!(JobOutcome::of(true, true), JobOutcome::Skipped);
        assert_eq!(JobOutcome::of(false, false), JobOutcome::Completed);
        assert_eq!(JobOutcome::of(true, false), JobOutcome::Failed);
    }

    #[tokio::test]
    async fn open_queue_enqueues_without_worker() {
        // `open_queue` is the enqueue-only half of `start`: it must set
        // up the storage + indexes and hand back a usable queue with no
        // worker `Monitor` spawned.
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let queue = open_queue(pool).await.unwrap();
        let task_id = queue
            .enqueue(JobKind::CoverGen, serde_json::json!({"asset_id": "x"}))
            .await
            .unwrap();
        assert!(!task_id.is_empty());
    }

    /// Queue stub behind the invalidator — records what the debounced
    /// hook enqueues so the test can pin the W4-a contract.
    struct RecordingQueue {
        jobs: Mutex<Vec<(JobKind, serde_json::Value)>>,
        notify: tokio::sync::Notify,
    }

    #[async_trait]
    impl asterism_core::domain::repository::JobQueue for RecordingQueue {
        async fn enqueue(
            &self,
            kind: JobKind,
            payload: serde_json::Value,
        ) -> Result<String, DomainError> {
            self.jobs.lock().unwrap().push((kind, payload));
            self.notify.notify_one();
            Ok("recorded".into())
        }
    }

    #[tokio::test]
    async fn auto_tag_handler_fires_query_group_invalidator() {
        use asterism_core::application::query_group_invalidation::QueryGroupInvalidator;

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        // Seed a persona + one labelled asset the handler can tag.
        let pid = uuid::Uuid::now_v7();
        let aid = uuid::Uuid::now_v7();
        isle.call(move |conn| {
            conn.execute(
                "INSERT INTO persona (id, pack_id, name, created_at, updated_at)
                 VALUES (?1, 'p', 'P', 0, 0)",
                rusqlite::params![pid],
            )?;
            conn.execute(
                "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                    modality, labels, occurred_at, created_at, updated_at)
                 VALUES (?1, ?2, 'fs', ?3, 'dialogue', '[\"alpha\"]', 0, 0, 0)",
                rusqlite::params![
                    aid,
                    pid,
                    crate::sqlite::stored_locator(&format!("a-{aid}.md"))
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        // Invalidator cell wired to a recording queue — the handler
        // chain path under test (W4-a).
        let recording = Arc::new(RecordingQueue {
            jobs: Mutex::new(Vec::new()),
            notify: tokio::sync::Notify::new(),
        });
        let cell = Arc::new(std::sync::OnceLock::new());
        cell.set(QueryGroupInvalidator::new(
            recording.clone() as Arc<dyn asterism_core::domain::repository::JobQueue>
        ))
        .ok();

        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let env = JobEnv {
            deps: JobDeps {
                emitter: Arc::new(RecordingEmitter {
                    records: Mutex::new(Vec::new()),
                    notify: tokio::sync::Notify::new(),
                }),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index: search_index.clone(),
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh: Arc::new(
                    asterism_core::application_support::QueryGroupRefreshService::new(
                        query_groups.clone(),
                        Arc::new(asterism_core::application::QueryGroupService::new(
                            query_groups,
                            personas,
                            assets_shared,
                            groups_shared,
                        )),
                    ),
                ),
                query_group_invalidator: cell,
                // Left empty: this test never exercises the retention
                // sweep, and an unbound cell degrades to "no sweep".
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                // Inert here — no preview job runs in this test.
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
            },
            queue: open_queue(pool).await.unwrap(),
        };

        let msg = handlers::auto_tag(&env, &serde_json::json!({"asset_id": aid.to_string()}))
            .await
            .unwrap();
        assert!(msg.contains("tagged"), "handler ran: {msg}");

        // The invalidator debounces (200 ms) before enqueueing — wait
        // for the recorded enqueue rather than sleeping a fixed time.
        tokio::time::timeout(Duration::from_secs(5), recording.notify.notified())
            .await
            .expect("debounced QueryGroupRefresh should be enqueued");
        let jobs = recording.jobs.lock().unwrap();
        assert_eq!(jobs.len(), 1, "one collapsed refresh for the persona");
        assert!(matches!(jobs[0].0, JobKind::QueryGroupRefresh));
        assert_eq!(jobs[0].1["persona_id"], pid.to_string());
    }

    /// The single-doc indexing path enforces the fold rule in Rust,
    /// not in SQL, for the same reason it enforces the trash rule
    /// there: the queue is asynchronous, so the row can be folded
    /// *after* its `index_rebuild` job was enqueued — which is the
    /// normal order of events, since the fold is downstream of the
    /// hash job that ingest enqueues alongside this one.
    ///
    /// The keeper is indexed in the same test with the same fixture,
    /// so "skipped" is a decision about the folded row rather than a
    /// harness that could not index anything.
    #[tokio::test]
    async fn index_rebuild_skips_a_folded_row_and_still_indexes_the_keeper() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();

        // Real files, so the live case actually reaches Tantivy.
        let corpus = tempfile::tempdir().unwrap();
        let keeper_path = corpus.path().join("keeper.md");
        let headstone_path = corpus.path().join("copy.md");
        std::fs::write(&keeper_path, "a body worth indexing").unwrap();
        std::fs::write(&headstone_path, "the same body, second copy").unwrap();

        let pid = uuid::Uuid::now_v7();
        let keeper = uuid::Uuid::now_v7();
        let headstone = uuid::Uuid::now_v7();
        let (keeper_loc, headstone_loc) = (
            keeper_path.to_string_lossy().to_string(),
            headstone_path.to_string_lossy().to_string(),
        );
        isle.call(move |conn| {
            conn.execute(
                "INSERT INTO persona (id, pack_id, name, created_at, updated_at)
                 VALUES (?1, 'p', 'P', 0, 0)",
                rusqlite::params![pid],
            )?;
            for (id, locator) in [(keeper, &keeper_loc), (headstone, &headstone_loc)] {
                let stored = crate::sqlite::stored_locator(locator);
                conn.execute(
                    "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                        modality, labels, occurred_at, created_at, updated_at)
                     VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', 0, 0, 0)",
                    rusqlite::params![id, pid, stored],
                )?;
                // Ingest always writes one, and indexing now reads it:
                // the body cache is for text, and the format is where
                // that is established. An asset with no material row
                // is not a shape `AssetService::add` can produce.
                conn.execute(
                    "INSERT INTO material (asset_id, ord, locator, mime,
                                           created_at, updated_at)
                     VALUES (?1, 0, ?2, 'text/plain', 0, 0)",
                    rusqlite::params![id, stored],
                )?;
            }
            let marked = conn.execute(
                "UPDATE asset SET folded_into = ?2 WHERE id = ?1",
                rusqlite::params![headstone, keeper],
            )?;
            assert_eq!(marked, 1, "the fixture must actually stand a headstone");
            Ok(())
        })
        .await
        .unwrap();

        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let env = JobEnv {
            deps: JobDeps {
                emitter: Arc::new(RecordingEmitter {
                    records: Mutex::new(Vec::new()),
                    notify: tokio::sync::Notify::new(),
                }),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index: search_index.clone(),
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh: Arc::new(
                    asterism_core::application_support::QueryGroupRefreshService::new(
                        query_groups.clone(),
                        Arc::new(asterism_core::application::QueryGroupService::new(
                            query_groups,
                            personas,
                            assets_shared,
                            groups_shared,
                        )),
                    ),
                ),
                query_group_invalidator: Arc::new(std::sync::OnceLock::new()),
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
            },
            queue: open_queue(pool).await.unwrap(),
        };

        let kept =
            handlers::index_rebuild(&env, &serde_json::json!({"asset_id": keeper.to_string()}))
                .await
                .unwrap();
        assert!(
            kept.starts_with("indexed asset"),
            "the keeper carries the text: {kept}"
        );

        let skipped = handlers::index_rebuild(
            &env,
            &serde_json::json!({"asset_id": headstone.to_string()}),
        )
        .await
        .unwrap();
        assert!(
            skipped.contains("was folded into"),
            "a headstone must not become a search hit: {skipped}"
        );
        assert!(
            !skipped.starts_with("indexed asset"),
            "and must not be reported as indexed: {skipped}"
        );

        // The body cache is the durable half of the same decision: a
        // row that never gets indexed must not leave a cached body
        // behind either.
        use asterism_core::domain::repository::AssetBodyRepository;
        let cached = env
            .deps
            .asset_bodies
            .get(&asterism_core::domain::value::AssetId::from_uuid(headstone))
            .await
            .unwrap();
        assert_eq!(cached, None, "no body cached for a folded row");
    }

    /// Teeth for the defect this gate exists for: a picture's bytes
    /// must not become a search document.
    ///
    /// The fixture points both assets at **the same readable text
    /// file** and differs only in the `material.mime` column. So the
    /// one filed as a picture is skipped while the one filed as text is
    /// indexed — from identical bytes, which is the only way to show
    /// that the decision is the declared format rather than anything
    /// about the content. Reversing it (asserting on a real PNG) would
    /// pass just as well if the reader had simply failed to decode.
    ///
    /// What it guards: `index_rebuild` used to read every asset's
    /// original as lossy UTF-8 under a 4 MiB cap, so a 5,000-file PNG
    /// corpus went into `asset_body` and Tantivy whole — tokenised,
    /// position-indexed, and stored [measured 2026-08-05, bench S preset].
    #[tokio::test]
    async fn a_picture_is_not_read_into_the_body_cache_or_the_index() {
        use asterism_core::domain::repository::AssetBodyRepository;
        use asterism_core::domain::value::AssetId;

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();

        // Two files carrying byte-identical, perfectly readable text.
        // Separate paths because `(source_kind, source_locator)` is
        // unique; the bytes are what has to match, and they do.
        const BODY: &str = "bytes that read perfectly well as text";
        // The picture's only words: a cover somebody's job wrote. It
        // shares no term with `BODY`, so "did the reader run" is a
        // decidable question about the cached body.
        const CAPTION: &str = "a caption naming what the picture shows";
        // A second surface with no column of its own on `asset`: the
        // thread. It has to reach the document through the repository
        // the handler holds, not through the row it loaded.
        const NOTE: &str = "the one we printed for the hallway";
        let corpus = tempfile::tempdir().unwrap();
        let picture_path = corpus.path().join("filed-as-a-picture.png");
        let text_path = corpus.path().join("filed-as-text.txt");
        std::fs::write(&picture_path, BODY).unwrap();
        std::fs::write(&text_path, BODY).unwrap();

        let pid = uuid::Uuid::now_v7();
        let as_picture = uuid::Uuid::now_v7();
        let as_text = uuid::Uuid::now_v7();
        let rows = [
            (
                as_picture,
                picture_path.to_string_lossy().to_string(),
                "image/png",
                Some(CAPTION),
            ),
            (
                as_text,
                text_path.to_string_lossy().to_string(),
                "text/plain",
                None,
            ),
        ];
        isle.call(move |conn| {
            conn.execute(
                "INSERT INTO persona (id, pack_id, name, created_at, updated_at)
                 VALUES (?1, 'p', 'P', 0, 0)",
                rusqlite::params![pid],
            )?;
            for (id, locator, mime, cover) in &rows {
                let stored = crate::sqlite::stored_locator(locator);
                conn.execute(
                    "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                        modality, labels, cover, occurred_at,
                                        created_at, updated_at)
                     VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', ?4, 0, 0, 0)",
                    rusqlite::params![id, pid, stored, cover],
                )?;
                conn.execute(
                    "INSERT INTO material (asset_id, ord, locator, mime,
                                           created_at, updated_at)
                     VALUES (?1, 0, ?2, ?3, 0, 0)",
                    rusqlite::params![id, stored, mime],
                )?;
            }
            // One note on the picture's thread — for a picture the
            // thread is often the only prose the library holds, so it
            // is part of the document or the picture is unfindable.
            conn.execute(
                "INSERT INTO asset_comment (id, asset_id, author_kind, body, created_at)
                 VALUES (?1, ?2, 'user', ?3, 0)",
                rusqlite::params![uuid::Uuid::now_v7(), as_picture, NOTE],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let env = JobEnv {
            deps: JobDeps {
                emitter: Arc::new(RecordingEmitter {
                    records: Mutex::new(Vec::new()),
                    notify: tokio::sync::Notify::new(),
                }),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index: search_index.clone(),
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh: Arc::new(
                    asterism_core::application_support::QueryGroupRefreshService::new(
                        query_groups.clone(),
                        Arc::new(asterism_core::application::QueryGroupService::new(
                            query_groups,
                            personas,
                            assets_shared,
                            groups_shared,
                        )),
                    ),
                ),
                query_group_invalidator: Arc::new(std::sync::OnceLock::new()),
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
            },
            queue: open_queue(pool).await.unwrap(),
        };

        let picture = handlers::index_rebuild(
            &env,
            &serde_json::json!({"asset_id": as_picture.to_string()}),
        )
        .await
        .unwrap();
        assert!(
            picture.starts_with("indexed asset"),
            "a picture with words about it is a document: {picture}"
        );

        // The same bytes, filed as text, are read — so what the
        // picture's document is missing is a decision about the format,
        // not a reader that could not have succeeded.
        let text =
            handlers::index_rebuild(&env, &serde_json::json!({"asset_id": as_text.to_string()}))
                .await
                .unwrap();
        assert!(
            text.starts_with("indexed asset"),
            "identical bytes filed as text are indexable: {text}"
        );

        // The durable half, and the actual claim: the picture's cached
        // body is what was said about it — the caption on the row and
        // the note on its thread — and the file it points at was never
        // opened, though it would have read perfectly.
        let picture_body = env
            .deps
            .asset_bodies
            .get(&AssetId::from_uuid(as_picture))
            .await
            .unwrap()
            .expect("a picture with words about it caches a body");
        assert!(
            picture_body.contains(CAPTION),
            "the row's own words are in the document: {picture_body}"
        );
        assert!(
            picture_body.contains(NOTE),
            "the thread reaches the document too: {picture_body}"
        );
        assert!(
            !picture_body.contains(BODY),
            "and the file was never opened: {picture_body}"
        );
        let text_body = env
            .deps
            .asset_bodies
            .get(&AssetId::from_uuid(as_text))
            .await
            .unwrap()
            .expect("the text row is the control: it must actually cache");
        assert!(
            text_body.contains(BODY),
            "identical bytes filed as text are read: {text_body}"
        );
    }

    /// The whole point of the axis, end to end: a prompt a generator
    /// compressed into the file is findable.
    ///
    /// Every earlier test in this change covers one joint — the walk
    /// recovers the chunk, the column round-trips, the composition reads
    /// both metadata columns. None of them fails if the joints are wired
    /// to each other wrongly, and that is exactly the state this work
    /// started from: `hash_artefact` computed the recovered text and the
    /// repository dropped it on the floor, so every unit test passed and
    /// nothing reached a document.
    ///
    /// So this runs the real jobs in the real order —
    /// `material_hash` (reads the bytes, writes the columns) then
    /// `index_rebuild` (composes the document) — over a real PNG on
    /// disk, and asserts on the cached body a search would be built
    /// from.
    ///
    /// `zTXt` deliberately: the meta digest walk excludes compressed
    /// chunks by definition, so a prompt stored this way exists in no
    /// other column. If the recovery is not wired through, there is
    /// nowhere else these words could come from and the assertion is
    /// unambiguous.
    #[tokio::test]
    async fn a_compressed_prompt_reaches_the_body_cache_through_the_real_jobs() {
        use asterism_core::domain::repository::{AssetBodyRepository, AssetRepository};
        use asterism_core::domain::value::AssetId;

        const PROMPT: &str = "a lighthouse at dusk, long exposure";

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();

        let corpus = tempfile::tempdir().unwrap();
        let picture_path = corpus.path().join("generated.png");
        std::fs::write(
            &picture_path,
            pngmeta::test_util::PngBuilder::new()
                .ztxt("parameters", PROMPT)
                .build(),
        )
        .unwrap();

        let pid = uuid::Uuid::now_v7();
        let asset_uuid = uuid::Uuid::now_v7();
        let stored = crate::sqlite::stored_locator(&picture_path.to_string_lossy());
        isle.call(move |conn| {
            conn.execute(
                "INSERT INTO persona (id, pack_id, name, created_at, updated_at) \
                 VALUES (?1, 'p', 'P', 0, 0)",
                rusqlite::params![pid],
            )?;
            conn.execute(
                "INSERT INTO asset (id, persona_id, source_kind, source_locator, \
                                    modality, labels, occurred_at, created_at, updated_at) \
                 VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', 0, 0, 0)",
                rusqlite::params![asset_uuid, pid, stored],
            )?;
            // No hashes on the row: the hashing pass is what this test
            // is asking to run, and a row that already had them would
            // be skipped by it.
            conn.execute(
                "INSERT INTO material (asset_id, ord, locator, mime, created_at, updated_at) \
                 VALUES (?1, 0, ?2, 'image/png', 0, 0)",
                rusqlite::params![asset_uuid, stored],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let env = JobEnv {
            deps: JobDeps {
                emitter: Arc::new(RecordingEmitter {
                    records: Mutex::new(Vec::new()),
                    notify: tokio::sync::Notify::new(),
                }),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index: search_index.clone(),
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh: Arc::new(
                    asterism_core::application_support::QueryGroupRefreshService::new(
                        query_groups.clone(),
                        Arc::new(asterism_core::application::QueryGroupService::new(
                            query_groups,
                            personas,
                            assets_shared,
                            groups_shared,
                        )),
                    ),
                ),
                query_group_invalidator: Arc::new(std::sync::OnceLock::new()),
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
            },
            queue: open_queue(pool).await.unwrap(),
        };

        let asset_id = AssetId::from_uuid(asset_uuid);
        let hashed = handlers::material_hash(
            &env,
            &serde_json::json!({"asset_id": asset_uuid.to_string()}),
        )
        .await
        .unwrap();
        assert!(
            hashed.contains("hashed=1"),
            "the pass has to read the bytes for anything downstream to exist: {hashed}"
        );

        // The joint that was missing: the reading survives as a column.
        let stored_row = env
            .deps
            .assets
            .find(&asset_id)
            .await
            .unwrap()
            .expect("the row is there");
        let recovered = stored_row.materials[0]
            .meta_text
            .as_deref()
            .expect("the hashing pass writes what it recovered");
        assert!(
            recovered.contains(PROMPT),
            "the compressed prompt is on the row: {recovered}"
        );
        assert_eq!(
            stored_row.materials[0].meta_kv, None,
            "and the digest's own column is empty, because the meta axis does not read zTXt \
             — so the words below can only have come from the recovery"
        );

        let indexed = handlers::index_rebuild(
            &env,
            &serde_json::json!({"asset_id": asset_uuid.to_string()}),
        )
        .await
        .unwrap();
        assert!(
            indexed.starts_with("indexed asset"),
            "a picture whose file carries a prompt is a document: {indexed}"
        );

        let body = env
            .deps
            .asset_bodies
            .get(&asset_id)
            .await
            .unwrap()
            .expect("the composed document is cached");
        assert!(
            body.contains(PROMPT),
            "the prompt somebody typed is what search is built from: {body}"
        );
    }

    /// The two effects a fold has outside its transaction: the
    /// headstone leaves the search index, and the Query Groups of its
    /// persona are told to re-evaluate (its Group membership and tag
    /// links just moved, and it left the live population entirely).
    ///
    /// Both are asserted against real machinery rather than a spy on
    /// the handler — a fresh read-only handle on the same index
    /// directory sees exactly what was committed, which is what the
    /// search path would see.
    #[tokio::test]
    async fn folding_takes_the_headstone_out_of_search_and_tells_the_query_groups() {
        use asterism_core::application::query_group_invalidation::QueryGroupInvalidator;
        use asterism_core::domain::repository::{
            AssetIndexer, AssetRetriever, IndexDoc, RetrievalIntent, RetrievalQuery,
        };
        use asterism_core::domain::value::{AssetId, PersonaId};

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();

        let pid = uuid::Uuid::now_v7();
        let keeper = uuid::Uuid::now_v7();
        let headstone = uuid::Uuid::now_v7();
        isle.call(move |conn| {
            conn.execute(
                "INSERT INTO persona (id, pack_id, name, created_at, updated_at)
                 VALUES (?1, 'p', 'P', 0, 0)",
                rusqlite::params![pid],
            )?;
            for (id, locator) in [(keeper, "/pics/keeper.png"), (headstone, "/pics/copy.png")] {
                conn.execute(
                    "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                        modality, labels, occurred_at, created_at, updated_at)
                     VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', 0, 0, 0)",
                    rusqlite::params![id, pid, crate::sqlite::stored_locator(locator)],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        // The headstone is in the index before the fold — without this
        // the assertion afterwards would hold over a document that
        // never existed.
        search_index
            .upsert(&IndexDoc {
                asset_id: AssetId::from_uuid(headstone),
                persona_id: PersonaId::from_uuid(pid),
                text: Some("heliotrope marginalia".to_string()),
            })
            .await
            .unwrap();
        search_index.flush().await.unwrap();
        let probe = |dir: std::path::PathBuf| async move {
            crate::search::TantivyIndex::open_read_only(dir)
                .unwrap()
                .retrieve(&RetrievalQuery {
                    intent: RetrievalIntent::Text("heliotrope".to_string()),
                    scope: None,
                    k: 10,
                })
                .await
                .unwrap()
        };
        let before = probe(tantivy_dir.path().to_path_buf()).await;
        assert_eq!(
            before
                .candidates
                .iter()
                .map(|c| c.asset_id)
                .collect::<Vec<_>>(),
            vec![AssetId::from_uuid(headstone)],
            "the fixture must actually put the row in the index"
        );

        let recording = Arc::new(RecordingQueue {
            jobs: Mutex::new(Vec::new()),
            notify: tokio::sync::Notify::new(),
        });
        let cell = Arc::new(std::sync::OnceLock::new());
        cell.set(QueryGroupInvalidator::new(
            recording.clone() as Arc<dyn asterism_core::domain::repository::JobQueue>
        ))
        .ok();

        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let env = JobEnv {
            deps: JobDeps {
                emitter: Arc::new(RecordingEmitter {
                    records: Mutex::new(Vec::new()),
                    notify: tokio::sync::Notify::new(),
                }),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index: search_index.clone(),
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh: Arc::new(
                    asterism_core::application_support::QueryGroupRefreshService::new(
                        query_groups.clone(),
                        Arc::new(asterism_core::application::QueryGroupService::new(
                            query_groups,
                            personas,
                            assets_shared,
                            groups_shared,
                        )),
                    ),
                ),
                query_group_invalidator: cell,
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
            },
            queue: open_queue(pool.clone()).await.unwrap(),
        };

        let message = handlers::asset_fold(
            &env,
            &serde_json::json!({
                "asset_id": headstone.to_string(),
                "keeper_id": keeper.to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(
            message.contains("unindexed=true"),
            "the handler reports what it did to the index: {message}"
        );

        // The other half of a fold, and the half the handler's message
        // does not report: the keeper now holds the headstone's
        // keywords, labels and comment thread, so its document was
        // composed from less than the row says. Asserted here because
        // nothing else can — `fold_symmetry_e2e` counts the queue at
        // the instant of each service call, which is before this job
        // has run, and the manual path's own enqueue is the one it
        // sees. Delete the enqueue in `handlers::asset_fold` and this
        // is the test that fails.
        let recomposed: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(CAST(job AS TEXT), '$.payload.asset_id') FROM Jobs \
              WHERE json_extract(CAST(job AS TEXT), '$.kind') = 'index_rebuild'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            recomposed,
            vec![keeper.to_string()],
            "the keeper of an automatic fold is queued for re-composition, \
             and the headstone is not"
        );

        let after = probe(tantivy_dir.path().to_path_buf()).await;
        assert!(
            after.candidates.is_empty(),
            "a headstone must not stay retrievable: {after:?}"
        );

        // The invalidator debounces per persona, so wait for the
        // enqueue rather than sleeping a fixed time.
        tokio::time::timeout(Duration::from_secs(5), recording.notify.notified())
            .await
            .expect("a fold must invalidate the persona's query groups");
        let jobs = recording.jobs.lock().unwrap();
        assert_eq!(jobs.len(), 1, "one collapsed refresh for the persona");
        assert!(matches!(jobs[0].0, JobKind::QueryGroupRefresh));
        assert_eq!(jobs[0].1["persona_id"], pid.to_string());
    }

    /// **A fold job over a row that is already a headstone still takes
    /// it out of search.**
    ///
    /// This is the branch the manual merge depends on. `merge_into`
    /// folds inside its own transaction and then `merge_assets` enqueues
    /// this job for the half that lives outside one, so the job always
    /// arrives at a row that `fold_into` will refuse with
    /// `AlreadyFolded`. Skipping on that refusal — which is what the
    /// handler used to do — leaves the manual path's enqueue doing
    /// nothing at all.
    ///
    /// The fixture folds through the **real** `merge_into` rather than
    /// writing `folded_into` by hand: the state under test is the one a
    /// merge leaves behind, and a hand-written column could be a state
    /// no verb produces.
    #[tokio::test]
    async fn a_fold_job_over_an_already_folded_row_still_retires_it() {
        use asterism_core::application::query_group_invalidation::QueryGroupInvalidator;
        use asterism_core::domain::merge_plan::MergePlan;
        use asterism_core::domain::repository::{
            AssetIndexer, AssetRepository, AssetRetriever, IndexDoc, RetrievalIntent,
            RetrievalQuery,
        };
        use asterism_core::domain::value::{AssetId, PersonaId};

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();

        let pid = uuid::Uuid::now_v7();
        let keeper = uuid::Uuid::now_v7();
        let headstone = uuid::Uuid::now_v7();
        isle.call(move |conn| {
            conn.execute(
                "INSERT INTO persona (id, pack_id, name, created_at, updated_at)
                 VALUES (?1, 'p', 'P', 0, 0)",
                rusqlite::params![pid],
            )?;
            for (id, locator) in [(keeper, "/pics/keeper.png"), (headstone, "/pics/copy.png")] {
                conn.execute(
                    "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                        modality, labels, occurred_at, created_at, updated_at)
                     VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', 0, 0, 0)",
                    rusqlite::params![id, pid, crate::sqlite::stored_locator(locator)],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        search_index
            .upsert(&IndexDoc {
                asset_id: AssetId::from_uuid(headstone),
                persona_id: PersonaId::from_uuid(pid),
                text: Some("heliotrope marginalia".to_string()),
            })
            .await
            .unwrap();
        search_index.flush().await.unwrap();
        let probe = |dir: std::path::PathBuf| async move {
            crate::search::TantivyIndex::open_read_only(dir)
                .unwrap()
                .retrieve(&RetrievalQuery {
                    intent: RetrievalIntent::Text("heliotrope".to_string()),
                    scope: None,
                    k: 10,
                })
                .await
                .unwrap()
        };

        // The merge does the fold, exactly as `merge_assets` would, and
        // leaves the document behind — it has no index port of its own.
        let assets = SqliteAssetRepository::new(isle.clone());
        let keeper_id = AssetId::from_uuid(keeper);
        let headstone_id = AssetId::from_uuid(headstone);
        let plan =
            MergePlan::declare(keeper_id, vec![headstone_id], &[keeper_id, headstone_id]).unwrap();
        let outcome = assets.merge_into(&plan, false).await.unwrap();
        assert!(
            outcome.committed && outcome.folded == vec![headstone_id],
            "the fixture must actually fold through the merge: {outcome:?}"
        );
        let before = probe(tantivy_dir.path().to_path_buf()).await;
        assert_eq!(
            before
                .candidates
                .iter()
                .map(|c| c.asset_id)
                .collect::<Vec<_>>(),
            vec![headstone_id],
            "a merge leaves the document standing — that is what this job is for"
        );

        let recording = Arc::new(RecordingQueue {
            jobs: Mutex::new(Vec::new()),
            notify: tokio::sync::Notify::new(),
        });
        let cell = Arc::new(std::sync::OnceLock::new());
        cell.set(QueryGroupInvalidator::new(
            recording.clone() as Arc<dyn asterism_core::domain::repository::JobQueue>
        ))
        .ok();

        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let env = JobEnv {
            deps: JobDeps {
                emitter: Arc::new(RecordingEmitter {
                    records: Mutex::new(Vec::new()),
                    notify: tokio::sync::Notify::new(),
                }),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index: search_index.clone(),
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh: Arc::new(
                    asterism_core::application_support::QueryGroupRefreshService::new(
                        query_groups.clone(),
                        Arc::new(asterism_core::application::QueryGroupService::new(
                            query_groups,
                            personas,
                            assets_shared,
                            groups_shared,
                        )),
                    ),
                ),
                query_group_invalidator: cell,
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
            },
            queue: open_queue(pool).await.unwrap(),
        };

        let message = handlers::asset_fold(
            &env,
            &serde_json::json!({
                "asset_id": headstone.to_string(),
                "keeper_id": keeper.to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(
            message.contains("already folded") && message.contains("unindexed=true"),
            "the job says it found the row standing and stood it down anyway: {message}"
        );

        let after = probe(tantivy_dir.path().to_path_buf()).await;
        assert!(
            after.candidates.is_empty(),
            "a headstone must not stay retrievable, whoever folded it: {after:?}"
        );

        // The other half of the outside-the-transaction work, owed for
        // the same reason: the row left the live population.
        tokio::time::timeout(Duration::from_secs(5), recording.notify.notified())
            .await
            .expect("the persona's query groups must be told");
        let jobs = recording.jobs.lock().unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(matches!(jobs[0].0, JobKind::QueryGroupRefresh));
        assert_eq!(jobs[0].1["persona_id"], pid.to_string());
    }

    /// A refused fold is reported, not raised as an error: the job
    /// engine has no retries, so an error here would be a dead row in
    /// the queue for a question that is already answered.
    #[tokio::test]
    async fn a_fold_of_a_row_that_is_gone_is_reported_rather_than_failed() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let tantivy_dir = tempfile::tempdir().unwrap();
        let search_index =
            Arc::new(crate::search::TantivyIndex::open(tantivy_dir.path().to_path_buf()).unwrap());
        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        let env = JobEnv {
            deps: JobDeps {
                emitter: Arc::new(RecordingEmitter {
                    records: Mutex::new(Vec::new()),
                    notify: tokio::sync::Notify::new(),
                }),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index: search_index.clone(),
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh: Arc::new(
                    asterism_core::application_support::QueryGroupRefreshService::new(
                        query_groups.clone(),
                        Arc::new(asterism_core::application::QueryGroupService::new(
                            query_groups,
                            personas,
                            assets_shared,
                            groups_shared,
                        )),
                    ),
                ),
                query_group_invalidator: Arc::new(std::sync::OnceLock::new()),
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
            },
            queue: open_queue(pool).await.unwrap(),
        };

        let message = handlers::asset_fold(
            &env,
            &serde_json::json!({
                "asset_id": uuid::Uuid::now_v7().to_string(),
                "keeper_id": uuid::Uuid::now_v7().to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(
            message.contains("skipped") && message.contains("no such asset"),
            "the refusal says which half of the re-read failed: {message}"
        );

        // A missing payload half is a different matter — that is a
        // malformed job, and it fails.
        let err = handlers::asset_fold(
            &env,
            &serde_json::json!({"asset_id": uuid::Uuid::now_v7().to_string()}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("keeper_id"), "{err}");
    }

    // ---- the series axis -------------------------------------------

    /// A `JobEnv` over one in-memory database. The caller owns the
    /// search directory so it outlives the index handle.
    async fn series_job_env(
        isle: &rusqlite_isle::AsyncIsle,
        pool: SqlitePool,
        search_dir: &std::path::Path,
    ) -> JobEnv {
        let query_groups = Arc::new(
            crate::sqlite::repo::query_group::SqliteQueryGroupRepository::new(isle.clone()),
        );
        let personas = Arc::new(crate::sqlite::repo::SqlitePersonaRepository::new(
            isle.clone(),
        ));
        let assets_shared = Arc::new(SqliteAssetRepository::new(isle.clone()));
        let groups_shared = Arc::new(crate::sqlite::repo::group::SqliteGroupRepository::new(
            isle.clone(),
        ));
        JobEnv {
            deps: JobDeps {
                emitter: Arc::new(RecordingEmitter {
                    records: Mutex::new(Vec::new()),
                    notify: tokio::sync::Notify::new(),
                }),
                assets: SqliteAssetRepository::new(isle.clone()),
                tags: SqliteTagRepository::new(isle.clone()),
                edges: SqliteEdgeRepository::new(isle.clone()),
                thumbs: SqliteThumbRepository::new(isle.clone()),
                modalities: SqliteModalityRepository::new(isle.clone()),
                asset_bodies: crate::sqlite::repo::SqliteAssetBodyRepository::new(isle.clone()),
                comments: crate::sqlite::repo::SqliteAssetCommentRepository::new(isle.clone()),
                search_index: Arc::new(
                    crate::search::TantivyIndex::open(search_dir.to_path_buf()).unwrap(),
                ),
                source_texts: Arc::new(crate::source_text::FsSourceTextReader::new()),
                dispatch: Arc::new(std::sync::OnceLock::new()),
                query_group_refresh: Arc::new(
                    asterism_core::application_support::QueryGroupRefreshService::new(
                        query_groups.clone(),
                        Arc::new(asterism_core::application::QueryGroupService::new(
                            query_groups,
                            personas,
                            assets_shared,
                            groups_shared,
                        )),
                    ),
                ),
                query_group_invalidator: Arc::new(std::sync::OnceLock::new()),
                retention_service: Arc::new(std::sync::OnceLock::new()),
                series: crate::sqlite::repo::SqliteSeriesRepository::new(isle.clone()),
                observations: crate::observe::ObservationStore::new(isle.clone()),
                material_layers: crate::sqlite::repo::SqliteMaterialLayerRepository::new(
                    isle.clone(),
                ),
                chapter_marks: crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone()),
                previews_dir: std::env::temp_dir().join("asterism-jobs-test-previews"),
                disclosure: Arc::new(std::sync::OnceLock::new()),
                visual_features: crate::sqlite::repo::SqliteVisualFeatureRepository::new(
                    isle.clone(),
                ),
                visual_encoder: Arc::new(std::sync::OnceLock::new()),
                tag_head: Arc::new(std::sync::OnceLock::new()),
                tag_evidence: crate::sqlite::repo::SqliteTagEvidenceRepository::new(isle.clone()),
                tag_vectors: crate::sqlite::repo::SqliteTagVectorRepository::new(isle.clone()),
            },
            queue: open_queue(pool).await.unwrap(),
        }
    }

    /// One persona to hang the fixtures off.
    async fn seed_persona(isle: &rusqlite_isle::AsyncIsle) -> uuid::Uuid {
        let pid = uuid::Uuid::now_v7();
        isle.call(move |conn| {
            conn.execute(
                "INSERT INTO persona (id, pack_id, name, created_at, updated_at)
                 VALUES (?1, 'p', 'P', 0, 0)",
                rusqlite::params![pid],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        pid
    }

    /// An asset whose primary material carries the metadata a walk would
    /// have written — the state `series_derive` finds a library in.
    ///
    /// `meta_hash` is filled beside `meta_kv` because the two travel
    /// together (`Material::meta_kv` is `Some` exactly when the digest
    /// is one); nothing under test reads it, and a fixture that split
    /// the pair would be a state no walk produces.
    async fn seed_walked_material(
        isle: &rusqlite_isle::AsyncIsle,
        persona: uuid::Uuid,
        mime: &str,
        meta_kv: Option<String>,
    ) -> uuid::Uuid {
        let aid = uuid::Uuid::now_v7();
        let mime = mime.to_string();
        isle.call(move |conn| {
            let stored = crate::sqlite::stored_locator(&format!("/pics/{aid}.png"));
            conn.execute(
                "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                    modality, labels, occurred_at, created_at, updated_at)
                 VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', 0, 0, 0)",
                rusqlite::params![aid, persona, stored],
            )?;
            conn.execute(
                "INSERT INTO material (asset_id, ord, locator, mime, meta_hash, meta_kv,
                                       created_at, updated_at)
                 VALUES (?1, 0, ?2, ?3, ?4, ?5, 0, 0)",
                rusqlite::params![
                    aid,
                    stored,
                    mime,
                    meta_kv
                        .as_ref()
                        .map(|_| format!("m1-sha256:{}", "e".repeat(64))),
                    meta_kv
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        aid
    }

    /// A secondary original beside the primary — `ord = 1`, its own
    /// container and its own metadata. See
    /// `a_secondary_original_is_its_own_pair_and_gets_its_own_key` in the
    /// adapter for why the fixture has to exist somewhere.
    async fn attach_secondary_walked_material(
        isle: &rusqlite_isle::AsyncIsle,
        asset: uuid::Uuid,
        mime: &str,
        meta_kv: String,
    ) {
        let mime = mime.to_string();
        isle.call(move |conn| {
            let stored = crate::sqlite::stored_locator(&format!("/pics/{asset}.raw"));
            conn.execute(
                "INSERT INTO material (asset_id, ord, locator, mime, meta_hash, meta_kv,
                                       created_at, updated_at)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, 0, 0)",
                rusqlite::params![
                    asset,
                    stored,
                    mime,
                    format!("m1-sha256:{}", "f".repeat(64)),
                    meta_kv
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    /// `count` assets, each with one walked original, in one call — the
    /// shape a page-boundary fixture needs without `count` round trips.
    async fn seed_many_walked_materials(
        isle: &rusqlite_isle::AsyncIsle,
        persona: uuid::Uuid,
        count: usize,
    ) {
        isle.call(move |conn| {
            for seed in 0..count {
                let aid = uuid::Uuid::now_v7();
                let stored = crate::sqlite::stored_locator(&format!("/pics/{aid}.png"));
                conn.execute(
                    "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                        modality, labels, occurred_at, created_at, updated_at)
                     VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', 0, 0, 0)",
                    rusqlite::params![aid, persona, stored],
                )?;
                conn.execute(
                    "INSERT INTO material (asset_id, ord, locator, mime, meta_hash, meta_kv,
                                           created_at, updated_at)
                     VALUES (?1, 0, ?2, 'image/png', ?3, ?4, 0, 0)",
                    rusqlite::params![
                        aid,
                        stored,
                        format!("m1-sha256:{}", "e".repeat(64)),
                        vdsl_container(Some("phase8_hires.lua"), seed as u64)
                    ],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    /// A PNG container as the walk records it: the generator's chunk,
    /// and a `prompt` chunk that differs per image.
    ///
    /// The `prompt` is what makes the grouping assertions mean anything
    /// — it is why all eleven measured images are distinct under
    /// every digest and every exclusion, and a fixture holding it
    /// constant would let a handler that groups by accident pass.
    /// `script: None` is the generator before it wrote one (v0.3.0):
    /// the keyword is there and the path resolves nowhere.
    fn vdsl_container(script: Option<&str>, seed: u64) -> String {
        let chunk = |value: serde_json::Value| {
            serde_json::Value::String(
                serde_json::to_string(&value).expect("built by the serialiser"),
            )
        };
        let vdsl = match script {
            Some(script) => serde_json::json!({
                "script": script,
                "timestamp": "2026-04-26T15:48:29.514778+09:00",
                "version": "0.4.0",
            }),
            None => serde_json::json!({
                "timestamp": "2026-04-26T15:48:29.514778+09:00",
                "version": "0.3.0",
            }),
        };
        serde_json::to_string(&serde_json::json!({
            "prompt": chunk(serde_json::json!({"3": {"inputs": {"seed": seed}}})),
            "vdsl": chunk(vdsl),
        }))
        .expect("built by the serialiser")
    }

    /// Every derived row, as `(outcome, key)`.
    async fn filed_series(isle: &rusqlite_isle::AsyncIsle) -> Vec<(String, Option<String>)> {
        isle.call(|conn| {
            let mut stmt =
                conn.prepare("SELECT outcome, key FROM material_series ORDER BY outcome, key")?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .unwrap()
    }

    /// **The walk ends**, and it ends because every pair gets a row —
    /// including the two answers that are not keys.
    ///
    /// The fixture is one material per outcome plus one that is not a
    /// pair at all:
    ///
    /// - two PNGs off one run and one off another → `derived`;
    /// - a PNG whose generator predates the `script` field → the keyword
    ///   is there and the path resolves nowhere, `nothing_to_select`;
    /// - **a JPEG carrying the same chunk** → the rule is written against
    ///   PNG, `not_applicable`. This is the row the termination claim
    ///   rests on: it can never become a key, so if declining did not
    ///   file a row it would come back on every page forever;
    /// - a material nothing has walked (`meta_kv IS NULL`) → no pair, and
    ///   no row.
    ///
    /// Checked by mutation on 2026-08-10 by filing only `Derived` (an
    /// early `return` in `DerivedTally::record` for the other two arms).
    /// The second pass then reported *"series_derive pass: derived=0
    /// empty=1 not_applicable=1 …"* instead of "nothing left to derive",
    /// and a third pass reported the same again — the walk had stopped
    /// shrinking, and a full page would have chain-enqueued itself for
    /// the life of the process. Restored, the second pass is empty.
    #[tokio::test]
    async fn the_series_walk_terminates_because_a_declined_pair_is_still_answered() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool, search_dir.path()).await;
        let persona = seed_persona(&isle).await;

        for (mime, meta_kv) in [
            (
                "image/png",
                Some(vdsl_container(Some("phase8_hires.lua"), 1)),
            ),
            (
                "image/png",
                Some(vdsl_container(Some("phase8_hires.lua"), 2)),
            ),
            (
                "image/png",
                Some(vdsl_container(Some("phase9_portrait.lua"), 3)),
            ),
            ("image/png", Some(vdsl_container(None, 4))),
            (
                "image/jpeg",
                Some(vdsl_container(Some("phase8_hires.lua"), 5)),
            ),
            ("image/png", None),
        ] {
            seed_walked_material(&isle, persona, mime, meta_kv).await;
        }

        let first = handlers::series_derive(&env, &serde_json::json!({"batch": true}))
            .await
            .unwrap();
        assert!(
            first.contains("derived=3 empty=1 not_applicable=1 failed=0"),
            "one pass answers every pair the one seeded rule is offered: {first}"
        );

        let second = handlers::series_derive(&env, &serde_json::json!({"batch": true}))
            .await
            .unwrap();
        assert_eq!(
            second, "series_derive pass: nothing left to derive",
            "the walk has to empty — every pair was answered"
        );

        // The durable half, so "answered" is not just what the message
        // said: five rows, and the two silences are filed as themselves.
        let rows = filed_series(&isle).await;
        assert_eq!(
            rows.len(),
            5,
            "one row per pair, and none for the unwalked material: {rows:#?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|(outcome, _)| outcome == "not_applicable")
                .count(),
            1,
            "the JPEG's declined pair is a row: {rows:#?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|(outcome, _)| outcome == "nothing_to_select")
                .count(),
            1,
            "the rule ran on the older generator's chunk and found nothing: {rows:#?}"
        );
        assert!(
            rows.iter()
                .filter(|(outcome, _)| outcome == "derived")
                .all(|(_, key)| key.as_deref().is_some_and(|k| k.starts_with("sk1-sha256:"))),
            "{rows:#?}"
        );
    }

    /// The VDSL measurement, reproduced **through the database**:
    /// eleven images off two runs land on two keys, five and six.
    ///
    /// `domain/series.rs` freezes this over the pure function. What is
    /// added here is everything between: the rule as V73 seeded it and
    /// the adapter read it back, the containers as `meta_kv` columns, the
    /// walk that pairs them, and the keys as `material_series` rows. A
    /// path list flattened in storage, a rule the walk never offered, a
    /// key written under the wrong pair — none of those can be seen from
    /// the pure side, and each of them lands here as a group count.
    ///
    /// The split is asserted rather than the number of groups: "two
    /// groups" is also what a handler that grouped by the `timestamp`
    /// would produce, and `[5, 6]` is not.
    ///
    /// Checked by mutation on 2026-08-10 by seeding the rule with an
    /// empty `include` — the whole container, which is what the
    /// measurement tried first. This failed with *left `[1, 1, 1, 1, 1,
    /// 1, 1, 1, 1, 1, 1]`, right `[5, 6]`*: the eleven images separate
    /// because the per-image `prompt` chunk is still in the selection,
    /// which is the finding that turned this axis from a denylist into a
    /// selection, reproduced here through the column and the walk.
    #[tokio::test]
    async fn the_walk_reproduces_the_measured_five_and_six_through_the_database() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool, search_dir.path()).await;
        let persona = seed_persona(&isle).await;

        for seed in 0..5 {
            let meta = vdsl_container(Some("phase8_hires.lua"), 1_000 + seed);
            seed_walked_material(&isle, persona, "image/png", Some(meta)).await;
        }
        for seed in 0..6 {
            let meta = vdsl_container(Some("phase9_portrait.lua"), 2_000 + seed);
            seed_walked_material(&isle, persona, "image/png", Some(meta)).await;
        }

        let message = handlers::series_derive(&env, &serde_json::json!({"batch": true}))
            .await
            .unwrap();
        assert!(
            message.contains("derived=11"),
            "every image is a key under this rule: {message}"
        );

        let mut sizes: Vec<i64> = isle
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT COUNT(*) FROM material_series \
                      WHERE outcome = 'derived' GROUP BY key",
                )?;
                stmt.query_map([], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap();
        sizes.sort_unstable();
        assert_eq!(
            sizes,
            vec![5, 6],
            "selecting the recipe recovers the two runs — through the column, \
             the rule as stored, and the walk"
        );
    }

    /// The per-asset pass answers **every** original of the asset, not
    /// only the primary.
    ///
    /// `series_derive`'s per-asset arm loops the materials and the walk's
    /// population is materials, so both have to hold; this is the
    /// handler-side half of the adapter's
    /// `a_secondary_original_is_its_own_pair_and_gets_its_own_key`.
    /// Without it an `if material.ord != 0 { continue }` — which reads as
    /// harmless while every asset has one original — would pass.
    ///
    /// The two originals carry different recipes, so "both answered" is
    /// two different keys rather than two rows.
    #[tokio::test]
    async fn the_per_asset_pass_answers_every_original_not_only_the_primary() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool, search_dir.path()).await;
        let persona = seed_persona(&isle).await;

        let asset = seed_walked_material(
            &isle,
            persona,
            "image/png",
            Some(vdsl_container(Some("phase8_hires.lua"), 1)),
        )
        .await;
        attach_secondary_walked_material(
            &isle,
            asset,
            "image/png",
            vdsl_container(Some("phase9_portrait.lua"), 2),
        )
        .await;

        let message =
            handlers::series_derive(&env, &serde_json::json!({"asset_id": asset.to_string()}))
                .await
                .unwrap();
        assert!(
            message.contains("derived=2"),
            "one rule, two originals, two answers: {message}"
        );

        let filed: Vec<(i64, Option<String>)> = isle
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT ord, key FROM material_series WHERE asset_id = ?1 ORDER BY ord",
                )?;
                stmt.query_map(rusqlite::params![asset], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap();
        assert_eq!(
            filed.iter().map(|(ord, _)| *ord).collect::<Vec<_>>(),
            vec![0, 1],
            "an answer per original: {filed:#?}"
        );
        assert_ne!(
            filed[0].1, filed[1].1,
            "each original was read as itself — the recipes differ, so the keys do"
        );
        // And the walk agrees there is nothing left, so the per-asset
        // pass and the walk have the same idea of what a pair is.
        let swept = handlers::series_derive(&env, &serde_json::json!({"batch": true}))
            .await
            .unwrap();
        assert_eq!(swept, "series_derive pass: nothing left to derive");
    }

    /// A full page chains, and **the cursor it enqueues is the one it
    /// parses**.
    ///
    /// Everything else here runs against a handful of pairs, so `full` is
    /// always false and the chain branch — with the payload it writes and
    /// the parse that reads it back — never runs at all. The fixture is
    /// `SERIES_DERIVE_PAGE + 1` pairs, the real page size rather than a
    /// test-only knob, because a knob production never turns is how the
    /// real value goes untested.
    ///
    /// The assertion is on the enqueued payload rather than only on the
    /// second page's count, and that is the point: a chained cursor that
    /// fails to parse falls to `None`, which restarts the walk from the
    /// beginning — and since the answered pairs have rows, the *answers*
    /// come out identical while the walk goes quadratic in the number of
    /// pages. Nothing about the outcome can see that. The wire shape can.
    ///
    /// Checked by mutation on 2026-08-10 by renaming the enqueued
    /// `"strategy_id"` key to `"strategy"`: *left `Null`, right
    /// `"019fe8f8-1400-7000-8000-000000000001"`*. Every assertion about
    /// the *answers* still passed under that edit, which is the reason
    /// this test reads the payload.
    #[tokio::test]
    async fn a_full_page_chains_and_the_cursor_it_writes_is_the_one_it_reads() {
        use asterism_core::domain::repository::SeriesRepository as _;

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool.clone(), search_dir.path()).await;
        let persona = seed_persona(&isle).await;

        let page_size = handlers::SERIES_DERIVE_PAGE;
        seed_many_walked_materials(&isle, persona, page_size as usize + 1).await;

        // Where the page ends, read through the same statement the
        // handler runs — so the expectation is the walk's own ordering
        // rather than a second guess at it.
        let first_page = env
            .deps
            .series
            .scan_underived(None, page_size)
            .await
            .unwrap();
        assert_eq!(first_page.len(), page_size as usize, "the page fills");
        let last = first_page.last().expect("page is non-empty");
        let (last_asset, last_ord, last_rule) = (last.asset_id, last.ord, last.strategy.id);

        let first = handlers::series_derive(&env, &serde_json::json!({"batch": true}))
            .await
            .unwrap();
        assert!(
            first.contains(&format!("derived={page_size}")) && first.contains("more=true"),
            "a full page reports itself full: {first}"
        );

        let queued: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(CAST(job AS TEXT), '$.payload') FROM Jobs \
              WHERE json_extract(CAST(job AS TEXT), '$.kind') = 'series_derive'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(queued.len(), 1, "one chained page, not none and not two");
        let chained: serde_json::Value = serde_json::from_str(&queued[0]).unwrap();
        assert_eq!(chained["batch"], true);
        assert_eq!(chained["cursor"]["asset_id"], last_asset.to_string());
        assert_eq!(chained["cursor"]["ord"], last_ord);
        assert_eq!(
            chained["cursor"]["strategy_id"],
            last_rule.to_string(),
            "the cursor names the pair the page ended on, in the shape the parse reads"
        );

        // Running exactly what it enqueued finishes the walk, and stops.
        let second = handlers::series_derive(&env, &chained).await.unwrap();
        assert!(
            second.contains("derived=1") && second.contains("more=false"),
            "the chained page picks up where the first left off: {second}"
        );
        let queued_after: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM Jobs WHERE json_extract(CAST(job AS TEXT), '$.kind') = 'series_derive'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(queued_after, 1, "a short page chains nothing");

        let third = handlers::series_derive(&env, &serde_json::json!({"batch": true}))
            .await
            .unwrap();
        assert_eq!(third, "series_derive pass: nothing left to derive");
    }

    /// The per-asset entry point, end to end: the fingerprint pass writes
    /// a container's metadata and asks for its keys in the same breath.
    ///
    /// Without this an imported file carries no key until the next start,
    /// which is the whole difference between an axis that is derived and
    /// one that is derived eventually. The enqueue is best-effort and
    /// swallowed, so the assertion is on the durable queue row rather
    /// than on the handler's message — a lost enqueue is silent by
    /// design, and only the row proves it happened.
    ///
    /// Checked by mutation on 2026-08-10 by removing the
    /// `derive_series_after_hash` call from `hash_material`: the queue
    /// held no `series_derive` row, and the assertion failed at
    /// *"the fingerprint pass must ask for the keys of the metadata it
    /// just wrote"*.
    #[tokio::test]
    async fn the_fingerprint_pass_asks_for_the_keys_of_the_metadata_it_just_wrote() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool.clone(), search_dir.path()).await;
        let persona = seed_persona(&isle).await;

        // A real PNG carrying a real `vdsl` chunk, so the walker writes
        // `meta_kv` rather than the test writing it.
        let corpus = tempfile::tempdir().unwrap();
        let chunk = serde_json::to_string(&serde_json::json!({
            "script": "phase8_hires.lua",
            "version": "0.4.0",
        }))
        .unwrap();
        let mut text = b"vdsl\0".to_vec();
        text.extend_from_slice(chunk.as_bytes());
        let bytes = pngmeta::test_util::PngBuilder::new()
            .raw_chunk(*b"IDAT", 8, b"pixels!!")
            .raw_chunk(*b"tEXt", text.len() as u32, &text)
            .build();
        let path = corpus.path().join("run.png");
        std::fs::write(&path, &bytes).unwrap();

        let aid = uuid::Uuid::now_v7();
        let locator = path.to_string_lossy().to_string();
        isle.call(move |conn| {
            let stored = crate::sqlite::stored_locator(&locator);
            conn.execute(
                "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                    modality, labels, occurred_at, created_at, updated_at)
                 VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', 0, 0, 0)",
                rusqlite::params![aid, persona, stored],
            )?;
            conn.execute(
                "INSERT INTO material (asset_id, ord, locator, mime, created_at, updated_at)
                 VALUES (?1, 0, ?2, 'image/png', 0, 0)",
                rusqlite::params![aid, stored],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let hashed =
            handlers::material_hash(&env, &serde_json::json!({"asset_id": aid.to_string()}))
                .await
                .unwrap();
        assert!(
            hashed.contains("hashed=1"),
            "the fixture must hash: {hashed}"
        );

        let asked: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(CAST(job AS TEXT), '$.payload.asset_id') FROM Jobs \
              WHERE json_extract(CAST(job AS TEXT), '$.kind') = 'series_derive'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            asked,
            vec![aid.to_string()],
            "the fingerprint pass must ask for the keys of the metadata it just wrote"
        );

        // And running what it asked for derives a key off the container
        // the walker read — no second read of the file.
        let derived =
            handlers::series_derive(&env, &serde_json::json!({"asset_id": aid.to_string()}))
                .await
                .unwrap();
        assert!(derived.contains("derived=1"), "{derived}");
        let rows = filed_series(&isle).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "derived");
        assert!(
            rows[0]
                .1
                .as_deref()
                .is_some_and(|k| k.starts_with("sk1-sha256:"))
        );
    }

    // ---- chapter bands ---------------------------------------------

    /// A material pointing at a real file on disk, at `ord = 0`.
    ///
    /// Seeded through SQL rather than through `AssetService` for the
    /// reason its neighbours are: what is under test is a handler over
    /// stored rows, and routing the fixture through the ingest path
    /// would put that path's own enqueues in the queue this test reads.
    async fn seed_material_at(
        isle: &rusqlite_isle::AsyncIsle,
        persona: uuid::Uuid,
        path: &std::path::Path,
        mime: &str,
    ) -> uuid::Uuid {
        let aid = uuid::Uuid::now_v7();
        let path = path.to_string_lossy().to_string();
        let mime = mime.to_string();
        isle.call(move |conn| {
            let stored = crate::sqlite::stored_locator(&path);
            conn.execute(
                "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                    modality, labels, occurred_at, created_at, updated_at)
                 VALUES (?1, ?2, 'fs', ?3, 'tape', '[]', 0, 0, 0)",
                rusqlite::params![aid, persona, stored],
            )?;
            conn.execute(
                "INSERT INTO material (asset_id, ord, locator, mime, created_at, updated_at)
                 VALUES (?1, 0, ?2, ?3, 0, 0)",
                rusqlite::params![aid, stored, mime],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        aid
    }

    /// The handler end to end: a real container on disk, read by a real
    /// ffmpeg, filed into the imported band by the ports `JobDeps`
    /// carries.
    ///
    /// The reading itself is covered against the same fixture in
    /// `tests/chapter_scan_job.rs`; what only this test can reach is the
    /// wiring — that the handler resolves the two layer ports off
    /// `JobDeps`, hands them to the intake, and reports what landed.
    /// Wiring one of those fields to the wrong isle would leave every
    /// assertion in that file passing.
    #[tokio::test]
    async fn chapter_scan_files_the_sections_a_real_container_declares() {
        let bin = crate::jobs::thumb_ffmpeg::ffmpeg_binary();
        assert!(
            bin.is_some(),
            "ffmpeg is required for this test: brew install ffmpeg (or set $ASTERISM_FFMPEG)"
        );
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../asterism-importer-video/tests/fixtures/chaptered.mkv");
        assert!(
            fixture.is_file(),
            "{} is missing — run `python3 scripts/gen-test-fixtures.py`",
            fixture.display()
        );

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool, search_dir.path()).await;
        let persona = seed_persona(&isle).await;
        let aid = seed_material_at(&isle, persona, &fixture, "video/x-matroska").await;

        let message =
            handlers::chapter_scan(&env, &serde_json::json!({"asset_id": aid.to_string()}))
                .await
                .unwrap();
        assert!(
            message.contains("filed=1") && message.contains("sections=3"),
            "the message states what the file declared: {message}"
        );
        assert!(
            message.contains("refused=0") && message.contains("unreadable=0"),
            "nothing in the fixture is unrepresentable: {message}"
        );

        let layers = crate::sqlite::repo::SqliteMaterialLayerRepository::new(isle.clone());
        let chapters = crate::sqlite::repo::SqliteChapterMarkRepository::new(isle.clone());
        let bands = layers
            .list_by_asset(&asterism_core::domain::value::AssetId::from_uuid(aid))
            .await
            .unwrap();
        let band = bands
            .iter()
            .find(|l| {
                l.origin == asterism_core::domain::material_layer::LayerOrigin::Imported
                    && l.role == asterism_core::domain::material_layer::LayerRole::Structure
            })
            .expect("the reading opened an imported structure band");
        assert!(
            band.is_default,
            "the file's own division is the best answer until a person says otherwise"
        );
        let stored = chapters.list_by_layer(&band.id).await.unwrap();
        assert_eq!(
            stored
                .iter()
                .map(|c| (c.span.start_ms(), c.label.as_str()))
                .collect::<Vec<_>>(),
            [(0, "Opening"), (2_000, ""), (4_000, "Finale")],
            "the nanosecond timestamps the container declares arrive as milliseconds"
        );
    }

    /// A material with no timeline never reaches an ffmpeg, and gets no
    /// band.
    ///
    /// The eligibility rule is stated in three places — the ingest
    /// enqueue, the backfill's SQL, and the handler — and this is the
    /// one that has to hold whatever the other two let through: a
    /// `chapter_scan` aimed at a still by hand is still a `chapter_scan`
    /// that must not open the file.
    #[tokio::test]
    async fn chapter_scan_leaves_a_material_with_no_timeline_alone() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool, search_dir.path()).await;
        let persona = seed_persona(&isle).await;
        let aid = seed_material_at(
            &isle,
            persona,
            std::path::Path::new("/library/plate.png"),
            "image/png",
        )
        .await;

        let message =
            handlers::chapter_scan(&env, &serde_json::json!({"asset_id": aid.to_string()}))
                .await
                .unwrap();
        assert!(
            message.contains("not_timed=1") && message.contains("filed=0"),
            "a still is declined rather than read: {message}"
        );
        let layers = crate::sqlite::repo::SqliteMaterialLayerRepository::new(isle.clone());
        assert!(
            layers
                .list_by_asset(&asterism_core::domain::value::AssetId::from_uuid(aid))
                .await
                .unwrap()
                .is_empty(),
            "declining to read is not a reading, so it opens no band"
        );
    }

    /// An asset that is gone between enqueue and worker is a message,
    /// not an error — the same judgement every other per-asset handler
    /// records, and the reason a purge during an import wave does not
    /// fill the queue with failures.
    #[tokio::test]
    async fn chapter_scan_answers_a_vanished_asset_with_a_message() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool, search_dir.path()).await;

        let message = handlers::chapter_scan(
            &env,
            &serde_json::json!({"asset_id": uuid::Uuid::now_v7().to_string()}),
        )
        .await
        .unwrap();
        assert!(message.contains("gone"), "{message}");
    }

    /// A backfill page over an empty library ends the walk instead of
    /// chaining, which is what keeps a start on a read library at one
    /// query.
    #[tokio::test]
    async fn a_chapter_backfill_with_nothing_left_does_not_chain() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool.clone(), search_dir.path()).await;

        let message = handlers::chapter_scan(&env, &serde_json::json!({"batch": true}))
            .await
            .unwrap();
        assert!(message.contains("nothing left to read"), "{message}");
        let queued: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM Jobs WHERE json_extract(CAST(job AS TEXT), '$.kind') = 'chapter_scan'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(queued, 0, "a short page is the end of the walk");
    }

    /// Deterministic toy encoder for the visual-job tests: the L2
    /// normalized mean RGB plus one constant channel. Enough to make
    /// two red images neighbours and a blue one a stranger.
    struct FakeVisualEncoder {
        identity: asterism_core::domain::visual::ModelIdentity,
    }

    impl FakeVisualEncoder {
        fn new() -> Self {
            Self {
                identity: asterism_core::domain::visual::ModelIdentity {
                    model_id: "fake-model".into(),
                    dim: 4,
                    preprocess_ver: 1,
                },
            }
        }
    }

    impl asterism_core::domain::visual::VisualEncoder for FakeVisualEncoder {
        fn identity(&self) -> &asterism_core::domain::visual::ModelIdentity {
            &self.identity
        }

        fn encode_image(
            &self,
            rgb: &[u8],
            _width: u32,
            _height: u32,
        ) -> Result<Vec<f32>, DomainError> {
            let (mut r, mut g, mut b) = (0f64, 0f64, 0f64);
            for px in rgb.as_chunks::<3>().0 {
                r += px[0] as f64;
                g += px[1] as f64;
                b += px[2] as f64;
            }
            let v = [r as f32, g as f32, b as f32, 1.0];
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
            Ok(v.iter().map(|x| x / norm).collect())
        }

        fn encode_text(&self, text: &str) -> Result<Vec<f32>, DomainError> {
            // A two-word vocabulary is enough to test the mechanics:
            // "red…" names land on the red axis, everything else on
            // the blue one.
            if text.contains("red") {
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            } else {
                Ok(vec![0.0, 0.0, 1.0, 0.0])
            }
        }
    }

    /// Seed one persona and one image asset whose primary material
    /// points at a real PNG painted in `color`.
    async fn seed_image_asset(
        isle: &rusqlite_isle::AsyncIsle,
        persona: uuid::Uuid,
        dir: &std::path::Path,
        name: &str,
        color: [u8; 3],
    ) -> asterism_core::domain::value::AssetId {
        let path = dir.join(name);
        image::RgbImage::from_pixel(8, 8, image::Rgb(color))
            .save(&path)
            .unwrap();
        let id = uuid::Uuid::now_v7();
        // The storage rendering (v63): the tagged object, not a bare path.
        let locator =
            serde_json::json!({ "kind": "file", "path": path.to_string_lossy() }).to_string();
        isle.call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT OR IGNORE INTO persona (id, pack_id, name, created_at, updated_at)
                 VALUES (?1, 'p', 'P', 0, 0)",
                rusqlite::params![persona],
            )?;
            tx.execute(
                "INSERT INTO asset (id, persona_id, source_kind, source_locator,
                                    modality, occurred_at, created_at, updated_at)
                 VALUES (?1, ?2, 'fs', ?3, 'image', 0, 0, 0)",
                rusqlite::params![id, persona, locator],
            )?;
            tx.execute(
                "INSERT INTO material (asset_id, ord, locator, mime, created_at, updated_at)
                 VALUES (?1, 0, ?2, 'image/png', 0, 0)",
                rusqlite::params![id, locator],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
        asterism_core::domain::value::AssetId::from_uuid(id)
    }

    #[tokio::test]
    async fn visual_jobs_skip_without_a_model_and_run_with_one() {
        use asterism_core::domain::edge::EdgeKind;
        use asterism_core::domain::repository::EdgeRepository;

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let image_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool.clone(), search_dir.path()).await;

        let persona = uuid::Uuid::now_v7();
        let red =
            seed_image_asset(&isle, persona, image_dir.path(), "red.png", [220, 30, 20]).await;
        let red2 =
            seed_image_asset(&isle, persona, image_dir.path(), "red2.png", [210, 40, 25]).await;
        let blue =
            seed_image_asset(&isle, persona, image_dir.path(), "blue.png", [10, 20, 230]).await;

        // Without a bound encoder the handler settles as a skip.
        let message = env
            .deps
            .visual_encoder
            .get()
            .map(|_| String::new())
            .unwrap_or_else(|| "unset".into());
        assert_eq!(message, "unset");
        let out =
            handlers::visual_feature(&env, &serde_json::json!({ "asset_id": red.to_string() }))
                .await
                .unwrap();
        assert!(out.contains("no model configured"), "{out}");

        // Bind the fake and encode all three through the batch walk.
        env.deps
            .visual_encoder
            .set(Arc::new(FakeVisualEncoder::new()))
            .map_err(|_| ())
            .unwrap();
        let out = handlers::visual_feature(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        assert!(out.contains("encoded=3"), "{out}");
        let again = handlers::visual_feature(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        assert!(again.contains("nothing left"), "{again}");

        // The rebuild materialises the red pair and refuses the blue
        // stranger — and carries its derivation identity.
        let out = handlers::visual_edge_rebuild(
            &env,
            &serde_json::json!({ "asset_id": red.to_string() }),
        )
        .await
        .unwrap();
        assert!(out.contains("1 visual edge"), "{out}");
        let edges = env
            .deps
            .edges
            .edges_of(&red, Some(EdgeKind::VisualSimilarity), 10)
            .await
            .unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].to, red2);
        assert_eq!(edges[0].label.as_deref(), Some("fake-model"));
        assert!(edges[0].weight.unwrap() > 0.9);
        let _ = blue;

        // The tag pass proposes only what the pixels support: the red
        // image earns the red tag, not the blue one, and evidence is
        // `suggested` — nothing touches `asset_tag`.
        use asterism_core::domain::repository::{TagEvidenceRepository, TagRepository};
        use asterism_core::domain::visual::TagSuggestionDisposition;
        let red_tag = env.deps.tags.find_or_create("red circle").await.unwrap();
        let _blue_tag = env.deps.tags.find_or_create("blue square").await.unwrap();
        let out =
            handlers::visual_tag_suggest(&env, &serde_json::json!({ "asset_id": red.to_string() }))
                .await
                .unwrap();
        assert!(out.contains("1 tag(s) suggested"), "{out}");
        let evidence = env
            .deps
            .tag_evidence
            .of_asset(&red, "fake-model")
            .await
            .unwrap();
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].tag_id, red_tag.id);
        assert_eq!(evidence[0].disposition, TagSuggestionDisposition::Suggested);
        assert!(env.deps.tags.tags_of(&red).await.unwrap().is_empty());

        // The pass stamped the vector, so the backfill has nothing for
        // this asset; the other two are walked and stamped in turn.
        let out = handlers::visual_tag_suggest(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        assert!(out.contains("backfill"), "{out}");
        let out = handlers::visual_tag_suggest(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        assert!(out.contains("nothing left"), "{out}");
    }

    /// The bound trained head scores its rows and the per-head stamp
    /// re-walks the already-suggested library (#132): a tag with a
    /// trained row follows the row's verdict instead of cosine, every
    /// other tag stays zero-shot, and rows the new head does not
    /// affirm leave the queue.
    #[tokio::test]
    async fn a_bound_head_scores_its_rows_and_rewalks_the_library() {
        use asterism_core::domain::repository::{TagEvidenceRepository, TagRepository};
        use asterism_core::domain::tag_head::{BoundTagHead, TrainedRow};
        use asterism_core::domain::visual::{TagHeadRef, TagSuggestionDisposition};

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (isle, _driver) = crate::sqlite::open_and_migrate_in_memory().await.unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let image_dir = tempfile::tempdir().unwrap();
        let env = series_job_env(&isle, pool.clone(), search_dir.path()).await;

        let persona = uuid::Uuid::now_v7();
        let red =
            seed_image_asset(&isle, persona, image_dir.path(), "red.png", [220, 30, 20]).await;
        let blue =
            seed_image_asset(&isle, persona, image_dir.path(), "blue.png", [10, 20, 230]).await;
        env.deps
            .visual_encoder
            .set(Arc::new(FakeVisualEncoder::new()))
            .map_err(|_| ())
            .unwrap();
        let out = handlers::visual_feature(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        assert!(out.contains("encoded=2"), "{out}");
        let red_tag = env.deps.tags.find_or_create("red circle").await.unwrap();
        let blue_tag = env.deps.tags.find_or_create("blue square").await.unwrap();

        // The zero-shot pass walks and stamps both assets.
        handlers::visual_tag_suggest(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        let out = handlers::visual_tag_suggest(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        assert!(out.contains("nothing left"), "{out}");

        // A trained head arrives with two rows: the blue tag weighted
        // to accept a blue vector (fake encoder: normalized mean RGB +
        // constant, so the third channel is the blue one) and reject a
        // red one — and the red tag rejecting everything, so the
        // zero-shot red-on-red suggestion is no longer affirmed and
        // retirement has something real to do.
        let mut rows = std::collections::BTreeMap::new();
        rows.insert(
            blue_tag.id,
            TrainedRow {
                weights: vec![0.0, 0.0, 8.0, 0.0],
                bias: -2.0,
            },
        );
        rows.insert(
            red_tag.id,
            TrainedRow {
                weights: vec![0.0; 4],
                bias: -5.0,
            },
        );
        env.deps
            .tag_head
            .set(Arc::new(BoundTagHead {
                head: TagHeadRef::new("head-v1").unwrap(),
                rows,
            }))
            .map_err(|_| ())
            .unwrap();

        // The per-head stamp re-offers the whole library to the new
        // head — no re-encode happened, the vectors are the same.
        let out = handlers::visual_tag_suggest(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        assert!(!out.contains("nothing left"), "{out}");

        // Blue: the trained row accepts, and the evidence carries the
        // head that said so, with a probability past even odds.
        let blue_rows = env
            .deps
            .tag_evidence
            .of_asset(&blue, "fake-model")
            .await
            .unwrap();
        let b = blue_rows.iter().find(|r| r.tag_id == blue_tag.id).unwrap();
        assert_eq!(b.head.as_str(), "head-v1");
        assert_eq!(b.disposition, TagSuggestionDisposition::Suggested);
        assert!(b.score > 0.5, "{}", b.score);

        // Red: both trained rows reject it, so nothing lands — and the
        // zero-shot pass's red-on-red suggestion, which head-v1 did
        // not re-affirm, has been retired. An unruled suggestion is
        // the current head's opinion, and the current head's opinion
        // is "no".
        let red_rows = env
            .deps
            .tag_evidence
            .of_asset(&red, "fake-model")
            .await
            .unwrap();
        assert!(red_rows.is_empty(), "{red_rows:?}");

        // Stamped under head-v1: the walk is done until the next head.
        let out = handlers::visual_tag_suggest(&env, &serde_json::json!({ "batch": true }))
            .await
            .unwrap();
        assert!(out.contains("nothing left"), "{out}");
    }
}
