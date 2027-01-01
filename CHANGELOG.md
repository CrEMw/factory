# Changelog

All notable changes to this project are documented in this file.

The format is based on Keep a Changelog 1.1.0, and this project adheres to Semantic Versioning 2.0.0.

## [Unreleased]

## [0.31.0] - 2027-01-01

### Added

- A selection of tickets is saved under a name, for its author or for a circle: `hub_view("Name","assignee=alice&view=list")`.
- The view Month shows tickets on the day they are due, and how many tickets were created and done in each of the last 12 weeks.
  `/api/ticket-page` filters by `due_from` and `due_to`, and `/api/ticket-weeks` returns the weeks.
- A ticket repeats: `hub_repeat(T,"P1M")` or the field on its page. When it is done, the next one is created with the next date,
  the same people, components and circle. There is never more than one open. Migration 1061.
- A ticket with the tag `template` is offered in the form for a new ticket, and any ticket has the link "new ticket like this".
- Fields that an installation declares for its tickets, such as `decl home_severity(ticket: hub_node, level: string)@"team" one`, show on
  the page of a ticket and change there, with a check of their type.
- The document list shows documents that nobody changed or checked for 30, 90 or 180 days, and a document has the button Still right.
  In the API it is `stale` of `/api/document-page` and `POST /api/document-check`. Migration 1062.
- A merged commit closes a ticket with the line `Closes: <code>` in its message, and `hub_commit` has the commits that name a ticket.
  They come with the document snapshot, in `commits` of `POST /api/documents/sync`. Migration 1063.

## [0.30.0] - 2027-01-01

### Added

- A ticket in work shows who took it, in which agent session and since when. In Datalog it is `hub_holder(T,Person,Session,Since)`.
  It is read from the journal, so tickets taken earlier show it too.
- `write_datalog` takes `session`, `model`, `effort`, `ultracode` and `why` again. The history of a ticket shows them.
- A ticket can wait for a person: `hub_waiting(T,"alice")` or the field on its page. The person is notified, also by the
  own agent, and the person's comment ends the wait.
- A due date: `hub_due(T,"2027-05-31")` or the field on the page. The assignee, the author and whoever set the date get one
  entry in the inbox a day ahead. A moved date reminds again.
- The page Mine: tickets that wait for your answer, that you or your agents have in work, and that are assigned to you.
- The ticket list filters by: can be started, waits for a person, overdue, no change for 14, 30 or 60 days. Cards show what
  blocks a ticket. In `/api/ticket-page` the filters are `waiting`, `holder`, `overdue` and `quiet`.
- The list view changes the status, priority or project of all ticked tickets.
- The filtered list downloads as CSV or Markdown.
- Dates and the journal in Datalog: `hub_created`, `hub_updated` and `hub_change` (migration 1060).

### Fixed

- Reading the journal of many tickets took seconds: the access rule ran as a function for every row, and Postgres compiled
  the rules before each long query. The rule is now checked once per query, and the hub connects with `jit=off`.

## [0.29.0] - 2027-01-01

### Added

- A ticket has a discussion on its page, in `/api/tickets/{code}/comments` and in Datalog: `hub_comment(T,Text)` writes and
  `hub_discussion(T,At,Author,Kind,Text)` reads. Both searches find the words of comments. Whoever reads the ticket reads
  them. The author withdraws a comment, and its text is then gone.
- The history of a ticket keeps the previous text of each change (migration 1059). The page shows the changed lines and
  restores the earlier text. In Datalog it is `hub_text_before(T,Field,At,Author,Text)`. Changes made before the migration have no text.
- The inbox: a new assignment to you, `@name` in a text or a comment, a comment or a new status on a ticket that you
  created or are assigned to, and answers after your comment. The menu shows the number of new entries. Your own changes
  are not listed. It needs a login bound to a person.

### Fixed

- Search finds capitalized words of every script. A database with locale C, the default of CloudNativePG, folds ASCII
  letters only, so a Russian word at the start of a sentence was not found. Migration 1059 computes the stored words again.

## [0.28.0] - 2027-01-01

### Added

- The ticket page edits the summary, the text and the tags. A save is refused when one of them changed meanwhile, for
  example when an agent added to the text. `PATCH /api/tickets/{code}` takes `if_updated_at` for this.
- The board and the lists reload every 15 seconds while the tab is visible, no card is being dragged and
  the form of a new ticket is closed.
- The search box of the ticket pages finds words in the text, with Russian and English stemming.

### Changed

- Search reads the words stored with each ticket and document (migration 1058). It split every text on each query. The
  migration rewrites both tables once.

### Security

- `minimatch` 11.0.25 in the development app host (CPU use on a crafted pattern).

## [0.27.1] - 2026-12-30

### Fixed

- A new version of an estimate or of the WSJF inputs closes the previous one through the index of its key. It checked
  the right to write on every live row, so a program with a few tickets ran out of time.
- A Datalog program that hits a limit says which one: the time of one statement, the time of the whole program or the
  number of facts. The code is logged. GraphQL answered 500 when the whole program ran out of time.

## [0.27.0] - 2026-12-29

### Added

- GraphQL `search` finds words in the tickets and documents that the caller sees, with Russian and English stemming
  and ranked results. The MCP `query` tool reaches it.

## [0.26.2] - 2026-12-23

### Security

- The hub image is built on distroless Debian 13: it has no shell or package tools, and no known vulnerability with a
  released fix. The hub-web image takes current Alpine packages and has no npm.
- `sqlx` 0.9.1 replaces 0.8.6 and removes `rsa` (Marvin attack, GHSA-c38w-74pg-36hr) from the lock file. The hub never
  compiled it.
- `cross-spawn` 7.1.2 and `minimatch` 11.0.13 in the development app host.
- Rust 1.100.1, Node.js 26.15.1, Helm 4.3.3 and yq 4.55.1. The tools image no longer has gitleaks, which nothing in it
  used.

## [0.26.1] - 2026-12-23

### Fixed

- A computed write locks only its own tickets and does so fast. It checked the right to write on every ticket and ran
  out of time.
- Computed and ordinary writes take the locks of tickets and private facts in one order, and a new link does not wait
  for a computed write of its tickets. They could abort each other.
- The rules of one program have up to 1000 matches and compute up to 256 KiB. The limit was per rule, and the size had
  none. A result over 8 MiB is refused in the database, before the hub loads it.
- The documentation shows how to begin an empty text without losing a parallel one, and says that `query` returns null
  for a field without a value.

## [0.26.0] - 2026-12-22

### Added

- `includes(Text, Part)` searches any text, and `read_datalog` takes `limit` and `after` for pages.
- `+head :- body.` in `write_datalog` writes computed facts once, for example to add to a text.
- `operation_id` in `write_datalog` makes the retry of any program safe.

### Changed

- Row security computes the access of the actor once per statement instead of once per row (migration 1056).

### Removed

- The MCP tools `search_tickets`, `get_ticket`, `create_ticket` and `append_progress`. Use `read_datalog`, `query` and
  `write_datalog`, which serve every type of object. Newest-first order of `search_tickets` has no replacement: rows
  come in the order of their values. Receipts of `append_progress` are not carried over, so check the ticket before
  retrying an append across the upgrade.

## [0.25.4] - 2026-12-22

### Added

- Search project tickets, read compact cards with links and create scored tickets over MCP.

### Changed

- Share visible ticket fields in project queries and restrict direct edge lookups by source.

## [0.25.3] - 2026-12-22

### Added

- Append ticket progress with `append_progress` over MCP. Retries reuse the original journal receipt.

## [0.25.2] - 2026-12-22

### Changed

- Read ticket fields and planning inputs by object ID before materializing single-object queries.

## [0.25.1] - 2026-12-22

### Added

- Set ticket effort and cost of delay through `write_datalog`. Effort changes preserve scheduling inputs.

## [0.25.0] - 2026-12-20

### Added

- Write private notes without a right in any circle: `hub_note("4r", "Call back").` A fact without a circle now needs
  only a visible predicate, and everyone who signs in sees the predicates that come with the Hub. Migration 1055.
- Register and bind a person by their verified Entra tenant and object IDs on the first sign-in through `/login`.
  This needs `AUTH_CF_ACCESS_ENTRA_TENANT_ID` and the `tid` and `oid` claims in the Cloudflare Access token.

### Changed

- A verified directory identity selects the sign-in account instead of the email. Somebody who gets a reassigned
  address is refused.
- People see and retire their own sign-in link even while their person has no circle.

## [0.24.1] - 2026-12-19

### Fixed

- With `applicationHA: true`, a rolling update of hub and hub-web no longer needs a third eligible node.
  One old replica stops first and the other one serves until the new pod is ready.

## [0.24.0] - 2026-12-19

### Added

- End a `write_datalog` program with one `?-` query to read the result in the same transaction.
  If the query fails, the write is rolled back.
- Name the circle in the fact: `discussed("4r", "6b")@"AI Team".` shares it, and `?- discussed(X, Y)@C.` reads it.
  A declaration and the head of a rule name their circle in the same way.
- Create and change tickets, and assert or withdraw links, as the facts you read: `ticket(T)@"home". hub_title(T, "Fix login").
  hub_project(T, "portal"). blocks(T, "6b").` A variable names a new ticket. Migration 1053.
- Read the title, project, text, priority and tags of a ticket with `hub_title`, `hub_project`, `hub_body`, `hub_priority` and `hub_tag`.
- Find an object by its name, title or key, and a ticket by its code or old key, with `hub_name(X, "ABC-1")`.
- Read each ontology relation as its own predicate, as in `?- blocks(X, Y).`
- Read the members and rights of a circle you own with `hub_member(U, C)` and `hub_grant(U, C, Right)`. Migration 1052.

### Changed

- Datalog reads tickets, links, handoffs, plans and meetings from their tables. Migrations 1051 and 1054 replace the stored copy
  of them with views and remove the comparison of the whole graph after each write. `datalog.fact` holds only the facts
  that people add. In the change feed one entry without a predicate, with the operation `change`,
  now stands for all changed objects. Read `changeCursor` again after the upgrade: an older cursor is refused.
- Follow links from a named object first, so that `?- hub_precedes("4r", Y).` no longer starts from every link.
- **Breaking:** `read_datalog` and `write_datalog` accept only `program`. The fields `limit`, `circle`, `sourceKey`,
  `private` and `claim` are gone, as is the text/plain form of the internal Datalog API.
- **Breaking:** a fact written without a circle is private to its author. It used to be shared. The result counts
  such facts in `private` and no longer has `sourceKey`.
- Withdraw or replace a fact whichever program wrote it, within the named circle or your own private facts.
- Number tickets and all other graph objects from one counter. A ticket and its node now have the same number.
  Migration 1051 moves the ticket nodes and the nodes that held a ticket number, and keeps every link, event and right.
  Saved decimal or short IDs of moved nodes can now name another object. New ticket numbers have gaps.
- **Breaking:** the number is the only ID of a node or an edge. GraphQL shows it in short Base32 and accepts no other
  spelling: decimal, RFC 4648 and UUID inputs are refused. Migration 1051 drops the UUIDs. An older Hub cannot run on
  the migrated database and the image cannot be rolled back. Back up the database first, stop the old Hub, migrate,
  then start the new one. The circle of a team or a person
  takes the ID of that object, without the `node-` prefix. Migration 1051 renames it in the database. Replace `node-` circle IDs
  in `circle-policy.json` in the same rollout, the old form is refused.
- Use the same short Base32 ID in Datalog as in GraphQL, as in `hub_status("4r",S)`. The migration rewrites existing
  facts and rules.
- **Breaking:** GraphQL serves only the Datalog catalog, and MCP `mutate` and all GraphQL mutations are gone. `nodes`, `nodeByReference`,
  `graphView` and `graphCommand` no longer exist. Agents write tickets, links and circles with `write_datalog`. Ticket history,
  the next task, plans, estimates, documents and the mailbox stay on the web pages and have no MCP replacement yet.
  An agent can no longer create or complete a handoff or register a team.
- **Breaking:** a link has no ID in Datalog: `hub_edge(X, "blocks", Y)` has three places. Migration 1051 rewrites stored
  facts and rules, and stops if a rule uses the ID of a link.
- **Breaking:** change circles with the facts you read: `hub_parent`, `hub_member` and `hub_grant`, or `retract`. The
  commands `hub_circle_create`, `hub_circle_member` and `hub_circle_revoke` and the predicate `hub_policy_revision` are gone.
- A circle in a program is its ID or the name of its team. Only a circle policy admin can rename a team.
- **Breaking:** a withdrawal of a fact that is not there is a conflict, and nothing of the program is written. A program
  can use it to change a value only if nobody else did.
- **Breaking:** claim a handoff with `retract hub_queued(H, Destination).` and record its delivery with `hub_accepted`, `hub_delivered`
  and `hub_acknowledged`. `hub_handoff_step` is gone.
- Every writer may link what they can see, also with relations that allow no cycle or only one link, such as `blocks` and `part_of`.
  Before, this needed sight of every circle. A refused cycle shows its path only to those who see every circle.

## [0.23.1] - 2026-12-17

### Fixed

- Speed up edge reads under row security. Reading a few thousand edges took about 1.5 seconds. The edge policy
  ran the full node policies twice for every edge. Migration 1045 checks both endpoints in one statement,
  and the same edges stay visible. The circle check also computes the scope labels once.

## [0.23.0] - 2026-12-17

### Added

- Create a circle with `write_datalog` and manage direct member, agent and co-owner grants.
  Migration 1043 assigns a namespace to owned team circles without changing existing grants.
- Opt in to classified graph snapshots via the Datalog seed. Migration 1042 adds source checks
  for facts and journal entries, with recursive dependencies and per-meeting Teams totals.

### Fixed

- Speed up the component list, which took about 8 seconds with a few thousand edges. Row policies checked
  the node kinds of every edge with a scan of all node kinds. Migration 1044 reads each node kind by its key,
  and the same rows stay visible. The list now counts the tickets once per component.

## [0.22.0] - 2026-12-15

### Changed

- Remove native GraphQL `applyDatalog`. Use MCP `write_datalog` with the same program, circle,
  source key and privacy setting plus a write claim. Queries and subscriptions keep `@datalog`.
  After migrating legacy clients, set `HUB_GRAPHQL_READ_ONLY=true` on Hub Web to retire `mutate`.

## [0.21.0] - 2026-12-15

### Added

- Add an opt-in Datalog catalog, typed facts, rules, commit-ordered subscriptions and generated Rust GraphQL
  for new data via `@datalog` on the existing MCP tools. Migration 1041 leaves existing domains in place.
- Add `read_datalog` and `write_datalog` for plain Datalog text on MCP. A read may use request-local
  facts and recursive rules. A write commits the program atomically with the caller's claim.

## [0.20.1] - 2026-12-10

### Fixed

- Compute the actor's visible circles once per statement instead of once per row. Row policies called the circle
  walk for every row, so a page that read a few thousand graph nodes took seconds and blocked the database CPU.
  Statement triggers on the circle, membership, anchor, node, person and login tables reset the result inside a
  transaction. Migration 1040.

## [0.20.0] - 2026-12-10

### Added

- Declare the circle policy, its admins and the classification of unlabeled facts in the optional seed file
  `circle-policy.json`. `hub migrate` applies it as the schema owner before the domain seeds, so a GitOps
  installation starts without a manual MCP command. A repeat run adds no revision. Migration 1039.
- Grant MCP agents write access per circle membership with the optional `agentWrite` flag of the circle policy. An agent
  writes only where its login has both `canWrite` and `agentWrite`. Migration 1038.
- Serve the domain routes under circle authorization: tickets, ticket fields, estimates, WSJF, scopes, plans, `next`,
  backlog, ticket pages, documents, people, components, meetings and the mailbox. Each route runs in a transaction with
  the signed-in actor, and row-level security decides what it reads and writes.
- Recompute scope plans in the background as the plan service actor. It reads only facts of the home circle and
  writes only derived plan tables.
- Apply the `repositories.toml`, `people.toml`, `components.toml` and `scopes.toml` seeds in `hub migrate` as the
  schema owner. New domain records without labels land in the home circle.
- The circle policy command in `hub-web` accepts the optional `agentWrite` membership flag next to `agentRead`. It
  defaults to `false`.

### Changed

- Bind document sync to the registered `docs-<repo>` caller in the database. New documents land in the home circle.
  Document sync links only tickets of the home circle.
- Show a scope's plan, baselines and fever chart to readers of its root ticket. Refuse a baseline whose approver sees
  planning relations beyond the root ticket's circles.
- Require a direct home circle membership for the user mailbox exchange, the feed and the key list. A user exchanges
  only for its own login. Key owner checks read other logins' bindings in the database instead of through row security.
- Allow relations with account-wide cycle or cardinality rules only for an actor who sees every active circle.
- Keep the tracker sync and the delivery graph import off under circle authorization.
- `hub-web` keeps the planning and content views and commands in a circle schema. Tickets, estimates, WSJF, backlog,
  next task, plan, documents and the agent mailbox are available through `graphView` and `graphCommand`. Meeting
  operations stay out of a circle schema.
- `hub-web` page loads send the signed-in person as the actor. Hub can then apply circle authorization to page reads.
  A request without a session still goes without an actor.

## [0.19.0] - 2026-12-10

### Added

- Use a person or virtual team graph node as a circle's anchor. A personal circle follows the person's verified active
  login. A virtual team can keep a reviewed roster of person nodes before those people have signed in. Roster entries
  grant read access after a verified login is bound, and can be revoked through the same audited circle policy command.
- Register virtual team nodes through the standard graph node creation operation under the circle-policy operator's
  existing authority. Team registration leaves membership to the explicit circle policy grant.

### Changed

- Keep active node anchors and original source permissions in the graph authorization path, including subscriptions.
  Existing home and named circles remain usable during a staged transition.

## [0.18.0] - 2026-12-10

### Added

- Mirror Jira boards, sprints and sprint memberships into the property graph with opt-in, read-only polling on a
  signed Restate schedule. Readers need fresh delegated Jira proof as well as circle access. Migrations 1032 and 1033.
- Create and update projects through `createNode`, `updateNode` and `writeGraph` with the circle write checks of other
  writable types. Only a writer of the home circle creates a project; its circle labels may narrow who reads it. The project key is its slug, required on creation and immutable; tickets, the document registry,
  plans and flows keep referring to it.
- Connect a repository to one or more projects with `connectNodes` (`in_project`) and close a membership with
  `disconnectEdge`. A closed membership stays in the edge history.
- `disconnectEdge` works with scoped edge IDs: a writer can close an edge it could connect.
- Declare installation property definitions such as `project.code` in the optional seed file `ontology.json`.
  `hub migrate` applies it as the schema owner and journals each added revision; a repeat adds nothing.
  Migration 1034.

### Changed

- `project` in `delivery.json` and in delivery imports is optional. Without it the import adds only repositories,
  pull requests and their sources. With it, a repository that never had a project membership is placed in that
  project once; a membership closed or moved through the graph is not recreated.
- The `hub-seed` ConfigMap syncs in wave -2 and is mounted into the `hub-db-migrate` Job.

## [0.17.0] - 2026-12-10

### Added

- Manage circle structure, memberships and fact classification through an audited, versioned GraphQL command.
  An installation-authorized operator can initialize or repair policy through MCP while graph access is denied.

### Changed

- Require circle authorization for graph access. Installations need a valid home circle and a reviewed
  classification of existing data. Unclassified facts are hidden by PostgreSQL row-level security. Access to
  classified nodes, edges and subscription events also requires the applicable source permissions.
- After migration, older Hub images still require circle authorization on the migrated database.
- Legacy API routes return HTTP 403, including routes used by browser ticket and planning views and source adapters.
  The runtime skips startup imports, planning and tracker sync. Scoped graph reads, supported writes and
  subscriptions use the shared GraphQL API.

## [0.16.0] - 2026-12-10

### Added

- Register directory-backed people through standard graph writes with a stable Entra tenant and object identity.
  Registration adds no sign-in binding, membership or grant.

### Changed

- Require matching verified directory identity before linking a new sign-in to a person. Keep existing sign-in bindings.
- Generate typed domain views and commands from module declarations and expose them through `graphView` and
  `graphCommand`. Migrate the browser meeting views and retire the individual domain fields from GraphQL.
- Use shared graph operations to resolve established node references, connect directed edges and close writable edges.
  Keep the existing REST contracts for signed source adapters and compatibility clients.

## [0.15.0] - 2026-12-10

### Added

- Commit related graph node and directed edge writes together through the ontology-driven `writeGraph` mutation.
  Stable record keys and original transcript coordinates preserve graph identities on replay.

### Changed

- Use standard graph writes for evidence and records on imported meetings, under the existing occurrence grant and
  source visibility policies. Migrate `addMeetingKnowledge` callers to the common contract and retire the mutation.

## [0.14.0] - 2026-12-10

### Added

- Manage audited, occurrence-specific meeting write grants through MCP. Generic graph writes support selected
  meeting metadata relations under the same reader and writer policies.
- Expose canonical ticket WSJF and project-scoped readiness through the generated graph. Governed work requires an
  explicit intent, completion criteria, reviewed dependencies and evidence before closing.
- Schedule project resource capacity and outages in the existing Critical Chain planner. Derive stage history, WIP and
  delivery lead time from ticket events and confirmed blockers.
- Record structured handoffs and mirror authorized Jira sprint membership with source history.

### Changed

- Replace seed-issued occurrence grants with explicit Hub authorizations tied to the recipient's active login.
- Publish lowercase Crockford graph IDs and expose typed graph writes and subscription values from the ontology.

## [0.13.1] - 2026-12-09

### Added

- Add meeting-scoped graph records and public ticket evidence through a version-checked MCP mutation. Records
  inherit their meeting's current reader access, and imports can replay without duplicating records or edges.

### Changed

- Read one shared Teams transcript and paginated timeline per meeting occurrence. Existing part node IDs
  resolve to the shared transcript while its source parts, timecodes and ticket evidence remain available.
- Preserve omitted vectors across unchanged meeting imports and keep registration metadata installation-owned.

## [0.13.0] - 2026-12-09

### Added

- Let assigned circle owners edit the ontology within their own circle. Direct `can_schema` grants still support
  delegated editors, and MCP sessions require `agent_read`.

## [0.12.0] - 2026-12-09

### Added

- Add PostgreSQL row-level security for graph nodes, edges and meeting evidence. A reader can import a private
  transcript into a shared meeting and retain exclusive access to that transcript and its ticket evidence.
- Let granted editors declare graph types, edge shapes and typed properties through the GraphQL ontology mutation.
  Circle declarations apply to their own scope. Replaying a declaration leaves the revision unchanged.

### Changed

- Use compact Crockford Base32 for public node and edge IDs in GraphQL, MCP and graph views. Existing decimal,
  UUID and RFC 4648 inputs still resolve to the same records.

## [0.11.0] - 2026-12-09

### Added

- Import meeting snapshots through GraphQL and MCP with an explicit per-series grant. Retain timestamped
  ticket mentions until the corresponding ticket arrives.

### Changed

- GraphQL and MCP return public node IDs in Base32. Existing node ID formats are still accepted as input.

## [0.10.2] - 2026-12-09

### Fixed

- Check graph subscription access for each event so an old page cannot continue emitting after access is revoked.
- Restrict the Hub database role's access to event, cursor key, circle and ontology administration tables.
- Restore built-in graph reference rows when adopting an older database, including interrupted adoptions.

## [0.10.1] - 2026-12-08

### Fixed

- Committed graph changes reach subscriptions while earlier transactions are still open. Existing cursors resume
  with their original history cutoff.

## [0.10.0] - 2026-12-08

### Added

- An optional single-home circle model with inherited read access and direct write grants. The Hub applies circle
  labels to graph data, ontology, and subscription events.
- PostgreSQL enforces declared property types and required values in the applicable circle. Installation owners
  can register new graph types and properties in the catalog.

### Fixed

- The local Aspire stack signs requests between the web service and Hub and uses their runtime database roles.
- Local MCP verifies OAuth tokens using the keys served by the configured development origin.

## [0.9.0] - 2026-12-08

### Added

- An opt-in delivery CronJob reads GitHub pull requests and verifies Jira references with read-only machine credentials.
  The internal importer adds verified delivery relationships without restarting the Hub.

## [0.8.0] - 2026-12-08

### Added

- The Hub generates a GraphQL schema from its graph ontology and serves queries, mutations and subscriptions. Graph
  subscriptions replay authorized changes using opaque cursors. The web endpoint also supports GraphQL over SSE.
- Graph nodes and directed edges have JSON properties. Meeting and transcript nodes and relationships retain the reader
  scope of their series.

### Changed

- The MCP server exposes `query`, `mutate`, and `subscribe` for GraphQL operations. Agent mutations retain write provenance.

## [0.7.0] - 2026-12-08

### Added

- The Hub graph can own meeting series bindings and reader grants. The scheduled job reads its series from the graph,
  and authorized readers can list series before their first occurrence is imported.

## [0.6.0] - 2026-12-08

### Added

- An opt-in meeting sync job imports declared recurring Teams meetings, versioned transcripts, timestamped ticket evidence,
  typed properties and embeddings. The Hub web interface and MCP expose meeting evidence to the series' authorized readers.

## [0.5.0] - 2026-12-08

### Added

- The MCP `get_graph` delivery view lists repositories, pull requests, Jira issues and Replit tasks. Migration
  `1004_delivery_graph.sql` adds the node and relationship types. The optional `delivery.json` installation seed
  imports verified references and owns their relationships.

## [0.4.0] - 2026-12-04

### Added

- Two-way tracker sync with Jira Cloud, off unless the seed directory has `tracker.toml` (docs/configuration.md,
  "Tracker sync"). The baseline migration `1003_tracker_sync.sql` adds the outbox `sync.dirty`: every journal row marks
  its ticket, except rows of the seed, `service:tracker` and `service:jira`. A worker pushes summary, status (a
  transition by target status name), mapped links, the labels `hub-ref-<account>-<code>` and `hub-cancelled` and the
  issue property `factory-hub` with the write's provenance, and creates an issue for a hub ticket of a mapped project
  (adopting one with its hub-ref label first) and writes the key to `legacy_id`; `mode = "dry_run"` only logs. Forge
  Remote calls `POST /api/jira/forge/events` and `/tick` on hub-web (no session), hub checks the Forge Invocation
  Token and applies the current issue as `service:jira` when it is newer and the ticket has no pending push. The app
  system token from those calls is the only Jira credential and lives in memory.

## [0.3.0] - 2026-12-04

### Added

- Ticket seed keyed by an external key. `tickets/*.jsonl` in `HUB_SEED_DIR` (and so in `hub.seed.files`) lists
  tickets of an outside tracker by `legacy_id`; the new baseline migration `1002_import_tickets.sql` adds
  `graph.import_tickets`, which creates a ticket for a new key (the hub assigns the code), updates only the fields
  that differ for a known key, never deletes, sets `imported_updated_at` and reports created, updated, unchanged and
  errors. A repeated import writes no journal row. The seed owns the fields a row carries: a hub edit to one of them is
  set back on the next start. Rows the database refuses count in the metric `hub.seed.tickets.errors`.
- OIDC sign-in can be pinned to one Microsoft Entra user: `AUTH_OIDC_ENTRA_TENANT_ID`, `AUTH_OIDC_ENTRA_USER_ID` and
  `AUTH_OIDC_ENTRA_USER_EMAIL`. The verified ID token's `tid` and `oid` must match, and the configured email becomes
  that user's hub identity. The issuer must be the tenant-specific v2.0 issuer.

### Changed

- `graph.import_links` resolves a link end that is not a hub code by `tickets.legacy_id`, so `links/*.jsonl` can name
  seeded tickets by their external key. An end that is the hub code of one ticket and the `legacy_id` of another is
  skipped with reason `ambiguous_src` or `ambiguous_dst`.
- Seed links accept `relates_to` and `duplicates` besides `blocks` and `part_of`.
- With OIDC configured, an anonymous browser navigation to a protected page is redirected to `/login/fresh` and
  returns to the requested path after sign-in. API and other non-document requests without a session or entrance
  identity still get 401.

### Security

- Better Auth no longer accepts an ID token posted by the client to `/api/auth/sign-in/social` or
  `/api/auth/link-social`; OIDC sign-in only goes through the provider redirect. A captured ID token could otherwise
  be exchanged for a 30-day, fresh session.

## [0.2.0] - 2026-12-04

### Added

- Write provenance. Every journal row (`ticket_change`) and every estimate and WSJF version has a `meta` column
  (migration `1001_actor_meta.sql`, the first after the baseline). hub fills it from the new header
  `x-hub-actor-meta`, which only hub-web may send with a human or agent actor (403 from other callers, 400 when it is
  not a JSON object of at most 4096 bytes). hub adds the owner: the person bound on `/people` to the sign-in behind the
  actor. An agent whose sign-in is bound to no person still writes; its rows carry `owner: null` and
  `owner_unbound: true`, and hub logs a warning. Enforcing the binding comes later.
- `GET /api/tickets/{code}/history`: the journal rows and the estimate and WSJF versions of a ticket, newest first, at
  most 200, each with its actor and meta. The ticket page shows them in a new History section, and the MCP tool
  `get_ticket` returns them with `history: true`.

### Changed

- The MCP write tools (`create_ticket`, `update_ticket`, `set_ticket_fields`, `link_tickets`, `unlink`,
  `set_estimate`, `set_wsjf`) require `claim.why`, the reason for the write (1 to 1000 characters, so a non-ASCII reason still fits the 4 KiB meta limit). `claim.model`,
  `claim.effort`, `claim.ultracode` and `claim.session` are optional. hub-web sends the claim with the OAuth client id
  of the agent. The page labels these fields as stated by the agent. MCP clients that do not send `claim` get a
  validation error.

## [0.1.7] - 2026-12-02

### Changed

- A person who came through the entrance (Cloudflare Access, tailnet) without a hub session is the actor of ticket
  forms (links, estimate, WSJF, components) through their Better Auth account, found by email or created on first
  sight. Such an actor is never fresh: mailbox key decisions and login binding still need `/login/fresh`.

## [0.1.6] - 2026-12-02

### Security

- hub-web requires a person on every request: a Better Auth session or the identity the entrance sends with this
  request (Cloudflare Access JWT, tailnet user headers). Other requests get 401; before, pages and form actions served
  anyone who reached hub-web past the entrance. Health, `/mcp`, the mailbox, Better Auth, OAuth discovery and the
  sign-in pages stay open. An install whose browsers come only through OIDC now needs a session for pages too.

## [0.1.5] - 2026-12-02

### Changed

- The `hub-db` Cluster image is pinned by digest through the new value `db.image`, by default
  `ghcr.io/cloudnative-pg/postgresql:18.7-standard-trixie` (the deprecated `system` flavour is no longer used; pgvector
  is included). Upgrading restarts the database pod; with `db.instances: 1` the hub is briefly unavailable.

## [0.1.4] - 2026-11-28

### Added

- Optional PodMonitor for the `hub-db` Cluster: `db.podMonitor.enabled` (false by default) and `db.podMonitor.labels`,
  so a cluster Prometheus that selects PodMonitors by label can scrape the CloudNativePG exporter.

## [0.1.3] - 2026-11-28

### Fixed

- The agent mailbox feed on narrow screens: the message text takes a full-width line under the time and the agent
  instead of a narrow column beside them.

## [0.1.2] - 2026-11-27

### Fixed

- Cluster `hub-db` with `backup.enabled: false` no longer renders a null `spec.plugins` (rejected by schema
  validation such as kubeconform): it renders an empty list.

### Removed

- The empty `/seed` directory in the hub image: installation seeds come only from chart values (`hub.seed.files`).

## [0.1.1] - 2026-11-27

### Added

- `hub.seed.files` in the chart values: installation seeds as `{<path>: <content>}`, rendered into the ConfigMap
  `hub-seed`, mounted at `HUB_SEED_DIR` with `HUB_SEED_REQUIRED` true; a changed seed rolls `hub`.

### Security

- `hub-web`: markdown-it 15.0.3 (was 15.0.1).
- `apphost`: minimatch 11.0.1 for the linter dependencies (was 10.2.6).

## [0.1.0] - 2026-11-27

### Added

- Initial public release of the ticket hub engine under the Apache License 2.0.
- `services/hub`: the hub service in Rust on Postgres: tickets and their link graph, people, components, plan
  scopes, document repositories, and an agent mailbox.
- Database migrations embedded in `hub` and applied with `hub migrate`; `HUB_MIGRATIONS=baseline` selects the
  single-file baseline in `services/hub/baseline` (see `docs/migrations.md`).
- Seed import from `HUB_SEED_DIR`, with a neutral example in `examples/seed`.
- `hub-web`: the SvelteKit web UI with Better Auth login, an OAuth provider and an MCP endpoint, in English and
  Russian.
- `apphost/apphost.mts`: an Aspire AppHost for local runs and the source of the Helm chart.
- `deploy/chart`: a Helm chart generated by `tools/chart.sh` from the AppHost and `deploy/overlay`, with neutral
  defaults in `deploy/overlay/values.yaml`.
- `tools/check.sh`: one entry point for all checks.
