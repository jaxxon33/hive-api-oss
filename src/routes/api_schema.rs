//! An OpenAPI 3.1 description of the typed JSON responses, generated from the
//! Rust types so client code can be generated from it. The checked-in copy is
//! `docs/openapi.json`; `tests/api_schema.rs` fails when the two differ.
//!
//! Only endpoints whose whole body is one Rust type are listed. Replies built
//! by hand (jobs, push, sign-in, `?summary=1`, `POST /api/triage`) are left
//! out, because nothing would tie their description to what is really sent.

use schemars::generate::{SchemaGenerator, SchemaSettings};
use schemars::transform::transform_subschemas;
use schemars::{JsonSchema, Schema};
use serde_json::{json, Map, Value};

use super::titles_routes::TitlesBody;
use crate::agent_tiles::AgentTiles;
use crate::db::load::ThreadRead;
use crate::triage::model::TriagePayload;

fn get<T: JsonSchema>(generator: &mut SchemaGenerator, id: &str, summary: &str) -> Value {
    json!({
        "get": {
            "operationId": id,
            "summary": summary,
            "responses": {
                "200": {
                    "description": "OK",
                    "content": { "application/json": { "schema": generator.subschema_for::<T>() } }
                }
            }
        }
    })
}

/// Schemars describes an enum with documented variants as `oneOf` single
/// constants. A plain `enum` list means the same and more generators read it.
fn plain_enums(schema: &mut Schema) {
    transform_subschemas(&mut plain_enums, schema);
    let Some(Value::Array(variants)) = schema.get("oneOf") else { return };
    let names: Option<Vec<Value>> =
        variants.iter().map(|v| v.get("const").filter(|c| c.is_string()).cloned()).collect();
    if let Some(names) = names {
        schema.remove("oneOf");
        schema.insert("type".into(), json!("string"));
        schema.insert("enum".into(), Value::Array(names));
    }
}

/// The OpenAPI document.
pub fn openapi() -> Value {
    let mut generator = SchemaSettings::draft2020_12()
        .for_serialize()
        .with(|settings| settings.definitions_path = "/components/schemas".into())
        .with_transform(plain_enums)
        .into_generator();
    let paths = json!({
        "/api/triage": get::<TriagePayload>(
            &mut generator,
            "getTriage",
            "The inbox. `view=compact` has the same shape; `summary=1` is not described here.",
        ),
        "/api/triage/thread": get::<ThreadRead>(&mut generator, "getThread", "The events of one thread."),
        "/api/agent-tiles": get::<AgentTiles>(&mut generator, "getAgentTiles", "Agent quota readings and use counts."),
        "/api/titles": get::<TitlesBody>(&mut generator, "getTitles", "Stored thread titles."),
    });
    let schemas: Map<String, Value> = generator.take_definitions(true);
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Hive API",
            "version": "1",
            "description": "Generated from the Rust types; do not edit. Covers the 200 bodies of the typed GET \
                endpoints only. Parameters, authentication and the other endpoints are in README.md."
        },
        "paths": paths,
        "components": { "schemas": schemas }
    })
}
