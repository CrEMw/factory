//! Last complete Jira graph snapshots, preserved independently of the hub scheduling graph.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::tracker::valid_issue_key;

pub(crate) async fn replace(
    db: &PgPool,
    cloud_id: &str,
    hub_project: &str,
    jira_project: &str,
    issues: &[Value],
) -> Result<()> {
    let graph = snapshot(jira_project, issues)?;
    sqlx::query(
        "insert into sync.jira_project_graph (hub_project, cloud_id, jira_project, graph) values ($1, $2, $3, $4) \
         on conflict (hub_project) do update set cloud_id = excluded.cloud_id, jira_project = excluded.jira_project, \
         graph = excluded.graph, synced_at = now()",
    )
    .bind(hub_project)
    .bind(cloud_id)
    .bind(jira_project)
    .bind(graph)
    .execute(db)
    .await
    .context("replace Jira project graph snapshot")?;
    Ok(())
}

pub(crate) async fn get(db: &PgPool, hub_project: Option<&str>) -> Result<Vec<Value>> {
    #[cfg(chain)]
    if !sqlx::query_scalar::<_, bool>("select to_regclass('sync.jira_project_graph') is not null")
        .fetch_one(db)
        .await
        .context("look for Jira project graph snapshots")?
    {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        "select graph || jsonb_build_object('cloud_id', cloud_id, 'hub_project', hub_project, \
         'jira_project', jira_project, 'synced_at', synced_at) \
         from sync.jira_project_graph where $1::text is null or hub_project = $1 order by hub_project",
    )
    .bind(hub_project)
    .fetch_all(db)
    .await
    .context("read Jira project graph snapshots")
}

#[derive(Default)]
struct IssueKeys {
    by_id: BTreeMap<String, String>,
    by_key: BTreeMap<String, String>,
}

impl IssueKeys {
    fn remember(&mut self, issue: &Value) -> Result<String> {
        let id = jira_id(&issue["id"]).context("Jira issue id")?;
        if let Some(value) = issue.get("key").filter(|value| !value.is_null()) {
            let key = value
                .as_str()
                .filter(|key| valid_issue_key(key))
                .context("invalid Jira issue key")?;
            ensure!(
                self.by_id.get(&id).is_none_or(|previous| previous == key),
                "conflicting Jira keys for issue id {id}"
            );
            ensure!(
                self.by_key.get(key).is_none_or(|previous| previous == &id),
                "conflicting Jira issue ids for {key}"
            );
            self.by_id.insert(id.clone(), key.to_owned());
            self.by_key.insert(key.to_owned(), id.clone());
        }
        Ok(id)
    }

    fn endpoint(&self, id: &str) -> Value {
        json!({"id": id, "key": self.by_id.get(id)})
    }
}

#[derive(PartialEq)]
struct Link {
    type_id: String,
    source: String,
    target: String,
}

fn jira_id(value: &Value) -> Result<String> {
    let id = value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|number| number.to_string()))
        .context("missing Jira numeric id")?;
    ensure!(
        !id.is_empty() && !id.starts_with('0') && id.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid Jira numeric id"
    );
    Ok(id)
}

fn link_type_label<'a>(kind: &'a Value, field: &str) -> Result<&'a str> {
    kind[field]
        .as_str()
        .with_context(|| format!("missing Jira link type {field}"))
}

fn snapshot(jira_project: &str, issues: &[Value]) -> Result<Value> {
    let mut keys = IssueKeys::default();
    let mut issue_ids = BTreeSet::new();
    let mut types = BTreeMap::new();
    let mut links: BTreeMap<String, (Link, BTreeSet<String>)> = BTreeMap::new();
    let mut parents = BTreeMap::new();
    for issue in issues {
        let key = issue["key"]
            .as_str()
            .context("missing Jira snapshot issue key")?;
        ensure!(
            key.split_once('-')
                .is_some_and(|(project, _)| project == jira_project),
            "unexpected Jira issue project in snapshot"
        );
        let id = keys.remember(issue)?;
        ensure!(
            issue_ids.insert(id.clone()),
            "duplicate Jira snapshot issue {key}"
        );
        let fields = &issue["fields"];
        let issue_links = fields["issuelinks"]
            .as_array()
            .with_context(|| format!("missing Jira issuelinks array on {key}"))?;
        if !fields["parent"].is_null() {
            parents.insert(id.clone(), keys.remember(&fields["parent"])?);
        }
        for raw in issue_links {
            let link_id = jira_id(&raw["id"]).context("Jira link id")?;
            // Jira labels the other endpoint by the direction seen from this issue.
            let (source, target) = match (&raw["inwardIssue"], &raw["outwardIssue"]) {
                (Value::Null, outward) if !outward.is_null() => {
                    (id.clone(), keys.remember(outward)?)
                }
                (inward, Value::Null) if !inward.is_null() => (keys.remember(inward)?, id.clone()),
                _ => bail!("Jira link {link_id} must have exactly one direction in an issue"),
            };
            let kind = &raw["type"];
            let type_id = jira_id(&kind["id"]).context("Jira link type id")?;
            let definition = json!({
                "id": type_id,
                "name": link_type_label(kind, "name")?,
                "inward": link_type_label(kind, "inward")?,
                "outward": link_type_label(kind, "outward")?,
            });
            ensure!(
                types
                    .entry(type_id.clone())
                    .or_insert_with(|| definition.clone())
                    == &definition,
                "conflicting definitions for Jira link type {type_id}"
            );
            let link = Link {
                type_id,
                source,
                target,
            };
            if let Some((previous, observations)) = links.get_mut(&link_id) {
                ensure!(
                    previous == &link && observations.insert(id.clone()),
                    "conflicting observations of Jira link {link_id}"
                );
            } else {
                links.insert(link_id, (link, BTreeSet::from([id.clone()])));
            }
        }
    }
    let issues: Vec<_> = issue_ids.iter().map(|id| keys.endpoint(id)).collect();
    let links = links
        .into_iter()
        .map(|(id, (link, observations))| {
            // An edge added or removed between pages can appear on only one of its visible endpoints.
            if link.source != link.target
                && issue_ids.contains(&link.source)
                && issue_ids.contains(&link.target)
            {
                ensure!(
                    observations.len() == 2,
                    "incomplete observation of Jira link {id}"
                );
            }
            Ok(json!({
                "id": id,
                "type": types[&link.type_id],
                "source": keys.endpoint(&link.source),
                "target": keys.endpoint(&link.target),
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let parents: Vec<_> = parents
        .iter()
        .map(|(child, parent)| {
            json!({
                "child": keys.endpoint(child),
                "parent": keys.endpoint(parent),
            })
        })
        .collect();
    Ok(json!({"issues": issues, "links": links, "parents": parents}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn issue(id: &str, key: &str, links: Value) -> Value {
        json!({"id": id, "key": key, "fields": {"issuelinks": links}})
    }

    fn blocks(id: &str, end: &str, endpoint: Value) -> Value {
        let mut link = json!({
            "id": id,
            "type": {"id": "90", "name": "Blocks", "inward": "is blocked by", "outward": "blocks"}
        });
        link[end] = endpoint;
        link
    }

    #[test]
    fn snapshot_keeps_link_ids_directions_cycles_and_external_refs() {
        let a = issue(
            "101",
            "ACME-1",
            json!([
                blocks(
                    "201",
                    "outwardIssue",
                    json!({"id": 102, "fields": {"summary": "ignored"}})
                ),
                blocks("202", "inwardIssue", json!({"id": "102", "key": "ACME-2"})),
                blocks(
                    "203",
                    "inwardIssue",
                    json!({"id": "301", "key": "OTHER-1", "fields": {"summary": "ignored"}})
                ),
                blocks("204", "outwardIssue", json!({"id": "302"}))
            ]),
        );
        let mut b = issue(
            "102",
            "ACME-2",
            json!([
                blocks("201", "inwardIssue", json!({"id": "101", "key": "ACME-1"})),
                blocks("202", "outwardIssue", json!({"id": "101", "key": "ACME-1"}))
            ]),
        );
        b["fields"]["parent"] = json!({"id": "101", "fields": {"summary": "ignored"}});
        let mut c = issue("103", "ACME-3", json!([]));
        c["fields"]["parent"] = Value::Null;
        let actual = snapshot("ACME", &[a, b, c]).unwrap();
        let links = actual["links"].as_array().unwrap();
        assert_eq!(links.len(), 4);
        assert_eq!(links[0]["id"], "201");
        assert_eq!(
            links[0]["type"],
            json!({"id":"90", "name":"Blocks", "inward":"is blocked by", "outward":"blocks"})
        );
        assert_eq!(links[0]["source"], json!({"id":"101", "key":"ACME-1"}));
        assert_eq!(links[0]["target"], json!({"id":"102", "key":"ACME-2"}));
        assert_eq!(links[1]["source"], links[0]["target"]);
        assert_eq!(links[1]["target"], links[0]["source"]);
        assert_eq!(links[2]["source"], json!({"id":"301", "key":"OTHER-1"}));
        assert_eq!(links[2]["target"], links[0]["source"]);
        assert_eq!(links[3]["source"], links[0]["source"]);
        assert_eq!(links[3]["target"], json!({"id":"302", "key":null}));
        assert_eq!(actual["issues"].as_array().unwrap().len(), 3);
        assert_eq!(
            actual["parents"],
            json!([{"child":{"id":"102", "key":"ACME-2"}, "parent":{"id":"101", "key":"ACME-1"}}])
        );
        assert!(!actual.to_string().contains("ignored"));
    }

    #[test]
    fn rejects_one_sided_observation_of_internal_link() {
        let source = issue(
            "101",
            "ACME-1",
            json!([blocks(
                "201",
                "outwardIssue",
                json!({"id":"102", "key":"ACME-2"})
            )]),
        );
        let target = issue("102", "ACME-2", json!([]));
        assert!(snapshot("ACME", &[source, target]).is_err());
    }

    #[test]
    fn rejects_incomplete_and_inconsistent_jira_replies() {
        let complete = issue("101", "ACME-1", json!([]));
        assert!(snapshot("ACME", &[json!({"id":"101", "key":"ACME-1", "fields":{}})]).is_err());
        assert!(snapshot("ACME", &[issue("101", "ACME-1", Value::Null)]).is_err());
        assert!(snapshot("ACME", &[complete.clone(), complete.clone()]).is_err());
        assert!(
            snapshot(
                "ACME",
                &[complete.clone(), issue("102", "ACME-1", json!([]))]
            )
            .is_err()
        );
        assert!(snapshot("ACME", &[complete, issue("102", "OTHER-2", json!([]))]).is_err());

        let a = issue(
            "101",
            "ACME-1",
            json!([blocks(
                "201",
                "outwardIssue",
                json!({"id":"102", "key":"ACME-2"})
            )]),
        );
        let wrong_key = issue("102", "ACME-3", json!([]));
        assert!(snapshot("ACME", &[a.clone(), wrong_key]).is_err());
        let wrong_edge = issue(
            "102",
            "ACME-2",
            json!([blocks("201", "outwardIssue", json!({"id":"101"}))]),
        );
        assert!(snapshot("ACME", &[a, wrong_edge]).is_err());
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn pg_tests_jira_graph_snapshot_preserves_last_good() {
        let db = crate::pg_tests::db().await;
        let has_graph: bool =
            sqlx::query_scalar("select to_regclass('sync.jira_project_graph') is not null")
                .fetch_one(&db)
                .await
                .unwrap();
        if !has_graph {
            assert!(
                get(&db, Some("jira-graph-atomic"))
                    .await
                    .unwrap()
                    .is_empty()
            );
            return;
        }
        let cloud = "00000000-0000-4000-8000-000000000001";
        let project = "jira-graph-atomic";
        let issue = issue(
            "101",
            "ACME-1",
            json!([blocks(
                "201",
                "outwardIssue",
                json!({"id":"201", "key":"OTHER-1"})
            )]),
        );
        replace(&db, cloud, project, "ACME", std::slice::from_ref(&issue))
            .await
            .unwrap();
        let first = get(&db, Some(project)).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["cloud_id"], cloud);
        assert_eq!(first[0]["jira_project"], "ACME");
        assert_eq!(first[0]["links"][0]["id"], "201");
        replace(&db, cloud, project, "ACME", &[issue])
            .await
            .unwrap();
        let last_good = get(&db, Some(project)).await.unwrap();
        assert_eq!(last_good.len(), 1);
        assert_eq!(last_good[0]["links"], first[0]["links"]);
        let partial = json!({"id":"101", "key":"ACME-1", "fields":{}});
        assert!(
            replace(&db, cloud, project, "ACME", &[partial])
                .await
                .is_err()
        );
        assert_eq!(get(&db, Some(project)).await.unwrap(), last_good);
    }
}
