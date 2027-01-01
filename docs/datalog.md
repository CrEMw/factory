# Native Datalog in Hub

Migration 1041 adds typed predicates, facts, clauses and a commit-ordered journal to PostgreSQL.
A native assertion is authoritative on its own. It needs no entry in `graph.node` or `graph.edge`.
The Rust compiler translates rule bodies to parameterized SQL in the reader's transaction.
GraphQL types and relations come from the visible predicate declarations. A unary predicate of
scalar keys defines an object, a binary predicate links values, and `one` makes the last value
functional for a given key and source. An entity type checks the key representation. It does
not assert that the entity exists.

## One set of tools

MCP has `query`, `subscribe`, `read_datalog` and `write_datalog`. A new type of object is a declaration, and the
same four tools read and write it. Do not add a tool for a type. Extend the language or the options below instead.

- **Search.** `includes(Text, Part)` keeps the rows where the text has this literal part in any letter case. It works
  on every string, before the row limit: `?- hub_project(T,"demo"), hub_title(T,X), includes(X,"login").`
- **Pages.** `read_datalog` takes `limit` (1 to 1000, 100 by default). Rows come in one stable order,
  that of their values. It is not the order of creation: read all pages to find the latest objects. While
  `truncated` is true, send the same program with the last row as `after`.
- **Selected fields.** `query` returns the fields that you name, with null or an empty list for one without a value:
  `{ hubNode(id: "4r") { hubTitle hubStatus hubWsjf } }`.
- **Computed writes.** `+head :- body.` in `write_datalog` writes the facts that the body gives now and keeps no rule.
  This adds to a text, and the text itself never travels:

  ```prolog
  +hub_body("4r", N) :- hub_body("4r", O), concat(O, "\nBuild passed.", N).
  ```

  The body reads the state before the program. The objects of the facts are locked first, so parallel programs do not
  lose an update. A body without a match is a conflict. The rules of one program have up to 1000 matches and compute
  up to 256 KiB, and the time limits of a program apply: change some hundreds of tickets at a time. The access checks
  of ordinary facts apply. A literal without `@` also reads your private facts: name the circle in the body, as in
  `note(X)@"circle"`, when the fact goes to a circle. An empty field has no fact, so the first text has a condition of
  its own. It is a conflict if someone wrote first, and then you add to their text:

  ```prolog
  +hub_body("4r", "Text") :- ticket("4r"), not hub_body("4r", _).
  ```
- **Safe retries.** `write_datalog` takes `operation_id`: 1 to 128 ASCII letters, digits, dots, underscores, colons or
  hyphens. Choose a new ID for each intended write. After a timeout send the same ID and the same program. The program writes
  once, and `replayed` is true in the answer of a retry. The final query of a retry runs again under your current access,
  and its variables still name the objects that the first call created. Another program with the same ID is a conflict.
  IDs belong to the actor.

## Send Datalog text over MCP

`read_datalog` takes a `program` string. End with one `?-` query. Any preceding facts and rules apply only to this request. Use fresh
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
a unary predicate. For example, `?- ticket(T).` returns the same IDs as
`?- hub_kind(T, "ticket").` with the same row restrictions and result limit.
Use `{ ticket { id } }` in GraphQL. A visible type with no instances returns no rows.
A new type such as `flight_ticket` gets its own predicate on the next request.
Each visible ontology relation is a predicate too: `?- blocks(X, Y).` returns the same rows as
`?- hub_edge(X, "blocks", Y).`. A link is its two objects and the relation and has no ID.
Use `hub_kind` and `hub_edge` for names reserved by the language or Hub,
or when an existing predicate or generated GraphQL name takes precedence.

A `write_datalog` program has facts, exact withdrawals, computed writes, declarations and persistent rules.
A fact without a circle is private to the signed-in user. `@` names the circle that shares it:

```prolog
discussed("4r", "6b", 29)@"AI Team".
discussed("4s", "6b", 30).
```

The first fact goes to the circle of the team `AI Team`. The second stays private. The result is
`{"statements":2,"private":1}`. `statements` counts accepted statements, including replays, and
`private` counts the facts that only their author can read.

A private fact needs no right in any circle. It is enough to see the predicate, and everyone who signs in sees
the predicates that come with the Hub. People write `hub_note(About, Text)` themselves:

```prolog
hub_note("4r", "Call back on Monday").
```

The agent of a person reads, adds and withdraws the private facts of that person. To share a note, name a circle
in which you can write: `hub_note("4r", "Call back on Monday")@"AI Team".` Migration 1055.

People also write `hub_view(Name, Query)`, a saved selection of tickets. The query is the one of the ticket list, as in
`hub_view("My overdue", "assignee=alice&overdue=true&view=list").`

A stored predicate of two places, the first named `ticket`, is a field on the page of every ticket, with a check of its type:
`decl home_severity(ticket: hub_node, level: string)@"AI Team" one.` The page shows and writes the values in the circle of the ticket.
With `one` a ticket has one value, without it one a line. It takes the right `schema` in the circle to declare a field.

A query reads the circle in the same way, and a variable finds it: `?- discussed(T, M, _)@C.`
A private fact has no circle, so it never matches a literal with `@`. A rule can use `@` in its body too.
A rule computes its facts, so they have no circle of their own. Only a rule that renames one other
predicate passes the circle on, as in `?- ticket(T)@C.`

Name a circle by its ID or by the name of its team. Results always show the ID. The circle of a team
or a person has the ID of that object, as in `"5a"`. An ambiguous name is refused.
Only a circle policy admin can rename a team.
`?- hub_edit_scope(C, N).` lists the circles where you can declare predicates.

New predicates and rules are always shared, so a declaration or the head of a rule names the circle:

```prolog
decl link(src: string, dst: string)@"home".
link("a", "b")@"home".
meeting_ticket(M, T)@"home" :- discussed(T, M, _).
```

New short names get the namespace of their circle, here `home_link` and `home_meeting_ticket`.
An existing short name is looked up in the circle of the statement, then in the other circles that
`?- hub_edit_scope(C, N).` lists, then among object types and relations. If
several have it, use the full name from the catalog. Object IDs are quoted Base32 strings, the same as in GraphQL: `"4r"`.

A repeated fact changes nothing. A fact exists once per circle and once per author among private
facts, whichever program wrote it. `retract` and the replacement of a `one` value act within that
same audience: without a circle they reach your private facts only. Imported evidence never changes.

A withdrawal must find its fact. Otherwise the program is refused with a conflict and nothing is
written. So a program can change a value only if nobody else changed it first:

```prolog
retract state("job", "queued")@"home".
state("job", "taken")@"home".
```

Of two such programs one succeeds. A program that repeats a finished withdrawal gets the conflict too.

A write may end with one `?-` query. It runs after the write in the same transaction, under the
caller's row access, and adds `columns`, `rows` (up to 100) and `truncated` to the result:

```prolog
link("b", "c")@"home".
?- link("b", Y).
```

If the query is invalid or fails, nothing is written. Temporary rules are for `read_datalog` only. A rule in a write is stored.

### Tickets and links

A ticket and its links are written with the predicates that read them:

```prolog
ticket(T)@"AI Team".
hub_title(T, "Fix login").
hub_project(T, "portal").
blocks(T, "6b").
?- ticket(T).
```

- A variable in `ticket(T)@"circle"` is a new ticket. The same variable means that ticket in every fact and in
  the final query of the program, so the query above returns its ID. The circle is required. A repeated
  program creates another ticket.
- `hub_title` and `hub_project` are required. `hub_status` is `open`, `doing`, `done` or `cancelled` and starts as `open`.
  `hub_priority` is `p0` to `p3`. `hub_body` has the text and `hub_tag` takes many values.
- A new value replaces the old one: `hub_status("4r", "done").` To take a ticket only if it is still open, name the
  old value: `retract hub_status("4r", "open"). hub_status("4r", "doing").`
- A ticket is never withdrawn. Set its status to `cancelled`.
- `hub_comment("4r", "Text").` adds to the discussion of a ticket, and `@name` in the text notifies a person. `retract` withdraws
  your own comment with that text. Read the discussion with its authors and times, and the texts before each change, with
  `?- hub_discussion("4r", At, Author, Kind, Text).` and `?- hub_text_before("4r", "body", At, Author, Text).` Migration 1059.
- `hub_due("4r", "2027-05-31").` sets the day a ticket is due. `hub_waiting("4r", "alice").` says that it waits for the answer of
  a person, by handle. The person is notified, and the person's comment or the end of the ticket ends the wait. Migration 1060.
- `hub_repeat("4r", "P1M").` makes the ticket repeat: when it is done, the next one is created. The time is `P`, a number and `D`, `W`,
  `M` or `Y`. It is counted from the due day, or from today without one, and days that have passed are left out. Migration 1061.
- A template is a ticket with the tag `template`. Read its fields and write a new ticket with them. Keep it `cancelled`, so that
  nobody takes it in work.
- `?- hub_holder("4r", Person, Session, Since).` tells who took a ticket in work. `hub_created(T, At)` and `hub_updated(T, At)` have
  its dates, and `hub_change(T, At, Field, Author, Kind, Session, Old, New)` its journal. Tickets that changed this year:
  `?- hub_updated(T, At), At > "2027-01-01".`
- `blocks("4r", "6b").` asserts a link and `retract blocks("4r", "6b").` withdraws it. The same goes for every relation
  that the ontology lets you write. A program can withdraw one `part_of` and assert another.
- Fields and links belong to the circles of their objects, so they take no `@`. Both objects must be visible to
  you, and the write needs the right to write in the circle of the ticket or the link.
  The first ticket of a new project also needs the right to write in the home circle.
- A link that closes a cycle is refused with `cycle`, also if a part of the cycle is hidden from you. A second link of a
  relation that allows one, such as `part_of`, is refused with `single_violation`. The refusal does not name a hidden link,
  but it does show that there is one.
- Some relations need a person to confirm them. An agent cannot assert those. It also cannot withdraw a link that a
  person asserted or confirmed.

## GraphQL compatibility and subscriptions

The native catalog is the only public schema. The operation directive `@datalog` is optional. The same syntax works on
the authenticated GraphQL endpoint. The web transport selects the operation and checks its
budget. Hub checks the operation kind, caller, actor and permissions, then runs the operation
with `async-graphql`.

Native GraphQL supports queries and subscriptions only. Send the contents of
[transcripts.dl](../services/hub/examples/transcripts.dl) to `write_datalog` as `program`.

For example, submit these facts after the declarations.

```prolog
home_segment("m","shared","first",0)@"home".
home_segment("m","shared","second",0)@"home".
```

Send `home_segment("m","personal","capture",0).` without `@`, so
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

`search(text: String!, kinds: [String!], limit: Int = 100)` finds words in the titles and bodies of tickets and
documents, best match first:

```graphql
{ search(text: "invoice \"payment date\" -draft", kinds: ["ticket"]) { id kind code title rank } }
```

It is PostgreSQL full-text search with the `russian` configuration, which also stems English words. The text has the
[`websearch_to_tsquery`](https://www.postgresql.org/docs/current/textsearch-controls.html) syntax, and title matches
rank higher. The results are only objects that the caller's Datalog reads see. `code` is null for a document. There is
no index, and only the first 104,857 characters of a title and body together are searched.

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
in `datalog.json` in the installation seed directory to declare the predicates of the graph
on `hub migrate`. Leave the file out to skip this step.

```json
{"graph":"classified"}
```

The [declarations and rules](../services/hub/src/datalog/graph.dl) use the regular compiler.
Nothing is copied. Tickets, links, handoffs, plans and meetings stay in their tables, and each predicate that begins
with `hub_` and has no rules, except `hub_note`, is a [view](../services/hub/baseline/1054_read_tables.sql) over them. The table
`datalog.fact` holds only the facts that people add. A view shows active nodes and confirmed open edges with both
endpoints, under the row security of the reader. Records without labels or writer circles stay invisible until
explicitly classified.

Use `read_datalog` to find transitive dependencies or count Teams segments across parts.

```prolog
?- hub_precedes(X,Y), hub_status(X,S).
```

```prolog
?- hub_teams_total(Meeting,Count).
```

Find an object by name. `hub_name` has the name or title and the key of an object, and the code and the old key of a ticket:

```prolog
?- hub_name(X,"ABC-1"), hub_kind(X,Kind).
```

Count only visible rows. Absence of a visible dependency is not proof of readiness.
An evidence tuple joins to a segment by part and zero-based index. Original transcript text,
vectors, properties, aliases and historical revisions stay with the source. GraphQL
publishes the same declarations under `@datalog`. MCP writers change source facts only as
described for tickets, links, circles and handoffs. Source rules are immutable. Use separately named native rules to extend them.

A query sees every committed write at once. A subscription with `changes(predicate:)` also wakes when a visible object
changes and the predicate reads objects. This entry has no predicate, kind `object` and operation `change`, and stands
for all objects changed so far. It comes from the journal of the graph. Requery after a policy change. Removing the
seed does not turn off an existing managed catalog.

## Planning and dispatch

Migration 1047 projects the initiating user’s active handoff destination and
delivery state as `hub_dispatch(H,State,Destination,Circle)`. See
[dispatch and retries](configuration.md#cross-session-handoffs).

Migration 1048 publishes the current story points as `hub_effort(T,P)` and
the three delay inputs as `hub_delay(T,B,C,O)`. The read-only rule
`hub_wsjf(T,S)` returns the planning score in hundredths when both inputs
are present. The same value is available in GraphQL through `hubWsjf`.
No calculated score is stored. The planning forms and `write_datalog` edit the same inputs.

```prolog
hub_effort("4r",3).
hub_delay("4r",5,3,1).
?- hub_wsjf("4r",S).
```

This sets effort to 3 points and the business value, time criticality and risk reduction or opportunity to 5, 3 and 1.
The query returns 300. Use numeric points from 1, 2, 3, 5, 8, 13 and 21.
Write either input once per ticket per program, without a circle or `retract`.
You can use a new ticket variable in place of its ID. Changing effort keeps the duration estimates,
remaining work and earliest start. Repeating the same inputs creates no new versions.
The ticket's write permissions and planning constraints apply to the entire transaction.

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

Change a circle by writing the same facts with `write_datalog`. They name their circle, so they take no `@`:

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
repeated grant changes nothing, but repeating an old one after a withdrawal grants it again. A withdrawal of
a right or a member that is not there is a conflict. If
someone else changes a circle at the same moment, the program is refused with a conflict: read and retry.
Only a direct owner can change members, and a circle always keeps one owner. MCP also requires agent read
and write on the target. Home, personal circles, roster bindings, topology and recovery remain installation controls.
