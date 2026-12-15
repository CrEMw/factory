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

`write_datalog` takes a program of declarations, facts, persistent rules or exact withdrawals.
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
predicate. The owner comes from the signed-in user. Query the stored relation in a subsequent
`read_datalog` call with `{"program":"?- home_link(X,Y)."}`. A write containing a query fails
as a whole.

## GraphQL compatibility and subscriptions

Select the native catalog with the operation directive `@datalog`. The same syntax works on
the authenticated GraphQL endpoint. The web transport selects the operation and checks its
budget. Hub checks the operation kind, caller, actor and permissions, then runs the operation
with `async-graphql`. Omit the directive to use the current graph during migration.

For a circle `home` with ontology namespace `home`, pass the contents of
[transcripts.dl](../services/hub/examples/transcripts.dl) in the variable `program`. An agent must also
supply `claim.why` to the MCP `mutate` tool.

```graphql
mutation Apply($program: String!, $source: String!, $private: Boolean! = false) @datalog {
  applyDatalog(circle: "home", program: $program, sourceKey: $source, private: $private)
}
```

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
- Each `write_datalog` call or GraphQL mutation commits or rolls back as a unit. Replaying a fact
  with its original audience, source and tuple adds no event. Use `retract home_segment("m","shared","first",0).`
  with the original source for an exact withdrawal. Omission does not delete data.
  Supply at most one change per key in a program. For `one`, a replacement affects only this
  source and audience. Conflicting visible values from different sources fail a single-value
  read instead of silently picking a winner.
- Hub limits writes to 256 KiB, reads to 32,000 UTF-8 bytes and programs to 4096 statements.
  Recursive steps cannot concatenate strings. Keep opaque IDs as strings. Scope UUIDs use the existing
  lowercase Crockford codec.

## Existing installations

Deployment creates an empty native catalog. Existing domain writers, history, aliases and
vectors stay in place. There is no automatic copy or dual write. The PostgreSQL tests run
rollback-only rehearsals on disposable installations. The source projections live in
[ticket_source.sql](../services/hub/src/datalog/ticket_source.sql) and
[meeting_source.sql](../services/hub/src/datalog/meeting_source.sql). The reserved
`legacy:` source keys recheck the original row's permissions on fact and event reads.
They cannot be asserted via MCP. Original transcript text, evidence and embeddings stay behind
their source ACL.

Before switching an existing domain, reconcile both directions on an authorized snapshot and
its subsequent changes. Check IDs, aliases, evidence, vectors, subscriptions and the results
seen by each audience after revocation. Switch one writer at a time only after proving how to
replay subsequent native changes back into the previous writer. Until then keep existing
clients on the original contract. Rolling back the image preserves the native tables but
an older server cannot serve new native data.
