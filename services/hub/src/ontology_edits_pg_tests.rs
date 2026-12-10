use axum::{Extension, Json, extract::State};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};

use crate::{callers::Caller, graph, migrations, ontology, tx};

async fn editor(db: &PgPool, id: &str, kind: &str) -> Transaction<'static, Postgres> {
    tx::begin(
        db,
        &tx::Actor {
            id: id.into(),
            kind: kind.into(),
            meta: Some(json!({"claim":{"why":"set up test catalog"}})),
        },
    )
    .await
    .unwrap()
}

async fn apply(
    db: &mut Transaction<'_, Postgres>,
    scope: Option<&str>,
    revision: i32,
    definitions: Value,
) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar("select graph.apply_ontology($1, $2, $3)")
        .bind(scope)
        .bind(revision)
        .bind(definitions)
        .fetch_one(&mut **db)
        .await
}

async fn scopes(db: &mut Transaction<'_, Postgres>) -> Value {
    sqlx::query_scalar("select graph.ontology_edit_scopes()")
        .fetch_one(&mut **db)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn ontology_edits_require_independent_grants_and_isolate_circle_fields() {
    let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
    let admin = PgPool::connect(&uri).await.unwrap();
    let database = format!("hub_ontology_edits_{}", std::process::id());
    sqlx::query(&format!("create database {database}"))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let uri = format!("{base}/{database}");
    let owner = PgPool::connect(&uri).await.unwrap();
    migrations::baseline().run(&owner).await.unwrap();
    sqlx::query("select public.seed_instance('acme', 'Etc/UTC', 20, null, '{}')")
        .execute(&owner)
        .await
        .unwrap();
    let runtime = PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set role hub").execute(conn).await?;
                Ok(())
            })
        })
        .connect(&uri)
        .await
        .unwrap();

    let mut outsider = editor(&runtime, "user:bob", "agent").await;
    assert_eq!(scopes(&mut outsider).await, json!([]));
    assert_eq!(
        apply(&mut outsider, None, 0, json!({}))
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("GRDEN")
    );
    outsider.rollback().await.unwrap();
    assert_eq!(
        sqlx::query("insert into graph.node_kind (kind) values ('raw_catalog')")
            .execute(&runtime)
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("42501")
    );
    sqlx::query("insert into graph.ontology_admin (principal) values ('user:alice')")
        .execute(&owner)
        .await
        .unwrap();
    let mut editor_tx = editor(&runtime, "user:alice", "agent").await;
    assert_eq!(
        scopes(&mut editor_tx).await,
        json!([{"circle":null,"namespace":null,"revision":0}])
    );
    let global = json!({
        "nodeKinds":[{"label":"product_plan"}],
        "edgeTypes":[{"label":"plans","from":"product_plan","to":"project"}],
        "properties":[{"nodeKind":"product_plan","key":"release","type":"string","required":true}]
    });
    assert_eq!(
        apply(&mut editor_tx, None, 0, global.clone())
            .await
            .unwrap(),
        json!({"revision": 1,"added": 3})
    );
    assert_eq!(
        apply(&mut editor_tx, None, 0, global.clone())
            .await
            .unwrap(),
        json!({"revision": 1,"added": 0})
    );
    editor_tx.commit().await.unwrap();

    for (revision, definitions, code) in [
        (0, json!({"nodeKinds":[{"label":"stale_type"}]}), "GRCFL"),
        (
            1,
            json!({"properties":[{"nodeKind":"product_plan","key":"release","type":"boolean","required":true}]}),
            "GRCFL",
        ),
        (1, json!({"nodeKinds":[{"label":"product__plan"}]}), "GRCFL"),
        (
            1,
            json!({"nodeKinds":[{"label":"product_plan_node"}]}),
            "GRCFL",
        ),
        (
            1,
            json!({"nodeKinds":[{"label":"plans_product_plan_to_project_edge"}]}),
            "GRCFL",
        ),
        (
            1,
            json!({"edgeTypes":[{"label":"plans_","from":"product_plan","to":"project"}]}),
            "GRCFL",
        ),
        (
            1,
            json!({"properties":[{"nodeKind":"product_plan","key":"Release","type":"integer"}]}),
            "GRCFL",
        ),
        (
            1,
            json!({"properties":[{"nodeKind":"product_plan","key":"property_release","type":"integer"}]}),
            "GRCFL",
        ),
        (
            1,
            json!({"properties":[{"nodeKind":"product_plan","key":"property_release2","type":"integer"}]}),
            "GRCFL",
        ),
        (
            1,
            json!({"properties":[{"nodeKind":"product_plan","key":"Release[","type":"integer"}]}),
            "22023",
        ),
        (
            1,
            json!({"nodeKinds":[{"label":"rollback_type"}],"edgeTypes":[{"label":"bad_ref","from":"rollback_type","to":"missing"}]}),
            "22023",
        ),
        (
            1,
            json!({"nodeKinds":[{"label":"acl_type","writable":true}]}),
            "22023",
        ),
        (
            1,
            json!({"properties":[{"nodeKind":"product_plan","key":"existing_required","type":"string","required":true}]}),
            "22023",
        ),
        (
            1,
            json!({"properties":[{"nodeKind":"transcript","key":"hidden","type":"string"}]}),
            "22023",
        ),
    ] {
        let mut editor_tx = editor(&runtime, "user:alice", "agent").await;
        assert_eq!(
            apply(&mut editor_tx, None, revision, definitions)
                .await
                .unwrap_err()
                .as_database_error()
                .unwrap()
                .code()
                .as_deref(),
            Some(code)
        );
        editor_tx.rollback().await.unwrap();
    }
    let global_state: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from graph.node_kind where kind in ('stale_type', 'rollback_type', 'acl_type')),
         (select count(*) from graph.node_write_policy where kind = 'product_plan'),
         (select count(*) from graph.ontology_edit_audit where circle is null and revision = 1 and actor = 'user:alice'
             and actor_meta #>> '{claim,why}' = 'set up test catalog')",
    ).fetch_one(&owner).await.unwrap();
    assert_eq!(global_state, (0, 0, 1));

    sqlx::raw_sql(
        "insert into graph.circle (id, home) values ('home', true), ('alpha',false), ('child',false), ('beta',false);
         insert into graph.circle_parent values ('alpha','home'), ('child','alpha'), ('beta','home');
         insert into graph.circle_member (circle,principal,can_write,agent_read,can_schema,is_owner) values
            ('alpha','user:alice',false,true,false,true), ('child','user:child',true,false,false,false),
            ('beta','user:bob',true,false,true,false), ('child','user:carol',false,false,false,true);
         insert into graph.circle_ontology (circle,namespace) values
            ('home','home'), ('alpha','alpha'), ('child','child'), ('beta','beta');",
    ).execute(&owner).await.unwrap();
    let mut beta = editor(&runtime, "user:bob", "agent").await;
    assert_eq!(scopes(&mut beta).await, json!([]));
    assert_eq!(
        apply(&mut beta, Some("beta"), 0, json!({}))
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("GRDEN")
    );
    beta.rollback().await.unwrap();
    let mut beta = editor(&runtime, "user:bob", "human").await;
    assert_eq!(
        scopes(&mut beta).await,
        json!([{"circle":"beta","namespace":"beta","revision":0}])
    );
    beta.rollback().await.unwrap();
    let mut child_owner = editor(&runtime, "user:carol", "agent").await;
    assert_eq!(scopes(&mut child_owner).await, json!([]));
    assert_eq!(
        apply(&mut child_owner, Some("child"), 0, json!({}))
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("GRDEN")
    );
    child_owner.rollback().await.unwrap();
    let mut child_owner = editor(&runtime, "user:carol", "human").await;
    assert_eq!(
        scopes(&mut child_owner).await,
        json!([{"circle":"child","namespace":"child","revision":0}])
    );
    child_owner.rollback().await.unwrap();
    let mut alpha = editor(&runtime, "user:alice", "agent").await;
    assert_eq!(
        scopes(&mut alpha).await,
        json!([{"circle":"alpha","namespace":"alpha","revision":0}])
    );
    let local = json!({
        "nodeKinds":[{"label":"alpha_plan"}],
        "edgeTypes":[{"label":"alpha_plans","from":"alpha_plan","to":"project"}],
        "properties":[
            {"nodeKind":"alpha_plan","key":"status","type":"string","required":true,"description":"Current stage of the plan."},
            {"edgeType":"alpha_plans","from":"alpha_plan","to":"project","key":"rank","type":"integer","required":true,"description":"Priority in this project."}
        ]
    });
    assert_eq!(
        apply(&mut alpha, Some("alpha"), 0, local.clone())
            .await
            .unwrap(),
        json!({"revision":1,"added":4})
    );
    assert_eq!(
        apply(&mut alpha, Some("alpha"), 0, local).await.unwrap(),
        json!({"revision":1,"added":0})
    );
    alpha.commit().await.unwrap();
    for (reader, visible) in [("user:alice", true), ("user:bob", false)] {
        let Json(catalog) = ontology::get(
            State(runtime.clone()),
            Extension(Caller("hub-web".into())),
            tx::Actor {
                id: reader.into(),
                kind: "human".into(),
                meta: None,
            },
        )
        .await
        .unwrap();
        for (key, label, property, description) in [
            (
                "node_kinds",
                "alpha_plan",
                "status",
                "Current stage of the plan.",
            ),
            (
                "edge_types",
                "alpha_plans",
                "rank",
                "Priority in this project.",
            ),
        ] {
            let actual = catalog[key]
                .as_array()
                .unwrap()
                .iter()
                .find(|kind| kind["label"] == label)
                .and_then(|kind| kind["properties"][property]["description"].as_str());
            assert_eq!(actual, visible.then_some(description));
        }
    }
    let mut schema_only = editor(&runtime, "user:alice", "human").await;
    let create_record = "insert into graph.node (kind,key,properties)
        select p.kind,$1,$2 from graph.node_write_policy p
        where p.account=public.instance_account() and p.kind='alpha_plan'";
    let error = sqlx::query(create_record)
        .bind("schema_only")
        .bind(json!({"status":"draft"}))
        .execute(&mut *schema_only)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("GRDEN")
    );
    schema_only.rollback().await.unwrap();
    sqlx::query("update graph.circle_member set can_write=true where principal='user:alice' and circle='alpha'")
        .execute(&owner).await.unwrap();
    let mut writer = editor(&runtime, "user:alice", "human").await;
    assert_eq!(
        sqlx::query(create_record)
            .bind("missing_required")
            .bind(json!({}))
            .execute(&mut *writer)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_eq!(
        writer
            .commit()
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("GPRVL")
    );
    let mut writer = editor(&runtime, "user:alice", "human").await;
    assert_eq!(
        sqlx::query(create_record)
            .bind("has_required")
            .bind(json!({"status":"draft"}))
            .execute(&mut *writer)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    writer.commit().await.unwrap();
    for (scope, definitions, code) in [
        (
            Some("alpha"),
            json!({"properties":[{"nodeKind":"alpha_plan","key":"bad_description","type":"string","description":123}]}),
            "22023",
        ),
        (
            Some("alpha"),
            json!({"properties":[{"edgeType":"alpha_plans","from":"alpha_plan","to":"project","key":"long_description","type":"string","description":"a".repeat(1001)}]}),
            "22023",
        ),
        (
            Some("alpha"),
            json!({"properties":[{"nodeKind":"alpha_plan","key":"status","type":"string","required":true,"description":"A conflicting description."}]}),
            "GRCFL",
        ),
        (None, json!({}), "GRDEN"),
        (Some("home"), json!({}), "GRDEN"),
        (Some("child"), json!({}), "GRDEN"),
        (Some("beta"), json!({}), "GRDEN"),
        (
            Some("alpha"),
            json!({"nodeKinds":[{"label":"foreign_plan"}]}),
            "GRDEN",
        ),
        (
            Some("alpha"),
            json!({"properties":[{"nodeKind":"project","key":"global_field","type":"string"}]}),
            "GRDEN",
        ),
    ] {
        let mut alpha = editor(&runtime, "user:alice", "agent").await;
        assert_eq!(
            apply(&mut alpha, scope, 1, definitions)
                .await
                .unwrap_err()
                .as_database_error()
                .unwrap()
                .code()
                .as_deref(),
            Some(code)
        );
        alpha.rollback().await.unwrap();
    }

    let mut setup = tx::begin(&owner, &tx::Actor::seed("seed:ontology-fixture"))
        .await
        .unwrap();
    sqlx::raw_sql(
        "insert into graph.node (kind,key,properties,circle_labels,writer_circle) values
            ('alpha_plan','inside','{\"status\":\"draft\"}',array['alpha'],'alpha'),
            ('alpha_plan','descendant','{\"optional\":3}',array['child'],'child'),
            ('alpha_plan','mixed','{\"optional\":3}',array['alpha','beta'],'alpha');
         insert into graph.node (kind,key) values ('project','edge-root');",
    )
    .execute(&mut *setup)
    .await
    .unwrap();
    setup.commit().await.unwrap();
    let mut writer = editor(&runtime, "user:alice", "human").await;
    let write_edge = "insert into graph.edge (rel,src,src_kind,dst,dst_kind,properties)
        select 'alpha_plans', a.id, a.kind, b.id, b.kind, $1 from graph.node a, graph.node b
        where a.key='inside' and b.key='edge-root'";
    sqlx::query(write_edge)
        .bind(json!({}))
        .execute(&mut *writer)
        .await
        .unwrap();
    assert_eq!(
        writer
            .commit()
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("GPRVL")
    );
    let mut writer = editor(&runtime, "user:alice", "human").await;
    let (from, to, target_writable): (String, String, bool) = sqlx::query_as(
        "select a.scope_id::text,b.scope_id::text,graph.writable(b.circle_labels,b.writer_circle)
         from graph.node a, graph.node b where a.key='inside' and b.key='edge-root'",
    )
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    assert!(!target_writable);
    let input = || {
        serde_json::from_value(json!({
            "from":from,"to":to,"label":"alpha_plans","properties":{"rank":2}
        }))
        .unwrap()
    };
    let (created, receipt) = graph::write_edge_by_id(&mut writer, input(), true)
        .await
        .unwrap();
    assert!(created);
    writer.commit().await.unwrap();
    let mut writer = editor(&runtime, "user:alice", "human").await;
    assert_eq!(
        graph::write_edge_by_id(&mut writer, input(), true)
            .await
            .unwrap(),
        (false, receipt)
    );
    writer.commit().await.unwrap();
    let mut alpha = editor(&runtime, "user:alice", "agent").await;
    assert_eq!(
        apply(
            &mut alpha,
            Some("alpha"),
            1,
            json!({"properties":[{"nodeKind":"alpha_plan","key":"optional","type":"string"}]})
        )
        .await
        .unwrap(),
        json!({"revision":2,"added":1})
    );
    alpha.commit().await.unwrap();
    sqlx::query("update graph.circle_member set is_owner=false where principal='user:alice' and circle='alpha'")
        .execute(&owner).await.unwrap();
    let mut former_owner = editor(&runtime, "user:alice", "agent").await;
    assert_eq!(scopes(&mut former_owner).await, json!([]));
    assert_eq!(
        apply(&mut former_owner, Some("alpha"), 2, json!({}))
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("GRDEN")
    );
    former_owner.rollback().await.unwrap();
    let mut child = editor(&runtime, "user:child", "human").await;
    assert_eq!(scopes(&mut child).await, json!([]));
    let projected: Value = sqlx::query_scalar(
        "select graph.project_properties(kind,null,null,circle_labels,properties) from graph.node where key='descendant'"
    ).fetch_one(&mut *child).await.unwrap();
    assert_eq!(projected, json!({}));
    sqlx::query("update graph.node set properties = properties where key='descendant'")
        .execute(&mut *child)
        .await
        .unwrap();
    child.commit().await.unwrap();
}
