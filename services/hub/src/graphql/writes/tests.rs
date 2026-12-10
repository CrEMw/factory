use serde_json::json;

use super::*;

fn review_types() -> Types {
    Types::new(json!({
        "node_kinds": [{
            "name": "Review Record",
            "label": "review_record",
            "writable": true,
            "properties": {
                "review_score": {"type": "number", "description": "Review score in points."},
                "computed_score": {"type": "number", "storage": "native"}
            }
        }]
    }))
}

#[test]
fn typed_write_properties_keep_catalog_keys_and_reject_a_second_input() {
    let types = review_types();
    let mut body = json!({
        "label": "review_record",
        "name": "Review",
        "typedProperties": {"review_record": {"reviewScore": 4.5}}
    })
    .as_object()
    .unwrap()
    .clone();
    let mut conflict = body.clone();
    conflict.insert("properties".into(), json!({}));
    assert!(typed_properties(&mut conflict, RecordKind::Node, &types).is_err());
    let declared = typed_properties(&mut body, RecordKind::Node, &types)
        .unwrap()
        .unwrap();
    assert_eq!(declared.label, "review_record");
    assert_eq!(body["properties"], json!({"review_score": 4.5}));
}

#[tokio::test]
async fn standard_introspection_describes_typed_write_inputs() {
    let response = write_schema(review_types())
        .execute(
            r#"{
                typed: __type(name:"Graph_NodePropertiesInput") { isOneOf }
                fields: __type(name:"Graph_ReviewRecord_Properties") {
                    inputFields { name description }
                }
            }"#,
        )
        .await
        .into_result()
        .unwrap();
    assert_eq!(
        response.data.into_json().unwrap(),
        json!({
            "typed":{"isOneOf":true},
            "fields":{"inputFields":[{"name":"reviewScore","description":"Review score in points."}]}
        })
    );
}

fn write_schema(types: Types) -> async_graphql::dynamic::Schema {
    let types = Arc::new(types);
    let query =
        Object::new("Query").field(Field::new("guest", TypeRef::named(TypeRef::STRING), |_| {
            FieldFuture::from_value(None)
        }));
    let builder = async_graphql::dynamic::Schema::build("Query", Some("Mutation"), None);
    let (builder, mutation) = register(builder, Object::new("Mutation"), &types);
    types
        .register(builder)
        .register(query)
        .register(mutation)
        .finish()
        .unwrap()
}

#[tokio::test]
async fn ontology_mutation_uses_typed_input_result_and_oneof_target() {
    let schema = write_schema(Types::new(json!({
        "edit_scopes": [{"circle": null, "revision": 0}]
    })));
    let response = schema
        .execute(
            r#"{
                mutation: __type(name: "Mutation") {
                    fields {
                        name type { kind ofType { name } }
                        args { name type { kind ofType { name } } }
                    }
                }
                target: __type(name: "OntologyPropertyTargetInput") {
                    isOneOf inputFields { name }
                }
                propertyType: __type(name: "OntologyPropertyType") {
                    enumValues { name }
                }
            }"#,
        )
        .await
        .into_result()
        .unwrap()
        .data
        .into_json()
        .unwrap();
    let mutation = response["mutation"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["name"] == "applyOntology")
        .unwrap();
    assert_eq!(
        *mutation,
        json!({
            "name": "applyOntology",
            "type": {"kind": "NON_NULL", "ofType": {"name": "OntologyChangeResult"}},
            "args": [{
                "name": "input",
                "type": {"kind": "NON_NULL", "ofType": {"name": "OntologyChangeInput"}}
            }]
        })
    );
    assert_eq!(
        response["target"],
        json!({"isOneOf":true,"inputFields":[{"name":"nodeKind"},{"name":"edge"}]})
    );
    assert_eq!(
        response["propertyType"]["enumValues"],
        json!(
            [
                "STRING", "INTEGER", "NUMBER", "BOOLEAN", "DATETIME", "ARRAY", "OBJECT", "JSON"
            ]
            .map(|name| json!({"name": name}))
        )
    );
    let rejected = schema
        .execute(
            r#"mutation {
                applyOntology(input:{expectedRevision:0,properties:[{
                    target:{nodeKind:"ticket",edge:{label:"blocks",from:"ticket",to:"ticket"}},
                    key:"score",type:INTEGER
                }]}) { revision added }
            }"#,
        )
        .await;
    assert!(!rejected.errors.is_empty());
    assert!(
        rejected.errors[0]
            .message
            .to_ascii_lowercase()
            .contains("oneof"),
        "{:?}",
        rejected.errors
    );
}

#[test]
fn typed_ontology_input_preserves_targets_and_omits_nullable_definition_fields() {
    let input: OntologyChange = serde_json::from_value(json!({
        "circle": "alpha",
        "expectedRevision": 3,
        "nodeKinds": {"label": "alpha_work"},
        "edgeTypes": null,
        "properties": [
            {
                "target": {"nodeKind": "alpha_work"},
                "key": "estimate",
                "type": "INTEGER",
                "required": false,
                "description": null
            },
            {
                "target": {"edge": {"label": "alpha_blocks", "from": "alpha_work", "to": "alpha_work"}},
                "key": "metadata",
                "type": "JSON",
                "required": null,
                "description": "Relevant planning metadata."
            }
        ]
    }))
    .unwrap();
    assert_eq!(
        input.body(),
        json!({
            "scope": "alpha",
            "expected_revision": 3,
            "definitions": {
                "nodeKinds": [{"label": "alpha_work"}],
                "properties": [
                    {"nodeKind":"alpha_work","key":"estimate","type":"integer","required":false},
                    {
                        "edgeType":"alpha_blocks","from":"alpha_work","to":"alpha_work",
                        "key":"metadata","type":"json","description":"Relevant planning metadata."
                    }
                ]
            }
        }),
    );
}

#[test]
fn graph_id_numbers_must_be_safe_for_existing_clients() {
    assert_eq!(id_text(&json!(42)).unwrap(), "42");
    assert!(id_text(&json!(9_007_199_254_740_992_u64)).is_err());
    assert_eq!(
        id_text(&json!("9007199254740992")).unwrap(),
        "9007199254740992"
    );
}
