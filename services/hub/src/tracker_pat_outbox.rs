use anyhow::{Context, Result};
use serde_json::Value;
use sqlx::PgPool;

#[derive(sqlx::FromRow)]
pub(crate) struct Pending {
    pub change_id: i64,
    pub ticket_seq: i64,
    pub project: String,
    pub code: String,
    pub legacy_id: Option<String>,
    pub jira_cloud_id: Option<String>,
    pub jira_issue_id: Option<String>,
    pub actor: String,
    pub field: String,
    pub value: Value,
    pub attempts: i32,
}

pub(crate) async fn set_projects(db: &PgPool, projects: &[String]) -> Result<()> {
    if projects.is_empty()
        && !sqlx::query_scalar::<_, bool>(
            "select to_regclass('sync.jira_pat_projects') is not null",
        )
        .fetch_one(db)
        .await
        .context("check Jira PAT outbox schema")?
    {
        return Ok(());
    }
    let mut tx = db.begin().await.context("begin Jira PAT project setup")?;
    sqlx::query(
        "delete from sync.jira_pat_projects where account = public.instance_account() \
          and not (hub_project = any($1))",
    )
    .bind(projects)
    .execute(&mut *tx)
    .await
    .context("disable unconfigured Jira PAT projects")?;
    sqlx::query(
        "insert into sync.jira_pat_projects (account, hub_project) \
         select public.instance_account(), unnest($1::text[]) on conflict do nothing",
    )
    .bind(projects)
    .execute(&mut *tx)
    .await
    .context("enable configured Jira PAT projects")?;
    tx.commit().await.context("commit Jira PAT project setup")
}

pub(crate) async fn due(db: &PgPool, projects: &[String], limit: i64) -> Result<Vec<Pending>> {
    // Keep retries ordered for each ticket without blocking work on other tickets.
    sqlx::query_as(
        "select p.change_id, p.ticket_seq, t.project, t.code, t.legacy_id, t.jira_cloud_id, t.jira_issue_id, \
                j.actor, j.field, p.value, p.attempts \
         from sync.jira_pat_pending p \
         join sync.jira_pat_projects enabled on enabled.account = p.account and enabled.hub_project = p.hub_project \
         join public.tickets t on t.seq = p.ticket_seq and t.project = p.hub_project \
         join public.ticket_change j on j.id = p.change_id and j.account = p.account and j.ticket_seq = p.ticket_seq \
         where p.account = public.instance_account() and p.hub_project = any($1) and p.next_try <= now() \
           and not exists (select 1 from sync.jira_pat_pending earlier \
             where earlier.account = p.account and earlier.ticket_seq = p.ticket_seq \
               and earlier.hub_project = p.hub_project and earlier.change_id < p.change_id) \
         order by p.next_try, p.change_id limit $2",
    )
    .bind(projects)
    .bind(limit)
    .fetch_all(db)
    .await
    .context("select due Jira PAT changes")
}

pub(crate) async fn complete(db: &PgPool, pending: &Pending) -> Result<()> {
    sqlx::query(
        "delete from sync.jira_pat_pending \
         where account = public.instance_account() and change_id = $1 and ticket_seq = $2",
    )
    .bind(pending.change_id)
    .bind(pending.ticket_seq)
    .execute(db)
    .await
    .context("acknowledge Jira PAT change")?;
    Ok(())
}

pub(crate) async fn retry(db: &PgPool, pending: &Pending, seconds: i64, error: &str) -> Result<()> {
    sqlx::query(
        "update sync.jira_pat_pending set attempts = attempts + 1, last_error = left($3, 500), \
                next_try = now() + make_interval(secs => $4::double precision) \
         where account = public.instance_account() and change_id = $1 and ticket_seq = $2",
    )
    .bind(pending.change_id)
    .bind(pending.ticket_seq)
    .bind(error)
    .bind(seconds as f64)
    .execute(db)
    .await
    .context("schedule Jira PAT change retry")?;
    Ok(())
}
