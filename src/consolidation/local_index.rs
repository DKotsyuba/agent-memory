//! Scoped local vector search over the current redacted archive snapshot.

use anyhow::Result;
use rusqlite::Connection;
use serde_json::Value;

use super::{Event, Scope, browse, semantic};

pub(crate) use super::{browse::semantic_query, semantic::pending};

const MAX_HITS: usize = 200;

/// Select the best semantic hits from the current visible text revisions and
/// render their sessions and transcript rows using the ordinary browse contract.
pub(crate) fn browse(
    db: &Connection,
    scope: &Scope,
    events: &[Event],
    fingerprint: &str,
    query: &[f32],
    args: &Value,
) -> Result<Value> {
    let hits = semantic::search_visible(db, scope, events, fingerprint, query, MAX_HITS)?;
    browse::ranked(events, args, &hits)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A synthetic native message in one session.
    fn event(id: &str, session: &str, at: i64, text: &str) -> Event {
        Event {
            id: id.into(),
            session: session.into(),
            origin: "primary".into(),
            actor: "owner".into(),
            kind: "message".into(),
            at,
            text: text.into(),
        }
    }

    /// The authorized partition for synthetic archive events.
    fn scope() -> Scope {
        Scope {
            workspace: "workspace".into(),
            principal: "owner".into(),
        }
    }

    /// Each bounded pass advances the backlog, including after a changed digest.
    #[test]
    fn pending_advances_without_reindexing_current_or_blank_events() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope();
        let mut events = [
            event("a", "session", 1, "first"),
            event("b", "session", 2, "second"),
            event("empty", "session", 3, " \t"),
        ];
        assert!(pending(&db, &scope, &events, "model", 0)?.is_empty());
        let first = pending(&db, &scope, &events, "model", 1)?;
        assert_eq!(first, events[..1]);
        semantic::index(&mut db, &scope, &first, "model", |_| Ok(vec![vec![1.0]]))?;

        let next = pending(&db, &scope, &events, "model", 1)?;
        assert_eq!(next, events[1..2]);
        semantic::index(&mut db, &scope, &next, "model", |_| Ok(vec![vec![1.0]]))?;
        assert!(pending(&db, &scope, &events, "model", 10)?.is_empty());
        assert_eq!(pending(&db, &scope, &events, "new-model", 10)?, events[..2]);
        let peer = Scope {
            principal: "other-owner".into(),
            ..scope.clone()
        };
        assert_eq!(pending(&db, &peer, &events, "model", 10)?, events[..2]);

        events[0].text = "first, updated".into();
        assert_eq!(pending(&db, &scope, &events, "model", 10)?, events[..1]);
        events[0].text.clear();
        assert!(pending(&db, &scope, &events, "model", 10)?.is_empty());
        Ok(())
    }

    /// Rank sessions by their strongest hits and page their complete hit rows.
    #[test]
    fn semantic_browse_ranks_sessions_and_paginates_full_rows() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope();
        let body = "first full message in older session. ".repeat(128);
        let events = [
            event("a", "old", 1, &body),
            event("b", "old", 2, "another hit"),
            event("new", "new", 3, "recent message"),
            event("c", "old", 4, "unindexed follow-up"),
        ];
        semantic::index(&mut db, &scope, &events[..3], "model", |_| {
            Ok(vec![vec![1.0, 0.0], vec![0.4, 1.0], vec![0.7, 1.0]])
        })?;
        let args = json!({"mode": "semantic", "query": "unrelated literal text", "limit": 1});
        let first = browse(&db, &scope, &events, "model", &[1.0, 0.0], &args)?;
        assert_eq!(
            first["sessions"],
            json!([
                {"id": "old", "at": 4, "origin": "primary"},
                {"id": "new", "at": 3, "origin": "primary"}
            ])
        );
        assert_eq!(first["rows"][0]["id"], "a");
        assert_eq!(first["rows"][0]["text"], body);
        assert_eq!(first["next"], 1);

        let args = json!({
            "mode": "semantic", "query": "unrelated literal text", "session": "old",
            "order": "desc", "before": "b", "limit": 1
        });
        let page = browse(&db, &scope, &events, "model", &[1.0, 0.0], &args)?;
        assert_eq!(page["rows"][0]["id"], "a");
        assert_eq!(page["next"], Value::Null);
        let mut args = args;
        args["before"] = json!("c");
        assert!(browse(&db, &scope, &events, "model", &[1.0, 0.0], &args).is_err());
        Ok(())
    }

    /// Revoked and changed rows cannot occupy the ranking or qualify a session.
    #[test]
    fn semantic_browse_filters_visibility_and_digest_before_the_hit_limit() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        let scope = scope();
        let mut events: Vec<_> = (0..MAX_HITS + 1)
            .map(|n| event(&format!("hidden-{n}"), "revoked", 9, "formerly visible"))
            .collect();
        let visible = event("show", "allowed", 1, "limited access");
        let mut changed = event("changed", "stale", 8, "old revision");
        events.push(changed.clone());
        events.push(visible.clone());
        semantic::index(&mut db, &scope, &events, "model", |texts| {
            Ok(texts
                .iter()
                .map(|text| {
                    if text == &visible.text {
                        vec![0.0, 1.0]
                    } else {
                        vec![1.0, 0.0]
                    }
                })
                .collect())
        })?;
        changed.text = "new revision".into();
        let args = json!({"mode": "semantic", "query": "access"});
        let result = browse(
            &db,
            &scope,
            &[changed, visible],
            "model",
            &[1.0, 0.0],
            &args,
        )?;
        assert_eq!(
            result["sessions"],
            json!([{"id": "allowed", "at": 1, "origin": "primary"}])
        );
        assert_eq!(result["rows"][0]["id"], "show");
        assert_eq!(result["next"], Value::Null);
        Ok(())
    }

    /// Semantic encoding is available only for a valid browse request.
    #[test]
    fn semantic_query_requires_nonblank_text_and_valid_paging() -> Result<()> {
        for args in [
            json!({"query": "phrase"}),
            json!({"mode": "lexical", "query": "phrase"}),
            json!({"mode": "semantic"}),
            json!({"mode": "semantic", "query": " "}),
            json!({"mode": "semantic", "query": null}),
            json!({"mode": "semantic", "query": "phrase", "limit": 0}),
            json!({"mode": "semantic", "query": "phrase", "before": "id"}),
        ] {
            assert!(semantic_query(&args).is_err(), "{args}");
        }
        let args = json!({"mode": "semantic", "query": "phrase"});
        assert_eq!(semantic_query(&args)?, "phrase");
        Ok(())
    }
}
