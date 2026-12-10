# Rules for coding agents

These rules apply to every change in this repository, by people and by agents. Layout and quick start:
[README.md](README.md).

## Application stack

Use [Restate](https://restate.dev/), [Svelte with TypeScript](https://svelte.dev/docs/svelte/typescript),
and [`async-graphql`](https://crates.io/crates/async-graphql) as Factory's only application stack.

- Use TypeScript only in the Svelte frontend. Write all other Factory code in Rust, including Restate services and workflow
  handlers.
- Implement every GraphQL server in Rust with `async-graphql` as the sole server library. Use it for all schemas, queries,
  mutations, and subscriptions.
- Run all durable execution and workflow orchestration in Restate. This applies to every new or changed workflow,
  event-driven integration, background job, and scheduled task. Use Restate for retries, timers, idempotency, and recovery.

## Observability

Use the [OpenTelemetry SDK](https://opentelemetry.io/docs/) throughout Factory, including every service,
worker, scheduled job, and integration. Create spans for operations and propagate trace context across service
and asynchronous boundaries. Emit metrics and structured logs, and include trace and span IDs in logs
when available.

## Testing

Run every test suite through the AppHost on [Aspire 17](https://aspire.dev/whats-new/aspire-17/) or later.
Declare test runners and their dependencies in the AppHost. Use the same AppHost entry point locally and in CI.

## Before a pull request

- Run the current PR gate from the repository root with `tools/check.sh`. By default it checks the branch diff against
  `origin/main` and includes uncommitted and new files. Use `tools/check.sh --all` to run every check. Use
  `tools/check.sh <part>...` to run named checks with full output.
- Parts: `rust`, `rust-lint`, `web`, `node-tests`, `chart`, `pg-schema`, `cyrillic` (the gate parts), and `apphost`,
  `helm-lint`, `graph-pg` (local only; `graph-pg` and the catalog comparison in `pg-schema` need Docker). The list
  and what each part does are in the header of `tools/check.sh`.
- Add new static repository checks to `tools/check.sh` as parts.
- Do not open a PR with a failing part. If a part cannot run on your machine, say so in the PR.

## Database migrations

- Never edit a migration that is already applied anywhere. The service compares the checksum of every applied
  migration and refuses to start when one differs.
- A schema change is a new numbered migration file. How the migrators, the baseline and adopt work:
  [docs/migrations.md](docs/migrations.md).
- Migrations only move forward. At startup `hub` accepts a database with versions newer than its image, so a schema
  change must keep a running older `hub` working.

## The Helm chart is generated

- Never edit `deploy/chart` by hand. Change `apphost/apphost.mts` or `deploy/overlay`, then run `sh tools/chart.sh`
  and commit both the source and the regenerated `deploy/chart`. The `chart` part fails when they drift.
- Neutral defaults belong in `deploy/overlay/values.yaml`. Nothing specific to one installation goes there: an
  installation passes its own values file.
- The markers that `tools/chart.sh` turns into Helm text (`'{{= X }}'`, `x-helm-if`, `*.tpl` files) are described
  in its header.

## UI strings

- Every user-visible string in `hub-web` goes through i18n (`hub-web/src/lib/i18n`): add the key to the English
  dictionary, the default (`hub-web/src/lib/i18n/en.ts` and its group modules `en/<group>.ts`), and its Russian
  translation to `hub-web/src/lib/i18n/ru.ts`.
- `hub-web/src/lib/i18n/ru.ts` is the only place where Cyrillic text is allowed; the `cyrillic` part enforces this.

## Language

English for code, comments, identifiers, commit messages, pull requests and documentation.

## Secrets

- Never commit secrets, tokens, passwords, private keys or real connection strings, not even in tests or examples.
- In the cluster secrets come from a secret store through External Secrets (`secrets.remoteKeys` in the values);
  locally Aspire generates them.
- Use neutral examples: account `acme`, people `alice` and `bob`, addresses under `example.com`.
