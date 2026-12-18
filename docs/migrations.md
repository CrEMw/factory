# Hub database migrations: chain, baseline and adopt

Steps 2.12 and 2.15 of the factory plan. Code: `services/hub/src/migrations.rs`, `services/hub/src/adopt.rs`.

## Two migrators

- **Chain** (`HUB_MIGRATIONS` unset, empty or `chain`, in a build that has the chain): `services/hub/migrations/NNNN_*.sql`, versions 1-14 and 17-29 (15 and 16 were never
  merged). Files are frozen: sqlx stores a SHA-384 checksum of each file in `public._sqlx_migrations`, and the
  service refuses to start when a checksum differs (`migrations::verify`).
- **Baseline** (`HUB_MIGRATIONS=baseline`; unset or empty in a build without the chain): `services/hub/baseline/1000_baseline.sql`, version 1000, and the schema changes after it (below). It
  gives the same catalog as the whole chain (`sh tools/test-pg-schema.sh`). It carries the schema and its
  dictionaries, not the rows of installation registries: those come from the seed directory (`HUB_SEED_DIR`).

A build from a tree with the directory `services/hub/migrations` carries both (cfg `chain` from `services/hub/build.rs`);
env `HUB_MIGRATIONS` of `hub migrate` and of the service picks one, any other value is refused before connecting. A tree
without that directory builds only the baseline: unset or empty is `baseline`, `chain` is refused, and the tests that
need a chain database (adopt, the chain replay) are not built.

```sh
hub migrate                                   # chain
HUB_MIGRATIONS=baseline hub migrate --adopt   # adopt once, then the baseline
```

In the Helm chart the values `hub.migrations.source` and `hub.migrations.adoptChecksums` set both (docs/configuration.md).

Both migrators set `ignore_missing`, so the baseline ignores the chain versions left in an adopted journal, and the chain ignores version 1000.

A new database with `HUB_MIGRATIONS=baseline` gets version 1000 from plain `hub migrate`. A database built by the
chain needs `hub migrate --adopt` once; plain `hub migrate` with `HUB_MIGRATIONS=baseline` refuses such a database instead of
running the baseline over it. An adopted database may go back to `HUB_MIGRATIONS=chain` (its journal still has the chain versions). A database
built by the baseline alone must not: the chain would try to run 0001 over the existing schema (it fails and rolls
back).

## Schema changes after the baseline

The chain is frozen, and `1000_baseline.sql` and `catalog.txt` stay the schema of version 1000: adopt compares a
database built by the chain with that catalog, and `tools/test-pg-schema.sh` compares the chain with 1000 alone. A
later schema change is a new file `services/hub/baseline/NNNN_<name>.sql` with NNNN above 1000 (the first is
`1001_actor_meta.sql`). The baseline migrator runs it after 1000, on a new database and after adopt alike: `hub migrate
--adopt` records 1000 and checks the catalog first, then continues as `hub migrate` and runs the later versions. Do not
regenerate `catalog.txt` for such a change.

The chain migrator never sees these files: an installation on `HUB_MIGRATIONS=chain` has to adopt the baseline to get
them, and a hub of a tree with the chain that reads a new column needs the baseline too (the Rust Postgres tests that
need one skip themselves on the chain).

Migration `1020_ticket_wsjf_property.sql` reserves the generated `Ticket.wsjf` field. It stops before
changing the catalog if an installation already has a stored `wsjf` ticket property or a colliding
field definition. Move that custom property and its values to a distinct name before upgrading.

## `hub migrate --adopt`

Only with `HUB_MIGRATIONS=baseline`; otherwise `hub migrate --adopt` answers with an error. It runs where `hub migrate` runs (the Job
`hub-db-migrate`, as the schema owner), then continues as `hub migrate` (baseline migrator, instance seed).

In one transaction, under the advisory lock that sqlx `Migrator::run` takes (`Migrate::lock` on the same
connection; sqlx 0.8 derives the key from `current_database()` with CRC-32, so a parallel `hub migrate` waits):

1. If version 1000 is already in the journal, resume the normal migration run or repair an interrupted legacy adoption
   as described below.
2. The journal versions below 1000 must be exactly the versions of `HUB_ADOPT_CHECKSUMS`, each with
   `success = true` and the listed checksum. An extra version, a missing one, `success = false`, a different
   checksum or any version above 1000 is a refusal.
3. The schema catalog of the database (`services/hub/pg-schema.sql`) must equal `services/hub/baseline/catalog.txt` byte
   for byte: function bodies and attributes, views, comments, tables, columns, defaults, constraints, indexes,
   triggers, grants, default privileges, sequences, types, extensions.
4. Ensure the built-in `template` graph reference rows needed by later migrations exist. Insert missing rows and refuse
   conflicting built-in relationship definitions. Then record version `1000` and commit.

If migration `1004` failed in an earlier adoption and is still pending, rerun `hub migrate --adopt` with the reviewed
checksums. The migrator verifies the original chain and applied baseline prefix before repairing the reference rows and
continuing.

If the adoption checks reject the database, their transaction writes nothing. The report of journal or catalog
differences goes to stderr (`-` expected, `+` this database, at most 200 catalog lines) and `hub` exits with 1.

### HUB_ADOPT_CHECKSUMS

One line per chain migration, `<version> <sha384 hex>`; blank lines and lines starting with `#` are skipped. The
list comes from the reviewed migration files, not from the database being adopted:

```sh
for f in services/hub/migrations/[0-9]*.sql; do
  v="$(basename "$f" | sed 's/_.*//; s/^0*//')"
  echo "$v $(sha384sum "$f" | cut -d' ' -f1)"
done
```

### The expected catalog

`services/hub/baseline/catalog.txt` is the output of `services/hub/pg-schema.sql` on an empty database with only
`1000_baseline.sql` applied; `hub` embeds it at build time. Regenerate it with the baseline:

```sh
sh tools/test-pg-schema.sh --write-catalog
```

`sh tools/test-pg-schema.sh` (the `pg-schema` part of `tools/check.sh`, local only: it needs docker) fails when the
file is stale. Why an embedded file and not a comparison at adopt time: building the expected catalog needs the
baseline applied to another database (CREATEDB, which the migration role does not have) or next to the live schema
(the same schema names). Deparsed texts are stable within a Postgres major version; the file comes from Postgres 18,
and on another major the report says so.

## Tests

- `sh tools/test-graph-pg.sh` (part `graph-pg`, local, docker): the Rust Postgres tests with the chain plus the adopt
  tests (always on the baseline migrator), then the same with `HUB_MIGRATIONS=baseline`. The adopt tests: adopt of a chain database and a repeat; refusal of a
  foreign checksum, version 999, a missing version, `success = false`, an extra column, a function comment; a new
  database gets the baseline the normal way; and `auth generate` answers "already up to date" on the baseline too.
- `cargo test -p hub adopt`: parsing of `HUB_ADOPT_CHECKSUMS` and the journal comparison.
- `tools/test-baseline-pglite.mjs`: the PGlite tests that use `tools/hub-migrations.mjs` with
  `HUB_MIGRATIONS=baseline`.

## Rehearse a Datalog-only copy

Use a disposable, offline restore with a database name ending in `_native`, the
original roles and the same installation settings. Keep the original database
and its backups. Do not route production clients or workers to the copy.
Set `HUBDB_MIGRATE_URI` to the restore as the migration owner and run
`hub migrate --native-copy`. Normal deployments never request this operation.

The command applies pending baseline migrations before conversion. In a separate
transaction it reconciles managed facts, verifies the source table inventory,
encodes rows as internal Datalog facts and compares decoded multisets in both
directions before dropping source tables without CASCADE. SQL NULL is tagged
with 0 and present values with 1 followed by the PostgreSQL text representation.
Each argument retains its column name and SQL type in the predicate declaration.
Only Better Auth and Datalog retain base tables. Compatibility views decode the
internal facts for authorization and source checks. Internal predicates are
hidden from callers. The managed catalog exposes only classified projections.
Repeating the command on a converted database verifies the journal and instance.

Start Hub against the copy with the restricted hub role. Check the visible facts
and event stream with distinct accounts, including an owner and a denied reader.
Test a native write and replay its source key. Compare table counts, identifiers,
evidence and private captures against the source before discarding the restore.

The copy serves Datalog and the generated read and subscription schema.
Existing handoffs can advance through acknowledgement. The planning adapters
accept estimates, delay inputs, scopes and baseline approvals. The planner
uses the same queue counters and scheduling code against the converted views.
Isolate the restore from external callers and message delivery.

Ticket editing, new handoffs, source synchronization and operator
reclassification still require their original writers. Do not switch a live
database until these clients and reverse replay have been tested. Discarding
the copy loses any writes made only there.
