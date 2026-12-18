//! Wire schemas and validation for the explicitly configured archive scope.

use serde_json::{Value, json};

use super::{Operation, object};

const MAX_ITEMS: u64 = 50;
const DEFAULT_LIMIT: u64 = 20;
const MAX_QUERY_BYTES: usize = 512;
const MAX_PAGE_BYTES: usize = 98_304;
const MAX_ENVELOPE_BYTES: usize = 128 * 1024;
const MAX_SAFE_TIME_MS: i64 = 9_007_199_254_740_991;
const MAX_CURSOR_BYTES: usize = 256;
const MAX_SESSION_BYTES: usize = 512;
const SOURCES: [&str; 4] = ["native", "run", "pool", "bridge"];
const STATUS: [&str; 3] = ["unknown", "partial", "not_captured"];

/// Archive reads choose an exact session except when explicitly listing sessions.
pub(super) fn input(operation: Operation) -> (Value, Vec<&'static str>) {
    let mut properties = json!({
        "limit":{"type":"integer","minimum":1,"maximum":MAX_ITEMS,"default":DEFAULT_LIMIT},
        "cursor":cursor_schema()
    });
    let mut required = vec![];
    if operation != Operation::Sessions {
        properties["session"] = session_schema();
        properties["from_ms"] = time_bound_schema("Inclusive lower bound");
        properties["until_ms"] = time_bound_schema("Exclusive upper bound");
        required.push("session");
    }
    if operation == Operation::Recall {
        properties["query"] = json!({
            "type":"string","minLength":1,"maxLength":MAX_QUERY_BYTES,"pattern":r"\S",
            "description":"Literal case-sensitive substring, at most 512 UTF-8 bytes."
        });
        required.push("query");
    }
    (properties, required)
}

/// Bounds are optional Unix milliseconds that JavaScript clients can represent exactly.
fn time_bound_schema(bound: &str) -> Value {
    json!({
        "type":"integer","minimum":-MAX_SAFE_TIME_MS,"maximum":MAX_SAFE_TIME_MS,
        "description":format!("{bound} in Unix milliseconds. Omit for an unbounded interval. Bounded reads exclude unknown times.")
    })
}

/// Discovery exposes granted methods and supported sources without enumerating records.
pub(super) fn capabilities() -> Value {
    object(
        json!({
            "api_version":{"type":"integer","const":1},
            "scope":{"const":"archive"},
            "workspace":{"type":"string"},
            "methods":{"type":"array","uniqueItems":true,
                       "items":{"enum":Operation::ARCHIVE.map(Operation::name)}},
            "sources":sources_schema(),
            "limits":object(
                json!({
                    "max_items":{"type":"integer","const":MAX_ITEMS},
                    "max_query_bytes":{"type":"integer","const":MAX_QUERY_BYTES},
                    "cursor_ttl_seconds":{"type":"integer","const":3600},
                    "max_page_bytes":{"type":"integer","const":MAX_PAGE_BYTES}
                }),
                &["max_items","max_query_bytes","cursor_ttl_seconds","max_page_bytes"]
            )
        }),
        &[
            "api_version",
            "scope",
            "workspace",
            "methods",
            "sources",
            "limits",
        ],
    )
}

/// A bounded page reports which sources can contribute and how its walk is ordered.
pub(super) fn data(operation: Operation) -> Value {
    let item = if operation == Operation::Sessions {
        super::closed(json!({"session":session_schema()}), &["session"])
    } else {
        object(
            json!({
                "event_id":{"type":"string","minLength":1},
                "session":session_schema(),
                "source":{"enum":SOURCES},
                "kind":{"type":"string","minLength":1},
                "event_time_ms":{"type":["integer","null"]},
                "author":{"type":["string","null"]},
                "text":{"type":"string"},
                "offset_bytes":{"type":"integer","minimum":0,
                                "description":"Unescaped UTF-8 byte offset. Only the first item of a cursor request may have a nonzero offset."},
                "more":{"type":"boolean","description":"An unfinished event is the final item and requires a continuation cursor."}
            }),
            &[
                "event_id",
                "session",
                "source",
                "kind",
                "event_time_ms",
                "author",
                "text",
                "offset_bytes",
                "more",
            ],
        )
    };
    object(
        json!({
            "items":{"type":"array","maxItems":MAX_ITEMS,"items":item},
            "next_cursor":{"oneOf":[cursor_schema(),{"type":"null"}]},
            "coverage":object(
                json!({
                    "sources":sources_schema(),
                    "known_gaps":{"type":"null"},
                    "order":{"const":"ingest_or_reconstructed"},
                    "range":{"const":"authorized_scan"}
                }),
                &["sources","known_gaps","order","range"]
            )
        }),
        &["items", "next_cursor", "coverage"],
    )
}

/// Coverage never asserts that any kind of evidence has been fully captured.
fn sources_schema() -> Value {
    let mut source = object(
        json!({"source":{"enum":SOURCES},"messages":{"enum":STATUS},
               "tool_calls":{"enum":STATUS},"tool_results":{"enum":STATUS}}),
        &["source", "messages", "tool_calls", "tool_results"],
    );
    source["if"] = json!({"properties":{"source":{"const":"native"}}});
    source["then"] = json!({"properties":{
        "tool_calls":{"const":"not_captured"}, "tool_results":{"const":"not_captured"}
    }});
    json!({"type":"array","maxItems":SOURCES.len(),"items":source})
}

/// The service binds continuation tokens to their original request and caller.
fn cursor_schema() -> Value {
    json!({"type":"string","minLength":1,"maxLength":MAX_CURSOR_BYTES,"pattern":r"^[\x00-\x7f]+$"})
}

/// Session IDs are untrimmed identifiers, bounded in UTF-8 bytes at ingress.
fn session_schema() -> Value {
    json!({"type":"string","minLength":1,"maxLength":MAX_SESSION_BYTES,"pattern":r"\S",
           "not":{"pattern":r"[\x00-\x1f\x7f-\x9f]"},
           "description":"Exact session ID, at most 512 UTF-8 bytes."})
}

/// Accept the same public session bounds used for archive policy identifiers.
fn session_id(value: &Value) -> bool {
    value.as_str().is_some_and(|session| {
        session.len() <= MAX_SESSION_BYTES
            && !session.trim().is_empty()
            && !session.chars().any(char::is_control)
    })
}

/// Validate only continuation syntax. Its authenticity and expiry belong to the service.
fn cursor(value: &Value) -> bool {
    value.as_str().is_some_and(|cursor| {
        !cursor.is_empty() && cursor.len() <= MAX_CURSOR_BYTES && cursor.is_ascii()
    })
}

/// Parse a half-open interval. Only omission represents an unbounded endpoint.
fn time_bounds(arguments: &Value) -> Option<(Option<i64>, Option<i64>)> {
    let bound = |field| {
        arguments.get(field).map_or(Some(None), |value| {
            value
                .as_i64()
                .filter(|ms| (-MAX_SAFE_TIME_MS..=MAX_SAFE_TIME_MS).contains(ms))
                .map(Some)
        })
    };
    let (from, until) = (bound("from_ms")?, bound("until_ms")?);
    from.zip(until)
        .is_none_or(|(from, until)| from < until)
        .then_some((from, until))
}

/// Reject unknown arguments, implicit sessions and out-of-range values before dispatch.
pub(super) fn valid_arguments(operation: Operation, arguments: &Value) -> bool {
    let Some(args) = arguments.as_object() else {
        return false;
    };
    if !args
        .get("workspace")
        .and_then(Value::as_str)
        .is_some_and(agent_memory_core::reference::valid_repo)
    {
        return false;
    }
    if operation == Operation::Capabilities {
        return args.len() == 2 && arguments["scope"] == "archive";
    }
    if !args.keys().all(|key| match key.as_str() {
        "workspace" | "limit" | "cursor" => true,
        "session" | "from_ms" | "until_ms" => operation != Operation::Sessions,
        "query" => operation == Operation::Recall,
        _ => false,
    }) || args.get("limit").is_some_and(|value| {
        !value
            .as_u64()
            .is_some_and(|limit| (1..=MAX_ITEMS).contains(&limit))
    }) || args.get("cursor").is_some_and(|value| !cursor(value))
    {
        return false;
    }
    (operation == Operation::Sessions || session_id(&arguments["session"]))
        && time_bounds(arguments).is_some()
        && (operation != Operation::Recall
            || arguments["query"]
                .as_str()
                .is_some_and(|query| query.len() <= MAX_QUERY_BYTES && !query.trim().is_empty()))
}

/// Accept only a bounded typed archive envelope or a documented refusal with no private details.
pub(super) fn valid_response(operation: Operation, arguments: &Value, response: &Value) -> bool {
    if !serde_json::to_vec(response).is_ok_and(|bytes| bytes.len() <= MAX_ENVELOPE_BYTES) {
        return false;
    }
    if response["ok"] == false {
        let error = &response["error"];
        return response.get("data").is_none()
            && error["details"]
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
            && match error["code"].as_str() {
                Some("busy") => error["retryable"] == true,
                Some(
                    "archive_disabled"
                    | "invalid_arguments"
                    | "result_unavailable"
                    | "unsupported_feature"
                    | "forbidden"
                    | "stale_cursor",
                ) => error["retryable"] == false,
                _ => false,
            };
    }
    if response["ok"] != true || response.get("error").is_some() {
        return false;
    }
    let data = &response["data"];
    if operation == Operation::Capabilities {
        return data["api_version"] == 1
            && data["scope"] == "archive"
            && data["workspace"] == arguments["workspace"]
            && data["methods"].as_array().is_some_and(|methods| {
                let mut seen = std::collections::BTreeSet::new();
                methods.iter().all(|method| {
                    method
                        .as_str()
                        .and_then(Operation::from_name)
                        .is_some_and(|op| op.is_archive() && seen.insert(op.name()))
                })
            })
            && valid_sources(&data["sources"])
            && data["limits"]["max_items"] == MAX_ITEMS
            && data["limits"]["max_query_bytes"] == MAX_QUERY_BYTES
            && data["limits"]["cursor_ttl_seconds"] == 3600
            && data["limits"]["max_page_bytes"] == MAX_PAGE_BYTES;
    }
    valid_page(operation, arguments, data)
}

/// Check per-source coverage, including the absence of native tool capture.
fn valid_sources(value: &Value) -> bool {
    value.as_array().is_some_and(|sources| {
        let mut seen = std::collections::BTreeSet::new();
        sources.iter().all(|row| {
            row["source"].as_str().is_some_and(|source| {
                SOURCES.contains(&source)
                    && seen.insert(source)
                    && ["messages", "tool_calls", "tool_results"]
                        .iter()
                        .all(|field| {
                            row[*field]
                                .as_str()
                                .is_some_and(|state| STATUS.contains(&state))
                        })
                    && (source != "native"
                        || row["tool_calls"] == "not_captured"
                            && row["tool_results"] == "not_captured")
            })
        })
    })
}

/// Validate the requested session, time interval, item limit and event continuation boundaries.
fn valid_page(operation: Operation, arguments: &Value, data: &Value) -> bool {
    let limit = arguments["limit"].as_u64().unwrap_or(DEFAULT_LIMIT);
    let continuation = arguments["cursor"].is_string();
    let coverage = &data["coverage"];
    let Some((from, until)) = time_bounds(arguments) else {
        return false;
    };
    let time_matches = |time: &Value| {
        if time.is_null() {
            return from.is_none() && until.is_none();
        }
        time.as_i64().is_some_and(|ms| {
            from.is_none_or(|from| ms >= from) && until.is_none_or(|until| ms < until)
        })
    };
    valid_sources(&coverage["sources"])
        && coverage.get("known_gaps").is_some_and(Value::is_null)
        && coverage["order"] == "ingest_or_reconstructed"
        && coverage["range"] == "authorized_scan"
        && data
            .get("next_cursor")
            .is_some_and(|value| value.is_null() || cursor(value))
        && data["items"].as_array().is_some_and(|items| {
            let mut seen = std::collections::BTreeSet::new();
            items.len() as u64 <= limit
                && items.iter().enumerate().all(|(index, item)| {
                    if operation == Operation::Sessions {
                        return item.as_object().is_some_and(|item| item.len() == 1)
                            && session_id(&item["session"])
                            && item["session"].as_str().is_some_and(|id| seen.insert(id));
                    }
                    item["session"] == arguments["session"]
                        && item["event_id"]
                            .as_str()
                            .is_some_and(|id| !id.is_empty() && seen.insert(id))
                        && item["source"]
                            .as_str()
                            .is_some_and(|source| SOURCES.contains(&source))
                        && item["kind"].as_str().is_some_and(|kind| !kind.is_empty())
                        && item.get("event_time_ms").is_some_and(time_matches)
                        && item
                            .get("author")
                            .is_some_and(|author| author.is_null() || author.is_string())
                        && item["text"].is_string()
                        && item["offset_bytes"]
                            .as_u64()
                            .is_some_and(|offset| offset == 0 || continuation && index == 0)
                        && match item["more"].as_bool() {
                            Some(false) => true,
                            Some(true) => {
                                index + 1 == items.len()
                                    && data["next_cursor"].is_string()
                                    && item["text"].as_str().is_some_and(|text| !text.is_empty())
                            }
                            None => false,
                        }
                })
        })
        && serde_json::to_vec(data).is_ok_and(|bytes| bytes.len() <= MAX_PAGE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Backend,
        spaces_v1::{failure, invoke, page, valid_archive_arguments, valid_archive_response},
    };
    use std::sync::Arc;

    /// Bounds apply to UTF-8 bytes and the service receives the exact session text.
    #[test]
    fn spaces_v1_archive_input() {
        let recall = Operation::Recall.name();
        let args = json!({"workspace":"demo","session":" exact session ","query":"é".repeat(256),
                              "cursor":"a".repeat(256),"limit":50});
        assert!(valid_archive_arguments(recall, &args));
        for (field, invalid) in [
            ("query", json!("é".repeat(257))),
            ("query", json!(" \n")),
            ("session", json!("x\n")),
            ("session", json!("é".repeat(257))),
            ("session", json!(null)),
            ("cursor", json!("é")),
            ("cursor", json!("a".repeat(257))),
            ("cursor", json!("")),
            ("limit", json!(51)),
            ("limit", json!(1.0)),
            ("as_of", json!(0)),
            ("token", json!("untrusted")),
        ] {
            let mut probe = args.clone();
            probe[field] = invalid;
            assert!(!valid_archive_arguments(recall, &probe), "{field}");
        }
        assert!(!valid_archive_arguments(
            recall,
            &json!({"workspace":"demo","query":"literal"})
        ));
        assert!(!valid_archive_arguments(
            Operation::Sessions.name(),
            &json!({
                "workspace":"demo","session":"unexpected"
            })
        ));
        assert!(valid_archive_arguments(
            Operation::Capabilities.name(),
            &json!({
                "workspace":"demo","scope":"archive"
            })
        ));
        assert!(!valid_archive_arguments(
            Operation::Capabilities.name(),
            &json!({
                "workspace":"demo","scope":"archive","store_id":"db_other_scope"
            })
        ));
    }

    /// Event time filters are optional, signed, and half-open. Listing has no time filters.
    #[test]
    fn spaces_v1_archive_time_bounds() {
        for operation in [Operation::Transcript, Operation::Recall, Operation::Restore] {
            let (schema, required) = input(operation);
            assert_eq!(schema["from_ms"]["minimum"], -MAX_SAFE_TIME_MS);
            assert_eq!(schema["until_ms"]["maximum"], MAX_SAFE_TIME_MS);
            assert!(
                !required
                    .iter()
                    .any(|field| matches!(*field, "from_ms" | "until_ms"))
            );
            let mut args = json!({"workspace":"demo","session":"known"});
            if operation == Operation::Recall {
                args["query"] = json!("literal");
            }
            assert!(valid_archive_arguments(operation.name(), &args));
            args["from_ms"] = json!(-MAX_SAFE_TIME_MS);
            assert!(valid_archive_arguments(operation.name(), &args));
            args["until_ms"] = json!(MAX_SAFE_TIME_MS);
            assert!(valid_archive_arguments(operation.name(), &args));
            for (field, invalid) in [
                ("from_ms", json!(-MAX_SAFE_TIME_MS - 1)),
                ("until_ms", json!(MAX_SAFE_TIME_MS + 1)),
                ("from_ms", Value::Null),
                ("until_ms", Value::Null),
                ("until_ms", json!(0.0)),
                ("until_ms", json!(-MAX_SAFE_TIME_MS)),
            ] {
                let mut probe = args.clone();
                probe[field] = invalid;
                assert!(
                    !valid_archive_arguments(operation.name(), &probe),
                    "{field}"
                );
            }
            args["from_ms"] = json!(8);
            args["until_ms"] = json!(7);
            assert!(!valid_archive_arguments(operation.name(), &args));
        }
        let listing = Operation::Sessions;
        assert!(input(listing).0.get("from_ms").is_none());
        assert!(input(listing).0.get("until_ms").is_none());
        assert!(!valid_archive_arguments(
            listing.name(),
            &json!({"workspace":"demo","from_ms":0})
        ));
        assert!(!valid_archive_arguments(
            listing.name(),
            &json!({"workspace":"demo","until_ms":0})
        ));
    }

    /// Typed data distinguishes an empty successful page, uncertain history, and refusal.
    #[test]
    fn spaces_v1_archive_output() {
        let method = Operation::Transcript.name();
        let args = json!({"workspace":"demo","session":"known","limit":2});
        let mut page = json!({"ok":true,"data":{
            "items":[{"event_id":"event","session":"known","source":"native","kind":"unknown",
                      "event_time_ms":null,"author":null,"text":"é","offset_bytes":0,"more":true}],
            "next_cursor":"opaque",
            "coverage":{"sources":[{"source":"native","messages":"unknown",
                                    "tool_calls":"not_captured","tool_results":"not_captured"}],
                        "known_gaps":null,"order":"ingest_or_reconstructed","range":"authorized_scan"}
        }});
        assert!(valid_archive_response(method, &args, &page));
        let continuation = json!({"workspace":"demo","session":"known","limit":2,"cursor":"prior"});
        let mut resumed = page.clone();
        resumed["data"]["items"][0]["offset_bytes"] = json!(2);
        assert!(valid_archive_response(method, &continuation, &resumed));
        assert!(!valid_archive_response(method, &args, &resumed));

        let mut empty_part = page.clone();
        empty_part["data"]["items"][0]["text"] = json!("");
        assert!(!valid_archive_response(method, &args, &empty_part));

        let bounded = json!({"workspace":"demo","session":"known","from_ms":-10,"until_ms":10});
        let mut timed = page.clone();
        for (time, valid) in [
            (Value::Null, false),
            (json!(-11), false),
            (json!(-10), true),
            (json!(9), true),
            (json!(10), false),
        ] {
            timed["data"]["items"][0]["event_time_ms"] = time;
            assert_eq!(valid_archive_response(method, &bounded, &timed), valid);
        }

        let mut no_cursor = page.clone();
        no_cursor["data"]["next_cursor"] = Value::Null;
        assert!(!valid_archive_response(method, &args, &no_cursor));
        no_cursor["data"]["items"][0]["more"] = json!(false);
        assert!(valid_archive_response(method, &args, &no_cursor));

        let mut two_events = page.clone();
        let mut complete = page["data"]["items"][0].clone();
        complete["event_id"] = json!("earlier-event");
        complete["offset_bytes"] = json!(0);
        complete["more"] = json!(false);
        two_events["data"]["items"] = json!([complete, page["data"]["items"][0]]);
        assert!(valid_archive_response(method, &args, &two_events));
        let mut resumed_two = two_events.clone();
        resumed_two["data"]["items"][0]["offset_bytes"] = json!(2);
        assert!(valid_archive_response(method, &continuation, &resumed_two));
        resumed_two["data"]["items"][1]["offset_bytes"] = json!(2);
        assert!(!valid_archive_response(method, &continuation, &resumed_two));
        let mut split_before_end = two_events.clone();
        split_before_end["data"]["items"][0]["more"] = json!(true);
        split_before_end["data"]["items"][1]["more"] = json!(false);
        assert!(!valid_archive_response(method, &args, &split_before_end));
        two_events["data"]["items"][0]["event_id"] = json!("event");
        assert!(!valid_archive_response(method, &args, &two_events));

        let mut other_session = page.clone();
        other_session["data"]["items"][0]["session"] = json!("foreign");
        assert!(!valid_archive_response(method, &args, &other_session));
        let mut oversized = page.clone();
        oversized["data"]["items"][0]["text"] = json!("a".repeat(MAX_PAGE_BYTES));
        assert!(!valid_archive_response(method, &args, &oversized));
        page["data"]["items"] = json!([]);
        page["data"]["next_cursor"] = Value::Null;
        assert!(valid_archive_response(method, &args, &page));
        page["data"]["coverage"]["sources"][0]["messages"] = json!("complete");
        assert!(!valid_archive_response(method, &args, &page));
        assert!(!valid_archive_response(
            method,
            &args,
            &json!({"ok":true,"data":{"text":"legacy"}})
        ));
        for (code, retryable) in [
            ("stale_cursor", false),
            ("busy", true),
            ("result_unavailable", false),
        ] {
            assert!(valid_archive_response(
                method,
                &args,
                &super::super::failure(code, retryable)
            ));
        }
    }

    /// Bound both reply variants before producing structured output or its MCP text mirror.
    #[tokio::test]
    async fn spaces_v1_archive_envelope_limits() -> anyhow::Result<()> {
        let success = json!({"ok":true,"data":{
            "items":[],"next_cursor":null,
            "coverage":{"sources":[],"known_gaps":null,
                        "order":"ingest_or_reconstructed","range":"authorized_scan"}
        }});
        let args = json!({"workspace":"demo","session":"known"});
        for envelope in [success, failure("forbidden", false)] {
            for (extra, too_large) in [("extension".into(), false), ("x".repeat(1024 * 1024), true)]
            {
                let mut wire = envelope.clone();
                wire["optional_member"] = json!(extra);
                let expected = if too_large {
                    failure("result_unavailable", false)
                } else {
                    wire.clone()
                };
                let backend: Backend = Arc::new(move |_| {
                    let wire = wire.clone();
                    Box::pin(async move { Ok(page(wire)) })
                });
                let result = invoke(&backend, Operation::Transcript, args.clone()).await?;
                assert_eq!(result.structured_content.as_ref(), Some(&expected));
                assert_eq!(
                    result
                        .content
                        .first()
                        .and_then(|block| block.as_text())
                        .map(|text| text.text.as_str()),
                    Some(expected.to_string().as_str())
                );
            }
        }
        Ok(())
    }
}
