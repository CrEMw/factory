//! Project-owned calendars and shared pools for the existing Critical Chain planner.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, ensure};
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, types::Json};

use crate::{
    ccpm::model::{ResourceConstraints, ResourcePool, ResourceWindow, half_day_of},
    migrations, people, tx, valid_project,
};

type ProjectCalendar = (
    Option<NaiveDate>,
    Json<BTreeMap<String, Vec<ResourceWindow>>>,
);
type TicketRequirements = (i64, Json<BTreeMap<String, Option<u32>>>);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProjectSchedule {
    project: String,
    anchor: Option<NaiveDate>,
    #[serde(default)]
    pools: BTreeMap<String, ResourcePool>,
    #[serde(default)]
    people: BTreeMap<String, Vec<ResourceWindow>>,
}

pub(crate) async fn seed(db: &PgPool, text: Option<&str>) -> anyhow::Result<()> {
    let Some(text) = text else { return Ok(()) };
    ensure!(
        migrations::uses_baseline(),
        "project schedules require the baseline"
    );
    let mut projects: Vec<ProjectSchedule> =
        serde_json::from_str(text).context("parse project-schedule.json")?;
    let mut keys = BTreeSet::new();
    ensure!(projects.len() <= 500, "too many project schedules");
    for config in &mut projects {
        ensure!(
            valid_project(&config.project) && keys.insert(config.project.clone()),
            "invalid or duplicate project schedule"
        );
        ensure!(
            config
                .anchor
                .is_none_or(|d| (2000..=2100).contains(&d.year())),
            "invalid project schedule anchor"
        );
        ensure!(
            config.pools.len() <= 100 && config.people.len() <= 500,
            "too many project resources"
        );
        for (pool, resource) in &mut config.pools {
            ensure!(
                valid_project(pool) && (1..=999).contains(&resource.capacity),
                "invalid resource pool or capacity"
            );
            check_windows(&mut resource.unavailable)?;
        }
        for (person, windows) in &mut config.people {
            ensure!(
                people::valid_handle(person),
                "invalid resource calendar handle"
            );
            check_windows(windows)?;
        }
    }
    let mut transaction = db.begin().await.context("begin project schedule seed")?;
    tx::set_actor(&mut transaction, &tx::Actor::seed("project-schedule")).await?;
    sqlx::query("select plan.replace_project_schedules($1)")
        .bind(Json(projects))
        .execute(&mut *transaction)
        .await
        .context("replace project schedules")?;
    transaction
        .commit()
        .await
        .context("commit project schedules")
}

fn check_windows(windows: &mut [ResourceWindow]) -> anyhow::Result<()> {
    let min = half_day_of(NaiveDate::from_ymd_opt(2000, 1, 1).unwrap());
    let max = half_day_of(NaiveDate::from_ymd_opt(2101, 1, 1).unwrap());
    ensure!(windows.len() <= 100, "too many resource calendar intervals");
    windows.sort_by_key(|w| (w.start, w.end));
    ensure!(
        windows
            .iter()
            .all(|w| min <= w.start && w.start < w.end && w.end <= max),
        "invalid resource calendar interval"
    );
    ensure!(
        windows.windows(2).all(|pair| pair[0].end <= pair[1].start),
        "overlapping resource calendar intervals"
    );
    Ok(())
}

pub(crate) async fn load(
    conn: &mut PgConnection,
    root: i64,
    seqs: &[i64],
) -> anyhow::Result<Option<ResourceConstraints>> {
    if !migrations::uses_baseline() {
        return Ok(None);
    }
    let project: Option<ProjectCalendar> = sqlx::query_as(
        "select p.anchor,p.people from plan.project_schedule p join tickets t on t.project=p.project \
         where p.account=public.instance_account() and t.seq=$1",
    ).bind(root).fetch_optional(&mut *conn).await.context("load project schedule calendar")?;
    let rows: Vec<TicketRequirements> = sqlx::query_as(
        "select t.seq,d from tickets t cross join lateral plan.schedule_requirements(public.instance_account(),t.seq) d \
         where t.seq=any($1) and d <> '{}'::jsonb",
    ).bind(seqs).fetch_all(&mut *conn).await.context("load scope resource demands")?;
    if project.is_none() && rows.is_empty() {
        return Ok(None);
    }
    let anchor = project
        .as_ref()
        .and_then(|(anchor, _)| anchor.map(half_day_of));
    let people = project.map(|(_, people)| people.0).unwrap_or_default();
    let demands: BTreeMap<_, BTreeMap<_, _>> = rows
        .into_iter()
        .map(|(seq, requirements)| {
            (
                seq,
                requirements
                    .0
                    .into_iter()
                    .map(|(key, units)| (key, units.unwrap_or(0)))
                    .collect(),
            )
        })
        .collect();
    let keys: Vec<_> = demands
        .values()
        .flat_map(|r| r.keys().map(String::as_str))
        .collect();
    let pools: Vec<(String, Json<ResourcePool>)> = sqlx::query_as(
        "select key,properties from graph.node where account=public.instance_account() and kind='plan_resource' \
         and retired_at is null and properties->'active'='true'::jsonb and key=any($1)",
    ).bind(&keys).fetch_all(conn).await.context("load scope resource pools")?;
    Ok(Some(ResourceConstraints {
        anchor,
        people,
        demands,
        pools: pools.into_iter().map(|(key, data)| (key, data.0)).collect(),
    }))
}
