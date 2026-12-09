//! Read-only Jira Software snapshots and their public graph projection.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{Config, Tracker, valid_issue_key};
use crate::tx::{self, Actor};

const PAGE_LIMIT: usize = 1_000;
pub(super) const RETRY_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize, Serialize)]
struct Board {
    id: i64,
    name: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
struct Sprint {
    id: i64,
    name: String,
    state: SprintState,
    goal: Option<String>,
    origin_board_id: Option<i64>,
    start_date: Option<DateTime<Utc>>,
    end_date: Option<DateTime<Utc>>,
    activated_date: Option<DateTime<Utc>>,
    complete_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Copy, Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum SprintState {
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
struct Member {
    sprint_id: i64,
    issue_id: String,
    issue_key: String,
    project: String,
}

#[derive(Debug, PartialEq, Serialize)]
struct Visibility {
    board_id: i64,
    sprint_id: i64,
}

#[derive(Default)]
struct Snapshot {
    boards: Vec<Board>,
    sprints: BTreeMap<i64, Sprint>,
    visibility: Vec<Visibility>,
    members: Vec<Member>,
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

async fn get<T: serde::de::DeserializeOwned>(tracker: &Tracker, path: &str) -> anyhow::Result<T> {
    let value = tracker
        .send(Method::GET, path, None, false)
        .await?
        .context("configured Jira sprint source unavailable")?;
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
    let mut result = Snapshot::default();
    for &board_id in &tracker.cfg.sprint_boards {
        let board: Board = get(tracker, &format!("/rest/agile/1.0/board/{board_id}")).await?;
        ensure!(
            board.id == board_id && !board.name.trim().is_empty(),
            "invalid Jira board"
        );
        result.boards.push(board);
        let mut start = 0;
        let mut seen = BTreeSet::new();
        loop {
            let page: BoardPage = get(
                tracker,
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
        tracker
            .cfg
            .projects
            .iter()
            .map(|project| project.jira.as_str())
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
                get(tracker, &issue_path(sprint_id, token.as_deref(), &jql)?).await?;
            for issue in page.issues {
                ensure!(valid_issue_key(&issue.key), "invalid Jira sprint issue key");
                let Some(project) = tracker.cfg.by_jira(issue.key.split_once('-').unwrap().0)
                else {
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
                    project: project.hub.clone(),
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
