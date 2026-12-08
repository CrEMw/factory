//! Execute one journal operation at a time with the PAT of its verified Hub author.

use super::*;
use tracker_pat_outbox::Pending;

impl Tracker {
    pub(super) async fn push_personal_pending(&self, db: &PgPool) -> anyhow::Result<()> {
        let Some(pat) = &self.pat else {
            return Ok(());
        };
        for operation in tracker_pat_outbox::due(db, &self.cfg.hub_projects(), BATCH).await? {
            if operation
                .field
                .strip_prefix("edge:")
                .is_some_and(|rel| !self.cfg.links.contains_key(rel))
            {
                tracker_pat_outbox::complete(db, &operation).await?;
                continue;
            }
            let header = pat.lock().unwrap().user_header(&operation.actor);
            let result = match header {
                Some(header) => self.push_personal(db, &operation, &header).await,
                None => Err(anyhow::anyhow!("no Jira PAT for the Hub author")),
            };
            match result {
                Ok(key) => {
                    tracker_pat_outbox::complete(db, &operation).await?;
                    self.inbox.lock().unwrap().entry(key).or_default();
                }
                Err(error) => {
                    let backoff = (5_i64 << operation.attempts.clamp(0, 7)).min(MAX_BACKOFF_SECS);
                    let wait = error
                        .downcast_ref::<RateLimited>()
                        .map_or(backoff, |limit| limit.0.max(backoff));
                    tracing::warn!(change_id = operation.change_id, %error, "personal Jira push waiting for retry");
                    tracker_pat_outbox::retry(db, &operation, wait, &error.to_string()).await?;
                }
            }
        }
        Ok(())
    }

    async fn push_personal(
        &self,
        db: &PgPool,
        operation: &Pending,
        header: &HeaderValue,
    ) -> anyhow::Result<String> {
        let project = self
            .cfg
            .by_hub(&operation.project)
            .context("Hub project is no longer mapped")?;
        let mut key = operation.legacy_id.clone();
        if key.is_none() && operation.field == "created" {
            let label = self.label(&operation.code);
            let draft = NewJiraIssue {
                summary: operation.value["summary"]
                    .as_str()
                    .context("missing queued Jira title")?,
                body: operation.value["body"].as_str().unwrap_or_default(),
                label: &label,
            };
            key = self
                .adopt_or_create(db, operation.ticket_seq, project, draft, Some(header))
                .await?;
        }
        let key = key
            .filter(|k| valid_issue_key(k))
            .context("ticket has no Jira key yet")?;
        ensure!(
            operation
                .jira_cloud_id
                .as_deref()
                .is_none_or(|id| id == self.cfg.cloud_id),
            "ticket is linked to a different Jira site"
        );
        let identity = operation.jira_issue_id.as_deref().unwrap_or(&key);
        let issue = self.read_personal_issue(identity, header).await?;
        let canonical = snapshot_key(project, &issue)?;
        let path = format!("/rest/api/3/issue/{identity}");
        let fields = &issue["fields"];
        match operation.field.as_str() {
            "created" | "status" => {
                let value = if operation.field == "created" {
                    &operation.value["status"]
                } else {
                    &operation.value
                };
                let status = value.as_str().context("missing queued Jira status")?;
                let target = self
                    .cfg
                    .status
                    .get(status)
                    .context("queued status is no longer mapped")?;
                let cancelled = status == "cancelled";
                let has_label = fields["labels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|label| label.as_str() == Some(CANCELLED_LABEL));
                if cancelled != has_label {
                    let op = if cancelled { "add" } else { "remove" };
                    self.personal_write(
                        Method::PUT,
                        &path,
                        Some(json!({"update": {"labels": [{(op): CANCELLED_LABEL}]}})),
                        header,
                    )
                    .await?;
                }
                if !fields["status"]["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(target))
                {
                    self.transition(identity, target, Some(header)).await?;
                }
            }
            "summary" => {
                let summary = operation
                    .value
                    .as_str()
                    .context("missing queued Jira title")?;
                if fields["summary"].as_str() != Some(summary) {
                    self.personal_write(
                        Method::PUT,
                        &path,
                        Some(json!({"fields": {"summary": summary}})),
                        header,
                    )
                    .await?;
                }
            }
            field if field.starts_with("edge:") => {
                self.personal_link(db, canonical, fields, &operation.value, header)
                    .await?;
            }
            _ => bail!("unsupported Jira change in the personal write queue"),
        }
        Ok(canonical.to_owned())
    }

    async fn read_personal_issue(
        &self,
        identity: &str,
        header: &HeaderValue,
    ) -> anyhow::Result<Value> {
        self.send_as(
            Method::GET,
            &format!(
                "/rest/api/3/issue/{identity}?fields=summary,status,labels,project,issuelinks"
            ),
            None,
            false,
            Some(header),
        )
        .await?
        .context("linked Jira issue is unavailable to the author")
    }

    async fn personal_write(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        header: &HeaderValue,
    ) -> anyhow::Result<()> {
        self.send_as(method, path, body, true, Some(header))
            .await?
            .context("Jira write target is unavailable to the author")?;
        Ok(())
    }

    async fn personal_link(
        &self,
        db: &PgPool,
        source: &str,
        fields: &Value,
        value: &Value,
        header: &HeaderValue,
    ) -> anyhow::Result<()> {
        let rel = value["rel"]
            .as_str()
            .context("missing queued Jira relation")?;
        let ty = self
            .cfg
            .links
            .get(rel)
            .context("outgoing Jira relation is no longer mapped")?;
        let target_seq = value["target_seq"]
            .as_i64()
            .context("missing linked Hub ticket")?;
        let active = value["active"]
            .as_bool()
            .context("missing queued Jira edge state")?;
        let (project, target, cloud, id): (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            "select project, legacy_id, jira_cloud_id, jira_issue_id from tickets where seq = $1",
        ).bind(target_seq).fetch_optional(db).await?.context("linked Hub ticket is unavailable")?;
        let mapped = self
            .cfg
            .by_hub(&project)
            .context("linked Hub project is not mapped")?;
        ensure!(
            cloud
                .as_deref()
                .is_none_or(|cloud| cloud == self.cfg.cloud_id),
            "linked ticket belongs to a different Jira site"
        );
        let target = target
            .filter(|k| valid_issue_key(k))
            .context("linked ticket has no Jira key yet")?;
        let issue = self
            .read_personal_issue(id.as_deref().unwrap_or(&target), header)
            .await?;
        let canonical_target = snapshot_key(mapped, &issue)?;
        let links = fields["issuelinks"]
            .as_array()
            .context("Jira issue does not expose its links")?;
        let existing = links.iter().find(|link| {
            link["type"]["name"].as_str() == Some(ty)
                && link["outwardIssue"]["key"].as_str() == Some(canonical_target)
        });
        match (active, existing) {
            (true, None) => self.personal_write(Method::POST, "/rest/api/3/issueLink",
                Some(json!({"type": {"name": ty}, "inwardIssue": {"key": source}, "outwardIssue": {"key": canonical_target}})), header).await?,
            (false, Some(link)) => {
                let id = jira_issue_id(&link["id"]).context("invalid existing Jira link ID")?;
                self.personal_write(Method::DELETE, &format!("/rest/api/3/issueLink/{id}"), None, header).await?;
            }
            _ => {}
        }
        Ok(())
    }
}
