use std::{future::Future, pin::Pin, sync::LazyLock, time::Duration};

use anyhow::{Context as _, ensure};
use opentelemetry::{KeyValue, global, metrics::Counter};
use restate_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use tracing::Instrument;

const KEY: &str = "default";
const STATE: &str = "schedule";

static ATTEMPTS: LazyLock<Counter<u64>> = LazyLock::new(|| {
    global::meter("hub")
        .u64_counter("hub.jira.sprint_sync.attempts")
        .build()
});

type Reconcile =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

struct JiraSprintSync {
    interval: Duration,
    reconcile: Reconcile,
}

#[derive(Default, Deserialize, Serialize)]
struct Schedule {
    generation: u64,
    active: bool,
}

#[object]
impl JiraSprintSync {
    #[handler]
    async fn start(&self, context: ObjectContext<'_>) -> Result<(), TerminalError> {
        require_singleton(&context)?;
        let mut schedule = load_schedule(&context).await?;
        if schedule.active {
            return Ok(());
        }
        schedule.generation = schedule
            .generation
            .checked_add(1)
            .ok_or_else(|| TerminalError::new("Jira sprint schedule generation exhausted"))?;
        schedule.active = true;
        context
            .object_client::<JiraSprintSyncClient>(KEY)
            .tick(schedule.generation)
            .send();
        context.set(STATE, Json::from(schedule));
        Ok(())
    }

    #[handler]
    async fn stop(&self, context: ObjectContext<'_>) -> Result<(), TerminalError> {
        require_singleton(&context)?;
        let mut schedule = load_schedule(&context).await?;
        schedule.active = false;
        context.set(STATE, Json::from(schedule));
        Ok(())
    }

    #[handler(ingress_private)]
    async fn tick(&self, context: ObjectContext<'_>, generation: u64) -> Result<(), TerminalError> {
        require_singleton(&context)?;
        let schedule = load_schedule(&context).await?;
        if !schedule.active || schedule.generation != generation {
            return Ok(());
        }

        let result = context
            .run(|| async {
                let result = (self.reconcile)()
                    .instrument(tracing::info_span!("jira.sprint_sync.reconcile"))
                    .await;
                let outcome = if result.is_ok() {
                    "succeeded"
                } else {
                    "failed"
                };
                ATTEMPTS.add(1, &[KeyValue::new("outcome", outcome)]);
                tracing::info!(outcome, "Jira sprint reconciliation attempt");
                result.map_err(|_| anyhow::anyhow!("Jira sprint reconciliation failed").into())
            })
            .name("reconcile-jira-sprints")
            .retry_policy(RunRetryPolicy::default().max_attempts(3))
            .await;

        // A failed poll does not end the schedule or change the prior snapshot.
        context
            .object_client::<JiraSprintSyncClient>(KEY)
            .tick(generation)
            .send_after(self.interval);
        result
    }
}

fn require_singleton(context: &ObjectContext<'_>) -> Result<(), TerminalError> {
    if context.key() != KEY {
        return Err(TerminalError::new_with_code(
            400,
            "Invalid Jira sprint sync key",
        ));
    }
    Ok(())
}

async fn load_schedule(context: &ObjectContext<'_>) -> Result<Schedule, TerminalError> {
    Ok(context
        .get::<Json<Schedule>>(STATE)
        .await?
        .map(Json::into_inner)
        .unwrap_or_default())
}

pub(crate) fn server<F, Fut>(
    signing_keys: &[String],
    interval: Duration,
    reconcile: F,
) -> anyhow::Result<HttpServer>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    ensure!(
        interval.as_millis() > 0,
        "Jira sprint sync interval must be positive"
    );
    ensure!(
        !signing_keys.is_empty(),
        "Jira sprint sync requires a Restate identity key"
    );
    let mut endpoint = Endpoint::builder();
    for key in signing_keys {
        endpoint = endpoint
            .identity_key(key)
            .context("invalid Jira sprint sync Restate identity key")?;
    }
    Ok(HttpServer::new(
        endpoint
            .bind(JiraSprintSync {
                interval,
                reconcile: Box::new(move || Box::pin(reconcile())),
            })
            .build(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_requires_identity_and_an_interval() {
        let callback = || async { Ok(()) };
        let duration = Duration::from_secs(10);
        let valid_key = "publickeyv1_w7YHemBctH5Ck2nQRQ47iBBqhNHy4FV7t2Usbye2A6f".into();
        assert!(server(&[], duration, callback).is_err());
        assert!(server(&["invalid".into()], duration, callback).is_err());
        assert!(server(&[valid_key], Duration::ZERO, callback).is_err());
    }
}
