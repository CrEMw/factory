# Native Datalog in Hub

Migration 1041 adds typed predicates, facts, clauses and a commit-ordered journal to PostgreSQL.
A native assertion is authoritative on its own. It needs no entry in `graph.node` or `graph.edge`.
The Rust compiler translates rule bodies to parameterized SQL in the reader's transaction.
GraphQL types and relations come from the visible predicate declarations. A unary predicate of
scalar keys defines an object, a binary predicate links values, and `one` makes the last value
functional for a given key and source. An entity type checks the key representation. It does
not assert that the entity exists.

## Send Datalog text over MCP

`read_datalog` takes a `program` string and an optional `limit` (default 100, maximum 1000).
End with one `?-` query. Any preceding facts and rules apply only to this request. Use fresh
predicate names for them. A reader can compute a transitive closure without write or schema
permissions. For example, this self-contained program returns `b` and `c`.

```json
{
  "program": "link(\"a\",\"b\"). link(\"b\",\"c\").\nreach(X,Y) :- link(X,Y).\nreach(X,Z) :- reach(X,Y), link(Y,Z).\n?- reach(\"a\",Y)."
}
```

The result is `{"columns":["Y"],"rows":[["b"],["c"]],"truncated":false}`. The temporary
predicates never enter the catalog or journal. Each stored input is filtered for the caller.
Declarations, retractions, constraints and overriding visible predicate names are rejected.

When the managed graph catalog is enabled, each visible ontology node kind supplies
a read-only unary predicate. For example, `?- ticket(T).` returns the same IDs as
`?- hub_kind(T, "ticket").` with the same row restrictions and result limit.
Use `{ ticket { id } }` in GraphQL. A visible type with no instances returns no rows.
A new type such as `flight_ticket` gets its own predicate on the next request.
No new facts are stored. Use `hub_kind` for names reserved by the language or Hub,
or when an existing predicate or generated GraphQL name takes precedence.

`write_datalog` takes a program of declarations, facts, persistent rules or exact withdrawals.
For shared facts and rules you can send just `program` when you have exactly one writable
schema scope. Otherwise select it with `circle`. For example:

```prolog
discussed("AIM-1057", "5VE", 29).
discussed("AIM-1119", "5VE", 30).
meeting_ticket(M, T) :- discussed(T, M, _).
```

With a single editable scope, read back with `?- meeting_ticket("5VE", T).`.
With multiple scopes use the full predicate name from the catalog. Local names are qualified
with the selected namespace. Quoted IDs are string values. This creates circle assertions,
without changing imported evidence or resolving a segment to a capture. Replay the same text
in the same circle for the same SHA-256 source key. MCP supplies a default journal reason.
Use the explicit form for private data, declarations, retractions, policy changes, and
stable source identity across edits.

For a circle `home` with namespace `home`, send the following arguments to create a predicate
and assert one fact. Reuse the source key on retries.

```json
{
  "program": "decl home_link(src:string,dst:string).\nhome_link(\"a\",\"b\").",
  "circle": "home",
  "sourceKey": "sample:links",
  "claim": { "why": "Record the sample dependency" }
}
```

The result is `{"sourceKey":"sample:links","statements":2}`. The count describes accepted
statements, including replays. For personal facts add `"private": true` and use an existing
predicate. The owner comes from the signed-in user.

A write may end with one `?-` query. It runs after the write in the same transaction, under the
caller's row access, and adds `columns`, `rows` (up to 100) and `truncated` to the result:

```prolog
home_link("b", "c").
?- home_link("b", Y).
```

If the query is invalid or fails, nothing is written. The query does not change the generated
source key. Temporary rules are for `read_datalog` only. A rule in a write is stored.

## Plain UTF-8 requests on the internal Hub API

Authenticated Hub callers can POST a program as `Content-Type: text/plain` to
`/api/datalog/read` (default limit) or `/api/datalog/write`. For a write supply
exactly one each of `X-Hub-Circle`, `X-Hub-Source-Key` and `X-Hub-Private`
(`true` or `false`). The caller, signed actor, agent claim, limits and RLS are
the same as for JSON. Responses remain JSON. This does not expose a new public
endpoint or change the MCP JSON-RPC envelope.

## GraphQL compatibility and subscriptions

The native catalog is the only public schema. The operation directive `@datalog` is optional. The same syntax works on
the authenticated GraphQL endpoint. The web transport selects the operation and checks its
budget. Hub checks the operation kind, caller, actor and permissions, then runs the operation
with `async-graphql`.

Native GraphQL supports queries and subscriptions only. Send the contents of
[transcripts.dl](../services/hub/examples/transcripts.dl) to `write_datalog` as `program`
with `circle: "home"`, `sourceKey: "sample:schema"` and a reason in `claim.why`.

Use a stable source key for each import. For example, submit these facts with source
`sample:shared` after the declarations.

```prolog
home_segment("m","shared","first",0).
home_segment("m","shared","second",0).
```

Send `home_segment("m","personal","capture",0).` separately with `private: true` and a
different source. Both parts count toward one shared transcript. The personal fact and
its events also require the original signed-in actor. Never put personal content in shared
declarations, rules or a shared assertion. A private program can only change facts.

```graphql
query @datalog {
  changeCursor
  predicates { name declaration rules }
  homeHasTranscript(meeting: "m") { transcript }
  homeTotal(meeting: "m") { transcript segments }
  askDatalog(query: "?- home_total(M,T,N).", limit: 50)
}
```

`askDatalog` accepts the same temporary rules and final goal as `read_datalog`.
Use standard introspection with `query @datalog { __schema { queryType { fields { name } } } }`.
Read the cursor before waiting for a change. Subscribing to a rule also watches the facts it uses.

```graphql
subscription Watch($cursor: String!) @datalog {
  changes(after: $cursor, predicate: "home_total") { cursor predicate kind op }
}
```

Each event invalidates a read. Fetch current results as the authorized reader. Resume with
the last delivered cursor after a disconnect. Native cursors are bound to actor and actor
kind and are separate from graph cursors. The Hub stream ends after 60 seconds. MCP waits
up to 20 seconds for one event.

## Access and replay

- Schema changes require write and ontology-edit rights in that circle. Predicate and inverse
  names start with its registered namespace and an underscore. Dependencies must be visible to
  the audience. Existing definitions are immutable. Define a new predicate to change a rule.
- The current write grant is required for facts, including the agent write grant for MCP.
  PostgreSQL enforces circle and owner visibility before aggregation and for each notification.
  The access model uses Hub circles. Standalone Datalog access declarations, persisted
  constraints, bulk retractions and writes to derived predicates are rejected.
- Each `write_datalog` call commits or rolls back as a unit. Replaying a fact
  with its original audience, source and tuple adds no event. Use `retract home_segment("m","shared","first",0).`
  with the original source for an exact withdrawal. Omission does not delete data.
  Supply at most one change per key in a program. For `one`, a replacement affects only this
  source and audience. Conflicting visible values from different sources fail a single-value
  read instead of silently picking a winner.
- Hub limits writes to 256 KiB, reads to 32,000 UTF-8 bytes and programs to 4096 statements.
  Recursive steps cannot concatenate strings. Keep opaque IDs as strings. Scope UUIDs use the existing
  lowercase Crockford codec.

## Existing installations

The native catalog starts empty. With baseline migration 1042, put the following
in `datalog.json` in the installation seed directory to reconcile classified graph records
on each `hub migrate`. Leave the file out to skip this step.

```json
{"graph":"classified"}
```

The owner imports one repeatable snapshot after the domain seeds. The
[declarations and rules](../services/hub/src/datalog/graph.dl) use the regular compiler.
The [source mapping](../services/hub/baseline/1042_graph_facts.sql) preserves scoped Crockford
IDs and source keys. It reads active nodes, confirmed open edges with both endpoints,
ticket status, captures, timed segments and ticket evidence. Records without labels or writer
circles stay in the original store, invisible until explicitly classified. Neither membership
nor classification is granted by the import.

Use `read_datalog` to find transitive dependencies or count Teams segments across parts.

```prolog
?- hub_precedes(X,Y), hub_status(X,S).
```

```prolog
?- hub_teams_total(Meeting,Count).
```

Count only visible rows. Absence of a visible dependency is not proof of readiness.
An evidence tuple joins to a segment by part and zero-based index. Original text,
vectors, properties, aliases and historical revisions stay with the source. GraphQL
publishes the same declarations under `@datalog`. Source facts and rules are immutable
to MCP writers. Use separately named native rules to extend them.

With migration 1046 a managed catalog also follows source writes at commit.
The source transaction and its fact and journal changes succeed or fail together.
Multiple statements normally reconcile once, using the final state. A replay
emits no new events. The database still verifies the complete source tuple under
reader RLS for both facts and events, including private captures and edge endpoints.
A revoked or withdrawn tuple cannot deliver a delete payload through this filter.
Requery after a policy change. Removing the seed does not turn off an existing
managed catalog. Installations without managed predicates skip reconciliation.

Reconciliation compares the classified graph with its managed facts under a
single writer lock. Large graphs increase commit time. A stale repeatable-read
writer may receive SQLSTATE 40001 and must retry the entire transaction.
Native predicates do not participate in this comparison.

Before switching an existing domain, reconcile both directions on an authorized snapshot and
its subsequent changes. Check IDs, aliases, evidence, vectors, subscriptions and the results
seen by each audience after revocation. Switch one writer at a time only after proving how to
replay subsequent native changes back into the previous writer. Until then keep existing
clients on the original contract. Rolling back the image preserves the native tables but
an older server cannot serve new native data.

## Planning and dispatch

Migration 1047 projects the initiating user’s active handoff destination and
delivery state as `hub_dispatch(H,State,Destination,Circle)`. See
[dispatch and retries](configuration.md#cross-session-handoffs).

Migration 1048 publishes the current story points as `hub_effort(T,P)` and
the three delay inputs as `hub_delay(T,B,C,O)`. The read-only rule
`hub_wsjf(T,S)` returns the planning score in hundredths when both inputs
are present. The same value is available in GraphQL through `hubWsjf`.
No calculated score is stored. The planning forms still edit the inputs.

## Circle ownership

Migration 1049 lets a signed-in reader join their own membership and visible hierarchy
with authorized graph data. Use the same `read_datalog` tool. For example, find tickets
whose responsible circle is one of your effective circles:

```prolog
mine(T, C) :- hub_belongs(_, C), hub_ticket_circle(T, C).
?- mine(T, C).
```

- `hub_member(Principal, Circle)` is direct membership for the current identity only.
  It includes eligible team rosters, personal-circle ownership and agent read restrictions.
- `hub_parent(Child, Parent)` requires visibility of both endpoints.
- `hub_belongs(Principal, Circle)` follows the parent relation recursively from direct
  membership. A parent has no implicit read access to a child.
- `hub_ticket_circle(Ticket, Circle)` identifies the writer circle. The ticket's labels,
  owner and source checks still apply. The writer circle alone grants no permission.

The first three predicates are request-local. They are read-only and have no independent
change feed. Query again after a grant or revocation. After conversion membership lives in
protected internal facts, with no second roster. Reader rules cannot change RLS or grant
permissions. Submit a policy change separately with the previous revision.

Read `?- hub_policy_revision(R).` with MCP `read_datalog`. Send one ground fact per
`write_datalog` call with a non-private target `circle`, a reason in `claim.why` and a unique
`sourceKey` (1–128 characters, starting with a letter or digit, then letters, digits or `._:-`).
For example, for circle `design` in an installation whose home is `home`:

- `hub_circle_create(19,"home").` creates a fresh unanchored circle under home. The verified
  creator owns it and may write, delegate agent access and declare predicates in its
  namespace (see `?- hub_edit_scope(C,N).`). No existing records are reclassified.
- `hub_circle_member(20,"bob",true,true,false,true,false).` replaces Bob's direct grant.
  Flags are canWrite, agentRead, agentWrite, canSchema, isOwner, in that order. Use the Hub
  login ID. The recipient must already have the corresponding read access to ancestors.
- `hub_circle_revoke(21,"bob").` removes the direct grant. Other memberships still apply.

Use the returned revision for the next change. Replay the same key and fact on an uncertain
outcome. On conflict read the current revision and review the change before submitting again.
Only a direct owner can change grants. MCP also requires agent read and write on the target.
Home, personal circles, roster bindings, topology and recovery remain installation controls.
