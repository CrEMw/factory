//! Tracker sync: hub tickets and the issues of an outside tracker, Jira Cloud the first kind (docs/configuration.md
//! "Tracker sync"). Off unless `$HUB_SEED_DIR/tracker.toml` exists: without it no worker runs and the routes answer 404.
//!
//! Hub to Jira: the outbox `sync.dirty` (1003_tracker_sync.sql) marks a ticket on every journal row except the seed's and
//! the sync's own. Every 2 s the worker takes up to 20 due rows and pushes the current state of each ticket in a mapped
//! project: summary and status (a transition chosen by the name of its target status) when the journal fields name them,
//! the mapped links when an `edge:<rel>` field is there, the labels `hub-ref-<account>-<code>` and `hub-cancelled`, and
//! the issue property `factory-hub` with the provenance of the last write from the journal. A ticket without `legacy_id`
//! gets an issue: the hub-ref label is searched first (a push that died before the write-back adopts its issue), then
//! the issue is created and its key written to `legacy_id` as `service:tracker`. Errors back off (5 s doubling, at most
//! 10 min; `Retry-After` of a 429 pauses all calls); a push Jira will never take closes its row (`Rejected`), and a
//! push queues its issue for a pull. `mode = "dry_run"` reads Jira and logs every write instead.
//!
//! Jira to hub: direct polling uses scheduled Jira REST reads with OAuth client credentials or a scoped PAT. With Forge,
//! Forge Remote calls `POST /api/jira/events` (product events) and `POST /api/jira/tick` (scheduled) through
//! hub-web. Each call carries a Forge Invocation Token (FIT), checked here against the Forge JWKS (RS256, issuer, the app
//! id as audience, expiry, the configured cloud id); anything else is 401. The call also carries the app system token
//! (`x-forge-oauth-system`), kept in memory, so after a restart pushes wait for
//! the next Forge call. An event only queues the issue key; the worker reads the issue and applies summary and status
//! as `service:jira` when `fields.updated` is newer than `imported_updated_at` and the ticket has no pending push (the hub
//! wins). Only keys of mapped projects, only tickets of the mapped hub project. A created issue in a mapped project
//! becomes a hub ticket unless it carries this install's hub-ref label; other unknown keys are ignored; a deletion
//! event cancels its ticket. A tick re-reads every issue of the mapped projects updated since the newest
//! `imported_updated_at` minus 10 minutes, which covers lost events.
//!

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use axum::{
    Extension,
    body::Bytes,
    http::{HeaderMap, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{
    Method,
    header::{AUTHORIZATION, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use tracing::Instrument;

use crate::{
    code_for, telemetry, tracker_oauth::OAuth, tracker_pat::PatCredentials, tracker_pat_outbox, tx,
};

#[cfg(test)]
#[path = "tracker_pat_pg_tests.rs"]
mod pat_pg_tests;
#[path = "tracker_pat_writes.rs"]
mod pat_writes;

/// The FIT as hub-web passes it on: its own `authorization` header carries the hub caller secret.
pub const FIT_HEADER: &str = "x-forge-invocation-token";
/// The app system token Forge sends with `auth.appSystemToken`.
pub const TOKEN_HEADER: &str = "x-forge-oauth-system";
const JWKS_URL: &str = "https://forge.cdn.prod.atlassian-dev.net/.well-known/jwks.json";
const FIT_ISSUER: &str = "forge/invocation-token";
const PROPERTY: &str = "factory-hub";
const CANCELLED_LABEL: &str = "hub-cancelled";
const STATUSES: [&str; 4] = ["open", "doing", "done", "cancelled"];
/// Journal kinds that never mark (the trigger of 1003) and never show in the provenance.
const QUIET_KINDS: [&str; 3] = ["seed", "service:tracker", "service:jira"];
const EVERY: Duration = Duration::from_secs(2);
const OAUTH_RETRY: Duration = Duration::from_secs(30);
const BATCH: i64 = 20;
const MAX_BACKOFF_SECS: i64 = 600;
/// A dry run leaves its rows pending and looks at them again after this long; going live re-arms them.
const DRY_RUN_AGAIN_SECS: i64 = 3600;
const DRY_RUN: &str = "dry_run";

#[derive(Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    DryRun,
    Live,
}

/// `tracker.toml`.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    kind: String,
    mode: Mode,
    /// The Jira Cloud site id: API base and the FIT context.
    cloud_id: String,
    /// The Forge app id (`ari:cloud:ecosystem::app/<uuid>`): the FIT audience.
    app_id: Option<String>,
    polling: Option<Polling>,
    #[serde(rename = "project")]
    projects: Vec<Project>,
    /// Read the complete mapped projects on each scheduled reconciliation, including parent and issue links.
    #[serde(default)]
    full_reconciliation: bool,
    /// Hub status to the name of a Jira status, all four.
    status: BTreeMap<String, String>,
    /// Hub relation to the name of a Jira link type; other relations stay in the hub.
    #[serde(default)]
    links: BTreeMap<String, String>,
    #[serde(skip)]
    api_base: String,
    #[serde(skip)]
    jwks_url: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Polling {
    credentials_file: PathBuf,
    interval_seconds: u64,
    #[serde(default)]
    auth: PollingAuth,
    #[serde(default)]
    personal_writes: bool,
}

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum PollingAuth {
    #[default]
    Oauth,
    Pat,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Project {
    hub: String,
    jira: String,
    issue_type: String,
}

impl Config {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let mut c: Self = toml::from_str(text).context("parse tracker.toml")?;
        ensure!(
            c.kind == "jira",
            "tracker.toml: kind = \"jira\" is the only kind"
        );
        ensure!(
            !c.cloud_id.is_empty()
                && c.cloud_id.len() <= 64
                && c.cloud_id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b'-'),
            "tracker.toml: cloud_id is a UUID"
        );
        ensure!(
            matches!((&c.app_id, &c.polling), (Some(_), None) | (None, Some(_))),
            "tracker.toml: configure app_id or [polling]"
        );
        if let Some(app_id) = &c.app_id {
            ensure!(!app_id.trim().is_empty(), "tracker.toml: app_id is empty");
        }
        if let Some(polling) = &c.polling {
            ensure!(
                polling.credentials_file.is_absolute(),
                "tracker.toml: polling.credentials_file must be an absolute path"
            );
            ensure!(
                (30..=86400).contains(&polling.interval_seconds),
                "tracker.toml: polling.interval_seconds must be between 30 and 86400"
            );
            ensure!(
                polling.auth != PollingAuth::Pat || c.full_reconciliation,
                "tracker.toml: PAT polling needs full_reconciliation"
            );
            ensure!(
                !polling.personal_writes || polling.auth == PollingAuth::Pat,
                "tracker.toml: personal_writes needs PAT authentication"
            );
        }
        ensure!(
            !c.projects.is_empty(),
            "tracker.toml: at least one [[project]]"
        );
        for p in &c.projects {
            ensure!(
                crate::valid_project(&p.hub),
                "tracker.toml: bad hub project {:?}",
                p.hub
            );
            // The key goes into JQL unquoted: Jira project keys are capital letters, digits and underscores.
            ensure!(
                p.jira.len() <= 50
                    && p.jira.starts_with(|c: char| c.is_ascii_uppercase())
                    && p.jira
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                "tracker.toml: bad Jira project key {:?}",
                p.jira
            );
            ensure!(
                !p.issue_type.trim().is_empty(),
                "tracker.toml: issue_type is required"
            );
        }
        ensure!(
            c.status.len() == 4 && STATUSES.iter().all(|s| c.status.contains_key(*s)),
            "tracker.toml: [status] maps exactly open, doing, done and cancelled"
        );
        c.api_base = format!("https://api.atlassian.com/ex/jira/{}", c.cloud_id);
        c.jwks_url = JWKS_URL.to_owned();
        Ok(c)
    }

    fn by_hub(&self, project: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.hub == project)
    }

    fn by_jira(&self, key: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.jira == key)
    }

    fn hub_projects(&self) -> Vec<String> {
        self.projects.iter().map(|p| p.hub.clone()).collect()
    }

    /// The hub status of a Jira status. Two hub statuses on one Jira status (cancelled and done on Done): the
    /// `hub-cancelled` label tells them apart. A Jira status the map does not name: `None`, the hub keeps its status.
    fn hub_status(&self, jira: &str, labels: &[String]) -> Option<&'static str> {
        let hits: Vec<&'static str> = STATUSES
            .into_iter()
            .filter(|s| self.status[*s].eq_ignore_ascii_case(jira))
            .collect();
        let cancelled = labels.iter().any(|l| l == CANCELLED_LABEL);
        if hits.contains(&"cancelled") && (cancelled || hits.len() == 1) {
            return Some("cancelled");
        }
        hits.into_iter().find(|s| *s != "cancelled")
    }
}

#[derive(Deserialize, Clone, Debug)]
struct Jwk {
    kid: String,
    n: String,
    e: String,
}

/// A 429 (or 503 with `Retry-After`): the row waits that long and every call pauses.
#[derive(Debug)]
struct RateLimited(i64);

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rate limited, retry after {} s", self.0)
    }
}

impl std::error::Error for RateLimited {}

/// A push Jira will never take as it is: a 400 (a summary over 255 characters, a required field on the transition
/// screen), no transition to the target status, an issue gone or out of the app's sight. Retrying would keep the row
/// pending forever, and a pending row blocks every pull of the ticket: the row is closed, its error kept.
#[derive(Debug)]
struct Rejected(String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

/// code, project, summary, status, body, legacy key, immutable Jira ID and fields of a pending push.
type PushRow = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Vec<String>,
);

struct NewJiraIssue<'a> {
    summary: &'a str,
    body: &'a str,
    label: &'a str,
}
#[derive(sqlx::FromRow)]
struct PullRow {
    seq: i64,
    project: String,
    legacy_id: Option<String>,
    jira_issue_id: Option<String>,
    summary: String,
    status: String,
    imported_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pending: bool,
}

/// What the events of one queued key said.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Seen {
    created: bool,
    /// Only a deletion event cancels: Jira answers 404 for an issue the app cannot see as well.
    deleted: bool,
}

pub struct Tracker {
    cfg: Config,
    account: String,
    http: reqwest::Client,
    token: Mutex<Option<String>>,
    oauth: Option<OAuth>,
    pat: Option<Mutex<PatCredentials>>,
    pat_writes: bool,
    /// Direct polling waits for the first successful reconciliation before sending pending writes.
    poll_ready: AtomicBool,
    /// Issue keys to read, from events, the reconcile and pushes.
    inbox: Mutex<BTreeMap<String, Seen>>,
    reconcile: AtomicBool,
    pause_until: Mutex<Option<Instant>>,
    jwks: Mutex<(Option<Instant>, Vec<Jwk>)>,
}

/// The tracker of `tracker.toml`, its worker spawned; `None` without the file. Refuses a database without the outbox
/// (`HUB_MIGRATIONS=chain` has no 1003).
pub async fn start(
    db: &PgPool,
    text: Option<&str>,
    account: &str,
    authenticated_users: bool,
) -> anyhow::Result<Option<Arc<Tracker>>> {
    let Some(text) = text else {
        return Ok(None);
    };
    let mut t = Tracker::new(Config::parse(text)?, account)?;
    let outbox: Option<String> = sqlx::query_scalar("select to_regclass('sync.dirty')::text")
        .fetch_one(db)
        .await
        .context("look for sync.dirty")?;
    ensure!(
        outbox.is_some(),
        "tracker.toml needs the table sync.dirty (baseline migration 1003); HUB_MIGRATIONS=chain does not have it"
    );
    t.pat_writes = !t.dry() && t.cfg.polling.as_ref().is_some_and(|p| p.personal_writes);
    ensure!(
        !t.pat_writes || authenticated_users,
        "personal Jira writes need HUB_CALLERS_REQUIRED and an authenticated hub-web caller"
    );
    let writable_projects = if t.pat_writes {
        t.cfg.hub_projects()
    } else {
        Vec::new()
    };
    tracker_pat_outbox::set_projects(db, &writable_projects).await?;
    let t = Arc::new(t);
    tracing::info!(mode = ?t.cfg.mode, projects = ?t.cfg.hub_projects(), personal_writes = t.pat_writes, "tracker sync on");
    let (worker, db) = (t.clone(), db.clone());
    tokio::spawn(async move { worker.run(db).await });
    Ok(Some(t))
}

impl Tracker {
    fn new(cfg: Config, account: &str) -> anyhow::Result<Self> {
        let oauth = cfg
            .polling
            .as_ref()
            .filter(|p| p.auth == PollingAuth::Oauth)
            .map(|p| OAuth::load(&p.credentials_file))
            .transpose()?;
        let pat = cfg
            .polling
            .as_ref()
            .filter(|p| p.auth == PollingAuth::Pat)
            .map(|p| PatCredentials::load(&p.credentials_file).map(Mutex::new))
            .transpose()?;
        let mut http = reqwest::Client::builder().timeout(Duration::from_secs(20));
        if pat.is_some() {
            http = http.redirect(reqwest::redirect::Policy::none());
        }
        Ok(Self {
            cfg,
            account: account.to_owned(),
            http: http.build().context("tracker http client")?,
            token: Mutex::new(None),
            oauth,
            pat,
            pat_writes: false,
            poll_ready: AtomicBool::new(false),
            inbox: Mutex::new(BTreeMap::new()),
            reconcile: AtomicBool::new(true),
            pause_until: Mutex::new(None),
            jwks: Mutex::new((None, Vec::new())),
        })
    }

    fn dry(&self) -> bool {
        self.cfg.mode == Mode::DryRun
    }

    fn label(&self, code: &str) -> String {
        format!("hub-ref-{}-{code}", self.account)
    }

    async fn run(self: Arc<Self>, db: PgPool) {
        if self.pat.is_none()
            && !(self.cfg.full_reconciliation && self.dry())
            && let Err(e) = self.prepare(&db).await
        {
            tracing::warn!(error = format!("{e:#}"), "tracker prepare failed");
        }
        let mut every = tokio::time::interval(EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut next_poll = Instant::now();
        let poll_period = self
            .cfg
            .polling
            .as_ref()
            .map(|p| Duration::from_secs(p.interval_seconds));
        loop {
            every.tick().await;
            let now = Instant::now();
            if let Some(period) = poll_period
                && now >= next_poll
                && !self.paused()
            {
                self.reconcile.store(true, Ordering::Relaxed);
                next_poll = now + period;
            }
            if let Err(e) = self.round(&db).await {
                tracing::warn!(error = format!("{e:#}"), "tracker round failed");
            }
        }
    }

    /// Queue Hub-origin tickets before the worker starts. The incremental tracker also labels existing Jira pairs.
    /// Clear stale field names for a project the worker has never seen, and rearm pending dry-run rows in live mode.
    async fn prepare(&self, db: &PgPool) -> anyhow::Result<()> {
        sqlx::query(
            "update sync.dirty d set fields = '{}' from tickets t \
             where t.seq = d.ticket_seq and d.account = public.instance_account() and t.project = any($1) \
               and d.fields <> '{}' and not exists (select 1 from sync.dirty prev join tickets pt on pt.seq = prev.ticket_seq \
                 where prev.account = d.account and pt.project = t.project and (prev.done > 0 or prev.last_error is not null))",
        )
        .bind(self.cfg.hub_projects())
        .execute(db)
        .instrument(telemetry::db_span("forget the backlog of new projects"))
        .await
        .context("forget the backlog of new projects")?;
        sqlx::query(
            "insert into sync.dirty (ticket_seq) select seq from tickets \
             where project = any($1) and ($2 or legacy_id is null) \
             on conflict do nothing",
        )
        .bind(self.cfg.hub_projects())
        .bind(!self.cfg.full_reconciliation)
        .execute(db)
        .instrument(telemetry::db_span("seed sync rows"))
        .await
        .context("seed sync rows")?;
        if !self.dry() {
            sqlx::query(
                "update sync.dirty d set next_try = now(), last_error = null from tickets t \
                 where d.ticket_seq = t.seq and d.last_error = $1 and d.marked > d.done and t.project = any($2)",
            )
            .bind(DRY_RUN)
            .bind(self.cfg.hub_projects())
            .execute(db)
            .instrument(telemetry::db_span("re-arm dry run rows"))
            .await
            .context("re-arm dry run rows")?;
        }
        Ok(())
    }

    async fn round(&self, db: &PgPool) -> anyhow::Result<()> {
        if self.paused() {
            return Ok(());
        }
        if self.cfg.polling.is_none() && self.token.lock().unwrap().is_none() {
            tracing::debug!("tracker waits for the app system token");
            return Ok(());
        }
        // Hold one worker round across rolling deployments. Ticket writes use their own transactions.
        let mut lock = db.begin().await.context("begin tracker lock")?;
        let acquired: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock(193702, 0)")
            .fetch_one(&mut *lock)
            .await
            .context("acquire tracker lock")?;
        if !acquired {
            return Ok(());
        }
        if let (Some(pat), Some(polling)) = (&self.pat, &self.cfg.polling) {
            let credentials = PatCredentials::load(&polling.credentials_file)?;
            *pat.lock().unwrap() = credentials;
        }
        if self.reconcile.swap(false, Ordering::Relaxed) {
            match self.reconcile(db).await {
                Ok(()) => self.poll_ready.store(true, Ordering::Relaxed),
                Err(e) => {
                    // Direct polling retries on its schedule. Forge also retries after a failed catch-up.
                    if self.cfg.polling.is_none() {
                        self.reconcile.store(true, Ordering::Relaxed);
                    }
                    tracing::warn!(error = format!("{e:#}"), "tracker reconcile failed");
                }
            }
        }
        if self.cfg.polling.is_some() && !self.poll_ready.load(Ordering::Relaxed) {
            return Ok(());
        }
        let inbox = std::mem::take(&mut *self.inbox.lock().unwrap());
        for (key, seen) in inbox {
            if let Err(e) = self.pull(db, &key, seen).await {
                tracing::warn!(key, error = format!("{e:#}"), "tracker pull failed");
                // Not lost: the next tick reads it again.
                self.reconcile.store(true, Ordering::Relaxed);
            }
        }
        // Full-reconciliation dry runs inspect Jira and Hub without marking or processing the durable outbox.
        if self.cfg.full_reconciliation && self.dry() {
            return Ok(());
        }
        if self.pat.is_some() {
            if self.pat_writes {
                self.push_personal_pending(db).await?;
            }
            lock.rollback().await.context("release tracker lock")?;
            return Ok(());
        }
        // Rows of unmapped projects stay pending, as on an install without a tracker: updating them here would lock
        // against the hub's own writes.
        let due: Vec<i64> = sqlx::query_scalar(
            "select d.ticket_seq from sync.dirty d join tickets t on t.seq = d.ticket_seq \
             where d.account = public.instance_account() and d.marked > d.done and d.next_try <= now() \
               and t.project = any($2) order by d.next_try limit $1",
        )
        .bind(BATCH)
        .bind(self.cfg.hub_projects())
        .fetch_all(db)
        .instrument(telemetry::db_span("select due sync rows"))
        .await
        .context("select due sync rows")?;
        for seq in due {
            if self.paused() {
                break;
            }
            self.process(db, seq).await?;
        }
        lock.rollback().await.context("release tracker lock")?;
        Ok(())
    }

    fn paused(&self) -> bool {
        self.pause_until
            .lock()
            .unwrap()
            .is_some_and(|t| Instant::now() < t)
    }

    /// One push and its outcome on the row: done, or the error and the next try.
    async fn process(&self, db: &PgPool, seq: i64) -> anyhow::Result<()> {
        let marked: Option<i64> = sqlx::query_scalar(
            "select marked from sync.dirty where account = public.instance_account() and ticket_seq = $1",
        )
        .bind(seq)
        .fetch_optional(db)
        .await
        .context("select sync row")?;
        let Some(marked) = marked else {
            return Ok(());
        };
        let outcome = self.push(db, seq).await;
        let q = match &outcome {
            Ok(()) if self.dry() => sqlx::query(
                "update sync.dirty set attempts = 0, last_error = $2, \
                   next_try = now() + make_interval(secs => $3) \
                 where account = public.instance_account() and ticket_seq = $1",
            )
            .bind(seq)
            .bind(DRY_RUN)
            .bind(DRY_RUN_AGAIN_SECS as f64),
            Ok(()) => sqlx::query(
                "update sync.dirty set done = greatest(done, $2), \
                   fields = case when marked = $2 then '{}' else fields end, \
                   attempts = 0, last_error = null, next_try = now() \
                 where account = public.instance_account() and ticket_seq = $1",
            )
            .bind(seq)
            .bind(marked),
            Err(e) if e.chain().any(|c| c.is::<Rejected>()) => {
                tracing::warn!(
                    seq,
                    error = format!("{e:#}"),
                    "tracker push rejected, given up"
                );
                opentelemetry::global::meter("hub")
                    .u64_counter("hub.tracker.push.rejected")
                    .build()
                    .add(1, &[]);
                sqlx::query(
                    "update sync.dirty set done = greatest(done, $2), \
                       fields = case when marked = $2 then '{}' else fields end, \
                       attempts = attempts + 1, last_error = left($3, 500), next_try = now() \
                     where account = public.instance_account() and ticket_seq = $1",
                )
                .bind(seq)
                .bind(marked)
                .bind(format!("rejected: {e:#}"))
            }
            Err(e) => {
                let wait = e
                    .downcast_ref::<RateLimited>()
                    .map(|r| r.0)
                    .unwrap_or_default();
                tracing::warn!(seq, error = format!("{e:#}"), "tracker push failed");
                sqlx::query(
                    "update sync.dirty set attempts = attempts + 1, last_error = left($2, 500), \
                       next_try = now() + make_interval(secs => greatest($3, least($4, 5 * 2 ^ least(attempts, 20)))) \
                     where account = public.instance_account() and ticket_seq = $1",
                )
                .bind(seq)
                .bind(format!("{e:#}"))
                .bind(wait as f64)
                .bind(MAX_BACKOFF_SECS as f64)
            }
        };
        q.execute(db)
            .instrument(telemetry::db_span("update sync row"))
            .await
            .context("update sync row")?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------------------------
    // Hub to Jira

    async fn push(&self, db: &PgPool, seq: i64) -> anyhow::Result<()> {
        let row: Option<PushRow> =
            sqlx::query_as(
                "select t.code, t.project, t.summary, t.status, t.body, t.legacy_id, \
                        case when t.jira_cloud_id = $2 then t.jira_issue_id end, d.fields \
                 from tickets t join sync.dirty d on d.ticket_seq = t.seq and d.account = public.instance_account() \
                 where t.seq = $1",
            )
            .bind(seq)
            .bind(self.cfg.full_reconciliation.then_some(&self.cfg.cloud_id))
            .fetch_optional(db)
            .instrument(telemetry::db_span("select ticket to push"))
            .await
            .context("select ticket to push")?;
        let Some((code, project, summary, status, body, legacy_id, jira_issue_id, fields)) = row
        else {
            return Ok(());
        };
        let Some(p) = self.cfg.by_hub(&project) else {
            return Ok(());
        };
        let label = self.label(&code);
        let has = |f: &str| fields.iter().any(|x| x == f || x == "created");
        let (key, fresh) = match legacy_id {
            Some(k) => (k, false),
            None => match self
                .adopt_or_create(
                    db,
                    seq,
                    p,
                    NewJiraIssue {
                        summary: &summary,
                        body: &body,
                        label: &label,
                    },
                    None,
                )
                .await?
            {
                Some(k) => (k, true),
                None => return Ok(()),
            },
        };
        let id_or_key = jira_issue_id.as_deref().unwrap_or(&key);
        let path = format!("/rest/api/3/issue/{id_or_key}");
        let Some(issue) = self
            .send(
                Method::GET,
                &format!(
                    "{path}?fields=summary,status,labels,project,issuelinks&properties={PROPERTY}"
                ),
                None,
                false,
            )
            .await?
        else {
            return Err(Rejected(format!("{key}: no such issue, or the app cannot see it")).into());
        };
        let jira_key = if self.cfg.full_reconciliation {
            if issue["fields"]["project"]["key"] != p.jira {
                return Err(Rejected(format!(
                    "{key}: issue is outside the configured Jira project"
                ))
                .into());
            }
            snapshot_key(p, &issue)?
        } else {
            &key
        };
        let f = &issue["fields"];
        let labels: Vec<String> = serde_json::from_value(f["labels"].clone()).unwrap_or_default();
        let mut edit = serde_json::Map::new();
        if (fresh || has("summary")) && f["summary"].as_str() != Some(summary.as_str()) {
            edit.insert("fields".into(), json!({"summary": summary}));
        }
        let mut label_ops = Vec::new();
        if !labels.contains(&label) {
            label_ops.push(json!({"add": label}));
        }
        if fresh || has("status") {
            let cancelled = status == "cancelled";
            if cancelled != labels.iter().any(|l| l == CANCELLED_LABEL) {
                label_ops
                    .push(json!({ (if cancelled { "add" } else { "remove" }): CANCELLED_LABEL }));
            }
        }
        if !label_ops.is_empty() {
            edit.insert("update".into(), json!({"labels": label_ops}));
        }
        if !edit.is_empty() {
            self.send(Method::PUT, &path, Some(Value::Object(edit)), true)
                .await?;
        }
        if fresh || has("status") {
            let target = &self.cfg.status[&status];
            if !f["status"]["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(target))
            {
                self.transition(id_or_key, target, None).await?;
            }
        }
        if fresh || fields.iter().any(|x| x.starts_with("edge:")) {
            self.push_links(db, seq, jira_key, f).await?;
        }
        let prop = self.provenance(db, seq, &code).await?;
        if issue["properties"][PROPERTY] != prop {
            self.send(
                Method::PUT,
                &format!("{path}/properties/{PROPERTY}"),
                Some(prop),
                true,
            )
            .await?;
        }
        if !self.dry() {
            // A Jira edit skipped as pending while this push waited: read the issue once more.
            self.inbox
                .lock()
                .unwrap()
                .entry(jira_key.to_owned())
                .or_default();
        }
        Ok(())
    }

    /// The issue of a hub-born ticket: the one carrying its hub-ref label, else a new one; the key goes to `legacy_id`.
    /// `None` in a dry run.
    async fn adopt_or_create(
        &self,
        db: &PgPool,
        seq: i64,
        p: &Project,
        issue: NewJiraIssue<'_>,
        credential: Option<&HeaderValue>,
    ) -> anyhow::Result<Option<String>> {
        let NewJiraIssue {
            summary,
            body,
            label,
        } = issue;
        let mut jql = format!("labels = \"{label}\"");
        if self.cfg.full_reconciliation {
            jql = format!("project = {} AND {jql}", p.jira);
        }
        let found = self
            .search(&jql, 1, credential)
            .await?
            .into_iter()
            .next()
            .map(|i| i.0);
        if self.dry() {
            tracing::info!(seq, adopt = ?found, "tracker dry_run: would create or adopt an issue");
            return Ok(None);
        }
        let key = match found {
            Some(k) => k,
            None => {
                let mut fields = json!({
                    "project": {"key": p.jira},
                    "issuetype": {"name": p.issue_type},
                    "summary": summary,
                    "labels": [label],
                });
                if !body.trim().is_empty() {
                    fields["description"] = json!({"type": "doc", "version": 1, "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": body}]}]});
                }
                let res = self
                    .send_as(
                        Method::POST,
                        "/rest/api/3/issue",
                        Some(json!({ "fields": fields })),
                        true,
                        credential,
                    )
                    .await?
                    .unwrap_or_default();
                res["key"]
                    .as_str()
                    .context("create issue: no key in the answer")?
                    .to_owned()
            }
        };
        let mut tx = begin(db, "tracker", "service:tracker").await?;
        sqlx::query("update tickets set legacy_id = $2 where seq = $1 and legacy_id is null")
            .bind(seq)
            .bind(&key)
            .execute(&mut *tx)
            .await
            .context("write legacy_id")?;
        // A ticket linking to this one could not push that link while this one had no key.
        sqlx::query(
            "select sync.touch(e.account, gs.ticket_seq, 'edge:' || e.rel) from graph.ticket gd \
             join graph.edge e on e.dst = gd.node_id and e.account = gd.account and e.valid_to is null \
               and e.state = 'confirmed' and e.rel = any($2) \
             join graph.ticket gs on gs.node_id = e.src and gs.account = e.account \
             where gd.account = public.instance_account() and gd.ticket_seq = $1 \
             order by gs.ticket_seq",
        )
        .bind(seq)
        .bind(self.cfg.links.keys().cloned().collect::<Vec<_>>())
        .execute(&mut *tx)
        .await
        .context("mark linked tickets")?;
        tx.commit().await.context("commit legacy_id")?;
        Ok(Some(key))
    }

    async fn transition(
        &self,
        key: &str,
        target: &str,
        credential: Option<&HeaderValue>,
    ) -> anyhow::Result<()> {
        let path = format!("/rest/api/3/issue/{key}/transitions");
        let list = self
            .send_as(Method::GET, &path, None, false, credential)
            .await?
            .unwrap_or_default();
        let id = list["transitions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| {
                t["to"]["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
            })
            .and_then(|t| t["id"].as_str())
            .ok_or_else(|| Rejected(format!("{key}: no transition to {target:?}")))?;
        let response = self
            .send_as(
                Method::POST,
                &path,
                Some(json!({"transition": {"id": id}})),
                true,
                credential,
            )
            .await?;
        ensure!(
            credential.is_none() || response.is_some(),
            "Jira transition is unavailable"
        );
        Ok(())
    }

    /// Outward links of the mapped types: the hub's live confirmed edges whose other end has a key. A Jira link is removed
    /// only where the hub had that edge and closed it: Jira links are not pulled, so any other link is a person's.
    async fn push_links(&self, db: &PgPool, seq: i64, key: &str, f: &Value) -> anyhow::Result<()> {
        if self.cfg.links.is_empty() {
            return Ok(());
        }
        let edges: Vec<(String, String, bool)> = sqlx::query_as(
            "select e.rel, t.legacy_id, e.valid_to is null from graph.ticket gs \
             join graph.edge e on e.src = gs.node_id and e.account = gs.account and e.rel = any($2) \
               and (e.valid_to is not null or e.state = 'confirmed') \
             join graph.ticket gd on gd.node_id = e.dst and gd.account = e.account \
             join tickets t on t.seq = gd.ticket_seq \
             where gs.account = public.instance_account() and gs.ticket_seq = $1 and t.legacy_id is not null",
        )
        .bind(seq)
        .bind(self.cfg.links.keys().cloned().collect::<Vec<_>>())
        .fetch_all(db)
        .await
        .context("select edges to push")?;
        let (live, closed): (Vec<_>, Vec<_>) = edges.into_iter().partition(|e| e.2);
        let pairs = |v: Vec<(String, String, bool)>| -> BTreeSet<(String, String)> {
            v.into_iter()
                .map(|(rel, k, _)| (self.cfg.links[&rel].clone(), k))
                .collect()
        };
        let (want, gone) = (pairs(live), pairs(closed));
        let types: BTreeSet<&String> = self.cfg.links.values().collect();
        let have: Vec<(String, String, String)> = f["issuelinks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| {
                let ty = l["type"]["name"].as_str()?.to_owned();
                let other = l["outwardIssue"]["key"].as_str()?.to_owned();
                Some((ty, other, l["id"].as_str()?.to_owned()))
            })
            .filter(|(ty, _, _)| types.contains(ty))
            .collect();
        for (ty, other) in &want {
            if !have.iter().any(|(t, o, _)| t == ty && o == other) {
                // inwardIssue carries the outward phrase: `key` blocks `other`.
                self.send(
                    Method::POST,
                    "/rest/api/3/issueLink",
                    Some(json!({"type": {"name": ty}, "inwardIssue": {"key": key}, "outwardIssue": {"key": other}})),
                    true,
                )
                .await?;
            }
        }
        for (ty, other, id) in &have {
            let pair = (ty.clone(), other.clone());
            if gone.contains(&pair) && !want.contains(&pair) {
                self.send(
                    Method::DELETE,
                    &format!("/rest/api/3/issueLink/{id}"),
                    None,
                    true,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// The `factory-hub` issue property: the last write to the ticket other than the seed's and the sync's.
    async fn provenance(&self, db: &PgPool, seq: i64, code: &str) -> anyhow::Result<Value> {
        let last: Option<(i64, String, String, Option<Value>)> = sqlx::query_as(
            "select id, actor, actor_kind, meta from ticket_change \
             where account = public.instance_account() and ticket_seq = $1 and actor_kind <> all($2) \
             order by id desc limit 1",
        )
        .bind(seq)
        .bind(&QUIET_KINDS[..])
        .fetch_optional(db)
        .await
        .context("select provenance")?;
        let (id, actor, kind, meta) = match last {
            Some((id, a, k, m)) => (json!(id), json!(a), json!(k), m.unwrap_or_default()),
            None => (Value::Null, Value::Null, Value::Null, Value::Null),
        };
        Ok(json!({
            "install": self.account, "hub_code": code, "change_id": id, "actor": actor, "actor_kind": kind,
            "owner": meta["owner"], "claim": meta["claim"],
        }))
    }

    // -----------------------------------------------------------------------------------------------------------
    // Jira to hub

    /// Applies the current state of one issue (events and reconcile alike) to the ticket of that key in the mapped hub
    /// project.
    async fn pull(&self, db: &PgPool, key: &str, seen: Seen) -> anyhow::Result<()> {
        let Some(mapped) = key
            .split_once('-')
            .and_then(|(prefix, _)| self.cfg.by_jira(prefix))
        else {
            return Ok(());
        };
        let issue = self
            .send(
                Method::GET,
                &format!("/rest/api/3/issue/{key}?fields=summary,status,labels,updated,project"),
                None,
                false,
            )
            .await?;
        if let Some(issue) = issue {
            if self.cfg.full_reconciliation {
                let Some(project) = issue["fields"]["project"]["key"]
                    .as_str()
                    .and_then(|project| self.cfg.by_jira(project))
                else {
                    return Ok(());
                };
                let key = snapshot_key(project, &issue)?;
                return self
                    .apply_issue(db, project, key, &issue, seen.created)
                    .await;
            }
            return self
                .apply_issue(db, mapped, key, &issue, seen.created)
                .await;
        }
        // A 404 alone may indicate loss of permission. Only a deletion event cancels a ticket.
        if !seen.deleted {
            return Ok(());
        }
        let mut tx = begin(db, "jira", "service:jira").await?;
        if let Some(row) = self.ticket_by_jira(&mut tx, mapped, key, None).await?
            && !row.pending
            && row.status != "cancelled"
        {
            if self.dry() {
                tracing::info!(key, seq = row.seq, "tracker dry_run: would cancel");
                return Ok(());
            }
            sqlx::query(
                "update tickets set status = 'cancelled', updated_at = now() where seq = $1",
            )
            .bind(row.seq)
            .execute(&mut *tx)
            .await
            .context("cancel ticket")?;
            tx.commit().await.context("commit cancel")?;
        }
        Ok(())
    }

    async fn ticket_by_jira(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        mapped: &Project,
        key: &str,
        id: Option<&str>,
    ) -> anyhow::Result<Option<PullRow>> {
        sqlx::query_as(
            "select t.seq, t.project, t.legacy_id, t.jira_issue_id, t.summary, t.status, t.imported_updated_at, \
                   case when $5 and $6 then exists (select 1 from sync.jira_pat_pending d \
                     where d.account = public.instance_account() and d.ticket_seq = t.seq and d.hub_project = t.project) \
                   when $5 then false \
                   else exists (select 1 from sync.dirty d where d.account = public.instance_account() \
                     and d.ticket_seq = t.seq and d.marked > d.done) end as pending \
             from tickets t where (t.jira_cloud_id = $3 and t.jira_issue_id = $4) \
                or (t.legacy_id = $1 and t.project = $2 and ($4::text is null or t.jira_issue_id is null)) \
             order by (t.jira_issue_id is not null) desc limit 1 for update",
        )
        .bind(key)
        .bind(&mapped.hub)
        .bind(&self.cfg.cloud_id)
        .bind(id)
        .bind(self.pat.is_some())
        .bind(self.pat_writes)
        .fetch_optional(&mut **tx)
        .await
        .context("select ticket by Jira identity or legacy key")
    }

    async fn apply_issue(
        &self,
        db: &PgPool,
        mapped: &Project,
        legacy_key: &str,
        issue: &Value,
        allow_create: bool,
    ) -> anyhow::Result<()> {
        let key = if self.cfg.full_reconciliation {
            snapshot_key(mapped, issue)?
        } else {
            legacy_key
        };
        let id = if self.cfg.full_reconciliation {
            Some(
                jira_issue_id(&issue["id"])
                    .with_context(|| format!("{key}: no valid Jira issue ID"))?,
            )
        } else {
            None
        };
        let cloud = id.as_ref().map(|_| self.cfg.cloud_id.as_str());
        let f = &issue["fields"];
        let updated = issue_updated(f).with_context(|| format!("{key}: no fields.updated"))?;
        let summary = f["summary"].as_str().unwrap_or("").trim().to_owned();
        let labels: Vec<String> = serde_json::from_value(f["labels"].clone()).unwrap_or_default();
        let status = f["status"]["name"]
            .as_str()
            .and_then(|n| self.cfg.hub_status(n, &labels));
        let mut tx = begin(db, "jira", "service:jira").await?;
        let row = self
            .ticket_by_jira(&mut tx, mapped, legacy_key, id.as_deref())
            .await?;
        match row {
            None => {
                let project = f["project"]["key"]
                    .as_str()
                    .and_then(|k| self.cfg.by_jira(k));
                let (true, Some(p)) = (allow_create, project) else {
                    return Ok(());
                };
                // The hub's own issue whose key did not reach legacy_id yet: the next push adopts it by this label.
                let own = format!("hub-ref-{}-", self.account);
                if summary.is_empty() || labels.iter().any(|l| l.starts_with(&own)) {
                    return Ok(());
                }
                if self.dry() {
                    tracing::info!(
                        key,
                        project = p.hub,
                        "tracker dry_run: would create a ticket"
                    );
                    return Ok(());
                }
                for _ in 0..5 {
                    let seq: i64 = sqlx::query_scalar(
                        "select nextval(pg_get_serial_sequence('tickets', 'seq'))",
                    )
                    .fetch_one(&mut *tx)
                    .await
                    .context("next ticket seq")?;
                    let taken: bool =
                        sqlx::query_scalar("select exists (select 1 from tickets where code = $1)")
                            .bind(code_for(seq))
                            .fetch_one(&mut *tx)
                            .await
                            .context("check ticket code")?;
                    if taken {
                        continue;
                    }
                    sqlx::query(
                        "insert into tickets (seq, project, code, summary, status, legacy_id, imported_updated_at, \
                                              jira_cloud_id, jira_issue_id) \
                         overriding system value values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                    )
                    .bind(seq)
                    .bind(&p.hub)
                    .bind(code_for(seq))
                    .bind(&summary)
                    .bind(status.unwrap_or("open"))
                    .bind(key)
                    .bind(updated)
                    .bind(cloud)
                    .bind(&id)
                    .execute(&mut *tx)
                    .await
                    .context("insert ticket from Jira")?;
                    tx.commit().await.context("commit ticket from Jira")?;
                    return Ok(());
                }
                bail!("no free ticket code after 5 tries")
            }
            Some(row) => {
                let unpaired = id.is_some() && row.jira_issue_id.is_none();
                let rebind = id.is_some()
                    && (unpaired
                        || row.legacy_id.as_deref() != Some(key)
                        || row.project != mapped.hub);
                // A seed records the time of its import, not the Jira issue's update time.
                let imported = if unpaired {
                    None
                } else {
                    row.imported_updated_at
                };
                let apply = !row.pending && imported.is_none_or(|i| i < updated);
                if !apply && !rebind {
                    return Ok(());
                }
                let summary = Some(summary).filter(|s| apply && !s.is_empty() && *s != row.summary);
                let status = status.filter(|s| apply && *s != row.status);
                if self.dry() {
                    tracing::info!(
                        key,
                        seq = row.seq,
                        rebind,
                        summary_changed = summary.is_some(),
                        ?status,
                        "tracker dry_run: would apply"
                    );
                    return Ok(());
                }
                sqlx::query(
                    "update tickets set summary = coalesce($2, summary), status = coalesce($3, status), \
                       updated_at = case when $2::text is null and $3::text is null then updated_at else now() end, \
                       imported_updated_at = $4, jira_cloud_id = coalesce($5, jira_cloud_id), \
                       jira_issue_id = coalesce($6, jira_issue_id), legacy_id = coalesce($7, legacy_id), \
                       project = coalesce($8, project) where seq = $1",
                )
                .bind(row.seq)
                .bind(summary)
                .bind(status)
                .bind(if apply { Some(updated) } else { imported })
                .bind(cloud)
                .bind(&id)
                .bind(rebind.then_some(key))
                .bind(rebind.then_some(mapped.hub.as_str()))
                .execute(&mut *tx)
                .await
                .context("apply Jira issue")?;
                tx.commit().await.context("commit Jira issue")?;
                Ok(())
            }
        }
    }

    /// Full snapshots when enabled. Otherwise queues issues updated since the newest import minus 10 minutes.
    async fn reconcile(&self, db: &PgPool) -> anyhow::Result<()> {
        if self.cfg.full_reconciliation {
            for project in &self.cfg.projects {
                let issues = self.full_snapshot(project).await?;
                let aliases = self.renamed_seeds(db, project, &issues).await?;
                for issue in &issues {
                    let key = snapshot_key(project, issue)?;
                    let legacy_key = aliases.get(key).map_or(key, String::as_str);
                    self.apply_issue(db, project, legacy_key, issue, true)
                        .await?;
                }
                if !self.dry() {
                    crate::tracker_graph::replace(
                        db,
                        &self.cfg.cloud_id,
                        &project.hub,
                        &project.jira,
                        &issues,
                    )
                    .await?;
                }
            }
            return Ok(());
        }
        let (minutes, since): (i64, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
            "select m, now() - make_interval(mins => m::int) from (select coalesce( \
               ceil(extract(epoch from now() - max(imported_updated_at)) / 60)::bigint, 1440) + 10 as m \
             from tickets where project = any($1)) x",
        )
        .bind(self.cfg.hub_projects())
        .fetch_one(db)
        .await
        .context("select reconcile window")?;
        let keys: Vec<String> = self.cfg.projects.iter().map(|p| p.jira.clone()).collect();
        let jql = format!(
            "project in ({}) AND updated >= \"-{minutes}m\" ORDER BY updated ASC",
            keys.join(", ")
        );
        let found = self.search(&jql, 5000, None).await?;
        let all: Vec<String> = found.iter().map(|f| f.0.clone()).collect();
        let known: Vec<String> =
            sqlx::query_scalar("select legacy_id from tickets where legacy_id = any($1)")
                .bind(&all)
                .fetch_all(db)
                .await
                .context("select known keys")?;
        let mut inbox = self.inbox.lock().unwrap();
        for (key, created) in found {
            let new = created.is_some_and(|c| c >= since);
            if known.contains(&key) || new {
                inbox.entry(key).or_default().created |= new;
            }
        }
        Ok(())
    }

    /// Jira resolves previous keys after a move. Try these aliases before creating unknown snapshot tickets.
    async fn renamed_seeds<'a>(
        &self,
        db: &PgPool,
        project: &Project,
        issues: &'a [Value],
    ) -> anyhow::Result<BTreeMap<&'a str, String>> {
        let existing: BTreeMap<String, bool> = sqlx::query_as::<_, (String, bool)>(
            "select legacy_id, jira_issue_id is null from tickets where project = $1 and legacy_id is not null",
        )
        .bind(&project.hub)
        .fetch_all(db)
        .await
        .context("read legacy keys for Jira reconciliation")?
        .into_iter()
        .collect();
        let mut targets = BTreeMap::new();
        for issue in issues {
            targets.insert(snapshot_key(project, issue)?, &issue["id"]);
        }
        let mut aliases = BTreeMap::new();
        if targets.keys().all(|key| existing.contains_key(*key)) {
            return Ok(aliases);
        }
        for (old_key, unpaired) in &existing {
            if !unpaired || targets.contains_key(old_key.as_str()) || !valid_issue_key(old_key) {
                continue;
            }
            let Some(issue) = self
                .send(
                    Method::GET,
                    &format!("/rest/api/3/issue/{old_key}?fields=project"),
                    None,
                    false,
                )
                .await?
            else {
                continue;
            };
            let found_project = issue["fields"]["project"]["key"]
                .as_str()
                .with_context(|| format!("{old_key}: no fields.project.key"))?;
            if found_project != project.jira {
                continue;
            }
            let key = snapshot_key(project, &issue)?;
            let id = jira_issue_id(&issue["id"])
                .with_context(|| format!("{key}: no valid Jira issue ID"))?;
            let Some((&canonical, &snapshot_id)) = targets.get_key_value(key) else {
                continue;
            };
            ensure!(
                jira_issue_id(snapshot_id).as_deref() == Some(id.as_str()),
                "{key}: Jira ID differs between alias resolution and the snapshot"
            );
            if !existing.contains_key(key) {
                ensure!(
                    aliases.insert(canonical, old_key.clone()).is_none(),
                    "{key}: multiple Hub legacy keys resolve to this Jira issue"
                );
            }
        }
        Ok(aliases)
    }

    /// Fetch all pages before applying any rows. A failed, malformed or repeated page is not a snapshot.
    async fn full_snapshot(&self, project: &Project) -> anyhow::Result<Vec<Value>> {
        let jql = format!("project = {} ORDER BY key ASC", project.jira);
        let mut request = json!({
            "jql": jql,
            "fields": ["summary", "status", "updated", "labels", "project", "parent", "issuelinks"],
            "maxResults": 100,
        });
        let (mut tokens, mut ids, mut keys) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let mut issues = Vec::new();
        loop {
            let response = self
                .send(
                    Method::POST,
                    "/rest/api/3/search/jql",
                    Some(request.clone()),
                    false,
                )
                .await?
                .context("no Jira search response for full reconciliation")?;
            let page = response["issues"]
                .as_array()
                .context("missing Jira search issues")?;
            for issue in page {
                let key = snapshot_key(project, issue)?;
                let id = jira_issue_id(&issue["id"])
                    .with_context(|| format!("{key}: no valid Jira issue ID"))?;
                ensure!(
                    ids.insert(id) && keys.insert(key.to_owned()),
                    "{key}: repeated issue in Jira search"
                );
                let fields = &issue["fields"];
                ensure!(
                    fields["summary"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
                        && fields["status"]["name"].is_string()
                        && fields["issuelinks"].is_array()
                        && fields["labels"]
                            .as_array()
                            .is_some_and(|a| a.iter().all(Value::is_string))
                        && issue_updated(fields).is_some(),
                    "{key}: incomplete issue in Jira search"
                );
                issues.push(issue.clone());
            }
            let next = &response["nextPageToken"];
            if response["isLast"] == true && next.is_null() {
                return Ok(issues);
            }
            let token = next
                .as_str()
                .filter(|s| !s.is_empty())
                .context("incomplete Jira search pagination")?;
            ensure!(
                response["isLast"] != true && tokens.insert(token.to_owned()),
                "inconsistent Jira search pagination"
            );
            request["nextPageToken"] = json!(token);
        }
    }

    /// Keys (and creation times) of a JQL search, page by page, at most `limit`.
    async fn search(
        &self,
        jql: &str,
        limit: usize,
        credential: Option<&HeaderValue>,
    ) -> anyhow::Result<Vec<(String, Option<chrono::DateTime<chrono::Utc>>)>> {
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut body = json!({"jql": jql, "fields": ["created"], "maxResults": 100});
            if let Some(p) = &page {
                body["nextPageToken"] = json!(p);
            }
            let res = self
                .send_as(
                    Method::POST,
                    "/rest/api/3/search/jql",
                    Some(body),
                    false,
                    credential,
                )
                .await?
                .unwrap_or_default();
            for i in res["issues"].as_array().into_iter().flatten() {
                let Some(key) = i["key"].as_str() else {
                    continue;
                };
                let created = i["fields"]["created"]
                    .as_str()
                    .and_then(|s| {
                        chrono::DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z").ok()
                    })
                    .map(|d| d.with_timezone(&chrono::Utc));
                out.push((key.to_owned(), created));
            }
            page = res["nextPageToken"].as_str().map(str::to_owned);
            if page.is_none() || out.len() >= limit {
                return Ok(out);
            }
        }
    }

    /// One authenticated Jira call. `write`: logged instead in a dry run. 404 is `None`.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        write: bool,
    ) -> anyhow::Result<Option<Value>> {
        self.send_as(method, path, body, write, None).await
    }

    async fn send_as(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        write: bool,
        credential: Option<&HeaderValue>,
    ) -> anyhow::Result<Option<Value>> {
        if write && self.dry() {
            tracing::info!(%method, path, body = body.map(|b| b.to_string()), "tracker dry_run: would write");
            return Ok(Some(Value::Null));
        }
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.cfg.api_base))
            .header("accept", "application/json");
        let authorization = if let Some(header) = credential {
            req = req.header(AUTHORIZATION, header.clone());
            None
        } else if let Some(pat) = &self.pat {
            ensure!(
                !write,
                "Jira writes in PAT mode require the author's credential"
            );
            req = req.header(AUTHORIZATION, pat.lock().unwrap().poll_header());
            None
        } else if let Some(oauth) = &self.oauth {
            let authorization = oauth.token().await?;
            req = req.header(AUTHORIZATION, authorization.clone());
            Some(authorization)
        } else {
            let token = self
                .token
                .lock()
                .unwrap()
                .clone()
                .context("no app system token yet: it comes with the next Forge call")?;
            req = req.bearer_auth(token);
            None
        };
        if let Some(b) = body {
            req = req
                .header("content-type", "application/json")
                .body(b.to_string());
        }
        let res = req
            .send()
            .await
            .with_context(|| format!("{method} {path}"))?;
        let status = res.status();
        if status == StatusCode::UNAUTHORIZED
            && let (Some(oauth), Some(authorization)) = (&self.oauth, authorization)
        {
            oauth.invalidate(&authorization).await;
            *self.pause_until.lock().unwrap() = Some(Instant::now() + OAUTH_RETRY);
            bail!("{method} {path}: Jira rejected the OAuth access token");
        }
        let retry_after = res
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<i64>().ok());
        if status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::SERVICE_UNAVAILABLE && retry_after.is_some())
        {
            let secs = retry_after.unwrap_or(60).clamp(1, MAX_BACKOFF_SECS);
            if credential.is_none() {
                *self.pause_until.lock().unwrap() =
                    Some(Instant::now() + Duration::from_secs(secs as u64));
            }
            return Err(RateLimited(secs)).context(format!("{method} {path}"));
        }
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if self.pat.is_some() && !status.is_success() {
            bail!("{method} {path}: Jira returned {status}");
        }
        let text = res.text().await.unwrap_or_default();
        // 401 and 403 are not here: an expired token or a permission fixed later.
        if status == StatusCode::BAD_REQUEST {
            return Err(Rejected(format!(
                "{method} {path}: {status}: {}",
                text.chars().take(300).collect::<String>()
            ))
            .into());
        }
        if !status.is_success() {
            bail!(
                "{method} {path}: {status}: {}",
                text.chars().take(300).collect::<String>()
            );
        }
        if text.trim().is_empty() {
            return Ok(Some(Value::Null));
        }
        Ok(Some(
            serde_json::from_str(&text).with_context(|| format!("{method} {path}: not JSON"))?,
        ))
    }

    // -----------------------------------------------------------------------------------------------------------
    // Forge calls

    /// Checks the FIT and keeps the app system token it came with.
    async fn admit(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let app_id = self.cfg.app_id.as_deref().ok_or(StatusCode::NOT_FOUND)?;
        let fit = headers
            .get(FIT_HEADER)
            .and_then(|v| v.to_str().ok())
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let kid = jwt_kid(fit).ok_or(StatusCode::UNAUTHORIZED)?;
        let mut keys = self.jwks.lock().unwrap().1.clone();
        if !keys.iter().any(|k| k.kid == kid) {
            keys = self.fetch_jwks().await;
        }
        if let Err(why) = verify_fit(fit, &keys, app_id, &self.cfg.cloud_id, now_secs()) {
            tracing::warn!(why, "forge invocation token rejected");
            return Err(StatusCode::UNAUTHORIZED);
        }
        if let Some(t) = headers
            .get(TOKEN_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|t| !t.is_empty())
        {
            *self.token.lock().unwrap() = Some(t.to_owned());
        }
        Ok(())
    }

    /// The Forge keys, fetched at most once a minute (a forged kid must not make the hub hammer the CDN).
    async fn fetch_jwks(&self) -> Vec<Jwk> {
        {
            let j = self.jwks.lock().unwrap();
            if j.0.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
                return j.1.clone();
            }
        }
        self.jwks.lock().unwrap().0 = Some(Instant::now());
        let keys = async {
            let res = self.http.get(&self.cfg.jwks_url).send().await?;
            let v: Value = serde_json::from_str(&res.error_for_status()?.text().await?)?;
            anyhow::Ok(serde_json::from_value::<Vec<Jwk>>(v["keys"].clone())?)
        }
        .await;
        match keys {
            Ok(k) => {
                self.jwks.lock().unwrap().1 = k.clone();
                k
            }
            Err(e) => {
                tracing::warn!(error = format!("{e:#}"), "forge jwks fetch failed");
                self.jwks.lock().unwrap().1.clone()
            }
        }
    }
}

async fn begin(
    db: &PgPool,
    id: &str,
    kind: &str,
) -> anyhow::Result<Transaction<'static, Postgres>> {
    let mut tx = db.begin().await.context("begin")?;
    tx::set_actor(
        &mut tx,
        &tx::Actor {
            id: id.to_owned(),
            kind: kind.to_owned(),
            meta: None,
        },
    )
    .await?;
    Ok(tx)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn b64(part: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok()
}

fn jwt_kid(jwt: &str) -> Option<String> {
    let header: Value = serde_json::from_slice(&b64(jwt.split('.').next()?)?).ok()?;
    header["kid"].as_str().map(str::to_owned)
}

/// A Forge Invocation Token: RS256 by a JWKS key, issuer, audience and `app.id` the app, not expired, for the site.
fn verify_fit(
    jwt: &str,
    keys: &[Jwk],
    app_id: &str,
    cloud_id: &str,
    now: i64,
) -> Result<(), &'static str> {
    let mut parts = jwt.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("not a JWT");
    };
    let header: Value = b64(h)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("bad header")?;
    if header["alg"] != "RS256" {
        return Err("alg is not RS256");
    }
    let key = keys
        .iter()
        .find(|k| header["kid"].as_str() == Some(k.kid.as_str()))
        .ok_or("unknown kid")?;
    let (n, e, sig) = (
        b64(&key.n).ok_or("bad key")?,
        b64(&key.e).ok_or("bad key")?,
        b64(s).ok_or("bad signature")?,
    );
    aws_lc_rs::signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(
            &aws_lc_rs::signature::RSA_PKCS1_2048_8192_SHA256,
            &jwt.as_bytes()[..h.len() + 1 + p.len()],
            &sig,
        )
        .map_err(|_| "bad signature")?;
    let c: Value = b64(p)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("bad claims")?;
    if c["iss"] != FIT_ISSUER {
        return Err("wrong issuer");
    }
    let aud_ok = match &c["aud"] {
        Value::String(a) => a == app_id,
        Value::Array(a) => a.iter().any(|x| x == app_id),
        _ => false,
    };
    if !aud_ok || c["app"]["id"] != app_id {
        return Err("wrong audience");
    }
    if c["exp"].as_i64().is_none_or(|exp| now >= exp) {
        return Err("expired");
    }
    if c["nbf"].as_i64().is_some_and(|nbf| now + 60 < nbf) {
        return Err("not yet valid");
    }
    let site = c["context"]["cloudId"] == cloud_id
        || c["app"]["installation"]["contexts"]
            .as_array()
            .is_some_and(|a| a.iter().any(|x| x["cloudId"] == cloud_id));
    if !site {
        return Err("wrong site");
    }
    Ok(())
}

pub(crate) fn valid_issue_key(k: &str) -> bool {
    k.split_once('-').is_some_and(|(p, n)| {
        !p.is_empty()
            && p.len() <= 50
            && p.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && !n.is_empty()
            && n.len() <= 12
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}

fn jira_issue_id(value: &Value) -> Option<String> {
    let id = match value {
        Value::String(s)
            if (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) =>
        {
            s.parse().ok()?
        }
        _ => value.as_u64()?,
    };
    (id > 0).then(|| id.to_string())
}

fn snapshot_key<'a>(project: &Project, issue: &'a Value) -> anyhow::Result<&'a str> {
    let key = issue["key"]
        .as_str()
        .filter(|k| valid_issue_key(k))
        .context("invalid Jira issue key")?;
    ensure!(
        key.split_once('-')
            .is_some_and(|(prefix, _)| prefix == project.jira)
            && issue["fields"]["project"]["key"] == project.jira,
        "{key}: issue is outside the configured Jira project"
    );
    Ok(key)
}

fn issue_updated(fields: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let stamp = fields["updated"].as_str()?;
    chrono::DateTime::parse_from_rfc3339(stamp)
        .or_else(|_| chrono::DateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.f%z"))
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc))
}

/// `POST /api/jira/events`: a Forge product event (issue created, updated, deleted). Answers at once; the worker reads
/// the issue.
pub async fn events(
    Extension(t): Extension<Option<Arc<Tracker>>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(t) = t else {
        return StatusCode::NOT_FOUND;
    };
    if let Err(s) = t.admit(&headers).await {
        return s;
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if v["selfGenerated"] == true {
        return StatusCode::OK;
    }
    let Some(key) = v["issue"]["key"].as_str().filter(|k| valid_issue_key(k)) else {
        return StatusCode::BAD_REQUEST;
    };
    // Only the mapped projects: a hub ticket elsewhere may carry an equal legacy_id from an old import.
    if t.cfg
        .by_jira(key.split('-').next().unwrap_or_default())
        .is_none()
    {
        return StatusCode::OK;
    }
    let mut inbox = t.inbox.lock().unwrap();
    let seen = inbox.entry(key.to_owned()).or_default();
    seen.created |= v["eventType"] == "avi:jira:created:issue";
    seen.deleted |= v["eventType"] == "avi:jira:deleted:issue";
    StatusCode::OK
}

/// `POST /api/jira/tick`: the Forge scheduled trigger; refreshes the app token and asks for a reconcile.
pub async fn tick(Extension(t): Extension<Option<Arc<Tracker>>>, headers: HeaderMap) -> StatusCode {
    let Some(t) = t else {
        return StatusCode::NOT_FOUND;
    };
    if let Err(s) = t.admit(&headers).await {
        return s;
    }
    t.reconcile.store(true, Ordering::Relaxed);
    StatusCode::OK
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const TOML: &str = r#"
kind = "jira"
mode = "live"
cloud_id = "0f1e2d3c-0000-4000-8000-000000000001"
app_id = "ari:cloud:ecosystem::app/00000000-0000-4000-8000-0000000000aa"

[[project]]
hub = "widgets"
jira = "WID"
issue_type = "Task"

[status]
open = "To Do"
doing = "In Progress"
done = "Done"
cancelled = "Done"

[links]
blocks = "Blocks"
duplicates = "Duplicate"
"#;

    pub(super) fn polling_toml(credentials: &str) -> String {
        TOML.replace(
            "app_id = \"ari:cloud:ecosystem::app/00000000-0000-4000-8000-0000000000aa\"",
            &format!("full_reconciliation = true\n\n[polling]\ncredentials_file = {credentials:?}\ninterval_seconds = 300"),
        )
    }

    #[test]
    fn config_parses_and_refuses_gaps() {
        let c = Config::parse(TOML).unwrap();
        assert_eq!(c.mode, Mode::Live);
        assert_eq!(
            c.api_base,
            "https://api.atlassian.com/ex/jira/0f1e2d3c-0000-4000-8000-000000000001"
        );
        assert_eq!(c.by_hub("widgets").unwrap().jira, "WID");
        for bad in [
            TOML.replace("kind = \"jira\"", "kind = \"github\""),
            TOML.replace("cancelled = \"Done\"\n", ""),
            TOML.replace("jira = \"WID\"", "jira = \"WID) OR (x\""),
            TOML.replace("0f1e2d3c-0000-4000-8000-000000000001", "x/../y"),
            TOML.replace("mode = \"live\"", "mode = \"yes\""),
            format!("{TOML}\nextra = 1\n"),
        ] {
            assert!(Config::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn polling_is_an_alternative_to_forge() {
        let text = polling_toml("/run/secrets/jira-oauth/credentials.json");
        let c = Config::parse(&text).unwrap();
        assert!(c.app_id.is_none());
        assert_eq!(c.polling.unwrap().interval_seconds, 300);
        for bad in [
            format!("app_id = \"forge\"\n{text}"),
            text.replace("interval_seconds = 300", "interval_seconds = 0"),
            text.replace("/run/secrets/jira-oauth/", ""),
        ] {
            assert!(Config::parse(&bad).is_err());
        }
    }

    #[test]
    fn jira_status_maps_back_with_the_cancelled_label() {
        let c = Config::parse(TOML).unwrap();
        let cancel = [CANCELLED_LABEL.to_owned()];
        assert_eq!(c.hub_status("To Do", &[]), Some("open"));
        assert_eq!(c.hub_status("in progress", &[]), Some("doing"));
        assert_eq!(c.hub_status("Done", &[]), Some("done"));
        assert_eq!(c.hub_status("Done", &cancel), Some("cancelled"));
        assert_eq!(c.hub_status("Review", &[]), None);
    }

    #[test]
    fn issue_keys() {
        for k in ["WID-1", "A_B2-12345"] {
            assert!(valid_issue_key(k), "{k}");
        }
        for k in ["", "WID", "wid-1", "WID-", "WID-1a", "WID-1 OR x"] {
            assert!(!valid_issue_key(k), "{k}");
        }
    }

    #[test]
    fn full_reconciliation_is_opt_in_and_issue_ids_are_canonical() {
        let enabled = TOML.replace(
            "kind = \"jira\"",
            "kind = \"jira\"\nfull_reconciliation = true",
        );
        assert!(!Config::parse(TOML).unwrap().full_reconciliation);
        assert!(Config::parse(&enabled).unwrap().full_reconciliation);
        assert_eq!(jira_issue_id(&json!(10021)), Some("10021".into()));
        assert_eq!(jira_issue_id(&json!("0010021")), Some("10021".into()));
        for invalid in [
            json!("0"),
            json!("1/2"),
            json!("+1"),
            json!(-1),
            json!(null),
        ] {
            assert_eq!(jira_issue_id(&invalid), None);
        }
    }

    #[tokio::test]
    async fn no_config_no_worker() {
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://x@127.0.0.1:1/x")
            .unwrap();
        assert!(start(&db, None, "acme", false).await.unwrap().is_none());
        assert!(
            start(&db, Some("kind = \"jira\""), "acme", false)
                .await
                .is_err()
        );
    }

    /// A test signer: an RSA key, its JWK and FITs with given claims.
    pub(super) struct Signer {
        key: aws_lc_rs::rsa::KeyPair,
        pub jwk: Jwk,
    }

    impl Signer {
        pub fn new(kid: &str) -> Self {
            let key = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
            // The public key is PKCS#1 DER: SEQUENCE { INTEGER n, INTEGER e }.
            let der = aws_lc_rs::signature::KeyPair::public_key(&key)
                .as_ref()
                .to_vec();
            fn tlv(der: &[u8], at: &mut usize) -> usize {
                let mut len = der[*at + 1] as usize;
                *at += 2;
                if len >= 0x80 {
                    let n = len - 0x80;
                    len = der[*at..*at + n]
                        .iter()
                        .fold(0, |a, b| a << 8 | *b as usize);
                    *at += n;
                }
                len
            }
            let mut at = 0;
            tlv(&der, &mut at);
            let n_len = tlv(&der, &mut at);
            // A DER INTEGER with the top bit set has a leading zero byte; a JWK does not.
            let n = der[at..at + n_len]
                .strip_prefix(&[0])
                .unwrap_or(&der[at..at + n_len])
                .to_vec();
            at += n_len;
            let e_len = tlv(&der, &mut at);
            let e = &der[at..at + e_len];
            let jwk = Jwk {
                kid: kid.to_owned(),
                n: URL_SAFE_NO_PAD.encode(&n),
                e: URL_SAFE_NO_PAD.encode(e),
            };
            Self { key, jwk }
        }

        pub fn sign(&self, claims: &Value) -> String {
            let h =
                URL_SAFE_NO_PAD.encode(json!({"alg": "RS256", "kid": self.jwk.kid}).to_string());
            let p = URL_SAFE_NO_PAD.encode(claims.to_string());
            let input = format!("{h}.{p}");
            let mut sig = vec![0; self.key.public_modulus_len()];
            self.key
                .sign(
                    &aws_lc_rs::signature::RSA_PKCS1_SHA256,
                    &aws_lc_rs::rand::SystemRandom::new(),
                    input.as_bytes(),
                    &mut sig,
                )
                .unwrap();
            format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig))
        }
    }

    pub(super) fn claims(c: &Config, exp: i64) -> Value {
        json!({
            "iss": FIT_ISSUER, "aud": c.app_id, "exp": exp, "nbf": exp - 300, "iat": exp - 300,
            "app": {"id": c.app_id, "installation": {"contexts": [{"cloudId": c.cloud_id}]}},
            "context": {"cloudId": c.cloud_id},
        })
    }

    #[test]
    fn fit_checks_signature_issuer_audience_expiry_and_site() {
        let c = Config::parse(TOML).unwrap();
        let s = Signer::new("k1");
        let keys = [s.jwk.clone()];
        let now = 1_900_000_000;
        let app_id = c.app_id.as_deref().unwrap();
        let check = |jwt: &str| verify_fit(jwt, &keys, app_id, &c.cloud_id, now);
        assert_eq!(check(&s.sign(&claims(&c, now + 60))), Ok(()));
        assert_eq!(check(&s.sign(&claims(&c, now - 1))), Err("expired"));
        let mut aud = claims(&c, now + 60);
        aud["aud"] = json!("ari:cloud:ecosystem::app/other");
        assert_eq!(check(&s.sign(&aud)), Err("wrong audience"));
        let mut iss = claims(&c, now + 60);
        iss["iss"] = json!("someone");
        assert_eq!(check(&s.sign(&iss)), Err("wrong issuer"));
        let mut site = claims(&c, now + 60);
        site["context"]["cloudId"] = json!("other");
        site["app"]["installation"]["contexts"] = json!([]);
        assert_eq!(check(&s.sign(&site)), Err("wrong site"));
        // Forged: another key under the same kid, a changed payload, alg none, garbage.
        let forger = Signer::new("k1");
        assert_eq!(
            check(&forger.sign(&claims(&c, now + 60))),
            Err("bad signature")
        );
        let good = s.sign(&claims(&c, now + 60));
        let mut parts: Vec<&str> = good.split('.').collect();
        let mut more = claims(&c, now + 60);
        more["exp"] = json!(now + 100_000);
        let tampered = URL_SAFE_NO_PAD.encode(more.to_string());
        parts[1] = &tampered;
        assert_eq!(check(&parts.join(".")), Err("bad signature"));
        let none = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"none","kid":"k1"}"#),
            parts[1]
        );
        assert_eq!(check(&none), Err("alg is not RS256"));
        assert!(check("x.y").is_err());
        assert_eq!(
            verify_fit(&good, &[], app_id, &c.cloud_id, now),
            Err("unknown kid")
        );
    }
}

/// Postgres tests with a fake Jira (axum): run by `tools/test-graph-pg.sh` (the filter `pg_tests`).
#[cfg(test)]
mod pg_tests {
    use super::{tests::*, *};
    use axum::{
        Router,
        extract::{Path, State},
        routing::{delete, get, post, put},
    };

    #[derive(Default)]
    struct Fake {
        issues: BTreeMap<String, Value>,
        writes: Vec<String>,
        next: u32,
        throttle: bool,
        incomplete_snapshot: bool,
        snapshot_pages_read: usize,
        aliases: BTreeMap<String, String>,
    }

    impl Fake {
        fn issue_key(&self, reference: &str) -> String {
            self.aliases
                .get(reference)
                .cloned()
                .or_else(|| {
                    self.issues
                        .iter()
                        .find(|(_, issue)| issue["id"].as_str() == Some(reference))
                        .map(|(key, _)| key.clone())
                })
                .unwrap_or_else(|| reference.to_owned())
        }
    }

    type Shared = Arc<Mutex<Fake>>;

    fn issue(key: &str, summary: &str, status: &str, labels: &[&str]) -> Value {
        json!({"key": key, "fields": {"summary": summary, "status": {"name": status}, "labels": labels,
               "issuelinks": [], "updated": "2030-01-01T00:00:00.000+0000",
               "project": {"key": key.split('-').next().unwrap()}}, "properties": {}})
    }

    fn identified_issue(key: &str, id: u64, summary: &str) -> Value {
        let mut identified = issue(key, summary, "In Progress", &[]);
        identified["id"] = json!(id.to_string());
        identified
    }

    fn throttled(f: &mut Fake) -> Option<axum::response::Response> {
        use axum::response::IntoResponse;
        f.throttle.then(|| {
            f.throttle = false;
            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "7")], "").into_response()
        })
    }

    async fn fake() -> (String, Shared) {
        use axum::response::{IntoResponse, Response};
        let s: Shared = Arc::default();
        async fn get_issue(State(s): State<Shared>, Path(k): Path<String>) -> Response {
            let mut f = s.lock().unwrap();
            if let Some(r) = throttled(&mut f) {
                return r;
            }
            match f.issues.get(&f.issue_key(&k)) {
                Some(i) => axum::Json(i.clone()).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        async fn put_issue(
            State(s): State<Shared>,
            Path(k): Path<String>,
            body: String,
        ) -> Response {
            let mut f = s.lock().unwrap();
            if let Some(r) = throttled(&mut f) {
                return r;
            }
            f.writes.push(format!("PUT {k} {body}"));
            let b: Value = serde_json::from_str(&body).unwrap();
            let key = f.issue_key(&k);
            let i = f.issues.get_mut(&key).unwrap();
            if let Some(sum) = b["fields"]["summary"].as_str() {
                i["fields"]["summary"] = json!(sum);
            }
            for op in b["update"]["labels"].as_array().into_iter().flatten() {
                let labels = i["fields"]["labels"].as_array_mut().unwrap();
                if let Some(a) = op.get("add") {
                    labels.push(a.clone());
                }
                if let Some(r) = op.get("remove") {
                    labels.retain(|l| l != r);
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        async fn transitions() -> axum::Json<Value> {
            axum::Json(json!({"transitions": [
                {"id": "11", "to": {"name": "To Do"}}, {"id": "21", "to": {"name": "In Progress"}},
                {"id": "31", "to": {"name": "Done"}}]}))
        }
        async fn do_transition(
            State(s): State<Shared>,
            Path(k): Path<String>,
            body: String,
        ) -> StatusCode {
            let mut f = s.lock().unwrap();
            f.writes.push(format!("TRANSITION {k} {body}"));
            let b: Value = serde_json::from_str(&body).unwrap();
            let name = match b["transition"]["id"].as_str().unwrap() {
                "11" => "To Do",
                "21" => "In Progress",
                _ => "Done",
            };
            let key = f.issue_key(&k);
            f.issues.get_mut(&key).unwrap()["fields"]["status"]["name"] = json!(name);
            StatusCode::NO_CONTENT
        }
        async fn property(
            State(s): State<Shared>,
            Path((k, p)): Path<(String, String)>,
            body: String,
        ) -> StatusCode {
            let mut f = s.lock().unwrap();
            f.writes.push(format!("PROPERTY {k} {p}"));
            let key = f.issue_key(&k);
            f.issues.get_mut(&key).unwrap()["properties"][p] = serde_json::from_str(&body).unwrap();
            StatusCode::OK
        }
        async fn create(State(s): State<Shared>, body: String) -> axum::Json<Value> {
            let mut f = s.lock().unwrap();
            f.next += 1;
            let key = format!("WID-{}", 100 + f.next);
            f.writes.push(format!("CREATE {key} {body}"));
            let b: Value = serde_json::from_str(&body).unwrap();
            let labels: Vec<&str> = b["fields"]["labels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l.as_str().unwrap())
                .collect();
            let i = issue(
                &key,
                b["fields"]["summary"].as_str().unwrap(),
                "To Do",
                &labels,
            );
            f.issues.insert(key.clone(), i);
            axum::Json(json!({"key": key}))
        }
        async fn search(
            State(s): State<Shared>,
            headers: HeaderMap,
            body: String,
        ) -> axum::Json<Value> {
            assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer app-token");
            let mut f = s.lock().unwrap();
            let b: Value = serde_json::from_str(&body).unwrap();
            let jql = b["jql"].as_str().unwrap();
            if jql.ends_with("ORDER BY key ASC") {
                assert_eq!(b["maxResults"], 100);
                assert_eq!(
                    b["fields"],
                    json!([
                        "summary",
                        "status",
                        "updated",
                        "labels",
                        "project",
                        "parent",
                        "issuelinks"
                    ])
                );
                f.snapshot_pages_read += 1;
                let i: usize = b["nextPageToken"]
                    .as_str()
                    .map_or(0, |p| p.parse().unwrap());
                let page: Vec<&Value> = f.issues.values().skip(i).take(1).collect();
                if f.incomplete_snapshot && i > 0 {
                    return axum::Json(json!({"issues": page, "isLast": false}));
                }
                let last = i + 1 >= f.issues.len();
                let mut result = json!({"issues": page, "isLast": last});
                if !last {
                    result["nextPageToken"] = json!((i + 1).to_string());
                }
                return axum::Json(result);
            }
            let issues: Vec<Value> = f
                .issues
                .values()
                .filter(|i| match jql.strip_prefix("labels = \"") {
                    Some(l) => i["fields"]["labels"].as_array().unwrap().contains(&json!(l.trim_end_matches('"'))),
                    None => true,
                })
                .map(|i| json!({"key": i["key"], "fields": {"created": "2000-01-01T00:00:00.000+0000"}}))
                .collect();
            axum::Json(json!({"issues": issues}))
        }
        async fn link(State(s): State<Shared>, body: String) -> StatusCode {
            s.lock().unwrap().writes.push(format!("LINK {body}"));
            StatusCode::CREATED
        }
        async fn unlink(State(s): State<Shared>, Path(id): Path<String>) -> StatusCode {
            s.lock().unwrap().writes.push(format!("UNLINK {id}"));
            StatusCode::NO_CONTENT
        }
        let app = Router::new()
            .route(
                "/oauth/token",
                post(|| async {
                    axum::Json(json!({"access_token": "app-token", "token_type": "Bearer", "expires_in": 3600}))
                }),
            )
            .route("/rest/api/3/issue/{k}", get(get_issue).put(put_issue))
            .route(
                "/rest/api/3/issue/{k}/transitions",
                get(transitions).post(do_transition),
            )
            .route("/rest/api/3/issue/{k}/properties/{p}", put(property))
            .route("/rest/api/3/issue", post(create))
            .route("/rest/api/3/search/jql", post(search))
            .route("/rest/api/3/issueLink", post(link))
            .route("/rest/api/3/issueLink/{id}", delete(unlink))
            .with_state(s.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}"), s)
    }

    #[tokio::test]
    async fn a_full_jira_snapshot_requires_all_pages() {
        let (t, fake) = tracker("snapshot", "live").await;
        let p = &t.cfg.projects[0];
        fake.lock().unwrap().issues = BTreeMap::from([
            ("WID-1".into(), identified_issue("WID-1", 10001, "first")),
            ("WID-2".into(), identified_issue("WID-2", 10002, "second")),
        ]);
        let issues = t.full_snapshot(p).await.unwrap();
        assert_eq!(issues.len(), 2);
        assert_eq!(fake.lock().unwrap().snapshot_pages_read, 2);
        fake.lock().unwrap().incomplete_snapshot = true;
        assert!(
            t.full_snapshot(p)
                .await
                .unwrap_err()
                .to_string()
                .contains("pagination")
        );
        {
            let mut f = fake.lock().unwrap();
            f.incomplete_snapshot = false;
            f.issues.get_mut("WID-2").unwrap()["id"] = json!("10001");
        }
        assert!(
            t.full_snapshot(p)
                .await
                .unwrap_err()
                .to_string()
                .contains("repeated")
        );
    }

    /// A tracker on the fake for hub project `project` (Jira WID), with a token.
    async fn tracker(project: &str, mode: &str) -> (Tracker, Shared) {
        let (base, fake) = fake().await;
        let text = TOML
            .replace("hub = \"widgets\"", &format!("hub = \"{project}\""))
            .replace("mode = \"live\"", &format!("mode = \"{mode}\""));
        let mut cfg = Config::parse(&text).unwrap();
        cfg.api_base = base;
        let t = Tracker::new(cfg, "demo").unwrap();
        *t.token.lock().unwrap() = Some("app-token".into());
        (t, fake)
    }

    async fn write(db: &PgPool, kind: &str, sql: &str, args: &[&str]) {
        let mut tx = begin(db, &format!("test:{kind}"), kind).await.unwrap();
        let mut q = sqlx::query(sql);
        for a in args {
            q = q.bind(*a);
        }
        q.execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    async fn ticket(db: &PgPool, project: &str, code: &str, legacy_id: Option<&str>) -> i64 {
        write(
            db,
            "agent",
            "insert into tickets (project, code, summary, legacy_id) values ($1, $2, 'first', nullif($3, ''))",
            &[project, code, legacy_id.unwrap_or("")],
        )
        .await;
        sqlx::query_scalar("select seq from tickets where code = $1")
            .bind(code)
            .fetch_one(db)
            .await
            .unwrap()
    }

    async fn row(db: &PgPool, seq: i64) -> (i64, i64, Vec<String>, i32, Option<String>) {
        sqlx::query_as("select marked, done, fields, attempts, last_error from sync.dirty where ticket_seq = $1")
            .bind(seq)
            .fetch_one(db)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn journal_marks_coalesce_and_skip_the_sync_and_the_seed() {
        let db = crate::pg_tests::db().await;
        let a = ticket(&db, "trk-mark", "trk-mark-a", None).await;
        let b = ticket(&db, "trk-mark", "trk-mark-b", None).await;
        assert_eq!(row(&db, a).await.0, 1);
        for (i, kind) in ["agent", "human", "service:hub-web", "agent", "agent"]
            .iter()
            .enumerate()
        {
            write(
                &db,
                kind,
                "update tickets set summary = $2 where code = $1",
                &["trk-mark-a", &format!("s{i}")],
            )
            .await;
        }
        write(
            &db,
            "agent",
            "update tickets set status = 'doing' where code = $1",
            &["trk-mark-a"],
        )
        .await;
        let (marked, done, fields, _, _) = row(&db, a).await;
        assert_eq!((marked, done), (7, 0));
        assert_eq!(fields, ["created", "summary", "status"]);
        for kind in QUIET_KINDS {
            write(
                &db,
                kind,
                "update tickets set summary = $2 where code = $1",
                &["trk-mark-a", kind],
            )
            .await;
        }
        assert_eq!(row(&db, a).await.0, 7, "the seed and the sync do not mark");
        // An edge marks both ends.
        write(
            &db,
            "human",
            "insert into graph.edge (src, src_kind, rel, dst, dst_kind) \
             select s.node_id, 'ticket', 'blocks', d.node_id, 'ticket' from graph.ticket s, graph.ticket d, tickets ts, tickets td \
             where s.ticket_seq = ts.seq and d.ticket_seq = td.seq and ts.code = $1 and td.code = $2",
            &["trk-mark-a", "trk-mark-b"],
        )
        .await;
        assert_eq!(row(&db, a).await.0, 8);
        let (bm, _, bf, _, _) = row(&db, b).await;
        assert_eq!(
            (bm, bf),
            (2, vec!["created".to_owned(), "edge:blocks".to_owned()])
        );
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn push_writes_what_changed_once() {
        let db = crate::pg_tests::db().await;
        let (t, fake) = tracker("trk-push", "live").await;
        fake.lock()
            .unwrap()
            .issues
            .insert("WID-1".into(), issue("WID-1", "first", "To Do", &[]));
        let seq = ticket(&db, "trk-push", "trk-push-a", Some("WID-1")).await;
        write(
            &db,
            "agent",
            "update tickets set summary = 'second', status = 'doing' where code = $1",
            &["trk-push-a"],
        )
        .await;
        t.process(&db, seq).await.unwrap();
        let (marked, done, fields, _, err) = row(&db, seq).await;
        assert_eq!((done, fields, err), (marked, vec![], None));
        let f = fake.lock().unwrap().issues["WID-1"].clone();
        assert_eq!(f["fields"]["summary"], "second");
        assert_eq!(f["fields"]["status"]["name"], "In Progress");
        assert_eq!(f["fields"]["labels"], json!(["hub-ref-demo-trk-push-a"]));
        let p = &f["properties"][PROPERTY];
        assert_eq!(
            (
                p["install"].as_str(),
                p["hub_code"].as_str(),
                p["actor_kind"].as_str()
            ),
            (Some("demo"), Some("trk-push-a"), Some("agent"))
        );
        assert!(p["change_id"].is_i64());
        let writes = fake.lock().unwrap().writes.clone();
        assert!(
            writes
                .iter()
                .any(|w| w.starts_with("TRANSITION WID-1") && w.contains("\"21\"")),
            "{writes:?}"
        );
        // Nothing new: a second push writes nothing.
        fake.lock().unwrap().writes.clear();
        t.push(&db, seq).await.unwrap();
        assert_eq!(fake.lock().unwrap().writes, Vec::<String>::new());
        // Cancelled: Done and the label.
        write(
            &db,
            "agent",
            "update tickets set status = 'cancelled' where code = $1",
            &["trk-push-a"],
        )
        .await;
        t.process(&db, seq).await.unwrap();
        let f = fake.lock().unwrap().issues["WID-1"].clone();
        assert_eq!(f["fields"]["status"]["name"], "Done");
        assert_eq!(
            f["fields"]["labels"],
            json!(["hub-ref-demo-trk-push-a", CANCELLED_LABEL])
        );
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn a_hub_ticket_adopts_its_labelled_issue_or_creates_one() {
        let db = crate::pg_tests::db().await;
        let (t, fake) = tracker("trk-new", "live").await;
        fake.lock().unwrap().issues.insert(
            "WID-7".into(),
            issue("WID-7", "first", "To Do", &["hub-ref-demo-trk-new-a"]),
        );
        let a = ticket(&db, "trk-new", "trk-new-a", None).await;
        let b = ticket(&db, "trk-new", "trk-new-b", None).await;
        // b blocks a: pushed once both have keys.
        write(
            &db,
            "human",
            "insert into graph.edge (src, src_kind, rel, dst, dst_kind) \
             select s.node_id, 'ticket', 'blocks', d.node_id, 'ticket' from graph.ticket s, graph.ticket d, tickets ts, tickets td \
             where s.ticket_seq = ts.seq and d.ticket_seq = td.seq and ts.code = $1 and td.code = $2",
            &["trk-new-b", "trk-new-a"],
        )
        .await;
        t.process(&db, b).await.unwrap();
        t.process(&db, a).await.unwrap();
        let key = |seq: i64| {
            let db = db.clone();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "select legacy_id from tickets where seq = $1",
                )
                .bind(seq)
                .fetch_one(&db)
                .await
                .unwrap()
            }
        };
        assert_eq!(key(a).await.as_deref(), Some("WID-7"));
        let kb = key(b).await.unwrap();
        let writes = fake.lock().unwrap().writes.clone();
        assert_eq!(
            writes.iter().filter(|w| w.starts_with("CREATE")).count(),
            1,
            "{writes:?}"
        );
        assert!(
            writes
                .iter()
                .any(|w| w.starts_with(&format!("CREATE {kb}"))),
            "{writes:?}"
        );
        assert!(
            !writes.iter().any(|w| w.starts_with("LINK")),
            "a had no key yet: {writes:?}"
        );
        // Adopting a re-marked b; its push now links.
        let (bm, bd, bf, _, _) = row(&db, b).await;
        assert!(bm > bd && bf.contains(&"edge:blocks".to_owned()));
        t.process(&db, b).await.unwrap();
        let writes = fake.lock().unwrap().writes.clone();
        let links: Vec<&String> = writes.iter().filter(|w| w.starts_with("LINK")).collect();
        assert_eq!(links.len(), 1, "{writes:?}");
        assert!(
            links[0].contains(&format!("\"inwardIssue\":{{\"key\":\"{kb}\"}}"))
                && links[0].contains("\"Blocks\""),
            "{links:?}"
        );
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn links_go_only_where_the_hub_closed_its_edge_and_a_rejected_push_closes_the_row() {
        let db = crate::pg_tests::db().await;
        let (t, fake) = tracker("trk-link", "live").await;
        let mut a_issue = issue("WID-20", "first", "To Do", &[]);
        a_issue["fields"]["issuelinks"] = json!([
            {"id": "1", "type": {"name": "Blocks"}, "outwardIssue": {"key": "WID-21"}},
            {"id": "2", "type": {"name": "Blocks"}, "outwardIssue": {"key": "WID-22"}}]);
        fake.lock().unwrap().issues.insert("WID-20".into(), a_issue);
        let a = ticket(&db, "trk-link", "trk-link-a", Some("WID-20")).await;
        ticket(&db, "trk-link", "trk-link-b", Some("WID-21")).await;
        ticket(&db, "trk-link", "trk-link-c", Some("WID-22")).await;
        let edge = "graph.edge e set valid_to = now(), close_reason = 'removed' from graph.ticket s, graph.ticket d, tickets ts, tickets td \
             where e.src = s.node_id and e.dst = d.node_id and s.ticket_seq = ts.seq and d.ticket_seq = td.seq \
               and ts.code = $1 and td.code = $2";
        write(
            &db,
            "human",
            "insert into graph.edge (src, src_kind, rel, dst, dst_kind) \
             select s.node_id, 'ticket', 'blocks', d.node_id, 'ticket' from graph.ticket s, graph.ticket d, tickets ts, tickets td \
             where s.ticket_seq = ts.seq and d.ticket_seq = td.seq and ts.code = $1 and td.code = $2",
            &["trk-link-a", "trk-link-c"],
        )
        .await;
        write(
            &db,
            "human",
            &format!("update {edge}"),
            &["trk-link-a", "trk-link-c"],
        )
        .await;
        t.process(&db, a).await.unwrap();
        let writes = fake.lock().unwrap().writes.clone();
        let unlinks: Vec<&String> = writes.iter().filter(|w| w.starts_with("UNLINK")).collect();
        assert_eq!(
            unlinks,
            ["UNLINK 2"],
            "the person's link 1 stays: {writes:?}"
        );
        // An issue Jira does not show: the row closes with its error instead of blocking pulls forever.
        let gone = ticket(&db, "trk-link", "trk-link-d", Some("WID-404")).await;
        t.process(&db, gone).await.unwrap();
        let (m, d, fields, _, err) = row(&db, gone).await;
        assert_eq!((d, fields), (m, vec![]));
        assert!(err.unwrap().starts_with("rejected: WID-404"));
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn a_new_project_forgets_edits_made_before_the_tracker() {
        let db = crate::pg_tests::db().await;
        let (t, fake) = tracker("trk-fresh", "live").await;
        fake.lock().unwrap().issues.insert(
            "WID-30".into(),
            issue("WID-30", "newer in jira", "To Do", &[]),
        );
        let a = ticket(&db, "trk-fresh", "trk-fresh-a", Some("WID-30")).await;
        write(
            &db,
            "agent",
            "update tickets set summary = 'old hub edit' where code = $1",
            &["trk-fresh-a"],
        )
        .await;
        t.prepare(&db).await.unwrap();
        let (m, d, fields, _, _) = row(&db, a).await;
        assert!(m > d, "still due, for the label");
        assert!(fields.is_empty());
        t.process(&db, a).await.unwrap();
        let f = fake.lock().unwrap().issues["WID-30"]["fields"].clone();
        assert_eq!(f["summary"], "newer in jira");
        assert_eq!(f["labels"], json!(["hub-ref-demo-trk-fresh-a"]));
        // Once the project was handled, a later edit is kept and pushed.
        write(
            &db,
            "agent",
            "update tickets set summary = 'new hub edit' where code = $1",
            &["trk-fresh-a"],
        )
        .await;
        t.prepare(&db).await.unwrap();
        assert_eq!(row(&db, a).await.2, ["summary"]);
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn dry_run_writes_nothing_and_keeps_the_row() {
        let db = crate::pg_tests::db().await;
        let (t, fake) = tracker("trk-dry", "dry_run").await;
        fake.lock()
            .unwrap()
            .issues
            .insert("WID-2".into(), issue("WID-2", "old", "To Do", &[]));
        let a = ticket(&db, "trk-dry", "trk-dry-a", Some("WID-2")).await;
        let b = ticket(&db, "trk-dry", "trk-dry-b", None).await;
        write(
            &db,
            "agent",
            "update tickets set summary = 'new', status = 'done' where code = $1",
            &["trk-dry-a"],
        )
        .await;
        t.process(&db, a).await.unwrap();
        t.process(&db, b).await.unwrap();
        let (other, _) = tracker("trk-dry-other", "live").await;
        other.prepare(&db).await.unwrap();
        assert_eq!(fake.lock().unwrap().writes, Vec::<String>::new());
        assert_eq!(
            fake.lock().unwrap().issues["WID-2"]["fields"]["summary"],
            "old"
        );
        for seq in [a, b] {
            let (m, d, _, _, err) = row(&db, seq).await;
            assert!(m > d);
            assert_eq!(err.as_deref(), Some(DRY_RUN));
        }
        let none: Option<String> =
            sqlx::query_scalar("select legacy_id from tickets where seq = $1")
                .bind(b)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(none, None);
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn a_429_waits_for_retry_after() {
        let db = crate::pg_tests::db().await;
        let (t, fake) = tracker("trk-429", "live").await;
        fake.lock()
            .unwrap()
            .issues
            .insert("WID-3".into(), issue("WID-3", "first", "To Do", &[]));
        let seq = ticket(&db, "trk-429", "trk-429-a", Some("WID-3")).await;
        fake.lock().unwrap().throttle = true;
        t.process(&db, seq).await.unwrap();
        let (m, d, _, attempts, err) = row(&db, seq).await;
        assert!(m > d);
        assert_eq!(attempts, 1);
        assert!(err.unwrap().contains("retry after 7 s"));
        let wait: f64 = sqlx::query_scalar("select extract(epoch from next_try - now())::float8 from sync.dirty where ticket_seq = $1")
            .bind(seq)
            .fetch_one(&db)
            .await
            .unwrap();
        assert!((5.0..=7.5).contains(&wait), "{wait}");
        assert!(t.paused());
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn pull_applies_newer_issues_unless_the_hub_has_a_pending_push() {
        let db = crate::pg_tests::db().await;
        let (t, fake) = tracker("trk-pull", "live").await;
        fake.lock().unwrap().issues.insert(
            "WID-4".into(),
            issue("WID-4", "from jira", "In Progress", &[]),
        );
        let seq = ticket(&db, "trk-pull", "trk-pull-a", Some("WID-4")).await;
        // Pending push (the creation marked it): the hub wins.
        t.pull(&db, "WID-4", Seen::default()).await.unwrap();
        let get = || {
            let db = db.clone();
            async move {
                sqlx::query_as::<_, (String, String)>(
                    "select summary, status from tickets where seq = $1",
                )
                .bind(seq)
                .fetch_one(&db)
                .await
                .unwrap()
            }
        };
        assert_eq!(get().await, ("first".into(), "open".into()));
        sqlx::query("update sync.dirty set done = marked where ticket_seq = $1")
            .bind(seq)
            .execute(&db)
            .await
            .unwrap();
        let before = row(&db, seq).await;
        t.pull(&db, "WID-4", Seen::default()).await.unwrap();
        assert_eq!(get().await, ("from jira".into(), "doing".into()));
        assert_eq!(
            row(&db, seq).await.0,
            before.0,
            "a write as service:jira does not mark"
        );
        let kind: String = sqlx::query_scalar(
            "select actor_kind from ticket_change where ticket_seq = $1 order by id desc limit 1",
        )
        .bind(seq)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(kind, "service:jira");
        // Not newer than the last import: skipped.
        fake.lock().unwrap().issues.get_mut("WID-4").unwrap()["fields"]["summary"] = json!("stale");
        t.pull(&db, "WID-4", Seen::default()).await.unwrap();
        assert_eq!(get().await.0, "from jira");
        // A 404 alone (maybe a permission) keeps the ticket; a deletion event cancels it.
        fake.lock().unwrap().issues.remove("WID-4");
        t.pull(&db, "WID-4", Seen::default()).await.unwrap();
        assert_eq!(get().await.1, "doing");
        let deleted = Seen {
            deleted: true,
            ..Seen::default()
        };
        t.pull(&db, "WID-4", deleted).await.unwrap();
        assert_eq!(get().await.1, "cancelled");
        // A created issue in the mapped project becomes a ticket; an unknown key on update does not.
        fake.lock()
            .unwrap()
            .issues
            .insert("WID-5".into(), issue("WID-5", "born in jira", "To Do", &[]));
        t.pull(&db, "WID-5", Seen::default()).await.unwrap();
        let count = || {
            let db = db.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "select count(*) from tickets where legacy_id = 'WID-5'",
                )
                .fetch_one(&db)
                .await
                .unwrap()
            }
        };
        assert_eq!(count().await, 0);
        let created = Seen {
            created: true,
            ..Seen::default()
        };
        // The hub's own issue (its hub-ref label) never becomes a second ticket.
        fake.lock().unwrap().issues.insert(
            "WID-6".into(),
            issue("WID-6", "hub born", "To Do", &["hub-ref-demo-trk-pull-x"]),
        );
        t.pull(&db, "WID-6", created).await.unwrap();
        let own: i64 = sqlx::query_scalar("select count(*) from tickets where legacy_id = 'WID-6'")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(own, 0);
        t.pull(&db, "WID-5", created).await.unwrap();
        assert_eq!(count().await, 1);
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn full_reconciliation_adopts_seeds_and_retains_identity_across_a_rename() {
        let db = crate::pg_tests::db().await;
        let (mut t, fake) = tracker("trk-complete", "dry_run").await;
        t.cfg.full_reconciliation = true;
        let seq = ticket(&db, "trk-complete", "trk-complete-a", Some("WID-730")).await;
        sqlx::query("update sync.dirty set done = marked where ticket_seq = $1")
            .bind(seq)
            .execute(&db)
            .await
            .unwrap();
        write(
            &db,
            "seed",
            "update tickets set imported_updated_at = '2031-01-01' where code = $1",
            &["trk-complete-a"],
        )
        .await;
        fake.lock().unwrap().issues = BTreeMap::from([
            (
                "WID-731".into(),
                identified_issue("WID-731", 160000001, "current Jira title"),
            ),
            (
                "WID-732".into(),
                identified_issue("WID-732", 160000002, "historical Jira issue"),
            ),
        ]);
        fake.lock().unwrap().aliases = BTreeMap::from([("WID-730".into(), "WID-731".into())]);
        let current = || {
            sqlx::query_as::<_, (String, String, Option<String>, String)>(
                "select legacy_id, summary, jira_issue_id, status from tickets where seq = $1",
            )
            .bind(seq)
            .fetch_one(&db)
        };
        let count = || {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from tickets where project = 'trk-complete'",
            )
            .fetch_one(&db)
        };
        t.reconcile(&db).await.unwrap();
        assert_eq!(
            current().await.unwrap(),
            ("WID-730".into(), "first".into(), None, "open".into())
        );
        assert_eq!(count().await.unwrap(), 1);

        t.cfg.mode = Mode::Live;
        fake.lock().unwrap().incomplete_snapshot = true;
        assert!(t.reconcile(&db).await.is_err());
        assert_eq!(current().await.unwrap().2, None);
        assert_eq!(count().await.unwrap(), 1);

        fake.lock().unwrap().incomplete_snapshot = false;
        t.reconcile(&db).await.unwrap();
        assert_eq!(
            current().await.unwrap(),
            (
                "WID-731".into(),
                "current Jira title".into(),
                Some("160000001".into()),
                "doing".into()
            )
        );
        assert_eq!(count().await.unwrap(), 2);

        write(
            &db,
            "agent",
            "update tickets set summary = 'pending Hub edit' where code = $1",
            &["trk-complete-a"],
        )
        .await;
        {
            let mut f = fake.lock().unwrap();
            f.issues.remove("WID-731");
            f.issues.remove("WID-732");
            f.issues.insert(
                "WID-733".into(),
                identified_issue("WID-733", 160000001, "renamed Jira issue"),
            );
        }
        t.reconcile(&db).await.unwrap();
        t.reconcile(&db).await.unwrap();
        assert_eq!(
            current().await.unwrap(),
            (
                "WID-733".into(),
                "pending Hub edit".into(),
                Some("160000001".into()),
                "doing".into()
            )
        );
        assert_eq!(
            count().await.unwrap(),
            2,
            "the rename never creates a duplicate and absence never deletes"
        );
        assert!(fake.lock().unwrap().writes.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn oauth_polling_reconciles_and_pushes_without_forge() {
        let db = crate::pg_tests::db().await;
        let (base, fake) = fake().await;
        let path = std::env::temp_dir().join(format!(
            "hub-test-tracker-oauth-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"{"client_id":"test-client","client_secret":"test-secret"}"#,
        )
        .unwrap();
        let mut cfg = Config::parse(
            &polling_toml(path.to_str().unwrap())
                .replace("hub = \"widgets\"", "hub = \"trk-poll\""),
        )
        .unwrap();
        cfg.api_base = base.clone();
        let mut t = Tracker::new(cfg, "demo").unwrap();
        t.oauth = Some(OAuth::with_endpoint(&path, format!("{base}/oauth/token")).unwrap());
        let t = Arc::new(t);
        fake.lock().unwrap().issues.insert(
            "WID-740".into(),
            identified_issue("WID-740", 7401, "Jira summary"),
        );
        write(
            &db,
            "seed",
            "insert into tickets (project, code, summary, legacy_id) values ('trk-poll', $1, 'Seed summary', 'WID-740')",
            &["trk-poll-a"],
        )
        .await;
        t.prepare(&db).await.unwrap();
        let mut holder = db.begin().await.unwrap();
        sqlx::query("select pg_advisory_xact_lock(193702, 0)")
            .execute(&mut *holder)
            .await
            .unwrap();
        t.round(&db).await.unwrap();
        assert_eq!(fake.lock().unwrap().snapshot_pages_read, 0);
        holder.rollback().await.unwrap();

        assert_eq!(
            tick(Extension(Some(t.clone())), HeaderMap::new()).await,
            StatusCode::NOT_FOUND
        );
        t.round(&db).await.unwrap();
        let code: String = sqlx::query_scalar(
            "select code from tickets where project = 'trk-poll' and jira_issue_id = '7401'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(code, "trk-poll-a");
        assert!(fake.lock().unwrap().writes.is_empty());
        write(
            &db,
            "agent",
            "update tickets set summary = 'Hub summary' where code = $1",
            &[&code],
        )
        .await;
        t.round(&db).await.unwrap();
        assert_eq!(
            fake.lock().unwrap().issues["WID-740"]["fields"]["summary"],
            "Hub summary"
        );
        assert_eq!(fake.lock().unwrap().snapshot_pages_read, 1);
        assert!(t.token.lock().unwrap().is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn the_routes_admit_only_a_valid_fit() {
        use tower::ServiceExt;
        let db = crate::pg_tests::db().await;
        let (mut t, _fake) = tracker("trk-fit", "live").await;
        let s = Signer::new("k1");
        // The JWKS from a local server.
        let jwks = json!({"keys": [{"kid": s.jwk.kid, "kty": "RSA", "n": s.jwk.n, "e": s.jwk.e}]});
        let app = Router::new().route("/jwks", get(move || async move { axum::Json(jwks) }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        t.cfg.jwks_url = format!("http://{}/jwks", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        *t.token.lock().unwrap() = None;
        let cfg = t.cfg.clone();
        let t = Arc::new(t);
        let hub = crate::app(db.clone(), crate::callers::Callers::default())
            .layer(Extension(Some(t.clone())));
        let call = |fit: Option<String>, body: &str| {
            let mut r =
                axum::http::Request::post("/api/jira/events").header(TOKEN_HEADER, "fresh-token");
            if let Some(f) = fit {
                r = r.header(FIT_HEADER, f);
            }
            let req = r.body(axum::body::Body::from(body.to_owned())).unwrap();
            let hub = hub.clone();
            async move { hub.oneshot(req).await.unwrap().status() }
        };
        let ev = r#"{"eventType": "avi:jira:created:issue", "selfGenerated": false, "issue": {"key": "WID-9"}}"#;
        let now = now_secs();
        assert_eq!(call(None, ev).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            call(Some(Signer::new("k1").sign(&claims(&cfg, now + 60))), ev).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(Some(s.sign(&claims(&cfg, now - 10))), ev).await,
            StatusCode::UNAUTHORIZED
        );
        let mut aud = claims(&cfg, now + 60);
        aud["aud"] = json!("ari:cloud:ecosystem::app/other");
        assert_eq!(call(Some(s.sign(&aud)), ev).await, StatusCode::UNAUTHORIZED);
        assert!(
            t.token.lock().unwrap().is_none(),
            "no token from a rejected call"
        );
        assert!(t.inbox.lock().unwrap().is_empty());
        assert_eq!(
            call(Some(s.sign(&claims(&cfg, now + 60))), ev).await,
            StatusCode::OK
        );
        assert_eq!(t.token.lock().unwrap().as_deref(), Some("fresh-token"));
        assert!(t.inbox.lock().unwrap()["WID-9"].created);
        // No tracker: 404.
        let off = crate::app(db, crate::callers::Callers::default())
            .layer(Extension(None::<Arc<Tracker>>));
        let req = axum::http::Request::post("/api/jira/tick")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            off.oneshot(req).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
}
