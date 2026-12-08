# Configuration

Reference of the environment variables of `hub` (Rust service) and `hub-web` (SvelteKit), and of the Helm values of
the chart in `deploy/chart`. Sources: `services/hub/src/config.rs` and the other `services/hub/src/*.rs` that read
env, `hub-web/src/lib/server`, `deploy/overlay/values.yaml` (the neutral chart defaults) and
`deploy/overlay/templates`.

An empty value counts as unset everywhere below unless noted.

## hub

### Installation settings

Read by both `hub migrate` and the `hub` service (`services/hub/src/config.rs`). An invalid value fails the command
before the first database query. `hub migrate` writes them into the `public.instance` row; the service checks env
against that row at startup.

| Variable | Default | Meaning |
|---|---|---|
| `HUB_ACCOUNT` | none, required | Account name, `^[a-z][a-z0-9-]{0,39}$`. Written to the database once; the service refuses to start if env and database disagree. |
| `HUB_TIMEZONE` | none, required | IANA time zone name such as `UTC`. Postgres must know it (`pg_timezone_names`). A zone different from the database logs a warning; the next `hub migrate` updates it. |
| `HUB_MAILBOX_PENDING_LIMIT` | `20` | Pending agent mailbox keys per owner, a positive integer. |
| `HUB_MAILBOX_PENDING_TTL` | unset: no limit | Lifetime of a pending mailbox key, a Postgres interval such as `7 days`. |
| `HUB_DOCUMENT_ROOTS` | `docs/superpowers` | Document roots in repositories, comma separated relative paths (no leading or trailing `/`, no `.` or `..`). Stored in `public.instance`; the document sync path check does not read it yet and accepts only `docs/superpowers/(intents\|specs\|plans)/...`. |
| `HUB_DOCUMENT_LINK_LABELS` | `{"describes":["Ticket","Tickets"],"closes":["Closes"],"and":["and"]}` | Words that introduce ticket links in documents. JSON object with exactly the keys `describes`, `closes` and `and`; each a list of 1 to 20 labels of 1 to 40 characters, without backquotes, control characters or spaces at the ends. |

### Service and migrations

| Variable | Default | Read by | Meaning |
|---|---|---|---|
| `HUBDB_URI` | none, required for the service | `hub`, `hub migrate` | Postgres connection URI. In the chart: the `uri` key of the secret `hub-db-hub` (role `hub`). |
| `HUBDB_MIGRATE_URI` | falls back to `HUBDB_URI` | `hub migrate` | Connection URI of the migration owner. In the chart: the `uri` key of the CNPG secret `hub-db-app`. |
| `PORT` | none, required | `hub` | HTTP port. The chart sets `8000` (`config.hub.PORT`). |
| `HUB_MIGRATIONS` | `chain` where the build has the chain, else `baseline` | `hub`, `hub migrate` | `chain` or `baseline`, see [migrations.md](migrations.md). Any other value is refused; `chain` too in a build without the chain. |
| `HUB_ADOPT_CHECKSUMS` | none | `hub migrate --adopt` | Expected journal of the migration chain, one `<version> <sha384 hex>` per line, see [migrations.md](migrations.md). |
| `HUB_CALLERS_DIR` | unset | `hub` | Directory of caller secrets: one file per caller, the file name is the caller name, the content its secret. Reread every 30 seconds. The chart mounts it at `/var/run/secrets/hub-callers`. |
| `HUB_CALLERS_REQUIRED` | `false` | `hub` | `true` or `1`: refuse to start without caller secrets. Without secrets and without this flag, `/api` is open to anyone who reaches the port (local runs only). The chart sets `true`. |
| `HUB_SEED_DIR` | unset | `hub` | Directory with seed files (`people.toml`, `components.toml`, `scopes.toml`, `repositories.toml`, `tracker.toml`, `delivery.json`, `tickets/*.jsonl`, `links/*.jsonl`), see `examples/seed` and [Tracker sync](#tracker-sync). |
| `HUB_SEED_REQUIRED` | `false` | `hub` | `true` or `1`: fail the start when the seed directory is missing or empty. |
| `HUB_DEFAULT_DOCS_REPO` | unset | `hub` | `owner/name` used by `GET /api/documents/<path>` without `?repo=`. Unset: such a request answers 400 `repo_required`. A bad shape fails the start. |

### Scheduled meeting import

Enable `meetingSync` to run a federated workload on its declared schedule. Set `image` to a signed `factory-tools`
digest, `clientId` to the workload identity application ID and `manifestConfigMap` to the installation's ConfigMap
containing `meetings.json`. Add the dedicated `hub-meetings` caller to `hub.callers` and bind its secret in
`secrets.remoteKeys.callers`. The caller only serves the meeting API and its project ticket catalog.

The manifest declares `ticket_project`, `data_zone` (`eu`), `embedding_endpoint`, `embedding_model`, optional
`embedding_dimensions` and `lookback_days`, and an explicit `series` array. Each series sets `key`, `title`,
`organizer_id`, `online_meeting_id`, `calendar_series_id`, optional `calendar_user_id`, and `readers` (immutable signed-in account IDs).
The identity needs access to those calendar instances, online meeting transcripts and the declared embedding deployment.
The schedule does not create recordings. Access to the meeting, transcript and evidence in the browser or MCP uses the
same series reader list. A new transcript capture or changed source version is reconciled on the next run. Unavailable
source artifacts do not erase captions already imported. Source text and derived properties are untrusted data.
Run one manifest per installation. Removing a series or setting its readers to an empty list revokes access on the
next run before any provider requests, while retaining the stored captures.

### Tracker sync

Two-way sync of hub tickets with the issues of an outside tracker; Jira Cloud is the only kind so far. It is off unless
the seed directory has `tracker.toml` (in the chart: `hub.seed.files`); without the file no worker runs and the routes
answer 404, so other installs are unaffected. Code: `services/hub/src/tracker.rs`, the outbox in
`services/hub/baseline/1003_tracker_sync.sql`.

```toml
kind = "jira"
# dry_run inspects Jira and Hub without sending updates. live enables updates.
mode = "dry_run"
# Read the entire Jira project and its links on scheduled ticks. The default keeps the incremental tracker.
full_reconciliation = true
# The Jira Cloud site id: the API base https://api.atlassian.com/ex/jira/<cloud_id> and the site of the invocation token.
cloud_id = "00000000-0000-4000-8000-000000000001"
# The Forge app id: the audience of the invocation token.
app_id = "ari:cloud:ecosystem::app/00000000-0000-4000-8000-0000000000aa"

# A hub project and its Jira project; a hub ticket of the project without legacy_id becomes an issue of issue_type.
[[project]]
hub = "widgets"
jira = "WID"
issue_type = "Task"

# Hub status to Jira status (all four). The hub moves an issue by the transition whose target status has this name.
# Two hub statuses on one Jira status: cancelled is told apart by the label hub-cancelled.
[status]
open = "To Do"
doing = "In Progress"
done = "Done"
cancelled = "Done"

# Hub relation to Jira link type; other relations stay in the hub.
[links]
blocks = "Blocks"
duplicates = "Duplicate"
```

**Hub to Jira.** Every journal row of a ticket (field edits, creation, links as `edge:<rel>`) marks it in `sync.dirty`,
except rows of the seed and of the sync itself (`service:tracker`, `service:jira`), the loop guard; marks coalesce per
ticket. Every 2 s up to 20 due tickets of the mapped projects are pushed: summary and status when the marks name them,
mapped links when a link changed (only previously closed Hub edges are candidates for removal in Jira),
the label `hub-ref-<account>-<code>`, the label `hub-cancelled`
with status cancelled, and the issue property `factory-hub` = `{install, hub_code, change_id, actor, actor_kind, owner,
claim}` from the last journal row. A ticket without `legacy_id` gets an issue: an issue with its hub-ref label is
adopted first, else one is created (summary, body as description, labels); the key is written to `legacy_id` as
`service:tracker`. At start the incremental tracker marks every ticket in a mapped project once to add its label
and property. Full reconciliation queues unlinked Hub tickets and pairs already-linked tickets during the scan.
For a project the worker has never handled, it clears the old pending field names before pushing. Failures back off from 5 s to 10 min, a 429 waits for
`Retry-After`; the row keeps `last_error`. A push Jira will never take (a 400, no transition to the target status, an
issue gone or hidden from the app) closes the row with `last_error` starting `rejected:` and counts in the metric
`hub.tracker.push.rejected`. After a push the worker reads the issue once more, which picks up a Jira edit skipped while
the push was pending. Rows of unmapped projects stay pending and are never read. The tracker needs the baseline
migrations (`sync.dirty`, 1003): hub refuses to start with `tracker.toml` on `HUB_MIGRATIONS=chain`. The caller names
`tracker` and `jira` are reserved: their writes would carry the sync's own actor kinds.
An incremental dry run leaves its rows pending and looks again every hour. Full reconciliation in dry-run mode
skips the outbox. Starting in `mode = "live"` processes outstanding rows for the mapped projects.

**Jira to hub.** A Forge app built with Forge Remote calls hub-web `POST /api/jira/forge/events` (issue created,
updated, deleted) and `POST /api/jira/forge/tick` (scheduled); hub-web passes the body and the two Forge headers to hub
(`/api/jira/events`, `/api/jira/tick`) without a session. hub verifies the Forge Invocation Token against
`https://forge.cdn.prod.atlassian-dev.net/.well-known/jwks.json` (RS256, issuer `forge/invocation-token`, audience and
`app.id` = `app_id`, not expired, cloud id = `cloud_id`) and answers 401 otherwise. The app system token in
`x-forge-oauth-system` is the only Jira credential: hub keeps it in memory, never in a secret, so after a restart
pushes wait for the next Forge call (at most one tick). An event only queues the issue key; the worker reads the issue
and writes summary and status as `service:jira` when `fields.updated` is newer than `imported_updated_at` and the
ticket has no pending push (the hub wins). Only keys of the mapped Jira projects are read, and only tickets of the
mapped hub project are written. A created issue in a mapped project becomes a hub ticket with `legacy_id`, unless it
carries a hub-ref label of this install (the hub's own issue, adopted by the next push); an update of an issue the hub
does not know is ignored; a deletion event cancels its ticket (a 404 alone does not: Jira answers it for an issue the
app cannot see, too). A tick re-reads the issues
of the mapped projects updated since the newest `imported_updated_at` minus 10 minutes, which covers lost events.
The incremental tracker does not read links made in Jira.

With `full_reconciliation = true`, each scheduled tick enumerates all visible issues of each mapped Jira project.
The worker imports historical issues and keeps the Jira issue ID alongside the current key. The first scan pairs
seeded tickets by key. If Jira resolves an old seeded key to a current issue in the same project snapshot, the
worker adopts the old ticket. Later scans find the same Hub ticket by its Jira ID after a key change. Issue edits
use the same outbox and conflict rules as the incremental tracker. Missing issues require a verified deletion event
before their Hub tickets are cancelled.

The published Jira snapshot preserves typed issue links, their direction, link and endpoint IDs, cross-project
references, and `parent` relationships, including dependency cycles. Its last complete version is available on the
Graph page and in the `jira` field of `GET /api/graph?project=<hub-project>&include_jira=true` and MCP `get_graph`
with `include_jira: true`. It is independent of the scheduling graph. The existing `[links]` setting still controls
which Hub scheduling links the tracker pushes to Jira. A failed or partial Jira scan does not replace the previous
source snapshot. `dry_run` leaves the ticket and Jira snapshot data untouched.

An install with a tracker must not also seed that tracker's project with `tickets/*.jsonl`: the seed owns the fields
of its rows and would set the synced values back on every start.

### Jira service account polling

To run without Forge, remove `app_id` from `tracker.toml` and add a table at the end of the file.

```toml
[polling]
credentials_file = "/var/run/secrets/hub-jira-oauth/credentials.json"
interval_seconds = 300
```

Keep `full_reconciliation = true` for a complete graph. The worker starts its first scan immediately, then runs
every `interval_seconds`. Outbound writes wait for the first successful scan. An absent issue stays in the Hub
because a search cannot distinguish Jira deletion from a permissions change. Links and parents are refreshed
from each complete snapshot.

Provision an [Atlassian Cloud OAuth credential for a service account](https://support.atlassian.com/user-management/docs/create-oauth-2-0-credential-for-service-accounts/)
and grant the account access to the mapped Jira project. `read:jira-work` is sufficient in `dry_run`. Live mode
also uses `write:jira-work` and the project's issue creation, editing, transition and linking permissions. Store a
JSON object with `client_id` and `client_secret` in the secret store. Set `secrets.remoteKeys.jiraOAuthCredentials`
to that key. The chart mounts the file on the hub worker, which refreshes the access token itself and rereads the
file at refresh. The hub pod needs HTTPS egress to `auth.atlassian.com` and `api.atlassian.com`. The Forge handlers
return 404 in polling mode.

### Personal Jira API tokens

For polling with Jira Cloud scoped API tokens, use `full_reconciliation = true` and this table in `tracker.toml`.
The first successful scan pairs existing tickets and saves the Jira graph in live mode.

```toml
[polling]
auth = "pat"
credentials_file = "/var/run/secrets/hub-jira-pat/credentials.json"
interval_seconds = 300
personal_writes = false
```

Store the JSON below in the secret store and set `secrets.remoteKeys.jiraPatCredentials` to its key. The `users`
object can be omitted for polling only. `poll` uses `read:jira-work` with visibility of all issues in scope,
including any linked issues in other projects. Personal write tokens use `read:jira-work` and `write:jira-work`
and the Jira user's issue permissions. Create and rotate them through the
[Atlassian account token page](https://support.atlassian.com/atlassian-account/docs/manage-api-tokens-for-your-atlassian-account/).

```json
{
  "poll": {"email": "reader@example.com", "token": "REPLACE_WITH_READ_TOKEN"},
  "users": {
    "user:example-hub-sub": {"email": "writer@example.com", "token": "REPLACE_WITH_USER_TOKEN"}
  }
}
```

`personal_writes = true` enables the personal outbox in live mode. It requires `HUB_CALLERS_REQUIRED` and an
authenticated `hub-web` caller. User keys are exact `user:<sub>` actors from the Hub journal. The tracker rereads
the secret each round, selects the author's credential and retains failed or uncredentialed operations for retry.
This mode sends new ticket creation, titles, mapped statuses and confirmed mapped links. Edits queued before
activation have no personal delivery record. Pending operations are ordered within a ticket. PAT mode uses only
HTTPS egress to `api.atlassian.com`.

### Forge Remote

With `app_id`, the hub pod needs egress to `api.atlassian.com` and `forge.cdn.prod.atlassian-dev.net` on 443, and the entrance must let
`/api/jira/forge/*` through without a person. A Forge manifest for such an app (check the keys against the Forge
manifest reference of the Forge CLI you deploy with):

```yaml
app:
  id: ari:cloud:ecosystem::app/00000000-0000-4000-8000-0000000000aa
  runtime:
    name: nodejs22.x
modules:
  trigger:
    - key: hub-issue-events
      endpoint: hub-events
      events:
        - avi:jira:created:issue
        - avi:jira:updated:issue
        - avi:jira:deleted:issue
      filter:
        ignoreSelf: true
        expression: event.issue.fields?.project?.key == 'WID'
  scheduledTrigger:
    - key: hub-tick
      endpoint: hub-tick
      interval: fiveMinute
  endpoint:
    - key: hub-events
      remote: hub
      route:
        path: /api/jira/forge/events
      auth:
        appSystemToken:
          enabled: true
    - key: hub-tick
      remote: hub
      route:
        path: /api/jira/forge/tick
      auth:
        appSystemToken:
          enabled: true
remotes:
  - key: hub
    baseUrl: https://hub.example.com
    operations:
      - compute
permissions:
  scopes:
    - read:jira-work
    - write:jira-work
    - read:app-system-token
```

Changing scopes or `remotes` later needs the site admin to consent again; declare them all in the first version.

### Telemetry

| Variable | Default | Meaning |
|---|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | unset: no export | OTLP endpoint for traces, metrics and logs. Only the `http/protobuf` protocol is built in. |
| `OTEL_SDK_DISABLED` | unset | `true` turns export off even with an endpoint. |
| `OTEL_SERVICE_NAME` | `hub` | Service name in telemetry. `OTEL_RESOURCE_ATTRIBUTES` is read by the SDK as usual. |

## hub-web

| Variable | Default | Meaning |
|---|---|---|
| `ORIGIN` | none, required | External address of hub-web: the adapter-node origin, the Better Auth base URL and the MCP resource address (`<ORIGIN>/mcp`). Chart: values `origin`. |
| `BETTER_AUTH_SECRET` | none, required | Signing key of sessions and tokens. Chart: key `password` of the secret `hub-web-auth`. |
| `HUBDB_URI` | none, required | Postgres URI for the Better Auth tables (schema `auth`). Chart: key `uri` of the secret `hub-db-hub-web` (role `hub_web`). |
| `HUB_HTTP` | none, required | Address of the hub service. Chart: `http://hub-service:8000`. |
| `HUB_CALLER_SECRET_FILE` | unset | File with the caller secret hub-web sends to hub (caller name `hub-web`). Reread every 30 seconds. Unset: requests go without a secret (works only against a hub in open mode). Chart: `/var/run/secrets/hub-caller/secret`. |
| `PORT` | adapter-node default | HTTP port. The chart sets `8001`; `/mcp` also uses it to fetch its own JWKS from `127.0.0.1`. |
| `HUB_LOCALE` | `en` | Interface language: `en` or `ru` (Russian). Any other value stops startup. |
| `PUBLIC_HUB_NAME` | `factory hub` | Hub name in the page header and titles. |
| `HUB_APP_NAME` | value of `PUBLIC_HUB_NAME` | Better Auth application name. |
| `MCP_SERVER_NAME` | `factory-hub` | Name of the MCP server reported to clients. |
| `MCP_OPEN_CLIENT_REGISTRATION` | `true` | Dynamic MCP client registration without sign-in. `true`/`1` or `false`/`0`; anything else stops startup. A token is still issued only after sign-in and consent. |
| `TRUSTED_PROXY_CIDRS` | `10.42.0.0/16,10.43.0.0/16` | Networks of proxies in front of hub-web, comma separated CIDRs. Used to find the client address in `X-Forwarded-For` for rate limiting. A bad entry stops startup. |
| `MAILBOX_PATH_TOKENS` | unset: mailbox closed | Path tokens of the agent mailbox (`/api/mailbox/<token>`), comma separated; two during a rotation. Empty: every mailbox path answers 404. |
| `NODE_ENV` | | `production` in the chart. With `production`, `AUTH_DEV_LOGIN` is refused. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | unset: no export | As for hub. `OTEL_SDK_DISABLED=true` turns export off. |
| `OTEL_METRIC_EXPORT_INTERVAL` | `60000` | Metric export interval in milliseconds. |

Sign-in variables (`AUTH_*`) are described in [identity-providers.md](identity-providers.md).

## Helm values

Defaults from `deploy/overlay/values.yaml`, merged by `tools/chart.sh` into `deploy/chart/values.yaml`. An install
passes its own values file over them. Empty and `null` values are either not rendered or rendered as empty strings;
both count as unset, so the service default applies.

### General

| Key | Default | Meaning |
|---|---|---|
| `nameOverride` | `""` | Chart name in labels (`app.kubernetes.io/name`); empty: the chart name `factory`. Part of immutable Deployment selectors: an install that already runs under another name keeps it here. |
| `nodeSelector` | `{}` | Node selector of all pods and of the database. |
| `origin` | `""` | `ORIGIN` of hub-web. Required in practice: hub-web does not start without it. |
| `otel.endpoint` | `""` | `OTEL_EXPORTER_OTLP_ENDPOINT` of hub and hub-web; empty: no telemetry. |

### Generated by Aspire

These keys come from the AppHost (`apphost/apphost.mts`), not from the overlay.

| Key | Default | Meaning |
|---|---|---|
| `parameters.hub.hub_image` | `hub:latest` | Image of hub and of the Job `hub-db-migrate`. |
| `parameters.hub_web.hub_web_image` | `hub-web:latest` | Image of hub-web. |
| `config.hub.PORT` | `"8000"` | Port of hub. |
| `config.hub_web.*` | `NODE_ENV` (`production`), `PORT` (`"8001"`), `HUB_HTTP`, `services__hub__http__0`, `HOST`, `HOSTNAME` | Env of hub-web. |

### Secrets

The chart reads secrets through External Secrets Operator.

| Key | Default | Meaning |
|---|---|---|
| `secrets.store.kind` | `SecretStore` | Kind of the secret store referenced by every ExternalSecret. |
| `secrets.store.name` | `hub-secrets` | Name of the secret store. |
| `secrets.remoteKeys.dbHub` | `hub-db-hub` | Password of the database role `hub`. |
| `secrets.remoteKeys.dbHubWeb` | `hub-db-hub-web` | Password of the database role `hub_web`. |
| `secrets.remoteKeys.backupStorageKey` | `hub-backup-storage-key` | Storage account key for backups. |
| `secrets.remoteKeys.webAuthSecret` | `hub-web-auth-secret` | `BETTER_AUTH_SECRET` of hub-web. |
| `secrets.remoteKeys.accessTeamDomain` | `hub-web-access-team-domain` | Cloudflare Access team domain. |
| `secrets.remoteKeys.accessAud` | `hub-web-access-aud` | Cloudflare Access application audience. |
| `secrets.remoteKeys.cloudflaredToken` | `hub-cloudflared-token` | Run token of the Cloudflare tunnel. |
| `secrets.remoteKeys.mailboxPathToken` | `null` | Mailbox path tokens (comma separated). `null`: no ExternalSecret, the mailbox answers 404. |
| `secrets.remoteKeys.oidcClientSecret` | `null` | Client secret of the OIDC entrance, mounted as the file `AUTH_OIDC_CLIENT_SECRET_FILE` (ExternalSecret `hub-web-oidc`). `null`: none. |
| `secrets.remoteKeys.jiraOAuthCredentials` | `null` | Jira service account credential JSON for tracker polling, mounted on hub at `/var/run/secrets/hub-jira-oauth/credentials.json`. |
| `secrets.remoteKeys.jiraPatCredentials` | `null` | Scoped Jira API token JSON for polling and personal writes, mounted on hub at `/var/run/secrets/hub-jira-pat/credentials.json`. |
| `secrets.remoteKeys.callers` | `{hub-web: hub-caller-hub-web}` | Secret store key per hub caller. `hub-web` is required; every name in `hub.callers` needs an entry. |

Changing a key makes ESO lose the secret.

### Database

CloudNativePG `Cluster` named `hub-db`.

| Key | Default | Meaning |
|---|---|---|
| `db.instances` | `1` | Number of Postgres instances. |
| `db.storage.size` | `5Gi` | Volume size. |
| `db.storage.class` | `standard` | Storage class. Cannot change on a live Cluster. |
| `db.resources.requests.cpu` | `100m` | |
| `db.resources.requests.memory` | `256Mi` | |
| `db.resources.limits.cpu` | `"1"` | |
| `db.resources.limits.memory` | `512Mi` | |
| `db.roleComments.hub` | `null` | `COMMENT ON ROLE` of `hub`; `null`: a neutral text. |
| `db.roleComments.hubWeb` | `null` | `COMMENT ON ROLE` of `hub_web`; `null`: a neutral text. |
| `db.podMonitor.enabled` | `false` | PodMonitor `hub-db` for the Prometheus Operator (metrics port of the CNPG instances). Needs the PodMonitor CRD. |
| `db.podMonitor.labels` | `{}` | Extra labels of the PodMonitor for the `podMonitorSelector` of Prometheus, for example `release: <kube-prometheus-stack release>`. |

### Backups

barman-cloud backups to Azure Blob Storage through the CNPG barman-cloud plugin. The `ObjectStore`,
`ScheduledBackup`, storage ExternalSecret and WAL archiver are rendered only when enabled.

| Key | Default | Meaning |
|---|---|---|
| `backup.enabled` | `false` | Turn backups on. |
| `backup.azure.account` | `""` | Storage account name. |
| `backup.destinationPath` | `""` | Destination path. Keep it byte for byte: a different path is a new archive, and the WAL chain breaks. |
| `backup.retention` | `14d` | Retention policy of backups and WAL. |
| `backup.schedule` | `"0 30 3 * * *"` | Base backup schedule (six-field cron). The first backup runs on creation. |

### Ingress

Two optional entrances to hub-web.

| Key | Default | Meaning |
|---|---|---|
| `ingress.tailscale.enabled` | `false` | Render the Tailscale Ingress. |
| `ingress.tailscale.className` | `tailscale` | Ingress class. |
| `ingress.tailscale.proxyGroup` | `""` | Tailscale proxy group (the `proxy-group` annotation of the Ingress). |
| `ingress.tailscale.host` | `""` | Host in `tls.hosts`. Keep it equal to `auth.providers.tailscale.host`. |
| `ingress.cloudflared.enabled` | `false` | Render the cloudflared connector (Deployment, Service, ExternalSecret). |
| `ingress.cloudflared.image` | the upstream `cloudflare/cloudflared` image, pinned by tag and digest | Connector image. |
| `ingress.cloudflared.tokenSecret` | `hub-cloudflared` | Kubernetes secret with the tunnel token (`TUNNEL_TOKEN`). |
| `ingress.cloudflared.protocol` | `http2` | Tunnel protocol (`--protocol`). |

### Sign-in

| Key | Default | Meaning |
|---|---|---|
| `auth.providers.cloudflareAccess.enabled` | `false` | Render the ExternalSecret `hub-web-access` and set `AUTH_CF_ACCESS_TEAM_DOMAIN` and `AUTH_CF_ACCESS_AUD` on hub-web. |
| `auth.providers.tailscale.host` | `""` | `AUTH_TAILSCALE_HOSTS` of hub-web. |
| `auth.extraOrigins` | `""` | `AUTH_EXTRA_ORIGINS` of hub-web. |

### hub and hub-web

| Key | Default | Meaning |
|---|---|---|
| `hub.callers` | `[]` | Callers of hub besides hub-web, for example `docs-<repo>` (a repository's document run). Each gets an ExternalSecret `hub-caller-<name>` and a file in the callers volume. |
| `hub.instance.account` | `null`, required | `HUB_ACCOUNT`. Rendering fails without it. |
| `hub.instance.timezone` | `null`, required | `HUB_TIMEZONE`. Rendering fails without it. |
| `hub.instance.mailboxPendingLimit` | `null` | `HUB_MAILBOX_PENDING_LIMIT`. |
| `hub.instance.mailboxPendingTtl` | `null` | `HUB_MAILBOX_PENDING_TTL`. |
| `hub.instance.documentRoots` | `[]` | `HUB_DOCUMENT_ROOTS`, joined with commas. |
| `hub.instance.documentLinkLabels` | `null` | `HUB_DOCUMENT_LINK_LABELS`, as a YAML map rendered to JSON. |
| `hub.migrations.source` | `baseline` | `HUB_MIGRATIONS` of the Job `hub-db-migrate` and of `hub`: `baseline` (one file, version 1000) or `chain` (the earlier migration chain, for a database that has not adopted the baseline yet). |
| `hub.migrations.adoptChecksums` | `null` | Expected journal of the chain, one `<version> <sha384 hex>` line each. Set: the Job runs `hub migrate --adopt` (needs `source: baseline`), see `docs/migrations.md`. |
| `hub.seed.files` | `null` | Installation seeds, `{<path>: <content>}`; a path is a file name or one directory and a file name (`people.toml`, `tickets/0001.jsonl`, `links/0001.jsonl`), see `examples/seed`. Set: ConfigMap `hub-seed` mounted at `HUB_SEED_DIR` with `HUB_SEED_REQUIRED` true, and a changed seed rolls hub. |
| `hub.env` | `{}` | More hub env, for example `HUB_DEFAULT_DOCS_REPO`; `HUB_SEED_DIR` and `HUB_SEED_REQUIRED` here only without `hub.seed.files`. Not for secrets: a name with `SECRET`, `PASSWORD`, `TOKEN` or `PRIVATE_KEY` fails the render. |
| `web.env` | `{}` | More hub-web env, for example `HUB_LOCALE`, `PUBLIC_HUB_NAME`. Not for secrets, as `hub.env`. |

The `hub.instance` block renders the same env into the Job `hub-db-migrate` and the Deployment `hub`.

### Example

```yaml
origin: https://hub.example.com
hub:
  instance:
    account: acme
    timezone: UTC
  callers: [docs-widgets]
  env:
    HUB_DEFAULT_DOCS_REPO: acme/widgets
secrets:
  remoteKeys:
    callers:
      hub-web: hub-caller-hub-web
      docs-widgets: hub-caller-docs-widgets
web:
  env:
    HUB_LOCALE: en
```
