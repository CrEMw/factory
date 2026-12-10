//! Read-only Jira Software snapshots and their public graph projection.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::Path,
    time::Duration,
};

use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use reqwest::{
    Method, Response, StatusCode,
    header::{ACCEPT, AUTHORIZATION, HeaderValue, RETRY_AFTER},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;

use super::{Config, MAX_BACKOFF_SECS, RateLimited, Tracker, valid_issue_key};
use crate::tracker_oauth::OAuth;
use crate::tx::{self, Actor};

#[cfg(test)]
mod http_tests;

const PAGE_LIMIT: usize = 1_000;
pub(super) const RETRY_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Board {
    pub(crate) id: i64,
    pub(crate) name: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(crate) struct Sprint {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) state: SprintState,
    pub(crate) goal: Option<String>,
    pub(crate) origin_board_id: Option<i64>,
    pub(crate) start_date: Option<DateTime<Utc>>,
    pub(crate) end_date: Option<DateTime<Utc>>,
    pub(crate) activated_date: Option<DateTime<Utc>>,
    pub(crate) complete_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Copy, Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SprintState {
    Future,
    Active,
    Closed,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BoardPage {
    values: Vec<Sprint>,
    start_at: usize,
    is_last: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssuePage {
    issues: Vec<Issue>,
    is_last: bool,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct Issue {
    id: String,
    key: String,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Member {
    pub(crate) sprint_id: i64,
    pub(crate) issue_id: String,
    pub(crate) issue_key: String,
    pub(crate) project: String,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Visibility {
    pub(crate) board_id: i64,
    pub(crate) sprint_id: i64,
}

#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    pub(crate) boards: Vec<Board>,
    pub(crate) sprints: BTreeMap<i64, Sprint>,
    pub(crate) visibility: Vec<Visibility>,
    pub(crate) members: Vec<Member>,
}

enum Authorization {
    Service(OAuth),
    Delegated(HeaderValue),
}

pub(crate) struct ReadOnlyJira {
    api_base: String,
    http: reqwest::Client,
    authorization: Authorization,
}

impl ReadOnlyJira {
    pub(crate) fn new(site: &str, credentials_file: &Path) -> anyhow::Result<Self> {
        Self::build(
            Self::api_base(site)?,
            Authorization::Service(OAuth::load(credentials_file)?),
        )
    }

    #[cfg(test)]
    fn delegated(site: &str, access_token_file: &Path) -> anyhow::Result<Self> {
        Self::delegated_at(Self::api_base(site)?, access_token_file)
    }

    pub(crate) fn for_reader(&self, access_token_file: &Path) -> anyhow::Result<Self> {
        Self::delegated_at(self.api_base.clone(), access_token_file)
    }

    fn delegated_at(api_base: String, access_token_file: &Path) -> anyhow::Result<Self> {
        let token =
            std::fs::read_to_string(access_token_file).context("read delegated Jira token file")?;
        let token = token.trim();
        ensure!(
            !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "invalid delegated Jira token"
        );
        let mut header = HeaderValue::try_from(format!("Bearer {token}"))
            .context("invalid delegated Jira authorization header")?;
        header.set_sensitive(true);
        Self::build(api_base, Authorization::Delegated(header))
    }

    fn api_base(site: &str) -> anyhow::Result<String> {
        ensure!(
            (1..=64).contains(&site.len())
                && site
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'),
            "invalid Jira Cloud site ID"
        );
        Ok(format!("https://api.atlassian.com/ex/jira/{site}"))
    }

    fn build(api_base: String, authorization: Authorization) -> anyhow::Result<Self> {
        Ok(Self {
            api_base,
            http: reqwest::Client::builder()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(20))
                .build()
                .context("Jira sprint HTTP client")?,
            authorization,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_endpoints(
        credentials_file: &Path,
        api_base: String,
        token_endpoint: String,
    ) -> anyhow::Result<Self> {
        Self::build(
            api_base,
            Authorization::Service(OAuth::with_endpoint(credentials_file, token_endpoint)?),
        )
    }

    #[tracing::instrument(name = "jira.sprints.verify_reader", skip_all)]
    pub(crate) async fn verify_reader(&self, expected_jira_account_id: &str) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Reader {
            account_id: String,
            active: Option<bool>,
        }

        ensure!(
            matches!(&self.authorization, Authorization::Delegated(_))
                && !expected_jira_account_id.is_empty(),
            "Jira reader verification requires a delegated identity"
        );
        let reader: Reader = get(self, "/rest/api/3/myself").await?;
        ensure!(
            reader.account_id == expected_jira_account_id && reader.active == Some(true),
            "delegated Jira account does not match the configured active reader"
        );
        Ok(())
    }

    #[tracing::instrument(name = "jira.sprints.verify_historical_issues", skip_all)]
    pub(crate) async fn visible_historical_issues(
        &self,
        ids: &[String],
    ) -> anyhow::Result<BTreeSet<String>> {
        ensure!(
            matches!(&self.authorization, Authorization::Delegated(_)),
            "historical Jira issue checks require a delegated identity"
        );
        let mut visible = BTreeSet::new();
        for batch in ids.chunks(50) {
            ensure!(
                batch
                    .iter()
                    .all(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())),
                "invalid historical Jira issue ID"
            );
            let jql = format!("id in ({})", batch.join(","));
            let mut cursor: Option<String> = None;
            let mut cursors = BTreeSet::new();
            for index in 0..PAGE_LIMIT {
                let mut url =
                    reqwest::Url::parse("https://api.atlassian.com/rest/api/3/search/jql")?;
                {
                    let mut query = url.query_pairs_mut();
                    query
                        .append_pair("jql", &jql)
                        .append_pair("fields", "key")
                        .append_pair("maxResults", "50");
                    if let Some(cursor) = &cursor {
                        query.append_pair("nextPageToken", cursor);
                    }
                }
                let page: IssuePage = get(
                    self,
                    &format!("{}?{}", url.path(), url.query().unwrap_or_default()),
                )
                .await?;
                for issue in page.issues {
                    ensure!(
                        batch.contains(&issue.id),
                        "unexpected historical Jira issue ID"
                    );
                    visible.insert(issue.id);
                }
                if page.is_last {
                    break;
                }
                cursor = page
                    .next_page_token
                    .filter(|token| !token.is_empty() && cursors.insert(token.clone()));
                ensure!(
                    cursor.is_some() && index + 1 < PAGE_LIMIT,
                    "incomplete historical Jira issue check"
                );
            }
        }
        Ok(visible)
    }

    #[tracing::instrument(
        name = "jira.sprints.fetch",
        skip_all,
        fields(board_count = boards.len(), project_count = projects.len())
    )]
    pub(crate) async fn fetch(
        &self,
        boards: &[i64],
        projects: &BTreeMap<String, String>,
    ) -> anyhow::Result<Snapshot> {
        ensure!(
            (1..=50).contains(&boards.len())
                && boards.iter().all(|id| *id > 0)
                && boards.iter().collect::<BTreeSet<_>>().len() == boards.len(),
            "expected one to 50 distinct positive Jira board IDs"
        );
        ensure!(
            !projects.is_empty()
                && projects.iter().all(|(jira, hub)| {
                    (1..=50).contains(&jira.len())
                        && jira.starts_with(|c: char| c.is_ascii_uppercase())
                        && jira.bytes().all(|byte| {
                            byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                        })
                        && crate::valid_project(hub)
                }),
            "invalid Jira sprint project mapping"
        );
        let projects = projects
            .iter()
            .map(|(jira, hub)| (jira.as_str(), hub.as_str()))
            .collect::<Vec<_>>();
        fetch_snapshot(self, boards, &projects).await
    }

    async fn get(&self, path: &str, authorization: &HeaderValue) -> anyhow::Result<Response> {
        self.http
            .get(format!("{}{path}", self.api_base))
            .header(AUTHORIZATION, authorization.clone())
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| error.without_url())
            .context("read Jira sprint source")
    }
}

trait JiraSprintRead {
    fn read(&self, path: &str) -> impl Future<Output = anyhow::Result<Value>> + Send;
}

impl JiraSprintRead for ReadOnlyJira {
    async fn read(&self, path: &str) -> anyhow::Result<Value> {
        let response = match &self.authorization {
            Authorization::Service(oauth) => {
                let token = oauth.token().await?;
                let response = self.get(path, &token).await?;
                if response.status() == StatusCode::UNAUTHORIZED {
                    oauth.invalidate(&token).await;
                    let retry = oauth.token().await?;
                    let response = self.get(path, &retry).await?;
                    if response.status() == StatusCode::UNAUTHORIZED {
                        oauth.invalidate(&retry).await;
                    }
                    response
                } else {
                    response
                }
            }
            Authorization::Delegated(token) => self.get(path, token).await?,
        };
        let status = response.status();
        let retry_after = response.headers().get(RETRY_AFTER);
        if status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::SERVICE_UNAVAILABLE && retry_after.is_some())
        {
            let seconds = retry_after
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<i64>().ok())
                .unwrap_or(60)
                .clamp(1, MAX_BACKOFF_SECS);
            return Err(RateLimited(seconds)).context("Jira sprint source is rate limited");
        }
        ensure!(status.is_success(), "Jira sprint source returned {status}");
        let body = response
            .bytes()
            .await
            .map_err(|error| error.without_url())
            .context("read Jira sprint response")?;
        serde_json::from_slice(&body).context("invalid Jira sprint response")
    }
}

impl JiraSprintRead for Tracker {
    async fn read(&self, path: &str) -> anyhow::Result<Value> {
        self.send(Method::GET, path, None, false)
            .await?
            .context("configured Jira sprint source unavailable")
    }
}

pub(crate) fn edge_label(label: &str) -> bool {
    matches!(
        label,
        "visible_on_board"
            | "in_sprint"
            | "participates_in_sprint"
            | "plans_sprint"
            | "reviews_sprint"
    )
}

pub(super) fn event(kind: &serde_json::Value) -> bool {
    matches!(
        kind.as_str(),
        Some(
            "avi:jira-software:created:sprint"
                | "avi:jira-software:started:sprint"
                | "avi:jira-software:updated:sprint"
                | "avi:jira-software:closed:sprint"
                | "avi:jira-software:deleted:sprint"
        )
    )
}

async fn get<T: serde::de::DeserializeOwned>(
    source: &impl JiraSprintRead,
    path: &str,
) -> anyhow::Result<T> {
    let value = source.read(path).await?;
    serde_json::from_value(value).context("invalid Jira sprint response")
}

fn issue_path(sprint: i64, token: Option<&str>, jql: &str) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse(&format!(
        "https://api.atlassian.com/rest/software/1.0/sprint/{sprint}/issue"
    ))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("maxResults", "100")
            .append_pair("fields", "project")
            .append_pair("jql", jql);
        if let Some(token) = token {
            query.append_pair("nextPageToken", token);
        }
    }
    Ok(format!(
        "{}?{}",
        url.path(),
        url.query().unwrap_or_default()
    ))
}

async fn fetch(tracker: &Tracker) -> anyhow::Result<Snapshot> {
    let projects = tracker
        .cfg
        .projects
        .iter()
        .map(|project| (project.jira.as_str(), project.hub.as_str()))
        .collect::<Vec<_>>();
    fetch_snapshot(tracker, &tracker.cfg.sprint_boards, &projects).await
}

async fn fetch_snapshot(
    source: &impl JiraSprintRead,
    boards: &[i64],
    projects: &[(&str, &str)],
) -> anyhow::Result<Snapshot> {
    let mut result = Snapshot::default();
    for &board_id in boards {
        let board: Board = get(source, &format!("/rest/agile/1.0/board/{board_id}")).await?;
        ensure!(
            board.id == board_id && !board.name.trim().is_empty(),
            "invalid Jira board"
        );
        result.boards.push(board);
        let mut start = 0;
        let mut seen = BTreeSet::new();
        loop {
            let page: BoardPage = get(
                source,
                &format!("/rest/agile/1.0/board/{board_id}/sprint?startAt={start}&maxResults=50"),
            )
            .await?;
            ensure!(
                page.start_at == start,
                "Jira board sprint page did not advance"
            );
            ensure!(
                page.is_last || !page.values.is_empty(),
                "incomplete Jira board sprint list"
            );
            start += page.values.len();
            for sprint in page.values {
                ensure!(
                    sprint.id > 0 && !sprint.name.trim().is_empty() && seen.insert(sprint.id),
                    "invalid or repeated Jira sprint on board"
                );
                result.visibility.push(Visibility {
                    board_id,
                    sprint_id: sprint.id,
                });
                if let Some(other) = result.sprints.get(&sprint.id) {
                    ensure!(
                        other == &sprint,
                        "Jira sprint changed while reading multiple boards"
                    );
                } else {
                    result.sprints.insert(sprint.id, sprint);
                }
            }
            if page.is_last {
                break;
            }
            ensure!(
                start > 0 && start <= 50 * PAGE_LIMIT,
                "incomplete Jira board sprint list"
            );
        }
    }
    let jql = format!(
        "project in ({})",
        projects
            .iter()
            .map(|(jira, _)| *jira)
            .collect::<Vec<_>>()
            .join(",")
    );
    let mut issue_keys = BTreeMap::new();
    let mut issue_ids = BTreeMap::new();
    for &sprint_id in result.sprints.keys() {
        let mut token = None;
        let mut tokens = BTreeSet::new();
        let mut seen = BTreeSet::new();
        loop {
            let page: IssuePage =
                get(source, &issue_path(sprint_id, token.as_deref(), &jql)?).await?;
            for issue in page.issues {
                ensure!(valid_issue_key(&issue.key), "invalid Jira sprint issue key");
                let key = issue.key.split_once('-').unwrap().0;
                let Some((_, project)) = projects.iter().find(|(jira, _)| *jira == key) else {
                    continue;
                };
                ensure!(
                    valid_issue_id(&issue.id) && seen.insert(issue.id.clone()),
                    "invalid or repeated Jira issue ID in sprint"
                );
                let prior = issue_keys.insert(issue.id.clone(), issue.key.clone());
                ensure!(
                    prior.is_none_or(|key| key == issue.key),
                    "Jira issue key changed during snapshot"
                );
                let prior = issue_ids.insert(issue.key.clone(), issue.id.clone());
                ensure!(
                    prior.is_none_or(|id| id == issue.id),
                    "Jira issue key was reassigned during snapshot"
                );
                result.members.push(Member {
                    sprint_id,
                    issue_id: issue.id,
                    issue_key: issue.key,
                    project: (*project).to_owned(),
                });
            }
            if page.is_last {
                break;
            }
            token = page.next_page_token;
            ensure!(
                token
                    .as_ref()
                    .is_some_and(|t| !t.is_empty() && tokens.insert(t.clone()))
                    && tokens.len() <= PAGE_LIMIT,
                "incomplete Jira sprint issue list"
            );
        }
    }
    Ok(result)
}

fn valid_issue_id(id: &str) -> bool {
    (1..=30).contains(&id.len()) && !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit())
}

/// The installation's allowlist is authoritative and can revoke access without deleting source history.
pub(super) async fn sync_readers(db: &PgPool, config: Option<&Config>) -> anyhow::Result<()> {
    let source = config.filter(|c| !c.sprint_boards.is_empty());
    let available: bool =
        sqlx::query_scalar("select to_regclass('sync.jira_sprint_access') is not null")
            .fetch_one(db)
            .await
            .context("look for Jira sprint ingestion tables")?;
    if !available {
        ensure!(
            source.is_none(),
            "tracker.toml sprint_boards needs baseline migration 1023"
        );
        return Ok(());
    }
    let mut tx = tx::begin(db, &Actor::seed("jira-sprint-readers"))
        .await
        .map_err(|error| anyhow::anyhow!("begin Jira sprint access installation: {error:?}"))?;
    if let Some(config) = source {
        sqlx::query(
            "insert into sync.jira_sprint_access as a (site, boards, projects, readers) values ($1,$2,$3,$4)
             on conflict (account) do update set site = excluded.site, boards = excluded.boards,
                projects = excluded.projects, readers = excluded.readers
             where (a.site,a.boards,a.projects,a.readers)
                is distinct from (excluded.site,excluded.boards,excluded.projects,excluded.readers)",
        )
        .bind(config.cloud_id.to_ascii_lowercase())
        .bind(&config.sprint_boards)
        .bind(
            config.projects.iter()
                .map(|project| format!("{}/{}", project.hub, project.jira))
                .collect::<Vec<_>>(),
        )
        .bind(&config.sprint_readers)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "delete from sync.jira_sprint_access where account = public.instance_account()",
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit()
        .await
        .context("commit Jira sprint access installation")?;
    Ok(())
}

pub(super) async fn reconcile(tracker: &Tracker, db: &PgPool) -> anyhow::Result<()> {
    // Order overlapping snapshots by when their reads began, using the database clock.
    let observed_at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(db)
        .await?;
    let snapshot = fetch(tracker).await?;
    apply(
        db,
        &tracker.cfg.cloud_id.to_ascii_lowercase(),
        observed_at,
        &snapshot,
    )
    .await?;
    Ok(())
}

async fn apply(
    db: &PgPool,
    site: &str,
    observed_at: DateTime<Utc>,
    snapshot: &Snapshot,
) -> anyhow::Result<bool> {
    let actor = Actor {
        id: "service:jira-sprints".into(),
        kind: "service:jira-sprints".into(),
        meta: None,
    };
    let mut tx = tx::begin(db, &actor)
        .await
        .map_err(|error| anyhow::anyhow!("begin Jira sprint snapshot: {error:?}"))?;
    // The watermark row also serializes writers from different Hub replicas for this site.
    let accepted = sqlx::query(
        "insert into sync.jira_sprint_scope as scope (site, observed_at) values ($1, $2)
         on conflict (account, site) do update set observed_at = excluded.observed_at
            where scope.observed_at < excluded.observed_at",
    )
    .bind(site)
    .bind(observed_at)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        != 0;
    if !accepted {
        return Ok(false);
    }
    sqlx::query(
        "insert into graph.node as n (kind, key, name, properties)
         select 'jira_board', $1 || '/' || x.id, x.name, jsonb_build_object('site',$1,'board_id',x.id::text)
         from jsonb_to_recordset($2) x(id bigint, name text)
         union all
         select 'jira_sprint', $1 || '/' || (x->>'id'), x->>'name',
            jsonb_strip_nulls(x - 'id' - 'name' -
                'origin_board_id' || jsonb_build_object('site',$1,'sprint_id',x->>'id','origin_board_id',x->>'origin_board_id'))
         from jsonb_array_elements($3) x
         on conflict (account, kind, key) do update set name = excluded.name, properties = excluded.properties
         where (n.name, n.properties) is distinct from (excluded.name, excluded.properties)",
    )
    .bind(site)
    .bind(sqlx::types::Json(&snapshot.boards))
    .bind(sqlx::types::Json(snapshot.sprints.values().collect::<Vec<_>>()))
    .execute(&mut *tx)
    .await
    .context("upsert Jira graph nodes")?;
    let visibility = sqlx::types::Json(&snapshot.visibility);
    sqlx::query(
        "delete from sync.jira_board_sprint b where b.account = public.instance_account() and b.site = $1
         and not exists (select from jsonb_to_recordset($2) x(board_id bigint, sprint_id bigint)
                         where (x.board_id,x.sprint_id) = (b.board_id,b.sprint_id))",
    )
    .bind(site)
    .bind(visibility)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into sync.jira_board_sprint (site, board_id, sprint_id)
         select $1, x.board_id, x.sprint_id from jsonb_to_recordset($2) x(board_id bigint, sprint_id bigint)
         on conflict do nothing",
    )
    .bind(site)
    .bind(visibility)
    .execute(&mut *tx)
    .await?;
    let members = sqlx::types::Json(&snapshot.members);
    sqlx::query(
        "update sync.jira_sprint_member m set last_observed_at = $3
         where m.account = public.instance_account() and m.site = $1 and m.last_observed_at is null
           and m.sprint_id = any($4)
           and not exists (select from jsonb_to_recordset($2) x(sprint_id bigint, issue_id text)
                           where (x.sprint_id,x.issue_id) = (m.sprint_id,m.issue_id))",
    )
    .bind(site)
    .bind(members)
    .bind(observed_at)
    .bind(snapshot.sprints.keys().copied().collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into sync.jira_sprint_issue (site, issue_id, ticket_seq)
         select distinct $1, x.issue_id, t.seq
         from jsonb_to_recordset($2) x(issue_id text, issue_key text, project text)
         join public.tickets t on (t.project, t.legacy_id) = (x.project, x.issue_key)
         on conflict do nothing",
    )
    .bind(site)
    .bind(members)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into sync.jira_sprint_member (site, sprint_id, issue_id, issue_key, project, first_observed_at)
         select $1, x.sprint_id, x.issue_id, x.issue_key, x.project, $3
         from jsonb_to_recordset($2) x(sprint_id bigint, issue_id text, issue_key text, project text)
         on conflict (account, site, sprint_id, issue_id) where last_observed_at is null do nothing",
    )
    .bind(site)
    .bind(members)
    .bind(observed_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await.context("commit Jira sprint snapshot")?;
    Ok(true)
}

pub(crate) const EDGES: &str = "
    union all
    select jsonb_build_array('visible_on_board', src.link_id, dst.link_id)::text,
        'visible_on_board', 'visible_on_board', src.public_id, dst.public_id, 'jira_sprint', 'jira_board', '{}'::jsonb
    from sync.jira_board_sprint b
    join visible src on (src.account, src.kind, src.key) = (b.account, 'jira_sprint', b.site || '/' || b.sprint_id)
    join visible dst on (dst.account, dst.kind, dst.key) = (b.account, 'jira_board', b.site || '/' || b.board_id)
    where $2::text is null or $2 = 'visible_on_board'
    union all
    select jsonb_build_array('in_sprint', src.link_id, dst.link_id, m.issue_id, m.first_observed_at at time zone 'UTC')::text,
        'in_sprint', 'in_sprint', src.public_id, dst.public_id, 'ticket', 'jira_sprint',
        jsonb_build_object('jira_issue_id', m.issue_id, 'first_observed_at', m.first_observed_at,
            'last_observed_at', m.last_observed_at)
    from sync.jira_sprint_member m
    join sync.jira_sprint_issue issue using (account, site, issue_id)
    join graph.ticket gt on (gt.account, gt.ticket_seq) = (issue.account, issue.ticket_seq)
    join visible src on src.id = gt.node_id
    join visible dst on (dst.account, dst.kind, dst.key) = (m.account, 'jira_sprint', m.site || '/' || m.sprint_id)
    where $2::text is null or $2 = 'in_sprint'
    union all
    select distinct jsonb_build_array('participates_in_sprint', src.link_id, dst.link_id)::text,
        'participates_in_sprint', 'participates_in_sprint', src.public_id, dst.public_id, 'project', 'jira_sprint', '{}'::jsonb
    from sync.jira_sprint_member m
    join visible src on (src.account, src.kind, src.key) = (m.account, 'project', m.project)
    join visible dst on (dst.account, dst.kind, dst.key) = (m.account, 'jira_sprint', m.site || '/' || m.sprint_id)
    where $2::text is null or $2 = 'participates_in_sprint'
    union all
    select distinct jsonb_build_array(relation.label, src.link_id, dst.link_id)::text,
        relation.label, relation.label, src.public_id, dst.public_id, 'meeting', 'jira_sprint', '{}'::jsonb
    from graph.meeting_occurrence o join visible src on (src.account, src.id) = (o.account, o.node_id)
    cross join lateral jsonb_array_elements(o.properties) property
    cross join lateral jsonb_array_elements(case when property->>'key' = 'jira_sprints'
        and jsonb_typeof(property->'value') = 'array' then property->'value' else '[]'::jsonb end) ref
    cross join lateral (
        select case ref->>'role'
            when 'planning' then 'plans_sprint' when 'review' then 'reviews_sprint' end as label,
            lower(ref->>'site') || '/' || (ref->>'id') as sprint_key
    ) relation
    join visible dst on (dst.account, dst.kind, dst.key) = (o.account, 'jira_sprint', relation.sprint_key)
    where relation.label is not null and ($2::text is null or $2 = relation.label)";

#[cfg(test)]
mod pg_tests;
