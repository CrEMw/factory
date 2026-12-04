//! Ticket seed `tickets/*.jsonl` from the `HUB_SEED_DIR` directory (seed.rs): tickets of an outside tracker keyed by
//! their external key `legacy_id`. [`seed`] collects the rows of all files in ascending name order and calls
//! `graph.import_tickets` (baseline 1002_import_tickets.sql) at startup with actor `seed:tickets`: a new key creates a
//! ticket (the hub assigns the code), a known key updates only the fields that differ, nothing is deleted. A field a
//! row leaves out keeps its value in the hub, and the seed owns a field a row carries: a hub edit to it is set back on
//! the next start. A link seed (`links/*.jsonl`) may name these tickets by `legacy_id`. So an install that syncs a
//! tracker (`tracker.toml`, tracker.rs) must not seed that tracker's project: the seed would set the synced fields back.
//!
//! A parse error fails the start (the example is checked by the test below). A row the database refuses (a CHECK) is
//! skipped and listed in the report under `errors`, which hub logs as a warning and counts in the metric
//! `hub.seed.tickets.errors`; any other database error fails the start, like the people seed.

use std::collections::BTreeSet;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::Instrument;

use crate::{graph_view::valid_key, telemetry, valid_priority, valid_project, valid_tags};

/// A seed row; field names as in `graph.import_tickets`.
#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SeedTicket {
    pub legacy_id: String,
    pub project: String,
    pub summary: String,
    /// Markdown; should carry the canonical URL of the ticket in the outside tracker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Appended to the body when the body does not contain it yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl SeedTicket {
    /// The same bounds as the CHECKs of `tickets`: the error shows up in a test, not at startup in the cluster.
    fn check(&self) -> Result<(), &'static str> {
        if !valid_key(&self.legacy_id) {
            return Err("legacy_id: 1 to 200 bytes without spaces");
        }
        if !valid_project(&self.project) {
            return Err("project: lowercase latin letters, digits and dashes, up to 40");
        }
        if self.summary.trim().is_empty() {
            return Err("summary is empty");
        }
        if self
            .status
            .as_deref()
            .is_some_and(|s| !matches!(s, "open" | "doing" | "done" | "cancelled"))
        {
            return Err("status: open, doing, done or cancelled");
        }
        if self.priority.as_deref().is_some_and(|p| !valid_priority(p)) {
            return Err("priority: p0, p1, p2 or p3");
        }
        if self.tags.as_deref().is_some_and(|t| !valid_tags(t)) {
            return Err("tags: up to 30, each 1 to 60 bytes");
        }
        Ok(())
    }
}

/// Rows of all ticket files in sequence: lines with `#` and empty lines are skipped; an error names the file and line,
/// a `legacy_id` twice is an error.
pub fn parse_ticket_files(files: &[(String, String)]) -> anyhow::Result<Vec<SeedTicket>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for (name, text) in files {
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let at = || format!("tickets/{name} line {}", i + 1);
            let mut t: SeedTicket = serde_json::from_str(line).with_context(at)?;
            // Trimmed like POST /api/tickets, so a tag " export" matches the component export.
            t.summary = t.summary.trim().to_owned();
            t.body = t.body.map(|b| b.trim().to_owned());
            t.tags = t
                .tags
                .map(|v| v.iter().map(|x| x.trim().to_owned()).collect());
            t.check().map_err(|e| anyhow::anyhow!("{}: {e}", at()))?;
            anyhow::ensure!(
                seen.insert(t.legacy_id.clone()),
                "{}: legacy_id {} twice",
                at(),
                t.legacy_id
            );
            out.push(t);
        }
    }
    Ok(out)
}

/// Import of the ticket seed; the report of `graph.import_tickets`, `None` without files.
pub async fn seed(
    db: &PgPool,
    files: &[(String, String)],
) -> anyhow::Result<Option<serde_json::Value>> {
    if files.is_empty() {
        return Ok(None);
    }
    let tickets = serde_json::to_value(parse_ticket_files(files)?)?;
    let mut tx = db.begin().await.context("begin seed tickets")?;
    let (report,): (serde_json::Value,) = sqlx::query_as("select graph.import_tickets($1::jsonb)")
        .bind(&tickets)
        .fetch_one(&mut *tx)
        .instrument(telemetry::db_span("import tickets"))
        .await
        .context("import tickets")?;
    tx.commit().await.context("commit seed tickets")?;
    let errors = report["errors"].as_array().map_or(0, Vec::len);
    opentelemetry::global::meter("hub")
        .u64_counter("hub.seed.tickets.errors")
        .build()
        .add(errors as u64, &[]);
    if errors > 0 {
        tracing::warn!(report = %report, "seed tickets: some rows skipped");
    } else {
        tracing::info!(report = %report, "seed tickets");
    }
    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_tickets_parse() {
        let seeds = crate::seed::Seeds::read(&crate::seed::example_dir()).unwrap();
        assert!(!parse_ticket_files(&seeds.tickets).unwrap().is_empty());
    }

    #[test]
    fn bad_rows_name_the_line() {
        let file = |text: &str| vec![("a.jsonl".to_owned(), text.to_owned())];
        let row = r#"{"legacy_id": "EXT-1", "project": "widgets", "summary": "s"}"#;
        assert_eq!(
            parse_ticket_files(&file(&format!("# c\n\n{row}\n")))
                .unwrap()
                .len(),
            1
        );
        let t = &parse_ticket_files(&file(
            &row.replace(r#""s""#, r#"" s ", "body": " b\n", "tags": [" export"]"#),
        ))
        .unwrap()[0];
        assert_eq!(
            (t.summary.as_str(), t.body.as_deref(), t.tags.as_deref()),
            ("s", Some("b"), Some(&["export".to_owned()][..]))
        );
        for (text, want) in [
            (format!("{row}\n{row}"), "line 2: legacy_id EXT-1 twice"),
            (row.replace("EXT-1", "EXT 1"), "line 1: legacy_id"),
            (row.replace("widgets", "Widgets"), "line 1: project"),
            (
                row.replace(r#""s""#, r#""s", "status": "closed""#),
                "line 1: status",
            ),
            (row.replace(r#""s""#, r#""s", "assignee": "bob""#), "line 1"),
        ] {
            let e = format!("{:#}", parse_ticket_files(&file(&text)).unwrap_err());
            assert!(e.contains(want), "{e}");
        }
    }
}
