use std::{collections::BTreeSet, sync::Arc};

use async_graphql::{
    Error, Name, Result, Value,
    dynamic::{
        Enum, EnumItem, Field, FieldFuture, FieldValue, Interface, InterfaceField, Object, Scalar,
        SchemaBuilder, TypeRef,
    },
};
use serde_json::{Value as Json, json};

use super::{GraphContext, identity, read_node};

pub(super) const NODE: &str = "Node";
pub(super) const EDGE: &str = "Edge";
pub(super) const NODE_PAGE: &str = "NodePage";
pub(super) const EDGE_PAGE: &str = "EdgePage";
pub(super) const ONTOLOGY: &str = "Ontology";
pub(super) const JSON: &str = "JSON";
pub(super) const DATE_TIME: &str = "DateTime";
const NODE_ID_DESCRIPTION: &str = "The opaque Crockford Base32 identifier of a graph node.";
const EDGE_ID_DESCRIPTION: &str = "The opaque Crockford Base32 identifier of a graph edge.";

pub(super) struct Property {
    pub key: String,
    pub field: String,
    pub scalar: &'static str,
    pub read_only: bool,
    kind: String,
    required: bool,
    pub description: Option<String>,
    deprecation: Option<String>,
}

pub(super) struct Definition {
    pub label: String,
    pub graphql_type: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub writable: bool,
    pub parent_writable: bool,
    pub linkable: bool,
    pub fields: Vec<Property>,
    original: Json,
}

pub(super) struct Types {
    scoped: bool,
    circles: Json,
    edit_scopes: Vec<Json>,
    nodes: Vec<Definition>,
    edges: Vec<Definition>,
}

#[derive(Clone, Copy)]
enum Kind {
    Node,
    Edge,
}

impl Kind {
    fn interface(self) -> &'static str {
        match self {
            Self::Node => NODE,
            Self::Edge => EDGE,
        }
    }

    fn generic(self) -> &'static str {
        match self {
            Self::Node => "GenericNode",
            Self::Edge => "GenericEdge",
        }
    }

    fn page(self) -> &'static str {
        match self {
            Self::Node => NODE_PAGE,
            Self::Edge => EDGE_PAGE,
        }
    }

    fn id_description(self) -> &'static str {
        match self {
            Self::Node => NODE_ID_DESCRIPTION,
            Self::Edge => EDGE_ID_DESCRIPTION,
        }
    }

    fn id(self, value: &str) -> Result<String> {
        match self {
            Self::Node => identity::encode_node_id(value),
            Self::Edge => identity::encode_edge_id(value),
        }
    }
}

fn pascal(key: &str) -> String {
    key.split('_')
        .filter_map(|part| {
            let (first, rest) = part.split_at_checked(1)?;
            Some(first.to_ascii_uppercase() + rest)
        })
        .collect()
}

fn unique(preferred: String, alternate: String, used: &mut BTreeSet<String>) -> String {
    if used.insert(preferred.clone()) {
        return preferred;
    }
    if used.insert(alternate.clone()) {
        return alternate;
    }
    for suffix in 2u32.. {
        let candidate = format!("{alternate}{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

pub(super) fn scalar(kind: &str) -> &'static str {
    match kind {
        "string" => TypeRef::STRING,
        "integer" => TypeRef::INT,
        "number" => TypeRef::FLOAT,
        "boolean" => TypeRef::BOOLEAN,
        "datetime" => DATE_TIME,
        _ => JSON,
    }
}

fn valid_property(key: &str) -> bool {
    (1..=100).contains(&key.len())
        && key.as_bytes()[0].is_ascii_alphabetic()
        && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn valid_label(label: &str) -> bool {
    (2..=40).contains(&label.len())
        && label.as_bytes()[0].is_ascii_lowercase()
        && label.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
}

fn flag(value: &Json, key: &str) -> bool {
    value[key].as_bool().unwrap_or(false)
}

fn array(value: &Json) -> &[Json] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

impl Definition {
    fn new(original: &Json, graphql_type: String, kind: Kind) -> Self {
        let mut used = field_names(kind)
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        let fields = original["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| {
                let kind = value["type"].as_str()?;
                if !valid_property(key) {
                    return None;
                }
                let name = pascal(key);
                let preferred = name[..1].to_ascii_lowercase() + &name[1..];
                let field = unique(preferred, format!("property{name}"), &mut used);
                Some(Property {
                    key: key.clone(),
                    field,
                    scalar: scalar(kind),
                    read_only: value["storage"] == "native",
                    kind: kind.to_owned(),
                    required: flag(value, "required"),
                    description: value["description"].as_str().map(str::to_owned),
                    deprecation: value["deprecationReason"].as_str().map(str::to_owned),
                })
            })
            .collect();
        Self {
            label: original["label"].as_str().unwrap_or_default().to_owned(),
            graphql_type,
            from: original["from"].as_str().map(str::to_owned),
            to: original["to"].as_str().map(str::to_owned),
            writable: flag(original, "writable"),
            parent_writable: flag(original, "parent_writable"),
            linkable: flag(original, "linkable"),
            fields,
            original: original.clone(),
        }
    }

    fn describe(&self) -> String {
        match (&self.from, &self.to) {
            (Some(from), Some(to)) => {
                let mut description =
                    format!("Directed {} relation from {from} to {to}.", self.label);
                if flag(&self.original, "single") {
                    description.push_str(
                        " A source has at most one active confirmed target for this relation.",
                    );
                }
                if flag(&self.original, "acyclic") {
                    description.push_str(" Confirmed edges of this relation cannot form a cycle.");
                }
                if flag(&self.original, "needs_confirm") {
                    description.push_str(
                        " This relation requires confirmation. Agent writes create proposals.",
                    );
                }
                if self.linkable {
                    description.push_str(" Available for linking when the caller can access both endpoints and write the edge.");
                } else {
                    description.push_str(
                        " Link creation is unavailable through the shared graph write operation.",
                    );
                }
                description
            }
            _ => {
                let mut description = format!("Graph node with label {}.", self.label);
                if self.writable {
                    description.push_str(" Can be created through the shared graph write operation within its access scope.");
                } else if self.parent_writable {
                    description.push_str(" Can be created under an authorized parent record.");
                }
                description
            }
        }
    }

    fn metadata(&self) -> Json {
        let mut value = self.original.clone();
        value["graphqlType"] = json!(self.graphql_type);
        value["parentWritable"] = json!(self.parent_writable);
        value["needsConfirm"] = json!(flag(&self.original, "needs_confirm"));
        value["writable"] = json!(self.writable);
        value["linkable"] = json!(self.linkable);
        value["fields"] = json!(self.fields.iter().map(|field| json!({
            "key": field.key, "field": field.field, "type": field.kind, "required": field.required,
            "readOnly": field.read_only, "storage": if field.read_only {"NATIVE"} else {"PROPERTIES"}
        })).collect::<Vec<_>>());
        value
    }
}

fn definitions(value: &Json) -> impl Iterator<Item = &Json> {
    array(value).iter().filter(|definition| {
        definition["name"].is_string()
            && definition["label"].as_str().is_some_and(valid_label)
            && definition["properties"].is_object()
    })
}

impl Types {
    pub(super) fn new(ontology: Json) -> Self {
        let mut used = [
            NODE,
            EDGE,
            NODE_PAGE,
            EDGE_PAGE,
            ONTOLOGY,
            "Query",
            "Mutation",
            "Subscription",
            "GenericNode",
            "GenericEdge",
            "OntologyEditScope",
            "OntologyChangeInput",
            "OntologyChangeResult",
            "OntologyNodeKindInput",
            "OntologyEdgeTypeInput",
            "OntologyPropertyInput",
            "OntologyPropertyTargetInput",
            "OntologyPropertyType",
            "NodeKind",
            "EdgeType",
            "PropertyDefinition",
            "GraphChange",
            "NodeLookup",
            "NodeReference",
            JSON,
            DATE_TIME,
            "String",
            "ID",
            "Int",
            "Float",
            "Boolean",
            "CreateNodeInput",
            "UpdateNodeInput",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut nodes: Vec<Definition> = Vec::new();
        for definition in definitions(&ontology["node_kinds"]) {
            let label = definition["label"].as_str().unwrap_or_default();
            if nodes.iter().any(|entry| entry.label == label) {
                continue;
            }
            let name = pascal(label);
            let name = unique(name.clone(), format!("{name}Node"), &mut used);
            nodes.push(Definition::new(definition, name, Kind::Node));
        }
        let mut edges: Vec<Definition> = Vec::new();
        for definition in definitions(&ontology["edge_types"]) {
            let from = definition["from"].as_str().unwrap_or_default();
            let to = definition["to"].as_str().unwrap_or_default();
            let label = definition["label"].as_str().unwrap_or_default();
            if !nodes.iter().any(|node| node.label == from)
                || !nodes.iter().any(|node| node.label == to)
                || !["single", "acyclic", "needs_confirm"]
                    .iter()
                    .all(|field| definition[field].is_boolean())
                || edges.iter().any(|edge| {
                    edge.label == label
                        && edge.from.as_deref() == Some(from)
                        && edge.to.as_deref() == Some(to)
                })
            {
                continue;
            }
            let name = format!("{}{}To{}Edge", pascal(label), pascal(from), pascal(to));
            let name = unique(name.clone(), format!("{name}Type"), &mut used);
            edges.push(Definition::new(definition, name, Kind::Edge));
        }
        Self {
            scoped: flag(&ontology, "scoped"),
            circles: json!(array(&ontology["circles"])),
            edit_scopes: array(&ontology["edit_scopes"]).to_vec(),
            nodes,
            edges,
        }
    }

    pub(super) fn scoped(&self) -> bool {
        self.scoped
    }

    pub(super) fn edit_scopes(&self) -> &[Json] {
        &self.edit_scopes
    }

    pub(super) fn node_kinds(&self) -> &[Definition] {
        &self.nodes
    }

    pub(super) fn edge_kinds(&self) -> &[Definition] {
        &self.edges
    }

    pub(super) fn connect_supported(&self) -> bool {
        self.edges
            .iter()
            .any(|edge| edge.original["linkable"].is_boolean())
    }

    fn node_type(&self, label: &str) -> &str {
        self.nodes
            .iter()
            .find(|entry| entry.label == label)
            .map_or(Kind::Node.generic(), |entry| &entry.graphql_type)
    }

    pub(super) fn node(&self, value: Json) -> FieldValue<'static> {
        let name = self
            .node_type(value["label"].as_str().unwrap_or_default())
            .to_owned();
        FieldValue::owned_any(value).with_type(name)
    }

    pub(super) fn edge(&self, value: Json) -> FieldValue<'static> {
        let label = value["label"].as_str().unwrap_or_default();
        let name = match (value["from_label"].as_str(), value["to_label"].as_str()) {
            (Some(from), Some(to)) => self.edges.iter().find(|edge| {
                edge.label == label
                    && edge.from.as_deref() == Some(from)
                    && edge.to.as_deref() == Some(to)
            }),
            _ => {
                let mut candidates = self.edges.iter().filter(|edge| edge.label == label);
                candidates.next().filter(|_| candidates.next().is_none())
            }
        }
        .map_or(Kind::Edge.generic(), |entry| &entry.graphql_type)
        .to_owned();
        FieldValue::owned_any(value).with_type(name)
    }

    pub(super) fn page(&self, value: Json) -> FieldValue<'static> {
        FieldValue::owned_any(value)
    }

    pub(super) fn ontology(&self) -> FieldValue<'static> {
        FieldValue::owned_any(json!({
            "nodeKinds": self.nodes.iter().map(Definition::metadata).collect::<Vec<_>>(),
            "edgeTypes": self.edges.iter().map(Definition::metadata).collect::<Vec<_>>(),
            "scoped": self.scoped,
            "circles": self.circles,
            "revision": self.edit_scopes.iter().find(|scope| scope["circle"].is_null())
                .map(|scope| &scope["revision"]),
            "editScopes": self.edit_scopes,
            "views": [],
            "commands": [],
        }))
    }

    pub(super) fn register(self: &Arc<Self>, builder: SchemaBuilder) -> SchemaBuilder {
        let mut builder = builder
            .data(Arc::clone(self))
            .register(Scalar::new(JSON))
            .register(
                Scalar::new(DATE_TIME)
                    .description("An ISO 8601 date and time with a timezone.")
                    .validator(
                        |value| matches!(value, Value::String(value) if valid_datetime(value)),
                    ),
            );
        for metadata in metadata_types() {
            builder = builder.register(metadata);
        }
        builder = builder.register(
            Enum::new("Graph_PropertyStorage")
                .item(EnumItem::new("NATIVE").description("Supplied by a Hub module."))
                .item(
                    EnumItem::new("PROPERTIES")
                        .description("Stored in the graph record properties."),
                ),
        );
        for kind in [Kind::Node, Kind::Edge] {
            builder = builder
                .register(interface(kind))
                .register(self.object(kind, None))
                .register(page_type(kind));
        }
        for node in &self.nodes {
            builder = builder.register(self.object(Kind::Node, Some(node)));
        }
        for edge in &self.edges {
            builder = builder.register(self.object(Kind::Edge, Some(edge)));
        }
        builder
    }

    fn object(&self, kind: Kind, definition: Option<&Definition>) -> Object {
        let name = definition.map_or(kind.generic(), |entry| &entry.graphql_type);
        let mut object = Object::new(name).implement(kind.interface());
        let (from, to) = definition.map_or((None, None), |entry| {
            (entry.from.as_deref(), entry.to.as_deref())
        });
        for field in entity_fields(kind, from, to) {
            object = object.field(field);
        }
        if let Some(definition) = definition {
            object = object.description(definition.describe());
            for property in &definition.fields {
                object = object.field(property_field(property, self.scoped));
            }
        }
        object
    }
}

fn valid_datetime(value: &str) -> bool {
    value.as_bytes().get(10) == Some(&b'T')
        && (value.ends_with('Z')
            || value
                .rsplit_once(['+', '-'])
                .is_some_and(|(_, offset)| offset.len() == 5))
        && chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

fn field_names(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Node => &["id", "name", "label", "properties"],
        Kind::Edge => &[
            "id",
            "name",
            "label",
            "properties",
            "from",
            "to",
            "source",
            "target",
        ],
    }
}

fn json_value(value: &Json) -> Result<Option<FieldValue<'static>>> {
    if value.is_null() {
        Ok(None)
    } else {
        Ok(Some(FieldValue::value(Value::from_json(value.clone())?)))
    }
}

fn scalar_field(name: &'static str, field_type: TypeRef) -> Field {
    Field::new(name, field_type, move |ctx| {
        FieldFuture::new(
            async move { json_value(&ctx.parent_value.try_downcast_ref::<Json>()?[name]) },
        )
    })
}

fn id_field(name: &'static str, kind: Kind) -> Field {
    Field::new(name, TypeRef::named_nn(TypeRef::ID), move |ctx| {
        FieldFuture::new(async move {
            let value = ctx.parent_value.try_downcast_ref::<Json>()?[name]
                .as_str()
                .ok_or_else(|| Error::new("Hub returned an invalid graph identifier"))?;
            Ok(Some(FieldValue::value(Value::String(kind.id(value)?))))
        })
    })
    .description(kind.id_description())
}

fn type_ref(name: &str) -> TypeRef {
    match name {
        "id" | "from" | "to" => TypeRef::named_nn(TypeRef::ID),
        "properties" => TypeRef::named_nn(JSON),
        "source" | "target" => TypeRef::named(NODE),
        _ => TypeRef::named_nn(TypeRef::STRING),
    }
}

fn interface(kind: Kind) -> Interface {
    field_names(kind)
        .iter()
        .fold(Interface::new(kind.interface()), |interface, &field| {
            let mut definition = InterfaceField::new(field, type_ref(field));
            if field == "id" {
                definition = definition.description(kind.id_description());
            } else if field == "from" || field == "to" {
                definition = definition.description(NODE_ID_DESCRIPTION);
            }
            interface.field(definition)
        })
}

fn endpoint(name: &'static str, id_key: &'static str, label: Option<&str>) -> Field {
    let description = label.map_or_else(
        || "An endpoint node visible to the current caller.".to_owned(),
        |label| format!("A visible endpoint node with label {label}. Select its fields with an inline fragment."),
    );
    let label = label.map(str::to_owned);
    Field::new(name, TypeRef::named(NODE), move |ctx| {
        let label = label.clone();
        FieldFuture::new(async move {
            let Some(id) = ctx.parent_value.try_downcast_ref::<Json>()?[id_key].as_str() else {
                return Ok(None);
            };
            let graph = ctx.data::<GraphContext>()?;
            let result = read_node(graph, id, label.as_deref()).await?;
            let types = ctx.data::<Arc<Types>>()?;
            Ok(result.map(|node| types.node(node)))
        })
    })
    .description(description)
}

fn entity_fields(kind: Kind, from: Option<&str>, to: Option<&str>) -> Vec<Field> {
    let mut fields = vec![
        id_field("id", kind),
        scalar_field("name", type_ref("name")),
        scalar_field("label", type_ref("label")),
        scalar_field("properties", type_ref("properties")),
    ];
    if matches!(kind, Kind::Edge) {
        fields.extend([
            id_field("from", Kind::Node),
            id_field("to", Kind::Node),
            endpoint("source", "from", from),
            endpoint("target", "to", to),
        ]);
    }
    fields
}

fn property_field(property: &Property, scoped: bool) -> Field {
    let key = property.key.clone();
    let scalar = property.scalar;
    let field_type = if property.required && !scoped {
        TypeRef::named_nn(scalar)
    } else {
        TypeRef::named(scalar)
    };
    let mut field = Field::new(&property.field, field_type, move |ctx| {
        let key = key.clone();
        FieldFuture::new(async move {
            let value = &ctx.parent_value.try_downcast_ref::<Json>()?["properties"][&key];
            if scalar == DATE_TIME
                && !value.is_null()
                && !value.as_str().is_some_and(valid_datetime)
            {
                return Err(Error::new(
                    "Expected an ISO 8601 date and time with a timezone",
                ));
            }
            json_value(value)
        })
    });
    let constraint = if property.read_only {
        Some("Read-only value supplied by a Hub module.")
    } else if property.required {
        Some("Required on the stored record.")
    } else {
        None
    };
    let description = [property.description.as_deref(), constraint]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if !description.is_empty() {
        field = field.description(description);
    }
    if let Some(reason) = &property.deprecation {
        field = field.deprecation(Some(reason));
    }
    field
}

fn page_type(kind: Kind) -> Object {
    Object::new(kind.page())
        .field(scalar_field("total", TypeRef::named_nn(TypeRef::INT)))
        .field(Field::new(
            "items",
            TypeRef::named_nn_list_nn(kind.interface()),
            move |ctx| {
                FieldFuture::new(async move {
                    let types = ctx.data::<Arc<Types>>()?;
                    let items = &ctx.parent_value.try_downcast_ref::<Json>()?["items"];
                    Ok(Some(FieldValue::list(array(items).iter().cloned().map(
                        |item| match kind {
                            Kind::Node => types.node(item),
                            Kind::Edge => types.edge(item),
                        },
                    ))))
                })
            },
        ))
}

fn object_list(name: &'static str, object_type: &'static str) -> Field {
    Field::new(name, TypeRef::named_nn_list_nn(object_type), move |ctx| {
        FieldFuture::new(async move {
            let items = &ctx.parent_value.try_downcast_ref::<Json>()?[name];
            Ok(Some(FieldValue::list(
                array(items).iter().cloned().map(FieldValue::owned_any),
            )))
        })
    })
}

fn fields(name: &'static str, descriptors: &[(&'static str, TypeRef)]) -> Object {
    descriptors
        .iter()
        .fold(Object::new(name), |object, (field, kind)| {
            object.field(scalar_field(field, kind.clone()))
        })
}

fn metadata_types() -> Vec<Object> {
    let text = || TypeRef::named_nn(TypeRef::STRING);
    let flag = || TypeRef::named_nn(TypeRef::BOOLEAN);
    let type_fields = || {
        [
            ("name", text()),
            ("label", text()),
            ("graphqlType", text()),
            ("properties", TypeRef::named_nn(JSON)),
        ]
    };
    let node = fields("NodeKind", &type_fields())
        .field(object_list("fields", "PropertyDefinition"))
        .field(scalar_field("writable", flag()))
        .field(scalar_field("parentWritable", flag()));
    let edge = fields("EdgeType", &type_fields())
        .field(object_list("fields", "PropertyDefinition"))
        .field(scalar_field("from", text()))
        .field(scalar_field("to", text()))
        .field(scalar_field("single", flag()))
        .field(scalar_field("acyclic", flag()))
        .field(scalar_field("needsConfirm", flag()))
        .field(scalar_field("linkable", flag()));
    let property = fields(
        "PropertyDefinition",
        &[
            ("key", text()),
            ("field", text()),
            ("type", text()),
            ("required", flag()),
            ("readOnly", flag()),
        ],
    )
    .field(Field::new(
        "storage",
        TypeRef::named_nn("Graph_PropertyStorage"),
        |ctx| {
            FieldFuture::new(async move {
                let storage = ctx.parent_value.try_downcast_ref::<Json>()?["storage"]
                    .as_str()
                    .ok_or_else(|| Error::new("Missing ontology property storage"))?;
                Ok(Some(FieldValue::value(Value::Enum(Name::new(storage)))))
            })
        },
    ));
    let scope = fields(
        "OntologyEditScope",
        &[
            ("circle", TypeRef::named(TypeRef::STRING)),
            ("namespace", TypeRef::named(TypeRef::STRING)),
            ("revision", TypeRef::named_nn(TypeRef::INT)),
        ],
    );
    let domain = fields(
        "Graph_DomainOperation",
        &[
            ("name", text()),
            ("description", TypeRef::named(TypeRef::STRING)),
            ("inputType", text()),
            ("resultType", text()),
        ],
    );
    let ontology = fields(
        ONTOLOGY,
        &[
            ("scoped", flag()),
            ("circles", TypeRef::named_nn_list_nn(TypeRef::STRING)),
            ("revision", TypeRef::named(TypeRef::INT)),
        ],
    )
    .field(object_list("nodeKinds", "NodeKind"))
    .field(object_list("edgeTypes", "EdgeType"))
    .field(object_list("editScopes", "OntologyEditScope"))
    .field(object_list("views", "Graph_DomainOperation"))
    .field(object_list("commands", "Graph_DomainOperation"));
    vec![property, scope, node, edge, domain, ontology]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use async_graphql::dynamic::Schema;

    async fn introspect_field(scoped: bool) -> Json {
        let types = Arc::new(Types::new(json!({
            "scoped": scoped,
            "node_kinds": [{
                "label": "ticket", "name": "Ticket", "properties": {
                    "name": {"type": "string", "required": true, "description": "Original name."},
                    "wsjf": {"type": "integer", "storage": "native"},
                }
            }]
        })));
        let query = Object::new("Query").field(Field::new("sample", TypeRef::named(NODE), |ctx| {
            FieldFuture::new(async move {
                let types = ctx.data::<Arc<Types>>()?;
                Ok(Some(types.node(json!({
                    "id": "42", "label": "ticket", "name": "Ticket",
                    "properties": { "name": "Original name", "wsjf": 15 }
                }))))
            })
        }));
        let query = query.field(Field::new("ontology", TypeRef::named_nn(ONTOLOGY), |ctx| {
            FieldFuture::new(async move { Ok(Some(ctx.data::<Arc<Types>>()?.ontology())) })
        }));
        let schema = types
            .register(Schema::build("Query", None, None).register(query))
            .finish()
            .unwrap();
        let response = schema
            .execute(
                r#"{
            sample { id ... on Ticket { propertyName wsjf } }
            __type(name:"Ticket"){ fields { name description type { kind name } } }
            ontology { scoped nodeKinds { fields { key field required storage readOnly } } }
        }"#,
            )
            .await;
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        response.data.into_json().unwrap()
    }

    #[tokio::test]
    async fn introspection_exposes_typed_properties_and_scope_nullability() {
        for (scoped, expected) in [(false, "NON_NULL"), (true, "SCALAR")] {
            let response = introspect_field(scoped).await;
            assert_eq!(
                response["sample"],
                json!({ "id":"1a", "propertyName":"Original name", "wsjf": 15 })
            );
            let fields = response["__type"]["fields"].as_array().unwrap();
            let field = fields
                .iter()
                .find(|field| field["name"] == "propertyName")
                .unwrap();
            assert_eq!(field["type"]["kind"], expected);
            assert_eq!(
                field["description"],
                "Original name. Required on the stored record."
            );
            let field = fields.iter().find(|field| field["name"] == "wsjf").unwrap();
            assert_eq!(
                field["description"],
                "Read-only value supplied by a Hub module."
            );
            assert_eq!(response["ontology"]["scoped"], scoped);
            assert_eq!(
                response["ontology"]["nodeKinds"][0]["fields"][1],
                json!({
                    "key":"wsjf","field":"wsjf","required":false,"storage":"NATIVE","readOnly":true
                })
            );
        }
    }

    #[tokio::test]
    async fn introspection_describes_directed_relations_and_confirmation() {
        let types = Arc::new(Types::new(json!({
            "node_kinds": [
                {"label": "ticket","name": "Ticket", "properties": {"summary":{"type":"string"}}},
                {"label": "person","name": "Person", "properties": {"email":{"type":"string"}}}
            ],
            "edge_types": [{
                "label": "assigned_to", "name": "Assigned To",
                "from": "ticket", "to": "person",
                "single": true, "acyclic": false, "needs_confirm": true,
                "linkable": false, "properties": {}
            }]
        })));
        let query =
            Object::new("Query").field(Field::new("edges", TypeRef::named(EDGE_PAGE), |_| {
                FieldFuture::new(async { Ok(None::<FieldValue<'static>>) })
            }));
        let schema = types
            .register(Schema::build("Query", None, None).register(query))
            .finish()
            .unwrap();
        let response = schema
            .execute(
                r#"{
            __type(name:"AssignedToTicketToPersonEdge"){
                description
                fields { name description type { name } }
            }
            edges {
                items {
                    ... on AssignedToTicketToPersonEdge {
                        source { ... on Ticket { summary } }
                        target { ... on Person { email } }
                    }
                }
            }
        }"#,
            )
            .await;
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        let value = response.data.into_json().unwrap();
        let description = value["__type"]["description"].as_str().unwrap();
        assert!(description.contains("from ticket to person"));
        assert!(description.contains("requires confirmation"));
        let fields = value["__type"]["fields"].as_array().unwrap();
        assert!(fields.iter().any(|field| {
            field["name"] == "source"
                && field["type"]["name"] == NODE
                && field["description"]
                    .as_str()
                    .unwrap()
                    .contains("label ticket")
        }));
        assert!(fields.iter().any(|field| {
            field["name"] == "target"
                && field["type"]["name"] == NODE
                && field["description"]
                    .as_str()
                    .unwrap()
                    .contains("label person")
        }));
    }
}
