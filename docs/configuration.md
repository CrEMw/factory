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
| `HUB_SEED_DIR` | unset | `hub` | Directory with seed files (`people.toml`, `components.toml`, `scopes.toml`, `repositories.toml`, `tracker.toml`, `delivery.json`, `ontology.json`, `circle-policy.json`, `ticket-readiness.json`, `project-schedule.json`, `project-flow.json`, `tickets/*.jsonl`, `links/*.jsonl`), see `examples/seed` and [Tracker sync](#tracker-sync). |
| `HUB_SEED_REQUIRED` | `false` | `hub` | `true` or `1`: fail the start when the seed directory is missing or empty. |
| `HUB_DEFAULT_DOCS_REPO` | unset | `hub` | `owner/name` used by `GET /api/documents/<path>` without `?repo=`. Unset: such a request answers 400 `repo_required`. A bad shape fails the start. |

### GraphQL and MCP

Use `query` and `subscribe` on `/mcp`. During migration, `mutate` remains available for the original graph.
These tools accept a GraphQL operation as `query`,
plus optional `variables` and `operationName`. Agent mutations require `claim.why`, which the Hub records with the write.
The authenticated web endpoint also accepts same-origin JSON POST requests at `/api/graphql` and serves subscriptions as SSE.

Use [native Datalog](datalog.md) directly with `read_datalog` for temporary rules and one final query,
and `write_datalog` to persist a program. Both take Datalog text in `program`. GraphQL clients can select
the native schema with `@datalog` for queries and subscriptions. Only `write_datalog` persists native data.

After migrating all original graph writers, set `HUB_GRAPHQL_READ_ONLY=true` on `hub-web` and reconnect MCP
clients. This removes `mutate` and disables GraphQL mutations over both HTTP and MCP. Leave it unset while
clients such as `tools/handoff-dispatch.mjs` still use `updateNode` or operators need `graphCommand`.
The switch does not migrate data, change grants or disable REST endpoints.

Use standard `__schema` and `__type` to inspect types generated from the installed ontology. The `ontology` field gives
the graph labels, directed shapes, confirmation rules, generic write capabilities and property descriptors. Use `node`,
`nodes`, and `edges` for typed graph records. An edge has `from` and `to` node IDs and can resolve its `source` and `target`.
The shared Hub boundary checks access before returning rows or counts.

For `subscribe`, get `changeCursor` with `query` and pass that cursor to `subscription { changes(after: ...) { cursor
kind nodeId } }`. Keep the cursor of the last event applied and use it to resume. The MCP call waits up to 20 seconds
for one event. An SSE request can keep receiving events. Events carry visible graph identities. Optionally select
`changes { node { id ... on Ticket { wsjf } } }` for typed current values from the same graph read path. A node that
has become unavailable resolves to null. Edge events invalidate an endpoint, and clients can refetch its edges.
Hidden objects and their edges stay out of the stream.
The Hub checks current access for each event before handing it to the transport. A committed access change takes effect
at the next check. A frame already handed to the transport may still arrive at the client.
Events are delivered in publication order. A committed change can be delivered while an earlier transaction is still open.
Upgraded servers accept cursors from the previous release and preserve their history cutoff. While replicas are upgrading,
a request routed to an older replica may reject a new cursor. Reuse the last cursor after the rollout completes.

GraphQL and MCP publish node IDs in lowercase positional Crockford Base32 (`0123456789abcdefghjkmnpqrstvwxyz`).
For example, the integer key `5998` is published as `5ve`. The same format applies to edge endpoints,
node IDs in mutation results and `GraphChange.nodeId`. Edge IDs use uppercase Crockford Base32.
Treat these IDs as opaque strings. Reuse them in `node`, `edges`, `updateNode`, `connectNodes` and
`disconnectEdge`. Resolve an established graph reference with `nodeByReference(label:, code:)`.

Previously issued uppercase Crockford IDs, RFC 4648 IDs, decimal integer keys and raw UUIDs still work as inputs. An all-digit Crockford
integer with two or more digits has a leading `0`, so `010` identifies decimal 32 and `10` still identifies
decimal 10. A scoped ID whose Crockford spelling would also be a valid old UUID encoding has the same leading
`0` discriminator. Crockford input also accepts lowercase, groups separated by hyphens and the lookalikes
`O` for `0` and `I` or `L` for `1` when the spelling is unambiguous. Derived read-only edges have stable IDs
that start with `0` and contain 21 characters.

After circle provisioning, `node(id:)` and `edges(node:)` accept historical integer IDs for visible records.
Read results return their current IDs. Use those IDs for scoped writes.

#### Extending the ontology

The installation owner registers node labels in `graph.node_kind` and directed edge shapes in `graph.rel_shape` for
the installation account. Declare properties in `graph.property_definition` for a node label or an edge shape. For
example, `{"type":"integer","required":true}` declares a required integer property. The catalog supports `string`,
`integer`, `number`, `boolean`, `datetime`, `array`, `object`, and `json`. Hub builds each GraphQL schema from this
catalog. PostgreSQL enforces declared types and rejects missing or null required properties. Add a required property
to a populated type in the same transaction as its backfill.

To enable generic writes for a custom node label, the installation owner adds its `(account, kind)` to
`graph.node_write_policy`. Built-in labels stay closed because a domain table owns their identity. The exception is
`project`, which is writable by default (see [Projects and repository membership](#projects-and-repository-membership)). Use `createNode` and `updateNode` for writable types, and `connectNodes` for linkable shapes.
The same property declarations generate typed output fields and the corresponding `typedProperties` inputs. Use the
node label as the input branch for nodes and the lower-camel-case GraphQL edge type for edges. `updateNode` merges
supplied properties and keeps omitted values. The Hub checks the target shape, record permissions, and required fields
when writing. The `writable` and `linkable` catalog fields help clients choose an operation. The result uses the same
typed `Node` or `Edge` as a graph read.

Use `writeGraph(input:)` to create nodes and connect edges in one transaction. Each new node needs a stable `key`.
Give a node a batch-local `ref` to use it as an edge endpoint in the same mutation. Each endpoint takes either a
graph `id` or a local `ref`. `writeGraph` uses the same property declarations and returns typed `nodes` and `edges`.

Domain modules and source adapters own canonical values, relationships, and business rules. The ontology declares
public types, relationship shapes, field types, and access rules. Property metadata distinguishes `NATIVE` values
supplied by a module from `PROPERTIES` stored on graph records. The generator publishes both using the same read path.
Native properties are `readOnly` for generic writes. A new calculation belongs in its module, which supplies the
result in the authorized graph view. A normal type or field uses declarations and the existing GraphQL operations.

The planning module supplies `Ticket.wsjf` as a nullable `Int` in hundredths. It uses the current scoring
inputs and effort estimate and returns null until both exist. Read it with `node`, `nodes`, a typed edge endpoint,
or the node in a `changes` subscription event. The `setWsjf` and `setEstimate` command cases edit the planning inputs.
Both publish a ticket invalidation after commit.

#### Projects and repository membership

A project is a graph node with label `project`. Its slug is installation-wide, so only a writer of the home circle
creates it with `createNode` or `writeGraph`: the writer circle of a project is the home circle, and `circleLabels`
may narrow who reads it. A writer of a child circle cannot claim a slug. A writer with a grant in the project's writer
circle changes its name and declared properties with `updateNode`. The `key` is the project slug
(lowercase letters, digits and hyphens, up to 40 characters). It is required on creation and cannot change: tickets,
the document registry, plans and flows refer to the project by it. Project slugs are unique in the installation. Circle
labels and a writer circle outside the caller's write grants are refused like any other write. Creating a slug taken
by a project the caller can see returns a conflict; a slug taken in a circle the caller cannot see answers exactly
like an unauthorized write.

```graphql
mutation CreateProject {
  createNode(input: { label: "project", name: "Widgets", key: "widgets",
    typedProperties: { project: { code: "WID" } }, circleLabels: ["example"], writerCircle: "example" }) { id }
  # "example" is the home circle here.
}
```

A repository belongs to a project through an `in_project` edge from the repository to the project. A repository can
belong to several projects. Use `connectNodes` with `label: "in_project"` to add a membership and `disconnectEdge` to
close it. Both use the circle checks of other graph edges, and a closed membership stays in the edge history.

Project properties such as `code` or `url` are ordinary property definitions. Declare them in the seed file
`ontology.json` (below) or with the owner connection in `graph.property_definition`.

#### Declaring installation properties in the seed

`ontology.json` in `HUB_SEED_DIR` declares property definitions of installation types, in the shape of the
`properties` section of `applyOntology`:

```json
{"properties": [{"nodeKind": "project", "key": "code", "type": "string"}]}
```

An entry targets a node label (`nodeKind`) or an edge shape (`edgeType`, `from`, `to`) and may set `required`.
`hub migrate` applies the file as the schema owner after the migrations, so in the chart `hub.seed.files` is mounted
into the `hub-db-migrate` Job as well. A definition takes the circle scope of its type. Repeating a declaration
adds nothing. A different type or `required` for an existing key fails the Job. Each added revision is journaled
with the actor `seed:ontology`. Removing an entry from the file does not remove a definition.

#### Module views and commands

Use `graphView` for typed searches, pages and projections described by a Hub module. Use `graphCommand` for behavior
such as replacing an estimate, importing an occurrence or exchanging a mailbox message. `ontology { views commands }`
and standard GraphQL introspection describe the available cases and their types. Each call selects one input case.
View cases that take no arguments accept `true`. Use GraphQL aliases for several views in one request.

```graphql
query Planning($code: String!) {
  ticket: nodeByReference(label: "ticket", code: $code) { id ... on Ticket { summary wsjf } }
  queue: graphView(input: { backlog: { limit: 10 } }) { backlog { items { code summary wsjf } } }
}
```

Use `connectNodes` to add a directed edge. Use `disconnectEdge(id:, reason: REMOVED)` to close a writable edge.
`disconnectEdge` uses the edge's writer and lifecycle checks. In scoped mode it accepts the edge's scoped ID and closes
only an edge whose shape `connectNodes` accepts, with a write grant in its writer circle. A closed edge stays in history. An imported occurrence grant authorizes additive writes.
REST page clients and signed scheduled adapters keep their existing contracts with Hub modules. Browser meeting pages
use the authenticated GraphQL executor shared with MCP.

#### Ticket readiness

The installation can enable ticket readiness by project using the baseline migration and `ticket-readiness.json`
in `HUB_SEED_DIR`. For example, `[{"project":"apps"}]` enables it for the `apps` project. The file replaces the
configured project list. Use `[]` to clear it. If the file is absent, any existing policies remain in effect.
Native tickets use the home circle in scoped mode. Per-circle policies require native ticket ownership and planning
operations that support circles.

Ticket properties capture `intent` as outcome text or a governing reference, and `definition_of_done` as a list of
verifiable criteria. Record reviewed dependencies with `dependencies_declared: true` and confirmed `blocks` edges
from each predecessor to the blocked ticket. This also records an explicit empty set when there are no predecessors.
Supply current cost-of-delay inputs and a positive story-point estimate through the existing planning operations.
Read `Ticket.readiness` in the generated graph alongside `Ticket.wsjf`. It reports missing inputs for planning,
starting, closing, and Critical Chain admission. Incomplete intake stays visible in the graph and backlog.

`readyTickets`, `nextTask`, and the transition to `doing` check governed work against current inputs and predecessors.
Moving work already in progress or done into a governed project checks the requirements for that status.
Trusted Jira imports preserve the source status. The read checks still apply before Hub recommends imported work.
Closing a governed item requires a `definition_of_done_evidence` object keyed by the exact criteria, with a source
reference for each. Use an `https://`, `http://`, `hub://`, or `ci://` reference to the verification record.

For Critical Chain, specify a resource through the confirmed assignee relation. An open task needs its positive
aggressive estimate in working half-days. Work already started needs a positive remaining estimate recorded at or
after the latest start. An unfinished predecessor can be scheduled first and blocks starting the dependent item.
The tracker mirrors Jira sprint membership as source data. The readiness result provides the Hub-side admission check
without changing membership in Jira.

#### Project capacity and flow

`project-schedule.json` declares the resource calendar and pools for individual projects already listed in
`ticket-readiness.json`. The normal planner still owns estimates, scope hierarchy, confirmed dependencies,
baselines, and buffers. Set an optional local calendar `anchor` as the earliest planned start. Calendar intervals
are half-open working half-days in the planner's existing calendar, whose epoch is 2024-01-01. The positive integer
`capacity` counts simultaneous units; `people` optionally supplies unavailable intervals by assignee handle.

```json
[{"project":"apps","anchor":"2027-01-04","pools":{"qa":{"capacity":2,"unavailable":[]}},"people":{}}]
```

Read `PlanResource` in the generated graph. Connect a ticket to a pool in its own project with `requires_resource`
and the positive integer `units` property. A confirmed demand consumes that many units for the duration of the
scheduled work. Assign an individual through the existing `assigned_to` relation. Removing a pool makes its existing
demands unavailable for scheduling. The graph retains its identity and recorded requirements. Use the existing plan
query for task forecasts, resource order, and buffer consumption. `Ticket.planAnchor` and `Ticket.planFinish` expose the
scope's configured anchor and latest computed finish. Resource waits are separate from feeding and project buffers.

When setting a configured project's task to `doing`, pass `remainingHd` to `updateTicket` to record the duration in
the same transaction. Use `setEstimate` to revise a running task's duration. A scope uses explicit working time and
applicable resources for admission. Story points and WSJF still support backlog ordering and sprint planning.

`project-flow.json` declares named value streams for projects with a readiness policy. Each stream has one entry and
one delivery stage, and can declare a blocked stage. A stage can count committed work towards WIP and set a reporting
limit. Source status changes, confirmed blockers and changes to `flow_blocked_reason` provide transition history.

```json
[{"project":"apps","stream":"delivery","stages":[
  {"stage":"queue","statuses":["open"]},
  {"stage":"active","statuses":["doing"],"entry":true,"counts_wip":true,"wip_limit":2},
  {"stage":"blocked","blocked":true,"counts_wip":true},
  {"stage":"delivered","statuses":["done"],"delivery":true}
]}]
```

Use the existing ticket edit to record `work_category` as `business_project`, `internal_it_project`,
`operational_change`, or `unplanned`. `Ticket.flowStages` exposes the current stage and timestamped history.
`Project.flowStreams` exposes WIP, configured limits, delivery counts, and lead time from entry to delivery. The
project stream and Jira sprint memberships remain independently readable. Each supplied file replaces its configured
project declarations. Omit a file to keep existing declarations, or supply `[]` to clear them. Circle mode requires
circle-aware native planning before these project declarations can be enabled there.

#### Cross-session handoffs

Use the existing `createNode` mutation with the `handoff` label and a caller-stable `requestKey`. Supply the existing
ticket code, source and destination session references, and the requesting message's reference, timestamp and text.
Historical records may supply a verified `messageSha256` in place of text retained in its source.
Include the source author when verified. The Hub separately records the signed-in submitting identity. An optional
decision with its source reference links to the project, ticket and requesting message. The handoff and delivery
outbox commit together. Submitting the same request returns the same handoff.

Use `edges(node: ...)` to read the handoff's work, sessions, request and evidence. The ticket's scope and the submitting
identity apply to the handoff, its related source records, and change events. The legacy ticket history excludes these
private edges. The Hub requires a write reason from the MCP claim or the authenticated graph input.

A dispatcher uses `updateNode` with the handoff ID, a distinct `eventKey` and the transition. A successful `claim` on
a queued record grants one dispatch attempt. A replayed claim returns a conflict. Record the provider's receipt as
`accepted`. Record `delivered` only with evidence from the destination, followed by `acknowledged` with a separate
source reference. Record `completed` and `released` with evidence. Use `attach_evidence` to link source artifacts
without advancing delivery. Verification and deployment evidence require the exact revision. An optional
`observedAt` preserves the original event time when backfilling.

After an uncertain send, check the destination for the handoff marker before changing state. A confirmed match can
record delivery even when the provider's acceptance response was lost. Keep an unconfirmed attempt in `dispatching`.
Returning it to the queue requires a human to record evidence that the earlier attempt did not send. Dispatch
messages carry the handoff reference so the receiver can read authorized source material from the Hub.

#### Circles in one home

Circle authorization is required. A valid policy has one home circle and connects every other circle to it. The runtime
uses the unprivileged `hub` database role with row-level security enabled. Without a valid policy, graph access is denied.
Migration 1030 keeps circle authorization active when an older Hub runs against the migrated database.

The installation owner authorizes a verified Hub user in `graph.circle_policy_admin` with the schema owner connection.
This separate capability permits circle policy administration. Graph reads still require circle membership and source access.
An authorized operator can initialize or repair the policy through MCP while graph access is denied.

Read `ontology { circlePolicyRevision }` before writing. Apply the desired changes with the existing MCP `mutate` tool
and a write claim. The following example initializes a home with one member:

```graphql
mutation InitializeHome {
  graphCommand(input: { applyCirclePolicy: {
    expectedRevision: 0
    requestKey: "initialize-example-home"
    policy: {
      circles: [{ id: "example", home: true }]
      memberships: [{ circle: "example", userId: "alice-hub-id", canWrite: true,
        agentRead: true, agentWrite: true, canSchema: false, isOwner: false }]
    }
  } }) {
    applyCirclePolicy { revision }
  }
}
```

Use `parents` to connect child circles, `memberships` to grant or replace access, and `revokeMemberships` to withdraw it.
Use the signed-in user's immutable Hub ID in membership entries. Reuse the same request key and payload on retry.
The command applies the changes atomically and rejects a different write against an old revision.

Membership grants access to ancestor circles. Reading a fact requires access to every label and any source-specific
permission. Writing also requires a direct write grant in the fact's writer circle.

`agentWrite` is optional and defaults to `false`. With `agentWrite: true` an MCP agent of that login writes in the
circle, as the human does. It requires `canWrite: true` in the same entry. Without it the agent reads, if it has
`agentRead`, and every write is refused. The circle policy stores `agentWrite` only when it is `true`, so earlier
requests stay equal to their retries.

A personal scope is anchored to the existing `person` node. A team scope is anchored to a `virtual_team` node.
Use `node-` followed by the canonical scoped Crockford ID of that node in the existing circle `id` and scope
references. The policy validates the anchor against the active graph node in the current installation. The personal
scope is available to the verified login bound to its person. MCP also requires an explicit `agentRead` grant for
that login. Personal scopes are leaves. Team access uses explicit memberships, with no automatic grant on account
creation. Original source and ownership checks still apply to every protected fact.

The circle policy operator can register a `virtual_team` node with `createNode`. Supply a stable `key`, a `name`,
and the same existing circle for its sole `circleLabels` entry and its `writerCircle`. Use the returned node ID for
the node-anchored team scope. A read-only team roster can reference an existing `person` node by supplying `person-`
followed by its canonical scoped ID in the existing membership `userId` field. The Person must already exist, and
the grant becomes usable through that Person's active verified login. Use the same identifier to revoke the grant.

#### Declaring the circle policy in the seed

After migration 1030 the service starts only with a valid circle policy or a policy admin. An installation that
deploys through GitOps can declare both in the optional seed file `circle-policy.json` of `HUB_SEED_DIR`.
`hub migrate` applies it as the schema owner after `ontology.json` and before the domain seeds, so the service starts
in the same rollout and seeded records land in the home circle. In the chart `hub.seed.files` is mounted into the
`hub-db-migrate` Job.

```json
{
  "admins": ["alice-hub-id"],
  "policy": {
    "circles": [{ "id": "example", "home": true }],
    "parents": [],
    "memberships": [{ "circle": "example", "userId": "alice-hub-id", "canWrite": true,
      "agentRead": true, "agentWrite": false, "canSchema": false, "isOwner": false }]
  },
  "classifyUnlabeled": { "circleLabels": ["example"], "writerCircle": "example" }
}
```

- `admins` is required and must not be empty. It is the exact set of `graph.circle_policy_admin`: an admin that is
  not in the list loses the capability. The Job fails if no listed admin has a Hub identity while an admin exists.
- `policy` takes `circles`, `parents` and `memberships` in the shape of `applyCirclePolicy`, including `agentWrite`.
  Circles and parents are only added. A `memberships` list is the exact set of memberships: the run revokes every
  membership that is not in it, including grants made through MCP. Without `memberships`, or without `policy`,
  no membership is revoked.
- An admin or a membership of a Hub user ID that does not exist yet is skipped with a warning in the Job log. A fresh
  installation therefore starts with its circles before the first sign-in. Run the Job again (the next sync) after
  that person signs in.
- `classifyUnlabeled` is optional. It labels every node without labels with `circleLabels` and `writerCircle`, then
  every edge without labels with the labels of its endpoints and type. Labelled facts are not changed. It uses the
  same classification path as `classifyNodes` and `classifyEdges`.

A repeat run with the same file changes nothing and adds no revision. A changed file applies the difference as one
new policy revision, journaled in `graph.circle_policy_request` with the user `seed:circle-policy` and the actor kind
`seed`. Removing the file changes nothing. The runtime role `hub` cannot run the seed. Migration 1039.

For an existing installation, rehearse the migration and classification on an isolated database copy. Use a reviewed
mapping with `classifyNodes` and `classifyEdges` to assign labels and writer circles to existing facts. The command
classifies nodes before their edges and preserves their database IDs. PostgreSQL keeps unclassified facts out of reads,
writes, counts, relation traversal, and subscription events.

To move access from a temporary single-person circle without rewriting its historical records, add the node-anchored
personal scope as a child of that circle. In the same policy request, give the verified owner the required MCP grant
on the personal scope and revoke the old direct grant. Confirm both the approved records and the existing cursor are
still available to that owner. Check that the migration adds no other members or descendants through the old circle.

The scoped API supports the same MCP tools and exposes available circles through `ontology { circles }`. Specify
`circleLabels` and `writerCircle` when creating a custom node. Links derive their labels from the endpoints and shape.
Retry keys are scoped to the writer and the reader labels. A retry in the same scope returns the original record.
Required properties apply to records whose labels cover the definition's label. Scoped GraphQL output fields are
nullable so a query can return records from several circles at once. The database enforces required values at commit.

The graph API serves scoped data. Humans with `canWrite` write records, and MCP agents also need `agentWrite`. MCP
readers need an explicit `agent_read` grant. Polling a saved subscription cursor checks current membership and source
access. Relations with account-wide cycle or cardinality rules (`blocks`, `part_of`, `duplicates`, `assigned_to`,
`component_of`) are writable only by an actor who sees every active circle. Their checks could otherwise reveal hidden
facts. A personal or team circle that the actor does not see keeps these relations read-only for that actor.

The domain routes (tickets, ticket fields, estimates, WSJF, scopes, plans, `next`, backlog, ticket pages and statistics,
the ticket graph, the delivery graph, edges, documents, people, components, meetings and the mailbox) work under circle
authorization. hub-web calls them for a signed-in human or an MCP agent. Each route checks the circle policy and runs its
queries in a transaction with that actor, so row-level security decides what it reads and writes:

- A ticket, its estimate, its WSJF and its journal are written by an actor who may write the ticket node. A new ticket,
  project, person, component or document without labels lands in the home circle. Only a writer of the home circle
  creates one.
- A login binding is created and retired only by its own human user, for a person that the user sees.
- A scope, its plan, its baselines, its fever chart and its plan queue entry are visible to anyone who sees the scope's
  root ticket. A scope or a baseline is written by an actor who may write its root ticket. A baseline is refused when
  the approver sees a planning relation of the scope (`part_of`, `duplicates`, `assigned_to`, `blocks`,
  `requires_resource`) in a circle beyond the root ticket's labels. Readiness is not enforced: `Ticket.readiness` stays
  empty until the graph can exclude restricted inputs from that calculation.
- The plan service recomputes scopes in the background as the actor `hub-plan` (kind `service:plan`). It sees exactly
  what a reader of only the home circle sees, so a stored plan never contains a fact of a narrower circle. A member
  who sees more gets the same stored plan. The plan service writes only derived plans and fever points. It runs only
  while the circle policy is valid.
- `hub migrate` applies the seeds `repositories.toml`, `people.toml`, `components.toml` and `scopes.toml` of
  `HUB_SEED_DIR` as the schema owner, after `ontology.json`, and labels the domain nodes it created with the home
  circle, and the edges between them with the labels of their endpoints. Older unclassified nodes keep waiting for
  the operator or for `classifyUnlabeled` in `circle-policy.json`. The runtime role does not write these registries.
- Document sync stays open only to the `docs-<repo>` caller of a repository in the registry. A definer function checks
  the caller against `repositories.toml` and labels new documents with the home circle. It links only tickets of the
  home circle. A code of a ticket in a narrower circle is reported as `unknown_code`, like a missing code. The
  repository list and its sync state are visible to anyone who sees the home circle.
- The mailbox is not graph data. `exchange-user`, the feed and the key list require a direct membership in the home
  circle: a human, or an agent with `agentRead` there. A user exchanges only for its own login. The exchange by curl
  key keeps working, because the key is its identity.

The tracker sync (`/api/jira/*`) and the delivery graph import stay off under circle authorization. They answer 403,
and the runtime does not start the tracker worker, even with `tracker.toml`.

#### Editing the ontology through MCP

For a circle, the installation owner registers its namespace in `graph.circle_ontology` and assigns ownership
by setting `is_owner` on a direct membership in `graph.circle_member`. This grants schema editing within that circle.
The installation owner can also delegate schema editing with `can_schema` on a direct membership. Removing
`is_owner` withdraws the editing right from ownership. A separate `can_schema` grant still applies.
Both editing rights apply only to the direct membership's circle. MCP sessions also require that membership's
`agent_read` grant. Writing graph records requires a separate `can_write` grant.

Read allowed scopes and their current revisions with `ontology { editScopes { circle namespace revision } }`. An
authorized editor uses the existing MCP `mutate` tool with a write claim:

```graphql
mutation EditOntology($circle: String, $revision: Int!, $definitions: JSON!) {
  applyOntology(circle: $circle, expectedRevision: $revision, definitions: $definitions)
}
```

Pass the target `circle` with the edit. For a namespace named `review`, send new labels with the `review_` prefix.
A declaration can add node kinds, edge shapes, and typed fields together:

```json
{
  "nodeKinds": [{"label": "review_report"}],
  "edgeTypes": [{"label": "review_describes", "from": "review_report", "to": "project"}],
  "properties": [{"nodeKind": "review_report", "key": "title", "type": "string", "required": true}]
}
```

For an edge field, use `edgeType`, `from` and `to` instead of `nodeKind`. Circle editors define properties on
their own types and shapes. Those fields apply within the declaring circle. Child circles and facts shared with a
sibling do not inherit them. Creating a record of a new circle type still requires the separate circle write grant.
Set `required: true` when adding a field and its new type or shape in the same declaration. Populated types need
an owner-managed backfill. Definitions are additive. Repeating an exact declaration returns the
current `revision` with `added: 0`. A conflicting definition, a generated GraphQL name collision, or a stale revision
with new changes rejects the whole declaration. Revisions track MCP declarations. Hub journals each applied revision
with the authenticated actor and write claim.

#### Registering directory people through MCP

With circles off, a global graph administrator can register a person after verifying the display name and immutable
tenant and object IDs in the installation's Entra directory. Use `createNode` or `writeGraph` with
`label: "person"`, `name` and `directoryIdentity: { tenantId, objectId }`. The directory pair supplies the stable
key. Replaying a registration returns the same node ID. A different name on replay returns a conflict. The Hub
keeps the identity pair in a private, audited mapping and adds no sign-in binding, membership or grants. Legacy
people keep their IDs and existing sign-in links.

New self-bindings require a fresh session and a signed application token for that same directory identity. For a
Cloudflare Access application restricted to the installation's Entra provider, forward the signed OIDC claims
`tid` and `oid` and set `AUTH_CF_ACCESS_ENTRA_TENANT_ID` in the Hub Web environment. Without that proof the Hub
refuses new self-bindings. People can retire their own links. Retiring a legacy link without a registered directory
identity leaves the profile without a self-binding path.

### Scheduled meeting import

Enable `meetingSync` to run a federated workload on its declared schedule. Set `image` to a signed `factory-tools`
digest, `clientId` to the workload identity application ID and `manifestConfigMap` to the installation's ConfigMap
containing `meetings.json`. Add the dedicated `hub-meetings` caller to `hub.callers` and bind its secret in
`secrets.remoteKeys.callers`. The caller only serves the meeting API and its project ticket catalog.

The installation configuration sets `ticket_project`, `data_zone` (`eu`), `embedding_endpoint`, `embedding_model`, and
optional `embedding_dimensions` and `lookback_days`. The worker reads active series from the Hub graph on each run.
Register a series through the dedicated caller with `PUT /api/meeting-series/:key`. Send its `title`, `readers` (immutable
signed-in account IDs) and `binding` (`organizer_id`, `online_meeting_id`, `calendar_series_id` and optional
`calendar_user_id`). The workload identity needs access to the selected calendar, its Teams transcripts and the
embedding deployment. Teams recording remains configured in Teams.

Series registration accepts optional graph `properties` as a JSON object. Omitting them preserves the existing
properties. The imported analysis is stored separately so a sync cannot overwrite the series registration.

Series readers control access to occurrences, transcripts and ticket links in the browser and MCP. An empty reader list
revokes access and excludes the series from subsequent import runs. The Hub rejects imports from an earlier series
revision after a reader or binding change. Source text and derived properties are untrusted data.

An explicit `series` array keeps an upgraded installation on its existing manifest flow for unbound series. A series
without imported occurrences can keep its key when registered with a binding. When legacy evidence already exists,
register the binding under a new key. The original node retains its evidence and access rules. Remove `series` from
the worker configuration once the graph owns the series you want the worker to sync.
The database protects graph-owned series during a binary rollback. Resume their imports with a graph-aware Hub and
worker.

#### Importing a meeting through MCP

For a bound series, the registration request accepts `importers`, a list of immutable Hub user IDs. When provided, it
replaces the list. An empty list revokes all import grants, and omitting the field preserves the list. A signed-in user
must be both a reader and an importer for the series. Changes to readers or import grants advance its revision.

Use MCP `query` with `{ graphView(input: { meetingSeries: { series: "planning" } }) { meetingSeries { items { seriesRevision } } } }`
to read the current series revision. The mutation below
uses the existing `mutate` tool with a write claim and the source calendar occurrence's exact `iCalUId`.

```graphql
mutation Import($series: String!, $iCalUid: String!, $snapshot: GraphDomain_MeetingSnapshotInput!) {
  graphCommand(input: { importMeeting: { series: $series, iCalUid: $iCalUid, snapshot: $snapshot } }) {
    importMeeting {
      series occurrence nodeId
      unmatchedTickets { legacyId relation captureId segmentIndex startMs }
    }
  }
}
```

Set `series` to the registered series key. The Hub derives the same occurrence key as the scheduled importer from the
`iCalUid`, so repeating the import addresses the same meeting. The snapshot takes `seriesRevision`, `title`,
`startsAt` (ISO 8601), `captures` and `ticketLinks`. Each capture has `source`, `externalId` and `segments`,
with `startMs`, `endMs` and `text` per segment. Each ticket link has `legacyId`, `relation`, `captureId` (the capture's
`externalId`) and zero-based `segmentIndex`. When the matching ticket arrives, the Hub attaches unmatched evidence to
that ticket if the relation can satisfy the installed ontology. This mutation is available in project mode.

#### Shared Teams transcripts

The browser and MCP read one shared Teams transcript and one `has_transcript` edge per meeting occurrence.
The oldest visible source part supplies the graph node ID. Other active part IDs still resolve to that transcript
and can filter its edges. Imports continue to address the original source parts by their `external_id`.

The Hub transcript module owns source parts, logical IDs, timeline paging, and visibility. The Teams adapter
defines grouping and retry equivalence, and the worker's Teams adapter reads Microsoft Graph and VTT. Scheduled
imports and `importMeeting` use the same Hub part import contract and existing graph operations.

The `meeting` view accepts `includeTranscript`, `segmentOffset` and `segmentLimit`. It paginates the shared Teams cues
together in part order, then by the original cue index.
Parts use the recording start, artifact creation time, or stable node order as available. Each part keeps its graph node ID, source ID,
properties and starting position in the combined timeline (`segmentOffset`). Each cue keeps its source
`captureId`, zero-based `segmentIndex` and original timecodes. When every recording start is known, the response also
provides timestamps relative to the first recording. Existing ticket links still address the original part and
local cue index. Private captures have independent timelines.

#### Additive meeting knowledge

A signed-in meeting reader with an active occurrence grant in project mode can use `createNode`, `connectNodes`
and `writeGraph` through MCP `mutate`. Use `writeGraph` for a batch that must commit together. Read the meeting and
ticket graph IDs before writing. Use the current `seriesRevision` from the `meetingSeries` view as `expectedRevision` for
writes to the imported occurrence. For evidence, use `captureId` and `segmentIndex` from the original shared
transcript part and its zero-based cue index.

```graphql
mutation RecordMeetingEvidence($meeting: ID!, $ticket: ID!, $revision: Int!, $capture: String!) {
  writeGraph(input: {
    nodes: [{
      label: "meeting_action", name: "Verify the rollout", key: "verify-rollout", ref: "action"
      parent: $meeting, expectedRevision: $revision
      typedProperties: { meeting_action: { description: "Check the deployed service." } }
      evidence: { captureId: $capture, segmentIndex: 11 }
    }]
    edges: [
      { from: { ref: "action" }, to: { id: $meeting }, label: "recorded_in", expectedRevision: $revision }
      { from: { id: $ticket }, to: { id: $meeting }, label: "discussed_in", expectedRevision: $revision
        evidence: { captureId: $capture, segmentIndex: 11 } }
    ]
  }) {
    nodes { id label name }
    edges { id label from to }
  }
}
```

The installed ontology defines which labels, relations and fields the caller can use. Connect person to meeting
with `attended`, meeting to project with `about`, meeting to document with `has_material`, and an action to its
owner with `owned_by`. Use the meeting graph ID as `parent` on new items and URL references to inherit the current
series reader access. A URL reference stores `url` on a `document` node and uses
`material:` followed by the lowercase SHA-256 of the UTF-8 URL as its key.

Clients migrating from `addMeetingKnowledge` can submit the same records through `writeGraph`. Resolve a legacy
ticket key to its graph ID and reuse existing item keys and original evidence coordinates.

Replaying the same request reuses the records and evidence. Reusing an item key with different content fails the
batch. Each item retains its original cue fingerprint. Its graph properties report `source_evidence_current: false`
when a later import changes or removes that cue. The write validates evidence against the shared transcript.

In project mode, a global graph administrator who already reads the meeting can call
`setMeetingWriteGrant(meeting:, person:, enabled:)` through MCP `mutate`. Use the meeting and person Crockford
graph IDs and a write claim. Set `enabled` to `true` to grant and `false` to revoke. The recipient needs an active
human login binding and current series reader access. Replacing the login binding requires a new grant.
Revoking a grant removes additive write access immediately.
Hub records the actor and claim for changes and returns `changed: false` on replay. The meeting series registration
continues to manage reader and snapshot import permissions. Private captures remain under their owner's ACL.

An upgrade clears earlier seed-issued authorizations. Reissue approved occurrence grants through Hub after rollout.

#### Private transcripts

A signed-in reader can attach their own transcript to an existing meeting. Use MCP `mutate` with a write
claim, the existing `series` and `occurrence` keys, and the transcript's stable `externalId`.

```graphql
mutation ImportPrivate($series: String!, $occurrence: String!, $transcript: GraphDomain_PrivateTranscriptInput!) {
  graphCommand(input: { importPrivateTranscript: { series: $series, occurrence: $occurrence, transcript: $transcript } }) {
    importPrivateTranscript { nodeId captureId unmatchedTickets { legacyId relation segmentIndex } }
  }
}
```

Send `segments` in the same format as a Teams capture. Optional `properties`, `embedding` and `ticketLinks` belong
to the private transcript. Each ticket link takes `legacyId`, `relation` and `segmentIndex`. Hub takes ownership
from the signed-in account. Repeating the import returns the same Base32 transcript `nodeId`.

To backfill a capture vector through MCP, send this command with the private transcript's Base32 ID.

```graphql
mutation Embed($series: String!, $occurrence: String!, $capture: ID!, $vector: GraphDomain_PrivateTranscriptEmbeddingInput!) {
  graphCommand(input: { setPrivateTranscriptEmbedding: {
    series: $series, occurrence: $occurrence, capture: $capture, vector: $vector
  } }) {
    setPrivateTranscriptEmbedding { nodeId dimensions }
  }
}
```

The vector takes `embedding` and `sourceSha256`, the lowercase SHA-256 of the UTF-8 compact JSON array of cue texts in
transcript order. Hub checks the digest under the owner's access before updating the vector. Reimporting with unchanged
cue text preserves the capture vector when the input omits it.

PostgreSQL row-level security protects the transcript, its graph node and edges, ticket evidence, and transcript
content including its properties and embeddings. The owner must remain a reader of the series. Other readers
continue to see the same meeting and its shared transcripts. The scheduled importer sees shared transcripts and
cannot read private evidence or include it in shared summaries. In circle mode the meeting import APIs are unavailable.

### Scheduled delivery import

Enable `deliverySync` with a signed `factory-tools` image digest. Its CronJob runs hourly at minute 17 UTC by default.
Add `hub-delivery` to `hub.callers` with its secret store key in `secrets.remoteKeys.callers`. That caller can only
publish a delivery import to the internal Hub API. The job needs HTTPS to the GitHub and Atlassian APIs and access to
`hub-service` on port 8000. Mount the source credentials through `deliverySync.remoteKeys`.

Set `deliverySync.config` with an optional project slug (`project`), GitHub repository names (`repositories`),
`github_app_id`, `github_installation_id`, and `jira_sites`. Each Jira site is keyed by its hostname and has a `cloud_id`
and a list of allowed `projects`. Install the GitHub App on the listed repositories with pull request read access.
Grant the Jira service account read access to those projects and an OAuth 2.0 credential scoped to Jira reads.

Each complete pass imports open pull requests, recent merges and their verified Jira and Replit references. The import
is additive and safe to repeat. Previously recorded relationships remain available as delivery history.
Repository membership belongs to the graph: with `project` set, the import places only a repository that never had
an `in_project` edge, and it never recreates a membership closed or moved through the graph. The import resolves the
project by its slug together with the home writer circle; a slug owned by another circle is an unknown project.
Set `deliverySync.suspend: true` before disabling the feature in an installation that retains untracked resources.

### Tracker sync

The Forge tracker below describes historical operation. In circle-scoped installations, use
[scoped Jira sprint polling](#scoped-jira-sprint-polling) for a read-only sprint mirror.

Two-way sync of hub tickets with the issues of an outside tracker; Jira Cloud is the only kind so far. It is off unless
the seed directory has `tracker.toml` (in the chart: `hub.seed.files`); without the file no worker runs and the routes
answer 404, so other installs are unaffected. Code: `services/hub/src/tracker.rs`, the outbox in
`services/hub/baseline/1003_tracker_sync.sql`.

```toml
kind = "jira"
# dry_run: read Jira and log every write instead of doing it (also the writes to the hub). live: write.
mode = "dry_run"
# The Jira Cloud site id: the API base https://api.atlassian.com/ex/jira/<cloud_id> and the site of the invocation token.
cloud_id = "00000000-0000-4000-8000-000000000001"
# The Forge app id: the audience of the invocation token.
app_id = "ari:cloud:ecosystem::app/00000000-0000-4000-8000-0000000000aa"
# Optional Jira Software sprint boards this installation is authorized to mirror.
sprint_boards = []
# Verified Hub login IDs with access to every board and issue covered by this mirror.
sprint_readers = []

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
mapped links when a link changed (a Jira link is removed only where the hub had that edge and closed it; Jira links
are not pulled, so any other link is left alone), the label `hub-ref-<account>-<code>`, the label `hub-cancelled`
with status cancelled, and the issue property `factory-hub` = `{install, hub_code, change_id, actor, actor_kind, owner,
claim}` from the last journal row. A ticket without `legacy_id` gets an issue: an issue with its hub-ref label is
adopted first, else one is created (summary, body as description, labels); the key is written to `legacy_id` as
`service:tracker`. At start every ticket of a mapped project is marked once, so issues a seed brought in get their
label and property; a project the worker never handled before first forgets the fields its marks collected, so the
first push does not write old hub values over newer Jira ones. Failures back off from 5 s to 10 min, a 429 waits for
`Retry-After`; the row keeps `last_error`. A push Jira will never take (a 400, no transition to the target status, an
issue gone or hidden from the app) closes the row with `last_error` starting `rejected:` and counts in the metric
`hub.tracker.push.rejected`. After a push the worker reads the issue once more, which picks up a Jira edit skipped while
the push was pending. Rows of unmapped projects stay pending and are never read. The tracker needs the baseline
migrations (`sync.dirty`, 1003): hub refuses to start with `tracker.toml` on `HUB_MIGRATIONS=chain`. The caller names
`tracker` and `jira` are reserved: their writes would carry the sync's own actor kinds.
A dry run leaves its rows pending and looks again every hour; `mode = "live"` takes them at once.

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
Links made in Jira are not pulled.

An install with a tracker must not also seed that tracker's project with `tickets/*.jsonl`: the seed owns the fields
of its rows and would set the synced values back on every start.

The hub pod needs egress to `api.atlassian.com` and `forge.cdn.prod.atlassian-dev.net` on 443, and the entrance must let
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

#### Jira Software sprint mirror

Set `sprint_boards` to the authorized Jira board IDs, for example `[11, 12]`, and `sprint_readers` to
the Hub login IDs of their authorized readers. Before enabling the mirror, independently verify each
reader's Jira access to all mirrored boards and issues, including Jira issue security. Remove readers
when their Jira access changes. Hub applies this installation-owned allowlist to the site, configured
boards and mapped projects. Removing the configuration revokes access to the retained history.
The mirror reads Jira with the same Forge app system token. It needs `read:board-scope:jira-software`, `read:sprint:jira-software`,
`read:issue-details:jira`, and `read:jql:jira`. To trigger reconciliation when a sprint changes, add a
separate Forge trigger pointing to the existing `hub-events` endpoint without the issue project filter,
and subscribe it to the sprint events:

```yaml
- key: hub-sprint-events
  endpoint: hub-events
  events:
    - avi:jira-software:created:sprint
    - avi:jira-software:started:sprint
    - avi:jira-software:updated:sprint
    - avi:jira-software:closed:sprint
    - avi:jira-software:deleted:sprint
```

Mapped issue events and the scheduled tick also reconcile. The mirror only sends Jira GET requests, including
in `dry_run` mode. Existing tracker push behavior follows the installation's tracker mode.

Query the generated GraphQL graph for `jira_sprint` and `jira_board`. Each node belongs to a Jira site and
keeps its Jira numeric ID as text. `visible_on_board` records each board that reports a sprint. `in_sprint`
connects matched Hub tickets from mapped Jira projects and keeps each separately observed assignment.
`first_observed_at` records when this installation first saw the assignment. `last_observed_at` records when
a later complete read first found it absent. It is null while the source still reports the assignment.
The initial import includes historical sprints and memberships still available through Jira. These observation
timestamps describe observations by this installation. `participates_in_sprint` connects the mapped projects
whose issues were observed.

A meeting source can declare planning or review references in the occurrence's import metadata:

```json
{"key":"jira_sprints","value":[{"site":"00000000-0000-4000-8000-000000000001","id":21,"role":"planning"}]}
```

The graph projects `plans_sprint` or `reviews_sprint` for explicitly identified sprints when both nodes are
visible to the reader. These relationships use exact source IDs, leaving ticket hierarchy separate.
Sprint mirrors are available in installations with circles disabled.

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

## Scoped Jira sprint polling

Factory can mirror one Jira board into one explicitly configured graph circle. This
worker is disabled unless `HUB_JIRA_SPRINT_CONFIG` points to a TOML file. It uses
a read-only Jira Cloud service account for the snapshot and separately verifies
delegated Jira credentials before granting each Hub reader visibility. The Jira
sprint data and ticket links require both current source proof and circle
membership, including when accessed from MCP. The worker sends only GET requests to the
Jira API.

```toml
bind = "0.0.0.0:9091"
signing_keys = ["<Restate public request identity key>"]
site = "00000000-0000-4000-8000-000000000001"
board_id = 11
circle = "engineering"
service_credentials_file = "/var/run/factory/jira-sprints/service.json"

[projects]
WID = "widgets"

[[readers]]
principal = "alice"
jira_account_id = "<verified Atlassian account ID>"
token_file = "/var/run/factory/jira-sprints/alice.token"
```

The service credentials JSON file supplies `client_id` and `client_secret`. Each
reader file supplies a rotating, delegated Jira access token for the verified
Hub-to-Jira account binding. Provision those files through the installation's
secret manager. Verify that readers can access `/myself`, the board, its sprints
and sprint issues on the source. Authorize the service account only to read the
selected data. The worker pins a reader token for each proof refresh. Proofs
expire after ten minutes, and an unavailable or denied delegated source
removes that reader's proof on the next completed refresh. Previously observed
issues are checked again through Jira's issue search so an issue leaving the board
does not by itself hide its history.

For Helm, set `hub.jiraSprintSync.secretName` to an existing Secret in the
installation namespace. Include `config.toml`, the service credentials JSON
and the delegated token files as separate keys. The chart mounts the Secret
read-only and creates the internal `hub-jira-sprints` service on port 9091.

Register the private HTTP/2 endpoint with a request-signing Restate installation,
then use its restricted ingress to invoke `JiraSprintSync/default/start`.
The object polls every five minutes and recognizes `JiraSprintSync/default/stop`.
An incomplete service snapshot leaves the last complete graph and membership
history intact. Reclassify any existing Jira records with the circle-policy
operator before attaching a previously populated source. A source already
assigned to a different site, board, project mapping or circle requires an explicit migration.

The test AppHost is `apphost/jira-sprint-sync-tests/apphost.cs`. Start it with
Aspire 17 or newer. It supplies isolated PostgreSQL and starts the same
synthetic HTTP and graph tests used in CI.

## Azure Blob backups

For keyless Barman Cloud backups set `backup.azure.credentials: workloadIdentity` and
`backup.azure.clientId` to the federated identity's client ID. Grant that identity access only
to the archive container and federate the installation namespace's `hub-db` service account.
First deploy with `backup.enabled: false`. Check the database pod's projected Azure token
and service account annotation before enabling backups. Then set `backup.destinationPath`
to the dedicated container URL and `backup.enabled: true`. Keep the archive path stable.
Verify the immediate base backup and WAL archiving, then restore to a separate cluster.
Existing installations default to `storageKey` and keep their ExternalSecret.
