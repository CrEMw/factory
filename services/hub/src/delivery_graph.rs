//! Delivery evidence from the installation's optional `delivery.json`: a repository, its PRs and their sources.
//! The seed adds confirmed graph relationships. Removing a seed entry does not remove a recorded relationship.
//! Repository membership in a project is a graph edge owned by the graph: the optional `project` only places a
//! repository that never had an `in_project` edge, so a membership closed or moved through the graph stays as it is.
//! The project is resolved by its slug together with the circle that owns installation projects (the home circle).

use anyhow::{Context, ensure};
use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::StatusCode,
};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use tracing::Instrument;

use crate::{AppError, bad, non_empty, query::valid_repo, telemetry, tx, valid_project};

pub(crate) const IMPORT_PATH: &str = "/api/delivery-graph/import";
pub(crate) const IMPORT_CALLER: &str = "hub-delivery";
pub(crate) const IMPORT_LIMIT: usize = 512 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seed {
    #[serde(default)]
    project: Option<String>,
    repositories: Vec<Repository>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Repository {
    name: String,
    #[serde(default)]
    pull_requests: Vec<PullRequest>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PullRequest {
    number: u32,
    #[serde(default)]
    issues: Vec<String>,
    #[serde(default)]
    replit_tasks: Vec<String>,
}

fn repository_url(name: &str) -> Option<String> {
    (valid_repo(name) && !name.ends_with("/.") && !name.ends_with("/.."))
        .then(|| format!("https://github.com/{}", name.to_ascii_lowercase()))
}

fn external_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (raw.len() <= 300
        && !raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        && url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn jira_url(raw: &str) -> Option<String> {
    let url = external_url(raw)?;
    let host = url.host_str()?.strip_suffix(".atlassian.net")?;
    if host.is_empty() {
        return None;
    }
    let key = url.path().strip_prefix("/browse/")?.trim_end_matches('/');
    let (project, number) = key.split_once('-')?;
    if project.len() > 50
        || !project.starts_with(|c: char| c.is_ascii_uppercase())
        || !project
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let number: u64 = number.parse().ok()?;
    (number > 0).then(|| format!("https://{host}.atlassian.net/browse/{project}-{number}"))
}

fn replit_key(raw: &str) -> Option<String> {
    if raw.contains("://") {
        let url = external_url(raw)?;
        return (url.host_str() == Some("replit.com")
            && url.path() != "/"
            && url.as_str().len() <= 300)
            .then(|| url.as_str().trim_end_matches('/').to_owned());
    }
    if !(1..=128).contains(&raw.len())
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let uuid = raw
        .split('-')
        .map(|part| {
            part.bytes()
                .all(|b| b.is_ascii_hexdigit())
                .then_some(part.len())
        })
        .eq([Some(8), Some(4), Some(4), Some(4), Some(12)]);
    Some(if uuid {
        raw.to_ascii_lowercase()
    } else {
        raw.to_owned()
    })
}

impl Seed {
    fn parse(text: &[u8]) -> anyhow::Result<Self> {
        let mut seed: Seed = serde_json::from_slice(text).context("parse delivery.json")?;
        ensure!(
            seed.project.as_deref().is_none_or(valid_project),
            "delivery.json: invalid project slug"
        );
        for repository in &mut seed.repositories {
            repository.name = repository_url(&repository.name)
                .context("delivery.json: invalid repository name")?;
            for pr in &mut repository.pull_requests {
                ensure!(pr.number > 0, "delivery.json: PR number must be positive");
                for issue in &mut pr.issues {
                    *issue = jira_url(issue).context("delivery.json: invalid Jira issue URL")?;
                }
                for task in &mut pr.replit_tasks {
                    *task =
                        replit_key(task).context("delivery.json: invalid Replit task URL or ID")?;
                }
            }
        }
        Ok(seed)
    }
}

async fn node(t: &mut Transaction<'_, Postgres>, kind: &str, key: &str) -> anyhow::Result<i64> {
    sqlx::query("insert into graph.node(kind, key) values ($1, $2) on conflict (account, kind, key) do nothing")
        .bind(kind).bind(key).execute(&mut **t).await.context("add delivery node")?;
    sqlx::query_scalar("select id from graph.node where account = public.instance_account() and kind = $1 and key = $2 and retired_at is null")
        .bind(kind).bind(key).fetch_optional(&mut **t).await.context("read delivery node")?
        .context("delivery node is retired")
}

async fn edge(
    t: &mut Transaction<'_, Postgres>,
    rel: &str,
    src: i64,
    dst: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "insert into graph.edge (src, src_kind, rel, dst, dst_kind) \
        select s.id, s.kind, $1, d.id, d.kind from graph.node s cross join graph.node d \
        where s.id = $2 and d.id = $3 on conflict do nothing",
    )
    .bind(rel)
    .bind(src)
    .bind(dst)
    .execute(&mut **t)
    .await
    .context("add delivery edge")?;
    Ok(())
}

/// The first membership of a repository: no `in_project` edge of it, live or closed, exists yet.
async fn place(t: &mut Transaction<'_, Postgres>, repo: i64, project: i64) -> anyhow::Result<()> {
    sqlx::query(
        "insert into graph.edge (src, src_kind, rel, dst, dst_kind) \
        select $1, 'repository', 'in_project', $2, 'project' where not exists ( \
            select from graph.edge where account = public.instance_account() \
            and src = $1 and rel = 'in_project' and dst_kind = 'project')",
    )
    .bind(repo)
    .bind(project)
    .execute(&mut **t)
    .await
    .context("add delivery repository membership")?;
    Ok(())
}

pub async fn seed(db: &PgPool, text: Option<&str>) -> anyhow::Result<()> {
    let Some(text) = text else { return Ok(()) };
    let seed = Seed::parse(text.as_bytes())?;
    ensure!(apply(db, seed).await?, "delivery.json: unknown project");
    Ok(())
}

pub(crate) async fn import(State(db): State<PgPool>, body: Bytes) -> Result<StatusCode, AppError> {
    let seed = Seed::parse(&body).map_err(|_| bad("invalid delivery graph"))?;
    if !apply(&db, seed).await? {
        return Err(bad("invalid delivery graph"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn apply(db: &PgPool, seed: Seed) -> anyhow::Result<bool> {
    let mut t = db.begin().await.context("begin delivery seed")?;
    tx::set_actor(&mut t, &tx::Actor::seed("seed:delivery")).await?;
    // Two rolling replicas can start with different versions of the same seed file.
    sqlx::query("select pg_advisory_xact_lock(193700, 173)")
        .execute(&mut *t)
        .await
        .context("lock delivery seed")?;
    let project: Option<i64> = match &seed.project {
        None => None,
        Some(key) => {
            let id = sqlx::query_scalar(
                "select id from graph.node where account = public.instance_account() \
                and kind = 'project' and key = $1 and retired_at is null \
                and graph.scope_writer(writer_circle) is not distinct from graph.scope_writer(null)",
            )
            .bind(key)
            .fetch_optional(&mut *t)
            .await
            .context("read delivery project")?;
            if id.is_none() {
                return Ok(false);
            }
            id
        }
    };
    for repo in seed.repositories {
        let repo_id = node(&mut t, "repository", &repo.name).await?;
        if let Some(project) = project {
            place(&mut t, repo_id, project).await?;
        }
        for pr in repo.pull_requests {
            let pr_id = node(
                &mut t,
                "pull_request",
                &format!("{}/pull/{}", repo.name, pr.number),
            )
            .await?;
            edge(&mut t, "in_repository", pr_id, repo_id).await?;
            for issue in pr.issues {
                let id = node(&mut t, "jira_issue", &issue).await?;
                edge(&mut t, "tracks", pr_id, id).await?;
            }
            for task in pr.replit_tasks {
                let id = node(&mut t, "replit_task", &task).await?;
                edge(&mut t, "from_replit_task", pr_id, id).await?;
            }
        }
    }
    t.commit().await.context("commit delivery seed")?;
    Ok(true)
}

#[derive(Deserialize)]
pub struct Filters {
    project: Option<String>,
    repo: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
}

pub async fn get(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Query(filters): Query<Filters>,
) -> Result<Json<Value>, AppError> {
    let project = non_empty(filters.project.as_deref());
    if project.is_some_and(|p| !valid_project(p)) {
        return Err(bad("project: invalid project slug"));
    }
    let repo = non_empty(filters.repo.as_deref())
        .map(|r| repository_url(r).ok_or_else(|| bad("repo: expected owner/name")))
        .transpose()?;
    let offset = filters.offset.unwrap_or(0);
    let limit = filters.limit.unwrap_or(50);
    if offset < 0 || !(1..=100).contains(&limit) {
        return Err(bad(
            "offset must be non-negative and limit must be 1 to 100",
        ));
    }
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let graph = sqlx::query_scalar(READ_GRAPH)
        .bind(project)
        .bind(repo)
        .bind(offset)
        .bind(limit)
        .fetch_one(&mut *tx)
        .instrument(telemetry::db_span("select delivery graph"))
        .await
        .context("select delivery graph")?;
    Ok(Json(graph))
}

const READ_GRAPH: &str = "
with project_edges as (
    select e.src, e.dst, e.rel from graph.edge e
    join graph.node p on p.id = e.dst and p.retired_at is null
    where e.account = public.instance_account() and e.rel = 'in_project'
    and e.src_kind = 'repository' and e.dst_kind = 'project'
    and e.valid_to is null and e.state = 'confirmed' and ($1::text is null or p.key = $1)
), repositories as (
    select n.id from graph.node n where n.account = public.instance_account()
    and n.kind = 'repository' and n.retired_at is null and ($2::text is null or n.key = $2)
    and ($1::text is null or exists (select 1 from project_edges p where p.src = n.id))
), pull_requests as (
    select e.src, e.dst, e.rel, n.key from graph.edge e join repositories r on r.id = e.dst
    join graph.node n on n.id = e.src and n.retired_at is null
    where e.rel = 'in_repository' and e.src_kind = 'pull_request' and e.dst_kind = 'repository'
    and e.valid_to is null and e.state = 'confirmed'
), page as (
    select src, dst, rel from pull_requests
    order by row_number() over (partition by dst order by key), key offset $3 limit $4
), edges as (
    select e.src, e.dst, e.rel from project_edges e join repositories r on r.id = e.src
    union all select src, dst, rel from page
    union all
    select e.src, e.dst, e.rel from graph.edge e join page pr on pr.src = e.src
    join graph.node n on n.id = e.dst and n.retired_at is null
    where ((e.rel = 'tracks' and e.dst_kind = 'jira_issue')
        or (e.rel = 'from_replit_task' and e.dst_kind = 'replit_task'))
    and e.valid_to is null and e.state = 'confirmed'
), nodes as (
    select id from repositories union select src from edges union select dst from edges
)
select jsonb_build_object(
    'total', (select count(*) from pull_requests), 'offset', $3::bigint, 'limit', $4::bigint,
    'nodes', coalesce((select jsonb_agg(jsonb_build_object('kind', n.kind, 'key', n.key) order by n.kind, n.key)
        from nodes join graph.node n using (id)), '[]'::jsonb),
    'edges', coalesce((select jsonb_agg(jsonb_build_object(
        'src', s.key, 'src_kind', s.kind, 'dst', d.key, 'dst_kind', d.kind, 'rel', e.rel)
        order by s.kind, s.key, e.rel, d.kind, d.key) from edges e join graph.node s on s.id = e.src
        join graph.node d on d.id = e.dst), '[]'::jsonb)
)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_project_is_optional_but_must_be_a_slug() {
        let seed = Seed::parse(br#"{"repositories":[{"name":"acme/widgets"}]}"#).unwrap();
        assert_eq!(seed.project, None);
        assert_eq!(seed.repositories[0].name, "https://github.com/acme/widgets");
        assert!(Seed::parse(br#"{"project":"Widgets","repositories":[]}"#).is_err());
        assert!(Seed::parse(br#"{"project":"widgets","repositories":[]}"#).is_ok());
    }
}
