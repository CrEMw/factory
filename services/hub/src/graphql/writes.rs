use std::{borrow::Cow, sync::Arc};

use async_graphql::{
    Error, ErrorExtensions, Result,
    dynamic::{
        Enum, Field, FieldFuture, FieldValue, InputObject, InputValue, Object, SchemaBuilder,
        TypeRef,
    },
};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use super::{
    GraphContext, graphql_error,
    identity::{decode_edge_id, decode_node_id, encode_edge_id},
    read_node,
    types::{Definition, EDGE, JSON, NODE, Types},
};
use crate::{graph, graph_records, meeting_grants, ontology};

const TYPED_NODE: &str = "Graph_NodePropertiesInput";
const TYPED_EDGE: &str = "Graph_EdgePropertiesInput";
const EVIDENCE: &str = "Graph_SegmentEvidenceInput";
const DIRECTORY_ID: &str = "Graph_DirectoryIdentityInput";
const WRITE_ENDPOINT: &str = "Graph_WriteEndpointInput";
const CREATE_NODE: &str = "CreateNodeInput";
const UPDATE_NODE: &str = "UpdateNodeInput";
const CONNECT_NODES: &str = "Graph_ConnectNodesInput";
const WRITE_NODE: &str = "Graph_WriteNodeInput";
const WRITE_EDGE: &str = "Graph_WriteEdgeInput";
const WRITE_GRAPH: &str = "Graph_WriteInput";
const WRITE_RESULT: &str = "Graph_WriteResult";
const DISCONNECT_RESULT: &str = "Graph_DisconnectResult";
const CLOSE_REASON: &str = "Graph_EdgeCloseReason";
const ONTOLOGY_CHANGE: &str = "OntologyChangeInput";
const ONTOLOGY_CHANGE_RESULT: &str = "OntologyChangeResult";
const ONTOLOGY_NODE_KIND: &str = "OntologyNodeKindInput";
const ONTOLOGY_EDGE_TYPE: &str = "OntologyEdgeTypeInput";
const ONTOLOGY_PROPERTY: &str = "OntologyPropertyInput";
const ONTOLOGY_PROPERTY_TARGET: &str = "OntologyPropertyTargetInput";
const ONTOLOGY_PROPERTY_TYPE: &str = "OntologyPropertyType";

type Body = Map<String, Value>;

#[derive(Clone, Copy)]
enum RecordKind {
    Node,
    Edge,
}

impl RecordKind {
    fn definitions(self, types: &Types) -> &[Definition] {
        match self {
            Self::Node => types.node_kinds(),
            Self::Edge => types.edge_kinds(),
        }
    }

    fn writable(self, definition: &Definition) -> bool {
        let can_write = match self {
            Self::Node => definition.writable || definition.parent_writable,
            Self::Edge => definition.linkable,
        };
        can_write && definition.fields.iter().any(|property| !property.read_only)
    }

    fn key(self, definition: &Definition) -> String {
        match self {
            Self::Node => definition.label.clone(),
            Self::Edge => {
                let mut key = definition.graphql_type.clone();
                key[..1].make_ascii_lowercase();
                key
            }
        }
    }

    fn input_name(self) -> &'static str {
        match self {
            Self::Node => TYPED_NODE,
            Self::Edge => TYPED_EDGE,
        }
    }
}

fn register_typed_properties(
    mut builder: SchemaBuilder,
    kind: RecordKind,
    types: &Types,
) -> (SchemaBuilder, bool) {
    let mut choice = InputObject::new(kind.input_name())
        .description("Supply properties for exactly one ontology type.")
        .oneof();
    let mut available = false;
    for definition in kind.definitions(types).iter().filter(|d| kind.writable(d)) {
        let input_name = format!("Graph_{}_Properties", definition.graphql_type);
        let properties = definition.fields.iter().filter(|p| !p.read_only).fold(
            InputObject::new(&input_name),
            |input, property| {
                let mut field = InputValue::new(&property.field, TypeRef::named(property.scalar));
                if let Some(description) = &property.description {
                    field = field.description(description);
                }
                input.field(field)
            },
        );
        builder = builder.register(properties);
        choice = choice.field(InputValue::new(
            kind.key(definition),
            TypeRef::named(input_name),
        ));
        available = true;
    }
    if available {
        builder = builder.register(choice);
    }
    (builder, available)
}

fn property_inputs(input: InputObject, typed: Option<&str>) -> InputObject {
    let input = input.field(InputValue::new("properties", TypeRef::named(JSON)));
    if let Some(typed) = typed {
        input.field(
            InputValue::new("typedProperties", TypeRef::named(typed))
                .description("Typed alternative to properties, generated from the ontology."),
        )
    } else {
        input
    }
}

fn node_input(name: &str, typed: Option<&str>, scoped: bool, directory: bool) -> InputObject {
    let mut input = property_inputs(InputObject::new(name), typed)
        .field(InputValue::new("label", TypeRef::named_nn(TypeRef::STRING)))
        .field(InputValue::new("name", TypeRef::named_nn(TypeRef::STRING)))
        .field(
            InputValue::new("key", TypeRef::named(TypeRef::STRING)).description(
                "Stable key within the type and parent. Directory identities supply their own key.",
            ),
        )
        .field(InputValue::new("parent", TypeRef::named(TypeRef::ID)))
        .field(InputValue::new(
            "expectedRevision",
            TypeRef::named(TypeRef::INT),
        ))
        .field(InputValue::new("evidence", TypeRef::named(EVIDENCE)));
    if scoped {
        input = input
            .field(InputValue::new(
                "circleLabels",
                TypeRef::named_nn_list(TypeRef::STRING),
            ))
            .field(InputValue::new(
                "writerCircle",
                TypeRef::named(TypeRef::STRING),
            ));
    }
    if directory {
        input = input.field(
            InputValue::new("directoryIdentity", TypeRef::named(DIRECTORY_ID))
                .description("Register a person verified in the installation directory."),
        );
    }
    input
}

fn edge_input(name: &str, endpoint: &str, typed: Option<&str>) -> InputObject {
    property_inputs(InputObject::new(name), typed)
        .field(InputValue::new("label", TypeRef::named_nn(TypeRef::STRING)))
        .field(InputValue::new("name", TypeRef::named(TypeRef::STRING)))
        .field(InputValue::new("state", TypeRef::named(TypeRef::STRING)))
        .field(InputValue::new(
            "expectedRevision",
            TypeRef::named(TypeRef::INT),
        ))
        .field(InputValue::new("evidence", TypeRef::named(EVIDENCE)))
        .field(InputValue::new("from", TypeRef::named_nn(endpoint)))
        .field(InputValue::new("to", TypeRef::named_nn(endpoint)))
}

pub(super) fn id_text(value: &Value) -> Result<Cow<'_, str>> {
    match value {
        Value::String(id) => Ok(Cow::Borrowed(id)),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
            if number
                .as_i64()
                .is_some_and(|id| id.unsigned_abs() <= MAX_SAFE_INTEGER)
            {
                Ok(Cow::Owned(number.to_string()))
            } else {
                Err(Error::new("Send large IDs as strings"))
            }
        }
        _ => Err(Error::new("Invalid graph ID")),
    }
}

fn typed_properties<'a>(
    body: &mut Body,
    kind: RecordKind,
    types: &'a Types,
) -> Result<Option<&'a Definition>> {
    let Some(typed) = body
        .remove("typedProperties")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    if body.contains_key("properties") {
        return Err(Error::new("Supply either properties or typedProperties"));
    }
    let Some((key, values)) = typed
        .as_object()
        .filter(|value| value.len() == 1)
        .and_then(|value| value.iter().next())
    else {
        return Err(Error::new("Expected exactly one typed properties branch"));
    };
    let values = values
        .as_object()
        .ok_or_else(|| Error::new("Expected a non-null typed properties branch"))?;
    let definition = kind
        .definitions(types)
        .iter()
        .find(|d| kind.writable(d) && kind.key(d) == *key)
        .ok_or_else(|| Error::new("Unknown writable graph type"))?;
    let properties = definition
        .fields
        .iter()
        .filter(|p| !p.read_only)
        .filter_map(|p| {
            values
                .get(&p.field)
                .map(|value| (p.key.clone(), value.clone()))
        })
        .collect();
    body.insert("properties".into(), Value::Object(properties));
    Ok(Some(definition))
}

fn rename(body: &mut Body, name: &str, key: &str) {
    if let Some(value) = body.remove(name) {
        body.insert(key.into(), value);
    }
}

fn evidence(body: &mut Body) {
    if let Some(Value::Object(coordinate)) = body.get_mut("evidence") {
        rename(coordinate, "captureId", "capture_id");
        rename(coordinate, "segmentIndex", "segment_index");
    }
}

fn checked_label(body: &Body, definition: Option<&Definition>, kind: &str) -> Result<()> {
    if definition.is_some_and(|d| body.get("label").and_then(Value::as_str) != Some(&d.label)) {
        return Err(Error::new(format!(
            "Typed properties do not match the {kind} label"
        )));
    }
    Ok(())
}

fn create_body(mut body: Body, types: &Types, scoped: bool) -> Result<Body> {
    let definition = typed_properties(&mut body, RecordKind::Node, types)?;
    checked_label(&body, definition, "node")?;
    if let Some(parent) = body.get_mut("parent").filter(|id| !id.is_null()) {
        *parent = Value::String(decode_node_id(&id_text(parent)?, scoped)?);
    }
    rename(&mut body, "expectedRevision", "expected_revision");
    rename(&mut body, "circleLabels", "circle_labels");
    rename(&mut body, "writerCircle", "writer_circle");
    rename(&mut body, "directoryIdentity", "directory_identity");
    if let Some(Value::Object(identity)) = body.get_mut("directory_identity") {
        rename(identity, "tenantId", "tenant_id");
        rename(identity, "objectId", "object_id");
    }
    evidence(&mut body);
    Ok(body)
}

fn edge_body(mut body: Body, types: &Types, scoped: bool, batch: bool) -> Result<Body> {
    let definition = typed_properties(&mut body, RecordKind::Edge, types)?;
    checked_label(&body, definition, "edge")?;
    if let Some(definition) = definition {
        body.insert("expected_from_label".into(), json!(definition.from));
        body.insert("expected_to_label".into(), json!(definition.to));
    }
    for key in ["from", "to"] {
        let endpoint = body
            .get_mut(key)
            .ok_or_else(|| Error::new("Missing edge endpoint"))?;
        if batch {
            if let Some(id) = endpoint.get_mut("id") {
                *id = Value::String(decode_node_id(&id_text(id)?, scoped)?);
            }
        } else {
            *endpoint = Value::String(decode_node_id(&id_text(endpoint)?, scoped)?);
        }
    }
    rename(&mut body, "expectedRevision", "expected_revision");
    evidence(&mut body);
    Ok(body)
}

fn decode_input<T: DeserializeOwned>(input: Value) -> Result<Json<T>> {
    serde_json::from_value(input).map(Json).map_err(|error| {
        Error::new("Hub request failed (422)").extend_with(|_, extensions| {
            extensions.set("httpStatus", 422);
            extensions.set(
                "hub",
                format!("Failed to deserialize the JSON body into the target type: {error}"),
            );
        })
    })
}

fn json_response<T: Serialize>(value: T) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| Error::new("Invalid graph result"))
}

fn create_node() -> Field {
    Field::new("createNode", TypeRef::named(NODE), |ctx| {
        FieldFuture::new(async move {
            let graph = ctx.data::<GraphContext>()?;
            graph.charge()?;
            let types = ctx.data::<Arc<Types>>()?;
            let body = create_body(
                ctx.args.try_get("input")?.deserialize()?,
                types,
                graph.scoped,
            )?;
            let (_, Json(node)) = graph_records::create_node(
                State(graph.db.clone()),
                Extension(graph.caller.clone()),
                graph.actor.clone(),
                decode_input(Value::Object(body))?,
            )
            .await
            .map_err(graphql_error)?;
            Ok(Some(types.node(json_response(node)?)))
        })
    })
    .description("Create or replay an authorized graph node.")
    .argument(InputValue::new("input", TypeRef::named_nn(CREATE_NODE)))
}

fn update_node() -> Field {
    Field::new("updateNode", TypeRef::named(NODE), |ctx| {
        FieldFuture::new(async move {
            let graph = ctx.data::<GraphContext>()?;
            graph.charge()?;
            let types = ctx.data::<Arc<Types>>()?;
            let mut body = ctx.args.try_get("input")?.deserialize()?;
            let id = decode_node_id(
                &id_text(&ctx.args.try_get("id")?.deserialize()?)?,
                graph.scoped,
            )?;
            if let Some(definition) = typed_properties(&mut body, RecordKind::Node, types)?
                && read_node(graph, &id, Some(&definition.label))
                    .await?
                    .is_none()
            {
                return Err(Error::new("Typed properties do not match a visible node"));
            }
            let Json(node) = graph_records::patch_node(
                State(graph.db.clone()),
                Extension(graph.caller.clone()),
                graph.actor.clone(),
                Path(id),
                decode_input(Value::Object(body))?,
            )
            .await
            .map_err(graphql_error)?;
            Ok(Some(types.node(json_response(node)?)))
        })
    })
    .description("Update the name or writable properties of an authorized node.")
    .argument(InputValue::new("id", TypeRef::named_nn(TypeRef::ID)))
    .argument(InputValue::new("input", TypeRef::named_nn(UPDATE_NODE)))
}

fn connect_nodes() -> Field {
    Field::new("connectNodes", TypeRef::named(EDGE), |ctx| {
        FieldFuture::new(async move {
            let graph = ctx.data::<GraphContext>()?;
            graph.charge()?;
            let types = ctx.data::<Arc<Types>>()?;
            let body = edge_body(
                ctx.args.try_get("input")?.deserialize()?,
                types,
                graph.scoped,
                false,
            )?;
            let Json(representation) = decode_input(json!({"representation":"graph"}))?;
            let (_, Json(edge)) = graph::create_edge_by_id(
                State(graph.db.clone()),
                Extension(graph.caller.clone()),
                graph.actor.clone(),
                Query(representation),
                decode_input(Value::Object(body))?,
            )
            .await
            .map_err(graphql_error)?;
            Ok(Some(types.edge(edge)))
        })
    })
    .description("Connect a source node to a target node with a directed edge.")
    .argument(InputValue::new("input", TypeRef::named_nn(CONNECT_NODES)))
}

fn receipts(
    key: &'static str,
    type_name: &'static str,
    convert: fn(&Types, Value) -> FieldValue<'static>,
) -> Field {
    Field::new(key, TypeRef::named_nn_list_nn(type_name), move |ctx| {
        FieldFuture::new(async move {
            let types = ctx.data::<Arc<Types>>()?;
            let value = ctx.parent_value.try_downcast_ref::<Value>()?;
            let records = value
                .get(key)
                .and_then(Value::as_array)
                .ok_or_else(|| Error::new("Invalid graph write result"))?;
            Ok(Some(FieldValue::list(
                records.iter().cloned().map(|record| convert(types, record)),
            )))
        })
    })
}

fn write_graph() -> Field {
    #[derive(serde::Deserialize)]
    struct BatchInput {
        nodes: Option<Vec<Body>>,
        edges: Option<Vec<Body>>,
    }

    Field::new("writeGraph", TypeRef::named(WRITE_RESULT), |ctx| FieldFuture::new(async move {
        let graph = ctx.data::<GraphContext>()?;
            graph.charge()?;
        let types = ctx.data::<Arc<Types>>()?;
        let input: BatchInput = ctx.args.try_get("input")?.deserialize()?;
        let nodes = input.nodes.unwrap_or_default().into_iter()
            .map(|body| create_body(body, types, graph.scoped)).collect::<Result<Vec<_>>>()?;
        let edges = input.edges.unwrap_or_default().into_iter()
            .map(|body| edge_body(body, types, graph.scoped, true)).collect::<Result<Vec<_>>>()?;
        let Json(result) = graph_records::write_graph(
            State(graph.db.clone()), Extension(graph.caller.clone()), graph.actor.clone(),
            decode_input(json!({ "nodes": nodes, "edges": edges }))?,
        ).await.map_err(graphql_error)?;
        Ok(Some(FieldValue::owned_any(json_response(result)?)))
    }))
    .description("Create graph nodes and directed edges in one transaction. Batch nodes require stable keys or verified directory identities.")
    .argument(InputValue::new("input", TypeRef::named_nn(WRITE_GRAPH)))
}

fn disconnect_edge() -> Field {
    Field::new("disconnectEdge", TypeRef::named(DISCONNECT_RESULT), |ctx| {
        FieldFuture::new(async move {
            let graph = ctx.data::<GraphContext>()?;
            graph.charge()?;
            let id = decode_edge_id(&id_text(&ctx.args.try_get("id")?.deserialize()?)?)?
                .parse::<i64>()
                .map_err(|_| Error::new("Invalid edge ID"))?;
            let reason = ctx
                .args
                .try_get("reason")?
                .enum_name()?
                .to_ascii_lowercase();
            let Json(mut edge) = graph::close_edge_by_id(
                State(graph.db.clone()),
                Extension(graph.caller.clone()),
                graph.actor.clone(),
                Path(id),
                Json(graph::CloseEdge { reason }),
            )
            .await
            .map_err(graphql_error)?;
            edge["id"] = Value::String(encode_edge_id(
                edge["id"]
                    .as_str()
                    .ok_or_else(|| Error::new("Invalid edge result"))?,
            )?);
            Ok(Some(FieldValue::owned_any(edge)))
        })
    })
    .description("Close an authorized, writable edge with a recorded reason.")
    .argument(InputValue::new("id", TypeRef::named_nn(TypeRef::ID)))
    .argument(InputValue::new("reason", TypeRef::named_nn(CLOSE_REASON)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OntologyChange {
    circle: Option<String>,
    expected_revision: i32,
    #[serde(default, deserialize_with = "optional_graphql_list")]
    node_kinds: Option<Vec<OntologyNodeKind>>,
    #[serde(default, deserialize_with = "optional_graphql_list")]
    edge_types: Option<Vec<OntologyEdgeType>>,
    #[serde(default, deserialize_with = "optional_graphql_list")]
    properties: Option<Vec<OntologyProperty>>,
}

// Dynamic resolvers receive raw input values. GraphQL coerces a singleton to a list.
fn optional_graphql_list<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum List<T> {
        Many(Vec<T>),
        One(T),
    }

    Ok(
        Option::<List<T>>::deserialize(deserializer)?.map(|list| match list {
            List::Many(values) => values,
            List::One(value) => vec![value],
        }),
    )
}

#[derive(Deserialize, Serialize)]
struct OntologyNodeKind {
    label: String,
}

#[derive(Deserialize, Serialize)]
struct OntologyEdgeType {
    label: String,
    from: String,
    to: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum OntologyPropertyTarget {
    NodeKind(String),
    Edge(OntologyEdgeType),
}

#[derive(Deserialize)]
struct OntologyProperty {
    target: OntologyPropertyTarget,
    key: String,
    #[serde(rename = "type")]
    value_type: String,
    required: Option<bool>,
    description: Option<String>,
}

impl OntologyProperty {
    fn definition(self) -> Value {
        let mut definition = match self.target {
            OntologyPropertyTarget::NodeKind(label) => {
                Body::from_iter([("nodeKind".into(), Value::String(label))])
            }
            OntologyPropertyTarget::Edge(edge) => Body::from_iter([
                ("edgeType".into(), Value::String(edge.label)),
                ("from".into(), Value::String(edge.from)),
                ("to".into(), Value::String(edge.to)),
            ]),
        };
        definition.insert("key".into(), Value::String(self.key));
        definition.insert(
            "type".into(),
            Value::String(self.value_type.to_ascii_lowercase()),
        );
        if let Some(required) = self.required {
            definition.insert("required".into(), Value::Bool(required));
        }
        if let Some(description) = self.description {
            definition.insert("description".into(), Value::String(description));
        }
        Value::Object(definition)
    }
}

impl OntologyChange {
    fn body(self) -> Value {
        let mut definitions = Body::new();
        if let Some(kinds) = self.node_kinds {
            definitions.insert("nodeKinds".into(), json!(kinds));
        }
        if let Some(edges) = self.edge_types {
            definitions.insert("edgeTypes".into(), json!(edges));
        }
        if let Some(properties) = self.properties {
            definitions.insert(
                "properties".into(),
                Value::Array(
                    properties
                        .into_iter()
                        .map(OntologyProperty::definition)
                        .collect(),
                ),
            );
        }
        json!({
            "scope": self.circle,
            "expected_revision": self.expected_revision,
            "definitions": definitions
        })
    }
}

fn register_ontology_input_types(builder: SchemaBuilder) -> SchemaBuilder {
    builder
        .register(
            InputObject::new(ONTOLOGY_NODE_KIND)
                .field(InputValue::new("label", TypeRef::named_nn(TypeRef::STRING))
                    .description("Label for the node kind.")),
        )
        .register(
            InputObject::new(ONTOLOGY_EDGE_TYPE)
                .field(InputValue::new("label", TypeRef::named_nn(TypeRef::STRING))
                    .description("Label for the directed relation."))
                .field(InputValue::new("from", TypeRef::named_nn(TypeRef::STRING))
                    .description("Node kind label at the source."))
                .field(InputValue::new("to", TypeRef::named_nn(TypeRef::STRING))
                    .description("Node kind label at the target.")),
        )
        .register(
            InputObject::new(ONTOLOGY_PROPERTY_TARGET)
                .oneof()
                .field(InputValue::new("nodeKind", TypeRef::named(TypeRef::STRING))
                    .description("Node kind label to receive the property."))
                .field(InputValue::new("edge", TypeRef::named(ONTOLOGY_EDGE_TYPE))
                    .description("Directed relation shape to receive the property.")),
        )
        .register(
            Enum::new(ONTOLOGY_PROPERTY_TYPE)
                .items(["STRING", "INTEGER", "NUMBER", "BOOLEAN", "DATETIME", "ARRAY", "OBJECT", "JSON"]),
        )
        .register(
            InputObject::new(ONTOLOGY_PROPERTY)
                .field(InputValue::new("target", TypeRef::named_nn(ONTOLOGY_PROPERTY_TARGET))
                    .description("The node kind or directed edge that owns this property."))
                .field(InputValue::new("key", TypeRef::named_nn(TypeRef::STRING))
                    .description("Property key in its owning type."))
                .field(InputValue::new("type", TypeRef::named_nn(ONTOLOGY_PROPERTY_TYPE))
                    .description("Value type enforced for the property."))
                .field(InputValue::new("required", TypeRef::named(TypeRef::BOOLEAN))
                    .description("Require a non-null value. Declare a new required property with its new owning type."))
                .field(InputValue::new("description", TypeRef::named(TypeRef::STRING))
                    .description("Text displayed in GraphQL introspection.")),
        )
        .register(
            InputObject::new(ONTOLOGY_CHANGE)
                .field(InputValue::new("circle", TypeRef::named(TypeRef::STRING))
                    .description("Editable circle. Omit for the installation scope."))
                .field(InputValue::new("expectedRevision", TypeRef::named_nn(TypeRef::INT))
                    .description("Current revision from ontology.editScopes."))
                .field(InputValue::new("nodeKinds", TypeRef::named_nn_list(ONTOLOGY_NODE_KIND))
                    .description("Node kinds to declare."))
                .field(InputValue::new("edgeTypes", TypeRef::named_nn_list(ONTOLOGY_EDGE_TYPE))
                    .description("Directed relations to declare."))
                .field(InputValue::new("properties", TypeRef::named_nn_list(ONTOLOGY_PROPERTY))
                    .description("Properties to declare for a node kind or an edge shape.")),
        )
}

fn apply_ontology() -> Field {
    Field::new(
        "applyOntology",
        TypeRef::named_nn(ONTOLOGY_CHANGE_RESULT),
        |ctx| {
            FieldFuture::new(async move {
                let graph = ctx.data::<GraphContext>()?;
                graph.charge()?;
                let body = ctx
                    .args
                    .try_get("input")?
                    .deserialize::<OntologyChange>()?
                    .body();
                if body.to_string().len() > ontology::EDIT_BODY_LIMIT {
                    return Err(Error::new("Hub request failed (413)").extend_with(
                        |_, extensions| {
                            extensions.set("httpStatus", 413);
                        },
                    ));
                }
                let Json(applied) = ontology::apply(
                    State(graph.db.clone()),
                    Extension(graph.caller.clone()),
                    graph.actor.clone(),
                    decode_input(body)?,
                )
                .await
                .map_err(graphql_error)?;
                Ok(Some(FieldValue::owned_any(applied)))
            })
        },
    )
    .description("Add definitions atomically to an authorized ontology scope.")
    .argument(InputValue::new("input", TypeRef::named_nn(ONTOLOGY_CHANGE)))
}

fn set_meeting_write_grant() -> Field {
    Field::new("setMeetingWriteGrant", TypeRef::named(JSON), |ctx| FieldFuture::new(async move {
        let graph = ctx.data::<GraphContext>()?;
            graph.charge()?;
        let meeting = decode_node_id(&id_text(&ctx.args.try_get("meeting")?.deserialize()?)?, graph.scoped)?;
        let person = decode_node_id(&id_text(&ctx.args.try_get("person")?.deserialize()?)?, graph.scoped)?;
        let Json(grant) = meeting_grants::set(
            State(graph.db.clone()), Extension(graph.caller.clone()), graph.actor.clone(),
            decode_input(json!({"meeting": meeting, "person": person, "enabled": ctx.args.try_get("enabled")?.boolean()?}))?,
        ).await.map_err(graphql_error)?;
        Ok(Some(async_graphql::Value::from_json(grant)?))
    }))
    .description("Grant or revoke additive writes for an active registered reader of one imported occurrence.")
    .argument(InputValue::new("meeting", TypeRef::named_nn(TypeRef::ID)))
    .argument(InputValue::new("person", TypeRef::named_nn(TypeRef::ID)))
    .argument(InputValue::new("enabled", TypeRef::named_nn(TypeRef::BOOLEAN)))
}

fn result_field(key: &'static str, type_name: &'static str) -> Field {
    Field::new(key, TypeRef::named_nn(type_name), move |ctx| {
        FieldFuture::new(async move {
            let data = ctx.parent_value.try_downcast_ref::<Value>()?;
            Ok(Some(async_graphql::Value::from_json(data[key].clone())?))
        })
    })
}

pub(super) fn register(
    builder: SchemaBuilder,
    mutation: Object,
    types: &Types,
) -> (SchemaBuilder, Object) {
    let scoped = types.scoped();
    let directory = !scoped
        && types
            .edit_scopes()
            .iter()
            .any(|scope| scope.get("circle").is_some_and(Value::is_null));
    let (builder, has_node_properties) =
        register_typed_properties(builder, RecordKind::Node, types);
    let (mut builder, has_edge_properties) =
        register_typed_properties(builder, RecordKind::Edge, types);
    let typed_node = has_node_properties.then_some(TYPED_NODE);
    let typed_edge = has_edge_properties.then_some(TYPED_EDGE);

    builder = builder
        .register(
            InputObject::new(EVIDENCE)
                .field(
                    InputValue::new("captureId", TypeRef::named_nn(TypeRef::STRING)).description(
                        "Original source part ID returned with the transcript segment.",
                    ),
                )
                .field(
                    InputValue::new("segmentIndex", TypeRef::named_nn(TypeRef::INT))
                        .description("Zero-based index within that source part."),
                ),
        )
        .register(
            InputObject::new(WRITE_ENDPOINT)
                .oneof()
                .field(InputValue::new("id", TypeRef::named(TypeRef::ID)))
                .field(
                    InputValue::new("ref", TypeRef::named(TypeRef::STRING))
                        .description("Batch-local reference of a node in this write."),
                ),
        )
        .register(node_input(CREATE_NODE, typed_node, scoped, directory))
        .register(
            property_inputs(InputObject::new(UPDATE_NODE), typed_node)
                .field(InputValue::new("name", TypeRef::named(TypeRef::STRING))),
        )
        .register(
            node_input(WRITE_NODE, typed_node, scoped, directory)
                .field(InputValue::new("ref", TypeRef::named(TypeRef::STRING))),
        )
        .register(edge_input(WRITE_EDGE, WRITE_ENDPOINT, typed_edge))
        .register(
            InputObject::new(WRITE_GRAPH)
                .field(InputValue::new("nodes", TypeRef::named_nn_list(WRITE_NODE)))
                .field(InputValue::new("edges", TypeRef::named_nn_list(WRITE_EDGE))),
        )
        .register(
            Object::new(WRITE_RESULT)
                .field(receipts("nodes", NODE, Types::node))
                .field(receipts("edges", EDGE, Types::edge)),
        );
    let mut mutation = mutation
        .field(create_node())
        .field(update_node())
        .field(write_graph());
    if types.connect_supported() {
        builder = builder.register(edge_input(CONNECT_NODES, TypeRef::ID, typed_edge));
        mutation = mutation.field(connect_nodes());
        if !scoped {
            builder = builder
                .register(Enum::new(CLOSE_REASON).items(["REMOVED", "REJECTED"]))
                .register(
                    Object::new(DISCONNECT_RESULT)
                        .field(result_field("id", TypeRef::ID))
                        .field(result_field("changed", TypeRef::BOOLEAN)),
                );
            mutation = mutation.field(disconnect_edge());
        }
    }
    if !types.edit_scopes().is_empty() {
        builder = register_ontology_input_types(builder).register(
            Object::new(ONTOLOGY_CHANGE_RESULT)
                .field(
                    result_field("revision", TypeRef::INT)
                        .description("Current revision of the edited scope."),
                )
                .field(
                    result_field("added", TypeRef::INT)
                        .description("Number of new definitions applied."),
                ),
        );
        mutation = mutation.field(apply_ontology());
    }
    if directory {
        builder = builder.register(
            InputObject::new(DIRECTORY_ID)
                .field(InputValue::new(
                    "tenantId",
                    TypeRef::named_nn(TypeRef::STRING),
                ))
                .field(InputValue::new(
                    "objectId",
                    TypeRef::named_nn(TypeRef::STRING),
                )),
        );
        mutation = mutation.field(set_meeting_write_grant());
    }
    (builder, mutation)
}

#[cfg(test)]
mod tests;
