//! The OpenAPI document of `/api/v1`: what its schemas say the bodies accept.

use super::*;

async fn openapi_document(state: &ApiState) -> Value {
    let (status, _, bytes) = send(state, Method::GET, "/api/v1/openapi.json", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    json_body(&bytes)
}

/// The schema of a property of a component, with a `$ref` followed into the components.
fn property<'a>(document: &'a Value, component: &str, field: &str) -> &'a Value {
    let schema = &document["components"]["schemas"][component]["properties"][field];
    assert!(!schema.is_null(), "{component}.{field} is in the document");
    followed(document, schema)
}

/// The schema that a `$ref` names, or the schema itself. A nullable reference is a `oneOf` of
/// the reference and `null`; its reference is followed.
fn followed<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
    let schema = match schema["oneOf"].as_array() {
        Some(members) => members
            .iter()
            .find(|member| member["type"] != "null")
            .expect("a member that is not null"),
        None => schema,
    };
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => {
            let name = reference
                .strip_prefix("#/components/schemas/")
                .expect("a component reference");
            &document["components"]["schemas"][name]
        }
        None => schema,
    }
}

/// Whether a schema of the document accepts `null`: a type list with `null`, or a `oneOf` that
/// has a `null` member.
fn accepts_null(schema: &Value) -> bool {
    let listed = schema["type"]
        .as_array()
        .is_some_and(|types| types.iter().any(|kind| kind == "null"));
    let member = schema["oneOf"]
        .as_array()
        .is_some_and(|members| members.iter().any(|member| member["type"] == "null"));
    listed || member
}

#[tokio::test]
async fn v1_openapi_document_describes_what_the_bodies_accept() {
    let dir = TestDir::new("openapi-facts");
    let file = auth_file_with_admin().await;
    save_auth(&dir, &file);
    let state = state(&dir).await;
    let document = openapi_document(&state).await;

    // An optional field refuses null, so the document has no null type for it.
    for field in [
        "url",
        "name",
        "host",
        "database",
        "user",
        "password",
        "readOnly",
        "production",
    ] {
        assert!(
            !accepts_null(property(&document, "ConnectionBody", field)),
            "ConnectionBody.{field}"
        );
    }
    assert_eq!(
        property(&document, "ConnectionBody", "url")["type"],
        "string"
    );
    assert_eq!(
        property(&document, "ConnectionBody", "readOnly")["type"],
        "boolean"
    );
    assert_eq!(
        property(&document, "ConnectionBody", "port")["type"],
        "integer"
    );
    assert_eq!(property(&document, "ConnectionBody", "port")["minimum"], 1);
    assert_eq!(
        property(&document, "ConnectionBody", "port")["maximum"],
        65535
    );
    assert!(!accepts_null(property(&document, "QueryBody", "maxRows")));
    assert_eq!(property(&document, "QueryBody", "maxRows")["minimum"], 1);
    assert!(property(&document, "QueryBody", "maxRows")["maximum"].is_null());
    assert!(!accepts_null(property(&document, "QueryBody", "database")));
    assert!(!accepts_null(property(&document, "QueryBody", "write")));

    // The fields that accept null keep it: `ssh` removes the tunnel with null.
    let ssh = &document["components"]["schemas"]["ConnectionBody"]["properties"]["ssh"];
    assert!(accepts_null(ssh), "ConnectionBody.ssh accepts null");
    assert!(accepts_null(property(
        &document,
        "CreateTokenBody",
        "expiresInDays"
    )));

    // The fixed word lists are the words that the core enums read and write.
    let words = |schema: &str, field: &str| -> Vec<String> {
        property(&document, schema, field)["enum"]
            .as_array()
            .expect("an enum list")
            .iter()
            .map(|word| word.as_str().expect("a word").to_owned())
            .collect()
    };
    assert_eq!(
        words("ConnectionBody", "ssl"),
        ["disable", "require", "verify-full"]
    );
    assert_eq!(
        words("ConnectionBody", "aiAccess"),
        ["off", "read", "write"]
    );
    assert_eq!(
        words("CreateTokenBody", "scope"),
        ["read", "write", "admin"]
    );
    assert_eq!(words("ConnectionBody", "color").len(), 8);

    // The token lifetime is 1 to 3650 days.
    let expiry = property(&document, "CreateTokenBody", "expiresInDays");
    assert_eq!(expiry["minimum"], 1);
    assert_eq!(expiry["maximum"], 3650);

    // The audit limit is 1 to 1000.
    let limit = &document["paths"]["/api/v1/audit"]["get"]["parameters"][0];
    assert_eq!(limit["name"], "limit");
    assert_eq!(limit["schema"]["minimum"], 1);
    assert_eq!(limit["schema"]["maximum"], 1000);
}
