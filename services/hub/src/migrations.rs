//! hub-db schema migrations. Only `hub migrate` runs them: in the cluster that is the Job `hub-db-migrate`
//! (an Argo CD hook before hub-web and hub) as the schema owner `app` (CNPG secret `hub-db-app`), locally the AppHost resource
//! `hub-migrate`. The service (`hub` without arguments) runs as role `hub` without DDL and does not run migrations:
//! at startup it checks the `_sqlx_migrations` journal against its embedded migrations and does not start if the database is behind.
//! After the migrations `hub migrate` seeds the public.instance row from env (config.rs, migration 0023).

use std::{collections::HashMap, net::IpAddr};

use anyhow::Context;
use sqlx::{
    PgPool,
    migrate::{Migration, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::config::Config;

/// Which embedded migrations an installation runs: env HUB_MIGRATIONS (step 2.15 of the factory plan, docs/migrations.md).
/// `chain` is services/hub/migrations, `baseline` the single baseline services/hub/baseline/1000_baseline.sql. The chain
/// exists only in a build that has the directory migrations (cfg `chain` from build.rs); there it is also the default
/// (unset or empty). A build without it has only the baseline: unset or empty is `baseline`, `chain` is refused. Any other
/// value is refused before connecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    #[cfg(chain)]
    Chain,
    Baseline,
}

impl Source {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::parse(std::env::var("HUB_MIGRATIONS").ok().as_deref())
    }

    pub fn parse(v: Option<&str>) -> anyhow::Result<Self> {
        match v.map(str::trim) {
            #[cfg(chain)]
            None | Some("" | "chain") => Ok(Self::Chain),
            #[cfg(not(chain))]
            None | Some("") => Ok(Self::Baseline),
            #[cfg(not(chain))]
            Some("chain") => {
                anyhow::bail!(
                    "HUB_MIGRATIONS=chain: this build has no migration chain, only `baseline`"
                )
            }
            Some("baseline") => Ok(Self::Baseline),
            Some(other) => {
                anyhow::bail!("HUB_MIGRATIONS={other:?}: expected `chain` or `baseline`")
            }
        }
    }

    pub fn migrator(self) -> Migrator {
        match self {
            #[cfg(chain)]
            Self::Chain => chain(),
            Self::Baseline => baseline(),
        }
    }
}

/// The migrations HUB_MIGRATIONS selects. ignore_missing: a rollback to an image without a new migration fails neither the
/// Job nor the service, which works with the newer schema (migrations only add); an adopted database keeps the chain
/// versions in its journal, and the baseline migrator ignores them, as the chain migrator ignores version 1000. Images before
/// this change cannot do that: a rollback past 0002 is forward only.
pub fn migrator() -> anyhow::Result<Migrator> {
    Ok(Source::from_env()?.migrator())
}

/// Readiness is available on installations that run the Factory baseline.
pub(crate) fn uses_baseline() -> bool {
    matches!(Source::from_env(), Ok(Source::Baseline))
}

/// The single baseline services/hub/baseline/1000_baseline.sql: what `hub migrate --adopt` records as applied.
pub fn baseline() -> Migrator {
    let mut m = sqlx::migrate!("./baseline");
    m.set_ignore_missing(true);
    m
}

/// The migration chain services/hub/migrations: the default migrator where it is built (cfg `chain`), and the database that
/// `hub migrate --adopt` adopts.
#[cfg(chain)]
pub fn chain() -> Migrator {
    let mut m = sqlx::migrate!();
    m.set_ignore_missing(true);
    m
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Apply,
    Adopt,
    LocalDemo,
    NativeCopy,
}

/// `hub migrate`: apply the migrations, seed instance and exit. Address: HUBDB_MIGRATE_URI (the app owner in the cluster),
/// else HUBDB_URI (one role for everything locally). The installation env is read before connecting: without HUB_ACCOUNT or
/// HUB_TIMEZONE the Job fails without touching the schema.
///
/// `hub migrate --adopt` (src/adopt.rs, only with HUB_MIGRATIONS=baseline): first record the baseline as applied on a database
/// built by the chain, then the same as `hub migrate`. HUB_MIGRATIONS and HUB_ADOPT_CHECKSUMS are read before connecting as well.
/// `hub migrate --local-demo` also initializes the synthetic circle for the local AppHost.
pub async fn run(action: Action) -> anyhow::Result<()> {
    let source = Source::from_env()?;
    anyhow::ensure!(
        action != Action::Adopt || source == Source::Baseline,
        "`hub migrate --adopt` needs HUB_MIGRATIONS=baseline (docs/migrations.md)"
    );
    let journal = if action == Action::Adopt {
        Some(crate::adopt::checksums_from_env()?)
    } else {
        None
    };
    let config = Config::from_env()?;
    let uri = match std::env::var("HUBDB_MIGRATE_URI") {
        Ok(uri) if !uri.is_empty() => uri,
        _ => {
            std::env::var("HUBDB_URI").context("neither HUBDB_MIGRATE_URI nor HUBDB_URI is set")?
        }
    };
    let pool = PgPoolOptions::new().max_connections(1);
    let db = if action == Action::LocalDemo {
        anyhow::ensure!(
            source == Source::Baseline,
            "local demo requires the baseline"
        );
        let options: PgConnectOptions = uri.parse().context("parse local demo database address")?;
        let deployed = std::env::var_os("HUBDB_MIGRATE_URI").is_some()
            || std::env::var_os("KUBERNETES_SERVICE_HOST").is_some();
        validate_local_demo_target(&options, &config.account, deployed)?;
        let db = pool
            .connect_with(options)
            .await
            .context("connect to the local demo database")?;
        check_local_demo_database(&db).await?;
        db
    } else {
        pool.connect(&uri)
            .await
            .context("connect to hub database as the migration owner")?
    };
    if native(&db).await? {
        anyhow::ensure!(
            matches!(action, Action::Apply | Action::NativeCopy),
            "native database"
        );
        verify(&db, &source.migrator()).await?;
        config.check_instance(&db).await?;
        return Ok(());
    }
    if action == Action::NativeCopy {
        anyhow::ensure!(
            source == Source::Baseline,
            "native copy requires the baseline"
        );
        let copy: bool = sqlx::query_scalar(
            "select right(current_database(), 7) = '_native' and not exists
             (select from pg_stat_activity where datname=current_database() and pid<>pg_backend_pid())"
        ).fetch_one(&db).await?;
        anyhow::ensure!(copy, "use an offline database copy ending in _native");
        config.check_instance(&db).await?;
        let migrator = source.migrator();
        migrator.run(&db).await?;
        let mut tx = db.begin().await?;
        sqlx::raw_sql(
            "set local lock_timeout='5s'; set local hub.actor='seed:native';
             set local hub.actor_kind='seed'; set local hub.native_copy='isolated';
             lock table datalog.predicate, datalog.fact, datalog.event in access exclusive mode",
        )
        .execute(&mut *tx)
        .await?;
        crate::datalog::refresh_graph(&mut tx).await?;
        sqlx::raw_sql(include_str!("datalog/native.sql"))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        verify(&db, &migrator).await?;
        config.check_instance(&db).await?;
        tracing::info!("converted offline database copy to Datalog");
        return Ok(());
    }
    match journal {
        Some(journal) => {
            let mut conn = db
                .acquire()
                .await
                .context("acquire a connection for adopt")?;
            crate::adopt::adopt(&mut conn, &journal).await?;
        }
        None if source == Source::Baseline => crate::adopt::refuse_unadopted(&db).await?,
        None => {}
    }
    let m = source.migrator();
    m.run(&db).await.context("run migrations")?;
    seed_instance(&db, &config).await?;
    crate::seed::sync_ontology(&db).await?;
    crate::seed::sync_circle_policy(&db).await?;
    crate::seed::sync_domain(&db).await?;
    if action == Action::LocalDemo {
        seed_local_demo(&db).await?;
    }
    let latest = latest(&m);
    db.close().await;
    tracing::info!(latest, "hub migrations applied");
    Ok(())
}

pub(crate) async fn native(db: &PgPool) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists(select from pg_catalog.pg_attribute
            where attrelid=to_regclass('datalog.predicate') and attname='internal' and not attisdropped)"
    ).fetch_one(db).await?)
}

fn validate_local_demo_target(
    options: &PgConnectOptions,
    account: &str,
    deployed: bool,
) -> anyhow::Result<()> {
    let host = options.get_host().trim_matches(['[', ']']);
    let loopback = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    anyhow::ensure!(
        !deployed
            && account == "demo"
            && loopback
            && options.get_socket().is_none()
            && options.get_database() == Some("hubdb")
            && options.get_username() == "postgres",
        "local demo requires the isolated AppHost hubdb on loopback as postgres with HUB_ACCOUNT=demo"
    );
    Ok(())
}

async fn check_local_demo_database(db: &PgPool) -> anyhow::Result<()> {
    let (owner, seeded): (bool, bool) = sqlx::query_as(
        "select current_database() = 'hubdb' and current_user = 'postgres' and session_user = 'postgres', \
         to_regclass('public.instance') is not null",
    )
    .fetch_one(db)
    .await
    .context("verify local demo database and owner")?;
    anyhow::ensure!(owner, "expected the local demo database and postgres owner");
    if seeded {
        let account: Option<String> = sqlx::query_scalar("select account from public.instance")
            .fetch_optional(db)
            .await
            .context("read the existing local demo account")?;
        anyhow::ensure!(
            account.is_none_or(|account| account == "demo"),
            "the database already belongs to a different Hub installation"
        );
    }
    Ok(())
}

async fn seed_local_demo(db: &PgPool) -> anyhow::Result<()> {
    let mut tx = db.begin().await.context("begin local demo setup")?;
    sqlx::query("insert into graph.circle (id, home) values ('demo', true) on conflict do nothing")
        .execute(&mut *tx)
        .await
        .context("create local demo home circle")?;
    let ready: bool = sqlx::query_scalar(
        "select graph.scope_ready() and exists (select from graph.circle where id = 'demo' and home)",
    )
    .fetch_one(&mut *tx)
    .await
    .context("verify the local demo home circle")?;
    anyhow::ensure!(
        ready,
        "the local demo database has a different or incomplete circle policy"
    );

    // The local AppHost configures a synthetic Better Auth user. Runtime graph access uses its stable user ID.
    sqlx::query(
        r#"insert into auth."user" (id, name, email, "emailVerified", "updatedAt")
           values ('factory-local-dev', 'dev', 'dev@local', true, now()) on conflict (email) do nothing"#,
    )
    .execute(&mut *tx)
    .await
    .context("create the synthetic AppHost user")?;
    let principal: String = sqlx::query_scalar(
        r#"select 'user:' || id from auth."user" where email = 'dev@local' and name = 'dev'
           and "emailVerified" and id ~ '^[A-Za-z0-9_-]{1,128}$'"#,
    )
    .fetch_one(&mut *tx)
    .await
    .context("resolve the synthetic AppHost user")?;
    sqlx::query(
        "insert into graph.circle_member (circle,principal,can_write,agent_read) \
         values ('demo',$1,true,true) on conflict do nothing",
    )
    .bind(principal)
    .execute(&mut *tx)
    .await
    .context("assign the synthetic user to the demo circle")?;
    tx.commit().await.context("commit local demo setup")?;
    Ok(())
}

/// Seeding public.instance with one call of public.seed_instance (0023): no row, it is written; a row exists, only
/// the time zone, limit, TTL, document roots and link labels (0027) change; a different account is rejected (HUBAC) and nothing is written. A time
/// zone change goes to the log as a WARN with the old and the new value.
pub async fn seed_instance(db: &PgPool, c: &Config) -> anyhow::Result<()> {
    let old: Option<String> =
        sqlx::query_scalar(
            "select public.seed_instance($1, $2, $3, $4::text::interval, $5, $6::text::jsonb)",
        )
            .bind(&c.account)
            .bind(&c.timezone)
            .bind(c.mailbox_pending_limit)
            .bind(c.mailbox_pending_ttl.as_deref())
            .bind(&c.document_roots)
            .bind(&c.document_link_labels)
            .fetch_one(db)
            .await
            .map_err(|e| {
                let code = e
                    .as_database_error()
                    .and_then(|d| d.code())
                    .map(|c| c.into_owned());
                let why = match code.as_deref() {
                    Some("HUBAC") => {
                        "HUB_ACCOUNT differs from the account written in public.instance"
                    }
                    Some("22023") => "HUB_TIMEZONE is not a time zone Postgres knows",
                    Some("22007" | "22008" | "22P02") => {
                        "HUB_MAILBOX_PENDING_TTL is not a Postgres interval"
                    }
                    Some("23514") => {
                        "an instance value (limit, TTL, HUB_DOCUMENT_LINK_LABELS) breaks a check of public.instance"
                    }
                    _ => "seed public.instance",
                };
                anyhow::Error::new(e).context(why)
            })?;
    match old {
        None => tracing::info!(account = %c.account, timezone = %c.timezone, "instance created"),
        Some(old) if old != c.timezone => tracing::warn!(
            account = %c.account,
            old = %old,
            new = %c.timezone,
            "instance timezone changed"
        ),
        Some(_) => tracing::info!(account = %c.account, "instance is up to date"),
    }
    Ok(())
}

/// Highest number of the embedded migrations (for the log).
fn latest(m: &Migrator) -> i64 {
    applicable(m).map(|x| x.version).max().unwrap_or(0)
}

fn applicable(m: &Migrator) -> impl Iterator<Item = &Migration> {
    m.iter().filter(|x| !x.migration_type.is_down_migration())
}

/// Schema check at service startup: every embedded migration is in `_sqlx_migrations`, applied successfully and with the same
/// checksum. Extra versions in the database (database newer than the image, rollback) are fine, as with `set_ignore_missing`.
/// Role hub only needs SELECT on the journal (0021_db_roles.sql).
pub async fn verify(db: &PgPool, m: &Migrator) -> anyhow::Result<()> {
    let rows: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("select version, success, checksum from public._sqlx_migrations")
            .fetch_all(db)
            .await
            .context("read _sqlx_migrations (no table: run `hub migrate` first)")?;
    let applied: HashMap<i64, (bool, Vec<u8>)> = rows
        .into_iter()
        .map(|(v, ok, sum)| (v, (ok, sum)))
        .collect();
    let (mut missing, mut failed, mut changed) = (Vec::new(), Vec::new(), Vec::new());
    for x in applicable(m) {
        match applied.get(&x.version) {
            None => missing.push(x.version),
            Some((false, _)) => failed.push(x.version),
            Some((true, sum)) if sum.as_slice() != &*x.checksum => changed.push(x.version),
            Some(_) => {}
        }
    }
    anyhow::ensure!(
        missing.is_empty() && failed.is_empty() && changed.is_empty(),
        "hub database schema does not match this image: missing {missing:?}, failed {failed:?}, \
         checksum changed {changed:?}; migrations run in `hub migrate` (Job hub-db-migrate), not in the service"
    );
    tracing::info!(latest = latest(m), "hub database schema is up to date");
    Ok(())
}

#[cfg(test)]
mod source_tests {
    use super::{Source, validate_local_demo_target};

    #[test]
    fn local_demo_requires_the_loopback_fixture_owner_and_database() {
        for uri in [
            "postgres://postgres@localhost:55443/hubdb",
            "postgres://postgres@127.0.0.1:55443/hubdb",
            "postgres://postgres@[::1]:55443/hubdb",
        ] {
            let options = uri.parse().unwrap();
            assert!(
                validate_local_demo_target(&options, "demo", false).is_ok(),
                "{uri}"
            );
            assert!(validate_local_demo_target(&options, "demo", true).is_err());
            assert!(validate_local_demo_target(&options, "staging", false).is_err());
        }
        for uri in [
            "postgres://postgres@db.example.com:55443/hubdb",
            "postgres://postgres@localhost:55443/staging",
            "postgres://app@localhost:55443/hubdb",
            "postgres://postgres@localhost:55443/hubdb?host=/tmp",
        ] {
            let options = uri.parse().unwrap();
            assert!(
                validate_local_demo_target(&options, "demo", false).is_err(),
                "{uri}"
            );
        }
    }

    #[test]
    fn hub_migrations_selects_the_source_and_refuses_anything_else() {
        #[cfg(chain)]
        {
            for v in [None, Some(""), Some("chain"), Some(" chain ")] {
                assert_eq!(Source::parse(v).unwrap(), Source::Chain, "{v:?}");
            }
            assert!(Source::Chain.migrator().iter().all(|x| x.version < 1000));
        }
        #[cfg(not(chain))]
        {
            for v in [None, Some(""), Some(" ")] {
                assert_eq!(Source::parse(v).unwrap(), Source::Baseline, "{v:?}");
            }
            assert!(Source::parse(Some("chain")).is_err());
        }
        assert_eq!(Source::parse(Some("baseline")).unwrap(), Source::Baseline);
        for v in ["Baseline", "base", "1000", "chain,baseline"] {
            assert!(Source::parse(Some(v)).is_err(), "{v:?}");
        }
        assert_eq!(
            Source::Baseline
                .migrator()
                .iter()
                .map(|x| x.version)
                .collect::<Vec<_>>(),
            (1000..=1049).chain([1051, 1052, 1053]).collect::<Vec<_>>()
        );
    }
}
