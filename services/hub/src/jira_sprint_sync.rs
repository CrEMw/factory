use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use restate_sdk::prelude::HttpServer;
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tokio::net::TcpListener;

use crate::{
    jira_sprint_workflow,
    tracker::sprints::{ReadOnlyJira, Snapshot},
    tx::{self, Actor},
};

const INTERVAL: Duration = Duration::from_secs(300);
const READER_TIMEOUT: Duration = Duration::from_secs(45);
const SERVICE_ACTOR: &str = "service:jira-sprints";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    bind: SocketAddr,
    signing_keys: Vec<String>,
    site: String,
    board_id: i64,
    circle: String,
    projects: BTreeMap<String, String>,
    service_credentials_file: PathBuf,
    readers: Vec<Reader>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reader {
    principal: String,
    jira_account_id: String,
    token_file: PathBuf,
}

fn actor() -> Actor {
    Actor {
        id: SERVICE_ACTOR.into(),
        kind: SERVICE_ACTOR.into(),
        meta: None,
    }
}

impl Config {
    fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.board_id > 0 && !self.projects.is_empty(),
            "a Jira board and project mapping are required"
        );
        let mut principals = BTreeSet::new();
        let mut accounts = BTreeSet::new();
        ensure!(
            (1..=16).contains(&self.readers.len())
                && self.readers.iter().all(|reader| {
                    (1..=128).contains(&reader.principal.len())
                        && reader
                            .principal
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                        && principals.insert(&reader.principal)
                        && accounts.insert(&reader.jira_account_id)
                        && !reader.jira_account_id.is_empty()
                }),
            "expected one to 16 distinct verified reader bindings"
        );
        ensure!(
            self.service_credentials_file.is_absolute()
                && self
                    .readers
                    .iter()
                    .all(|reader| reader.token_file.is_absolute()),
            "Jira credential files require absolute paths"
        );
        Ok(())
    }

    async fn configure(&self, db: &PgPool) -> anyhow::Result<()> {
        let projects = self
            .projects
            .iter()
            .map(|(jira, hub)| format!("{hub}/{jira}"))
            .collect::<Vec<_>>();
        let mut tx = tx::begin(db, &actor())
            .await
            .map_err(|error| anyhow::anyhow!("begin source configuration: {error:?}"))?;
        let configured: bool =
            sqlx::query_scalar("select sync.configure_jira_sprint_source($1, $2, $3, $4)")
                .bind(&self.site)
                .bind([self.board_id].as_slice())
                .bind(&projects)
                .bind(&self.circle)
                .fetch_one(&mut *tx)
                .await
                .context("configure Jira sprint source")?;
        ensure!(
            configured,
            "Jira sprint source is already configured with a different site, circle, board or project mapping"
        );
        tx.commit()
            .await
            .context("commit Jira sprint configuration")
    }
}

pub(crate) async fn serve(db: &PgPool) -> anyhow::Result<Option<(TcpListener, HttpServer)>> {
    let Some(path) = std::env::var_os("HUB_JIRA_SPRINT_CONFIG") else {
        return Ok(None);
    };
    let config_file =
        std::fs::read_to_string(path).context("read Jira sprint worker configuration")?;
    let mut config: Config = toml::from_str(&config_file)
        .map_err(|_| anyhow::anyhow!("parse Jira sprint worker configuration"))?;
    config.site.make_ascii_lowercase();
    config.validate()?;
    let jira = Arc::new(ReadOnlyJira::new(
        &config.site,
        &config.service_credentials_file,
    )?);
    let bind = config.bind;
    let signing_keys = config.signing_keys.clone();
    let config = Arc::new(config);
    let worker_config = Arc::clone(&config);
    let worker_db = db.clone();
    let server = jira_sprint_workflow::server(&signing_keys, INTERVAL, move || {
        let db = worker_db.clone();
        let config = Arc::clone(&worker_config);
        let jira = Arc::clone(&jira);
        async move { reconcile(&db, &config, &jira).await }
    })?;
    config.configure(db).await?;
    let listener = TcpListener::bind(bind)
        .await
        .context("bind Jira sprint Restate handler")?;
    Ok(Some((listener, server)))
}

#[tracing::instrument(name = "jira.sprints.reconcile", skip_all)]
async fn reconcile(db: &PgPool, config: &Config, jira: &ReadOnlyJira) -> anyhow::Result<()> {
    let observed_at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(db)
        .await?;
    let mut tx = tx::begin(db, &actor())
        .await
        .map_err(|error| anyhow::anyhow!("begin Jira history lookup: {error:?}"))?;
    let issue_ids: Vec<String> = sqlx::query_scalar("select sync.jira_sprint_known_issues($1)")
        .bind(&config.site)
        .fetch_one(&mut *tx)
        .await
        .context("load Jira issue history")?;
    tx.commit()
        .await
        .context("close Jira issue history lookup")?;

    let board = [config.board_id];
    let (source, proofs) = tokio::join!(
        jira.fetch(&board, &config.projects),
        collect_reader_proofs(config, jira, Arc::new(issue_ids)),
    );
    let snapshot = match source {
        Ok(source) => Some(source),
        Err(_) => {
            tracing::warn!("Jira sprint source returned an incomplete or unavailable snapshot");
            None
        }
    };
    let mut tx = tx::begin(db, &actor())
        .await
        .map_err(|error| anyhow::anyhow!("begin sprint reconciliation: {error:?}"))?;
    let current: bool = sqlx::query_scalar("select sync.claim_jira_sprint_readers($1, $2)")
        .bind(&config.site)
        .bind(observed_at)
        .fetch_one(&mut *tx)
        .await?;
    if current {
        sqlx::query("delete from sync.jira_sprint_proof where site = $1")
            .bind(&config.site)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "insert into sync.jira_sprint_proof (site,principal,kind,object_id,expires_at)
             select $1, p.principal, p.kind, p.object_id, $2 + interval '10 minutes'
             from jsonb_to_recordset($3) p(principal text,kind text,object_id text)",
        )
        .bind(&config.site)
        .bind(observed_at)
        .bind(json!(proofs))
        .execute(&mut *tx)
        .await
        .context("refresh Jira sprint reader proofs")?;
    }
    tx.commit()
        .await
        .context("commit Jira sprint reader proofs")?;
    if let Some(snapshot) = &snapshot {
        let mut tx = tx::begin(db, &actor())
            .await
            .map_err(|error| anyhow::anyhow!("begin Jira graph write: {error:?}"))?;
        let payload = json!({
            "boards": snapshot.boards,
            "sprints": snapshot.sprints.values().collect::<Vec<_>>(),
            "visibility": snapshot.visibility,
            "members": snapshot.members,
        });
        sqlx::query_scalar::<_, bool>("select sync.apply_jira_sprint_snapshot($1, $2, $3)")
            .bind(&config.site)
            .bind(observed_at)
            .bind(payload)
            .fetch_one(&mut *tx)
            .await
            .context("write classified Jira sprint graph")?;
        tx.commit().await.context("commit Jira sprint graph")?;
    }
    ensure!(snapshot.is_some(), "Jira sprint snapshot unavailable");
    Ok(())
}

#[derive(serde::Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct Proof {
    principal: String,
    kind: &'static str,
    object_id: String,
}

#[tracing::instrument(name = "jira.sprints.reader_proofs", skip_all)]
async fn collect_reader_proofs(
    config: &Config,
    jira: &ReadOnlyJira,
    issue_ids: Arc<Vec<String>>,
) -> BTreeSet<Proof> {
    let mut readers = tokio::task::JoinSet::new();
    for reader in &config.readers {
        let projects = config.projects.clone();
        let board_id = config.board_id;
        let client = jira.for_reader(&reader.token_file);
        let issue_ids = Arc::clone(&issue_ids);
        let (principal, account) = (reader.principal.clone(), reader.jira_account_id.clone());
        readers.spawn(async move {
            let client = client?;
            tokio::time::timeout(READER_TIMEOUT, async {
                client.verify_reader(&account).await?;
                let snapshot = client.fetch(&[board_id], &projects).await?;
                let current: BTreeSet<_> = snapshot.members.iter().map(|member| &member.issue_id).collect();
                let missing = issue_ids.iter().filter(|id| !current.contains(id)).cloned().collect::<Vec<_>>();
                let history: BTreeSet<String> = if missing.is_empty() {
                    BTreeSet::new()
                } else {
                    client.visible_historical_issues(&missing).await.unwrap_or_else(|_| {
                        tracing::warn!("Jira sprint reader authorization for historical issues could not be refreshed");
                        BTreeSet::new()
                    })
                };
                Ok::<_, anyhow::Error>(reader_proofs(&principal, snapshot, history).collect::<Vec<_>>())
            }).await?
        });
    }
    let mut proofs = BTreeSet::new();
    while let Some(result) = readers.join_next().await {
        match result {
            Ok(Ok(found)) => proofs.extend(found),
            _ => tracing::warn!("Jira sprint reader authorization could not be refreshed"),
        }
    }
    proofs
}

fn reader_proofs(
    principal: &str,
    snapshot: Snapshot,
    history: BTreeSet<String>,
) -> impl Iterator<Item = Proof> + '_ {
    snapshot
        .boards
        .into_iter()
        .map(|board| ("board", board.id.to_string()))
        .chain(
            snapshot
                .sprints
                .into_keys()
                .map(|id| ("sprint", id.to_string())),
        )
        .chain(
            snapshot
                .members
                .into_iter()
                .map(|member| ("issue", member.issue_id)),
        )
        .chain(history.into_iter().map(|id| ("issue", id)))
        .map(|(kind, object_id)| Proof {
            principal: principal.to_owned(),
            kind,
            object_id,
        })
}

#[cfg(test)]
#[path = "jira_sprint_sync_tests.rs"]
mod tests;
