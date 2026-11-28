//! Exercise the native approval route with and without the Guardian board extension.
use super::*;

enum ReviewCase {
    V3,
    V3WithReconsideration,
    V3RoutingFailure,
    EphemeralV3,
    Native,
}

fn expects_field(request: &responses::ResponsesRequest, field: &str) -> bool {
    request.body_json()["text"]["format"]["schema"]["properties"]
        .get(field)
        .is_some()
}

fn received_user_instruction(request: &responses::ResponsesRequest, text: &str) -> bool {
    request
        .inputs_of_type("function_call_output")
        .iter()
        .filter(|item| item["name"] == "guardian_original_evidence")
        .any(|item| {
            let batch: Value =
                serde_json::from_str(item["output"].as_str().expect("evidence text"))
                    .expect("evidence JSON");
            batch["sources"]
                .as_array()
                .expect("originals")
                .iter()
                .any(|source| {
                    let item = &source["original"]["payload"];
                    item["role"] == "user"
                        && item["content"]
                            .as_array()
                            .is_some_and(|parts| parts.iter().any(|part| part["text"] == text))
                })
        })
}
