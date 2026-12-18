//! Print the OpenAPI document: `cargo run --example print-openapi > docs/openapi.json`.

fn main() {
    println!("{:#}", hive_api::routes::api_schema::openapi());
}
