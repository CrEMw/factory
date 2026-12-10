use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::{
    callers, directory_identity::DirectoryIdentity, pg_tests::legacy_app, ticket_seed, tx,
};

const SERIES: &str = "knowledge-route-fixture";
const OCCURRENCE: &str = "/api/meetings/knowledge-route-fixture/occurrence";
const WRITE: &str = crate::graph_records::WRITE_PATH;
const IMPORTER: &str = "knowledge-fixture-importer";
const READER: &str = "knowledge-fixture-reader";
const OUTSIDER: &str = "knowledge-fixture-outsider";
const WEB: &str = "synthetic-knowledge-web-caller-secret";
const WORKER: &str = "synthetic-knowledge-worker-caller-secret";

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    user: Option<&str>,
    payload: Value,
) -> (StatusCode, Value) {
    let (caller, secret) = match user {
        Some(_) => ("hub-web", WEB),
        None => ("hub-meetings", WORKER),
    };
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header(callers::CALLER_HEADER, caller)
        .header("authorization", format!("Bearer {secret}"));
    if let Some(user) = user {
        request = request
            .header(tx::ACTOR_HEADER, format!("user:{user}"))
            .header(tx::ACTOR_KIND_HEADER, "agent");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(payload.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

async fn stored_snapshot(owner: &PgPool) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object('occurrence',to_jsonb(o),'series',to_jsonb(s),'captures',(
            select jsonb_agg(to_jsonb(c) order by c.external_id) from graph.meeting_capture c
            where (c.account,c.series,c.occurrence) = (o.account,o.series,o.occurrence)))
         from graph.meeting_occurrence o join graph.meeting_series s using (account,series)
         where o.account = public.instance_account() and o.series = $1 and o.occurrence = 'occurrence'",
    )
    .bind(SERIES)
    .fetch_one(owner)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn meeting_knowledge_retries_preserve_source_and_access() {
    let db = crate::pg_tests::db().await;
    let owner = PgPool::connect(&std::env::var("HUB_TEST_DB_URI").unwrap())
        .await
        .unwrap();
    let mut setup = tx::begin(&owner, &tx::Actor::seed("seed:meeting-knowledge-fixture"))
        .await
        .unwrap();
    sqlx::raw_sql(
        "insert into graph.node_kind (kind) values
           ('meeting_action'), ('meeting_decision'), ('meeting_proposal'), ('knowledge_fixture_fact')
           on conflict do nothing;
         insert into graph.node_write_policy (kind) values ('knowledge_fixture_fact');
         insert into graph.property_definition (node_kind,key,descriptor) values
           ('knowledge_fixture_fact','rank','{\"type\":\"integer\",\"required\":true}');
         insert into graph.rel_shape (rel,src_kind,dst_kind) values
           ('attended','person','meeting'), ('about','meeting','project'), ('has_material','meeting','document'),
           ('recorded_in','meeting_action','meeting'), ('recorded_in','meeting_decision','meeting'),
           ('recorded_in','meeting_proposal','meeting'), ('owned_by','meeting_action','person'),
           ('captured_at','knowledge_fixture_fact','meeting'),
           ('knowledge_material_ref','document','document') on conflict do nothing;",
    )
    .execute(&mut *setup)
    .await
    .unwrap();
    let fixture_nodes: Vec<(String, String)> = sqlx::query_as(
        "insert into graph.node (kind,key,name) values
           ('person','knowledge-fixture-person','Fixture Person'),
           ('person','knowledge-fixture-co-owner','Fixture Co-owner'),
           ('project','knowledge-fixture-project','Fixture Project'),
           ('document','knowledge-fixture-document','Fixture Existing Material')
         returning key,id::text",
    )
    .fetch_all(&mut *setup)
    .await
    .unwrap();
    sqlx::query(
        "insert into graph.person (node_id,handle,name)
         select id,key,name from graph.node where account = public.instance_account() and key = 'knowledge-fixture-person'",
    )
    .execute(&mut *setup)
    .await
    .unwrap();
    let tenant = "aa000000-0000-4000-8000-000000000001";
    let object = "ab000000-0000-4000-8000-000000000006";
    let directory_identity: DirectoryIdentity =
        serde_json::from_value(json!({"tenant_id":tenant,"object_id":object})).unwrap();
    sqlx::query(
        "insert into graph.person_directory_identity (handle,tenant_id,object_id,registered_by,registered_kind)
         values ('knowledge-fixture-person',$1::text::uuid,$2::text::uuid,$3,'human')",
    )
    .bind(tenant)
    .bind(object)
    .bind(format!("user:{IMPORTER}"))
    .execute(&mut *setup)
    .await
    .unwrap();
    sqlx::query("insert into graph.ontology_admin(principal) values ($1)")
        .bind(format!("user:{IMPORTER}"))
        .execute(&mut *setup)
        .await
        .unwrap();
    setup.commit().await.unwrap();
    let login_actor = tx::Actor {
        id: format!("user:{IMPORTER}"),
        kind: "human".into(),
        meta: None,
    };
    let mut binding = tx::begin(&owner, &login_actor).await.unwrap();
    tx::set_fresh(&mut binding).await.unwrap();
    directory_identity.set_verified(&mut binding).await.unwrap();
    sqlx::query(
        "insert into graph.person_login (user_id,handle) values ($1,'knowledge-fixture-person')",
    )
    .bind(IMPORTER)
    .execute(&mut *binding)
    .await
    .unwrap();
    binding.commit().await.unwrap();
    let fixture = |suffix: &str| {
        let key = format!("knowledge-fixture-{suffix}");
        fixture_nodes
            .iter()
            .find(|row| row.0 == key)
            .unwrap()
            .1
            .as_str()
    };
    let person = fixture("person");
    let co_owner = fixture("co-owner");
    let project = fixture("project");
    let existing_doc = fixture("document");
    ticket_seed::seed(&db, &[(
        "knowledge-source-fixture.jsonl".into(),
        r#"{"legacy_id":"KNOW-FIXTURE-1","project":"knowledge-fixture","summary":"Synthetic evidence ticket"}"#.into(),
    )])
    .await
    .unwrap();
    let callers = callers::CallerSet::new([("hub-meetings", WORKER), ("hub-web", WEB)]).unwrap();
    let app = legacy_app(db.clone(), callers::Callers::from_set(callers));
    let series_path = format!("/api/meeting-series/{SERIES}");
    let mut registry = json!({
        "title":"Synthetic meeting knowledge series", "readers":[IMPORTER, READER], "importers":[],
        "binding":{"organizer_id":"knowledge-organizer", "online_meeting_id":"knowledge-meeting", "calendar_series_id":"knowledge-calendar"}
    });
    let registration = request(&app, "PUT", &series_path, None, registry.clone()).await;
    assert_eq!(registration.0, StatusCode::OK, "{}", registration.1);
    assert_eq!(registration.1["series_revision"], 1);
    let mut snapshot = json!({
        "series_revision":1,"title":"Synthetic meeting knowledge", "starts_at":"2026-01-05T13:00:00Z",
        "properties":[{"key":"summary","value":"Preserve this synthetic snapshot"}],
        "embeddings":{"series":[0.1,0.2],"occurrence":[0.3,0.4]},
        "captures":[{"source":"fixture-recorder","external_id":"knowledge-shared","embedding":[0.5,0.6],"segments":[
            {"start_ms":120,"end_ms":340,"text":"Original evidence","embedding":[0.7,0.8]},
            {"start_ms":450,"end_ms":680,"text":"New shared evidence","embedding":[0.9,1.0]}
        ]}],
        "ticket_links":[{"legacy_id":"KNOW-FIXTURE-1","relation":"discussed_in","capture_id":"knowledge-shared","segment_index":0}]
    });
    let shared = request(&app, "PUT", OCCURRENCE, None, snapshot.clone()).await;
    assert_eq!(shared.0, StatusCode::OK, "{}", shared.1);
    let meeting = shared.1["node_id"].as_str().unwrap();
    let grant_path = crate::meeting_grants::PATH;
    let grant = |enabled| json!({"meeting":meeting,"person":person,"enabled":enabled});
    assert_eq!(
        request(&app, "POST", grant_path, Some(READER), grant(true))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&app, "POST", grant_path, None, grant(true)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(
            &app,
            "POST",
            grant_path,
            Some(IMPORTER),
            json!({"meeting":meeting,"person":co_owner,"enabled":true})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(&app, "POST", grant_path, Some(IMPORTER), grant(true)).await,
        (StatusCode::OK, json!({"enabled":true,"changed":true}))
    );
    assert_eq!(
        request(&app, "POST", grant_path, Some(IMPORTER), grant(true)).await,
        (StatusCode::OK, json!({"enabled":true,"changed":false}))
    );
    let mut legacy_boot = tx::begin(&db, &tx::Actor::seed("meeting-knowledge-grants"))
        .await
        .unwrap();
    sqlx::query("select graph.replace_meeting_knowledge_grants('[]')")
        .execute(&mut *legacy_boot)
        .await
        .unwrap();
    legacy_boot.commit().await.unwrap();
    assert_eq!(
        request(&app, "PUT", OCCURRENCE, Some(IMPORTER), snapshot.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let private = request(&app, "POST", &format!("{OCCURRENCE}/private-transcripts"), Some(IMPORTER), json!({
        "external_id":"knowledge-private","segments":[{"start_ms":12345,"end_ms":12700,"text":"Private synthetic evidence"}]
    })).await;
    assert_eq!(private.0, StatusCode::OK, "{}", private.1);
    registry["title"] = json!("Synthetic meeting knowledge series revised");
    let revised = request(&app, "PUT", &series_path, None, registry).await;
    assert_eq!(revised.0, StatusCode::OK, "{}", revised.1);
    assert_eq!(revised.1["series_revision"], 2);

    let read = |path: String, reader: &'static str| {
        let app = app.clone();
        async move {
            let (status, body) = request(&app, "GET", &path, Some(reader), Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        }
    };
    let edge_path = format!("/api/property-graph?kind=edge&node={meeting}");
    let initial = read(edge_path.clone(), READER).await;
    let existing_evidence = initial["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|edge| edge["label"] == "discussed_in")
        .unwrap();
    assert_eq!(existing_evidence["properties"]["segment_index"], 0);
    let source_before = stored_snapshot(&owner).await;
    assert_eq!(source_before["captures"].as_array().unwrap().len(), 2);

    let add = |user, body| request(&app, "POST", WRITE, user, body);
    let cue = json!({"capture_id":"knowledge-shared","segment_index":1});
    let material_url = "https://example.com/knowledge-deck";
    let material_key = format!("material:{:x}", Sha256::digest(material_url.as_bytes()));
    let payload = json!({
        "nodes":[
            {"ref":"action","label":"meeting_action","key":"action","name":"Fixture Action","parent":meeting,"expected_revision":2,
             "properties":{"description":"Verify the record"},"evidence":cue},
            {"ref":"decision","label":"meeting_decision","key":"decision","name":"Fixture Decision","parent":meeting,"expected_revision":2,
             "properties":{"description":"Use this shared cue"},"evidence":cue},
            {"ref":"proposal","label":"meeting_proposal","key":"proposal","name":"Fixture Proposal","parent":meeting,"expected_revision":2,
             "properties":{"description":"Try for one sprint","status":"Proposed"},"evidence":cue},
            {"ref":"material","label":"document","key":material_key,"name":"Fixture New Material","parent":meeting,"expected_revision":2,
             "properties":{"url":material_url}},
            {"ref":"fact","label":"knowledge_fixture_fact","key":"fact","name":"Fact from this occurrence","parent":meeting,
             "expected_revision":2,"properties":{"rank":3}}
        ],
        "edges":[
            {"from":{"id":person},"to":{"id":meeting},"label":"attended"},
            {"from":{"id":meeting},"to":{"id":project},"label":"about"},
            {"from":{"id":meeting},"to":{"id":existing_doc},"label":"has_material"},
            {"from":{"id":meeting},"to":{"ref":"material"},"label":"has_material"},
            {"from":{"ref":"action"},"to":{"id":meeting},"label":"recorded_in"},
            {"from":{"ref":"decision"},"to":{"id":meeting},"label":"recorded_in"},
            {"from":{"ref":"proposal"},"to":{"id":meeting},"label":"recorded_in"},
            {"from":{"ref":"action"},"to":{"id":person},"label":"owned_by"},
            {"from":{"ref":"action"},"to":{"id":co_owner},"label":"owned_by"},
            {"from":{"id":existing_evidence["from"]},"to":{"id":meeting},"label":"mentioned_in","evidence":cue},
            {"from":{"id":existing_evidence["from"]},"to":{"id":meeting},"label":"discussed_in",
             "evidence":{"capture_id":"knowledge-shared","segment_index":0}},
            {"from":{"ref":"fact"},"to":{"id":meeting},"label":"captured_at"}
        ]
    });
    for (actor, expected) in [
        (Some(READER), StatusCode::FORBIDDEN),
        (Some(OUTSIDER), StatusCode::NOT_FOUND),
        (None, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(add(actor, payload.clone()).await.0, expected);
    }
    let mut stale = payload.clone();
    stale["nodes"][0]["expected_revision"] = json!(1);
    assert_eq!(add(Some(IMPORTER), stale).await.0, StatusCode::CONFLICT);
    assert_eq!(read(edge_path.clone(), READER).await, initial);

    let first = add(Some(IMPORTER), payload.clone()).await;
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(first.1["edges"][10], *existing_evidence);
    assert_eq!(add(Some(IMPORTER), payload.clone()).await, first);
    let mut changed_replay = payload;
    changed_replay["nodes"][0]["properties"]["description"] =
        json!("Different content for the same key");
    assert_eq!(
        add(Some(IMPORTER), changed_replay).await.0,
        StatusCode::CONFLICT
    );
    let item_ids: Vec<&str> = first.1["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .take(3)
        .map(|record| record["id"].as_str().unwrap())
        .collect();
    assert_eq!(item_ids.len(), 3);
    let material = first.1["nodes"][3]["id"].as_str().unwrap();
    let fact = first.1["nodes"][4]["id"].as_str().unwrap();
    let fact_path = format!("/api/property-graph?kind=node&id={fact}");
    assert_eq!(
        read(fact_path.clone(), READER).await["items"][0]["properties"]["rank"],
        3
    );
    assert_eq!(read(fact_path, OUTSIDER).await["total"], 0);

    let after = read(edge_path.clone(), READER).await;
    let links = after["items"].as_array().unwrap();
    assert!(links.contains(existing_evidence));
    assert_eq!(
        after["total"].as_u64().unwrap(),
        initial["total"].as_u64().unwrap() + 9
    );
    for (relation, from, to) in [
        ("attended", person, meeting),
        ("about", meeting, project),
        ("has_material", meeting, existing_doc),
        ("has_material", meeting, material),
        ("recorded_in", item_ids[0], meeting),
        ("recorded_in", item_ids[1], meeting),
        ("recorded_in", item_ids[2], meeting),
        ("captured_at", fact, meeting),
        (
            "mentioned_in",
            existing_evidence["from"].as_str().unwrap(),
            meeting,
        ),
    ] {
        assert_eq!(
            links
                .iter()
                .filter(|e| e["label"] == relation && e["from"] == from && e["to"] == to)
                .count(),
            1
        );
    }
    let added_evidence = links
        .iter()
        .find(|edge| edge["label"] == "mentioned_in")
        .unwrap();
    assert_eq!(added_evidence["properties"]["segment_index"], 1);
    assert_eq!(
        added_evidence["properties"]["capture_id"],
        "knowledge-shared"
    );
    for (id, label) in
        item_ids
            .iter()
            .copied()
            .zip(["meeting_action", "meeting_decision", "meeting_proposal"])
    {
        let path = format!("/api/property-graph?kind=node&id={id}");
        let node = read(path.clone(), READER).await;
        assert_eq!(node["total"], 1);
        assert_eq!(node["items"][0]["label"], label);
        let properties = &node["items"][0]["properties"];
        assert_eq!(properties["start_ms"], 450);
        assert_eq!(properties["source_capture_id"], "knowledge-shared");
        assert_eq!(properties["source_segment_index"], 1);
        assert_eq!(properties["source_evidence_current"], true);
        if label == "meeting_proposal" {
            assert_eq!(properties["status"], "Proposed");
        }
        assert_eq!(read(path, OUTSIDER).await["total"], 0);
    }
    let material_path = format!("/api/property-graph?kind=node&id={material}");
    assert_eq!(
        read(material_path.clone(), READER).await["items"][0]["properties"]["url"],
        "https://example.com/knowledge-deck"
    );
    assert_eq!(read(material_path, OUTSIDER).await["total"], 0);
    let material_link = json!({"from":material,"to":existing_doc,"label":"knowledge_material_ref"});
    let added_material_link = request(
        &app,
        "POST",
        "/api/property-graph/edges",
        Some(IMPORTER),
        material_link.clone(),
    )
    .await;
    assert_eq!(
        added_material_link.0,
        StatusCode::CREATED,
        "{}",
        added_material_link.1
    );
    let canonical = request(
        &app,
        "POST",
        "/api/property-graph/edges?representation=graph",
        Some(IMPORTER),
        material_link.clone(),
    )
    .await;
    assert_eq!(canonical.0, StatusCode::OK, "{}", canonical.1);
    assert_eq!(canonical.1["id"], added_material_link.1["id"]);
    assert_eq!(
        read(
            "/api/property-graph?kind=edge&label=knowledge_material_ref".into(),
            OUTSIDER
        )
        .await["total"],
        0
    );
    for owner in [person, co_owner] {
        let owned_by = format!("/api/property-graph?kind=edge&label=owned_by&node={owner}");
        let owned = read(owned_by.clone(), READER).await;
        assert_eq!(owned["total"], 1);
        assert_eq!(owned["items"][0]["from"], item_ids[0]);
        assert_eq!(read(owned_by, OUTSIDER).await["total"], 0);
    }
    assert_eq!(read(edge_path.clone(), OUTSIDER).await["total"], 0);

    let private_cue = json!({"capture_id":private.1["capture_id"],"segment_index":0});
    let rolled_back = add(Some(IMPORTER), json!({
        "nodes":[
            {"ref":"rollback","label":"meeting_action","key":"rollback-valid","name":"Discard this action","parent":meeting,
             "expected_revision":2,"properties":{"description":"Valid first item"},"evidence":cue}
        ],
        "edges":[
            {"from":{"ref":"rollback"},"to":{"id":meeting},"label":"recorded_in"},
            {"from":{"id":existing_evidence["from"]},"to":{"id":meeting},"label":"discussed_in","evidence":private_cue}
        ],
    })).await;
    assert_eq!(rolled_back.0, StatusCode::BAD_REQUEST, "{}", rolled_back.1);
    assert_eq!(read(edge_path.clone(), READER).await, after);
    let parent = meeting.parse::<i64>().unwrap();
    let children: i64 =
        sqlx::query_scalar("select count(*) from graph.node where meeting_parent_id = $1")
            .bind(parent)
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(children, 5);
    assert_eq!(stored_snapshot(&owner).await, source_before);

    snapshot["series_revision"] = json!(2);
    let scheduled = request(&app, "PUT", OCCURRENCE, None, snapshot.clone()).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    assert_eq!(read(edge_path, READER).await, after);
    let source_before_graph_links = stored_snapshot(&owner).await;

    let generic_actor = tx::Actor {
        id: format!("user:{IMPORTER}"),
        kind: "agent".to_owned(),
        meta: None,
    };
    let mut generic = tx::begin(&db, &generic_actor).await.unwrap();
    let error = sqlx::query(
        "insert into graph.node (kind,key,name,meeting_parent_id) values ('meeting_action','generic-bypass','Generic bypass',$1)",
    ).bind(parent).execute(&mut *generic).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    generic.rollback().await.unwrap();

    let mut generic = tx::begin(&db, &generic_actor).await.unwrap();
    let error = sqlx::query(
        "insert into graph.edge (src,src_kind,rel,dst,dst_kind,state)
         values ($1,'person','attended',$2,'meeting','confirmed')",
    )
    .bind(co_owner.parse::<i64>().unwrap())
    .bind(parent)
    .execute(&mut *generic)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    generic.rollback().await.unwrap();

    let graph_links = "/api/property-graph/edges?representation=graph";
    let attendance = json!({"from":co_owner,"to":meeting,"label":"attended"});
    for (actor, expected) in [
        (READER, StatusCode::FORBIDDEN),
        (OUTSIDER, StatusCode::NOT_FOUND),
    ] {
        assert_eq!(
            request(&app, "POST", graph_links, Some(actor), attendance.clone())
                .await
                .0,
            expected
        );
    }
    let added = request(
        &app,
        "POST",
        graph_links,
        Some(IMPORTER),
        attendance.clone(),
    )
    .await;
    assert_eq!(added.0, StatusCode::CREATED, "{}", added.1);
    assert_eq!(added.1["from_label"], "person");
    assert_eq!(added.1["to_label"], "meeting");
    let replay = request(
        &app,
        "POST",
        graph_links,
        Some(IMPORTER),
        attendance.clone(),
    )
    .await;
    assert_eq!(replay, (StatusCode::OK, added.1));
    let visible_links = read(
        format!("/api/property-graph?kind=edge&node={meeting}"),
        READER,
    )
    .await;
    assert_eq!(
        visible_links["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|edge| edge["label"] == "attended" && edge["from"] == co_owner)
            .count(),
        1
    );
    assert_eq!(
        read(
            format!("/api/property-graph?kind=edge&node={meeting}"),
            OUTSIDER
        )
        .await["total"],
        0
    );

    let owner_link = json!({"from":item_ids[0],"to":co_owner,"label":"owned_by"});
    assert_eq!(
        request(
            &app,
            "POST",
            graph_links,
            Some(IMPORTER),
            owner_link.clone()
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        request(&app, "POST", graph_links, Some(READER), owner_link)
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    let other_path = format!("/api/meetings/{SERIES}/other-occurrence");
    let other = request(
        &app,
        "PUT",
        &other_path,
        None,
        json!({
            "series_revision":2, "title":"Another occurrence", "starts_at":"2026-01-06T13:00:00Z",
            "captures":[], "ticket_links":[]
        }),
    )
    .await;
    assert_eq!(other.0, StatusCode::OK, "{}", other.1);
    let other_id = other.1["node_id"].as_str().unwrap();
    for invalid_link in [
        json!({"from":co_owner,"to":other_id,"label":"attended"}),
        json!({"from":item_ids[0],"to":other_id,"label":"recorded_in"}),
        json!({"from":fact,"to":other_id,"label":"captured_at"}),
    ] {
        assert_eq!(
            request(&app, "POST", graph_links, Some(IMPORTER), invalid_link)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
    let fake_evidence = json!({"from":existing_evidence["from"],"to":meeting,"label":"discussed_in",
        "evidence":cue,"properties":{"source":"forged"}});
    assert_eq!(
        request(&app, "POST", graph_links, Some(IMPORTER), fake_evidence)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(request(&app, "POST", graph_links, Some(IMPORTER),
        json!({"from":existing_evidence["from"],"to":meeting,"label":"discussed_in","evidence":private_cue})).await.0,
        StatusCode::BAD_REQUEST);
    assert_eq!(stored_snapshot(&owner).await, source_before_graph_links);

    snapshot["captures"][0]["segments"][1]["speaker"] = json!("A corrected speaker");
    let edited = request(&app, "PUT", OCCURRENCE, None, snapshot).await;
    assert_eq!(edited.0, StatusCode::OK, "{}", edited.1);
    let historical = read(format!("/api/property-graph?id={}", item_ids[0]), READER).await;
    assert_eq!(
        historical["items"][0]["properties"]["source_evidence_current"],
        false
    );

    let mut rebound = tx::begin(&owner, &login_actor).await.unwrap();
    tx::set_fresh(&mut rebound).await.unwrap();
    directory_identity.set_verified(&mut rebound).await.unwrap();
    sqlx::query("update graph.person_login set retired_at=now(), retired_by='-' where account=public.instance_account()
                 and handle='knowledge-fixture-person' and user_id=$1 and retired_at is null")
        .bind(IMPORTER).execute(&mut *rebound).await.unwrap();
    sqlx::query(
        "insert into graph.person_login (user_id,handle) values ($1,'knowledge-fixture-person')",
    )
    .bind(IMPORTER)
    .execute(&mut *rebound)
    .await
    .unwrap();
    rebound.commit().await.unwrap();
    assert_eq!(
        request(
            &app,
            "POST",
            graph_links,
            Some(IMPORTER),
            attendance.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&app, "POST", grant_path, Some(IMPORTER), grant(true)).await,
        (StatusCode::OK, json!({"enabled":true,"changed":true}))
    );

    assert_eq!(
        request(&app, "POST", grant_path, Some(IMPORTER), grant(false)).await,
        (StatusCode::OK, json!({"enabled":false,"changed":true}))
    );
    assert_eq!(
        request(&app, "POST", grant_path, Some(IMPORTER), grant(false)).await,
        (StatusCode::OK, json!({"enabled":false,"changed":false}))
    );
    assert_eq!(
        request(&app, "POST", graph_links, Some(IMPORTER), attendance)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        add(
            Some(IMPORTER),
            json!({"edges":[{"from":{"id":person},"to":{"id":meeting},"label":"attended"}]})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let changes: Vec<bool> = sqlx::query_scalar(
        "select enabled from graph.meeting_write_grant_audit where meeting_id=$1 order by id",
    )
    .bind(parent)
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(changes, [true, true, false]);

    let cleared = request(
        &app,
        "PUT",
        &series_path,
        None,
        json!({
            "title":"Synthetic meeting knowledge series revised", "readers":[], "importers":[]
        }),
    )
    .await;
    assert_eq!(cleared.0, StatusCode::OK, "{}", cleared.1);
    assert_eq!(
        read(format!("/api/property-graph?id={}", item_ids[0]), READER).await["total"],
        0
    );
}
