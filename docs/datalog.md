# Native Datalog in Hub

Migration 1041 adds typed predicates, facts, clauses and a commit-ordered journal to PostgreSQL.
A native assertion is authoritative on its own. It needs no entry in `graph.node` or `graph.edge`.
The Rust compiler translates rule bodies to parameterized SQL in the reader's transaction.
GraphQL types and relations come from the visible predicate declarations. A unary predicate of
scalar keys defines an object, a binary predicate links values, and `one` makes the last value
functional for a given key and source. An entity type checks the key representation. It does
not assert that the entity exists.

## Send Datalog text over MCP

`read_datalog` takes only a `program` string and returns up to 100 rows.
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
Each visible ontology relation is a predicate too: `?- blocks(X, Y).` returns the same rows as
`?- hub_edge(X, "blocks", Y).`. A link is its two objects and the relation and has no ID.
No new facts are stored. These predicates are read-only. Use `hub_kind` and `hub_edge` for names reserved by the language or Hub,
or when an existing predicate or generated GraphQL name takes precedence.

`write_datalog` takes only a program: facts, exact withdrawals, declarations and persistent rules.
A fact without a circle is private to the signed-in user. `in_circle` shares it:

```prolog
in_circle("4r", "AI Team").
discussed("4r", "6b", 29).
discussed("4s", "6b", 30).
```

The first `discussed` fact goes to the circle of the team `AI Team`. The second stays private. The result is
`{"statements":2,"private":1}`. `statements` counts accepted statements, including replays, and
`private` counts the facts that only their author can read.

- `in_circle(object, "circle").` covers the facts and withdrawals whose first argument is that object.
- For a new predicate or rule the object is its name: `in_circle("link", "home").` The facts still need
  a circle of their own, otherwise they stay private.
- Both arguments are values. A variable is refused.
- It directs this write only. It is not stored, does not move an object and grants no access. A
  program that names an object without a fact about it is refused. To see where a ticket belongs,
  ask `?- in_circle(T, C).` with `read_datalog`.
- Name a circle by its ID or by the name of its team. Results always show the ID. The circle of a team
  or a person has the ID of that object, as in `"5a"`. An ambiguous name is refused.
  Only a circle policy admin can rename a team.
  `?- hub_edit_scope(C, N).` lists the circles where you can declare predicates.

New predicates and rules are always shared, so each needs a circle:

```prolog
in_circle("link", "home").
in_circle("meeting_ticket", "home").
in_circle("a", "home").
decl link(src: string, dst: string).
link("a", "b").
meeting_ticket(M, T) :- discussed(T, M, _).
```

New short names get the namespace of their circle, here `home_link` and `home_meeting_ticket`.
An existing short name is looked up in the circle of the statement, then in the other circles that
`?- hub_edit_scope(C, N).` lists, then among object types and relations. If
several have it, use the full name from the catalog. Object IDs are quoted Base32 strings, the same as in GraphQL: `"4r"`.

A repeated program changes nothing. A fact exists once per circle and once per author among private
facts, whichever program wrote it. `retract` and the replacement of a `one` value act within that
same audience: without a circle they reach your private facts only. Imported evidence never changes.

A write may end with one `?-` query. It runs after the write in the same transaction, under the
caller's row access, and adds `columns`, `rows` (up to 100) and `truncated` to the result:

```prolog
in_circle("b", "home").
link("b", "c").
?- link("b", Y).
```

If the query is invalid or fails, nothing is written. Temporary rules are for `read_datalog` only. A rule in a write is stored.

## GraphQL compatibility and subscriptions

The native catalog is the only public schema. The operation directive `@datalog` is optional. The same syntax works on
the authenticated GraphQL endpoint. The web transport selects the operation and checks its
budget. Hub checks the operation kind, caller, actor and permissions, then runs the operation
with `async-graphql`.

Native GraphQL supports queries and subscriptions only. Send the contents of
[transcripts.dl](../services/hub/examples/transcripts.dl) to `write_datalog` as `program`.

For example, submit these facts after the declarations.

```prolog
in_circle("m", "home").
home_segment("m","shared","first",0).
home_segment("m","shared","second",0).
```

Send `home_segment("m","personal","capture",0).` without `in_circle`, so
it stays private. Both parts count toward one shared transcript. The personal fact and
its events also require the original signed-in actor. Never put personal content in shared
declarations, rules or a shared assertion.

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
  for the same audience adds no event. Use `retract home_segment("m","shared","first",0).`
  for an exact withdrawal from that audience. Omission does not delete data.
  Supply at most one change per key in a program. For `one`, a replacement affects only this
  audience. Conflicting visible values from different audiences fail a single-value
  read instead of silently picking a winner.
- Hub limits writes to 256 KiB, reads to 32,000 UTF-8 bytes and programs to 4096 statements.
  Recursive steps cannot concatenate strings. IDs are strings. Graph objects use the short
  Crockford Base32 ID.

## Existing installations

The native catalog starts empty. With baseline migration 1042, put the following
in `datalog.json` in the installation seed directory to reconcile classified graph records
on each `hub migrate`. Leave the file out to skip this step.

```json
{"graph":"classified"}
```

The owner imports one repeatable snapshot after the domain seeds. The
[declarations and rules](../services/hub/src/datalog/graph.dl) use the regular compiler.
The [source mapping](../services/hub/baseline/1051_shared_object_numbers.sql) publishes object
IDs in Base32 and uses the numbers in source keys. It reads active nodes, confirmed open edges with both endpoints,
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

- `hub_member(Principal, Circle)` is direct membership: your own, and everyone's in a circle you own.
  Your own includes eligible team rosters, personal-circle ownership and agent read restrictions.
- `hub_grant(Principal, Circle, Right)` has the rights of the same direct members: `write`, `agent_read`,
  `agent_write`, `schema` and `owner`. A member without rights reads as a human.
  Rights from a team roster are listed under the `person:` principal.
- `hub_parent(Child, Parent)` requires visibility of both endpoints.
- `hub_belongs(Principal, Circle)` follows the parent relation recursively from direct
  membership. A parent has no implicit read access to a child.
- `hub_ticket_circle(Ticket, Circle)` identifies the writer circle. The ticket's labels,
  owner and source checks still apply. The writer circle alone grants no permission.

The predicates about members, rights and parents are request-local and have no independent
change feed. Query again after a grant or revocation. After conversion membership lives in
protected internal facts, with no second roster. Reader rules cannot change RLS or grant
permissions.

Change a circle by writing the same facts with `write_datalog`. They name their circle, so they need no `in_circle`:

```prolog
hub_parent("design", "home").
hub_grant("user:bob", "design", "write").
hub_grant("user:bob", "design", "agent_read").
```

- `hub_parent("design", "home").` creates a circle under home. Its author owns it with every right and
  may declare predicates in its namespace (see `?- hub_edit_scope(C,N).`). The same program can already
  write into the new circle. No existing records are reclassified. A parent link cannot be withdrawn.
- `hub_member("user:bob", "design").` adds a member who only reads. A right adds the membership too.
- `owner` needs `write`, and `agent_write` needs `agent_read`.
- `retract hub_grant("user:bob", "design", "write").` withdraws one right.
  `retract hub_member("user:bob", "design").` withdraws the direct membership with all its rights.
  Other memberships still apply.
- Name a member by the Hub login ID after `user:`. The recipient must already have the corresponding
  read access to ancestors. `person:` rows of a team roster are read-only here.

All changes of a program commit together, new circles and additions first, so one program can hand a circle over.
Add a member to a nested circle in a later program than to its parent. A
repeated program changes nothing, but repeating an old grant after a withdrawal grants it again. If
someone else changes a circle at the same moment, the program is refused with a conflict: read and retry.
Only a direct owner can change members, and a circle always keeps one owner. MCP also requires agent read
and write on the target. Home, personal circles, roster bindings, topology and recovery remain installation controls.
