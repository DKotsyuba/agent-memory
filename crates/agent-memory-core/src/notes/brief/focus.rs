//! Relevance selection from explicit notes, links and repository anchors.

use rusqlite::OptionalExtension as _;

use super::{Connection, Item, Kind, Options, Result, Section, flat, params};

/// A focus inside the already-selected workspace.
#[derive(Debug, Clone, Copy, Default)]
pub struct Focus<'a> {
    /// Task or experiment reference, as `note-N`.
    pub task: Option<&'a str>,
    /// Explicit member repository.
    pub repo: Option<&'a str>,
    /// Literal repository-relative path prefix.
    pub path: Option<&'a str>,
    /// Free phrase that names the task.
    pub query: Option<&'a str>,
    /// Files of the task.
    pub files: &'a [super::FileFocus<'a>],
    /// Answer a `task` focus with the page of that task instead of the focused sections.
    /// Explicit requests set it; automatic delivery does not.
    pub task_page: bool,
}

/// The sections of a matched focus and the ids of the stale notes it relates to.
pub(super) struct Selection {
    pub(super) sections: Vec<Section>,
    /// Stale notes matched by the focus itself, best first; mandatory notes that are only
    /// shown because they always are do not count.
    pub(super) stale: Vec<i64>,
}

/// Resolve focus and follow prerequisites only within general.
pub(super) fn select(conn: &Connection, options: &Options<'_>) -> Result<Option<Selection>> {
    let Focus {
        task, repo, path, ..
    } = options.focus;
    if task.is_none() && repo.is_none() && path.is_none() {
        return Ok(None);
    }
    let repo_for_path = repo.or(options.repo);
    if path.is_some_and(|path| !valid_path(path) || repo_for_path.is_none()) {
        return Ok(None);
    }
    let task = if let Some(task) = task {
        let Some(id) = task.strip_prefix("note-").and_then(super::super::parse_ref) else {
            return Ok(None);
        };
        let found = conn
            .query_row(
                "SELECT id FROM notes WHERE id=?1 AND space_slot=1 AND state='active'
                 AND category IN ('task','experiment')",
                [id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        if found.is_none() {
            return Ok(None);
        }
        found
    } else {
        None
    };

    let mut statement = conn.prepare_cached(
        "WITH RECURSIVE linked(id) AS (
             SELECT ?1 WHERE ?1 IS NOT NULL
             UNION
             SELECT target.id FROM linked
             JOIN note_links k ON k.note_id=linked.id AND k.target_type='note'
             JOIN notes target ON target.space_slot=1 AND k.target='note-' || target.id
             WHERE k.kind IN ('blocked_by','requires') AND target.state IN ('active','unverified')
         ), candidates AS (
             SELECT n.id,n.revision,n.title,n.category,n.state,n.author_kind,n.confirmed_at,
                    n.stale_since,n.updated_at,t.status,t.priority,g.severity,g.workaround,
                    c.strength,d.status AS decision_status,h.verified_at,doc.doc_kind,doc.status AS doc_status,
                    CASE
                      WHEN n.category='decision' AND n.state='active'
                           AND coalesce(d.status,'accepted')='accepted'
                           AND (n.confirmed_at IS NOT NULL OR n.author_kind='owner') THEN 1
                      WHEN n.category='convention' AND n.state='active' AND c.strength='must'
                           AND (n.repo IS NULL OR n.repo=?2) THEN 2
                      WHEN n.category='gotcha' AND g.severity='high'
                           AND n.state='active' AND n.repo IS NULL
                           AND NOT EXISTS(SELECT 1 FROM note_links k WHERE k.note_id=n.id
                                          AND k.repo IS NOT NULL) THEN 3
                      ELSE 4 END AS mandatory,
                    CASE
                      WHEN n.id=?1 THEN 1
                      WHEN n.id IN (SELECT id FROM linked) THEN 2
                      WHEN t.parent=?1 THEN 3
                      WHEN EXISTS(SELECT 1 FROM note_links k WHERE k.target_type='note'
                                  AND k.kind IN ('known_issue','fixes','rerun_of')
                                  AND ((k.note_id=?1 AND k.target='note-' || n.id)
                                       OR (k.note_id=n.id AND k.target='note-' || ?1))) THEN 4
                      WHEN ?3 IS NOT NULL AND EXISTS(
                           SELECT 1 FROM note_links k WHERE k.note_id=n.id AND k.repo=?2
                           AND k.status IN ('fresh','moved')
                           AND (k.path=?3 OR instr(k.path, ?3 || '/')=1)) THEN 5
                      WHEN ?1 IS NOT NULL AND ?3 IS NULL AND EXISTS(
                           SELECT 1 FROM note_links anchor JOIN note_links k
                           ON k.repo=anchor.repo AND k.path=anchor.path
                           WHERE anchor.note_id=?1 AND k.note_id=n.id
                           AND anchor.status IN ('fresh','moved') AND k.status IN ('fresh','moved')
                           AND (?4 IS NULL OR anchor.repo=?4)) THEN 5
                      WHEN ?1 IS NULL AND ?4 IS NOT NULL AND ?3 IS NULL AND (n.repo=?4 OR EXISTS(
                           SELECT 1 FROM note_links k WHERE k.note_id=n.id AND k.repo=?4
                           AND k.status IN ('fresh','moved'))) THEN 6
                      ELSE 7 END AS relevance
             FROM notes n
             LEFT JOIN note_task t ON t.note_id=n.id
             LEFT JOIN note_gotcha g ON g.note_id=n.id
             LEFT JOIN note_convention c ON c.note_id=n.id
             LEFT JOIN note_decision d ON d.note_id=n.id
             LEFT JOIN note_howto h ON h.note_id=n.id
             LEFT JOIN note_document doc ON doc.note_id=n.id
             WHERE n.space_slot=1 AND n.state IN ('active','unverified')
         )
         SELECT id,revision,title,category,state,author_kind,confirmed_at,stale_since,
                status,priority,severity,workaround,strength,decision_status,verified_at,
                doc_kind,doc_status,mandatory,relevance
         FROM candidates
         WHERE mandatory<4 OR (relevance<7 AND (
             relevance=1 OR ((category<>'task' OR status IN ('open','in_progress','blocked'))
             AND (category<>'decision' OR coalesce(decision_status,'accepted')='accepted')
             AND (category<>'document' OR coalesce(doc_status,'draft')<>'superseded')
             AND (category<>'todo' OR EXISTS(SELECT 1 FROM note_todo WHERE note_id=id AND status='open')))))
         ORDER BY mandatory,relevance,
                  CASE
                    WHEN category='gotcha' THEN 0
                    WHEN category='experiment' THEN 1
                    WHEN category IN ('task','todo') THEN 2
                    WHEN verified_at IS NOT NULL THEN 3
                    ELSE 4 END,
                  updated_at DESC,id DESC",
    )?;
    let mut rows = statement.query(params![task, repo_for_path, path, repo])?;
    let mut required = Vec::new();
    let mut relevant = Vec::new();
    let mut matched = false;
    let mut stale_ids = Vec::new();
    while let Some(row) = rows.next()? {
        let category: String = row.get(3)?;
        let kind = match category.as_str() {
            "task" => Kind::Task,
            "gotcha" => Kind::Gotcha,
            _ => Kind::Rule,
        };
        let mut item = Item::new(kind, row.get(0)?, row.get(1)?, &row.get::<_, String>(2)?);
        item.status = row.get(8)?;
        item.priority = row.get(9)?;
        item.severity = row.get(10)?;
        item.workaround = row.get::<_, Option<String>>(11)?.map(|text| flat(&text));
        item.strength = row.get(12)?;
        let mandatory: i64 = row.get(17)?;
        let relevance: i64 = row.get(18)?;
        matched |= relevance < 7;
        item.reason = Some(match (mandatory, relevance) {
            (1, _) => "owner decision",
            (2, _) => "mandatory convention",
            (3, _) => "critical gotcha",
            (_, 1) => "selected note",
            (_, 2) => "explicit prerequisite",
            (_, 3) => "subtask",
            (_, 4) => "explicit research link",
            (_, 5) => "path anchor",
            _ => "repository match",
        });
        let state: String = row.get(4)?;
        let stale: Option<i64> = row.get(7)?;
        let author: String = row.get(5)?;
        let confirmed: Option<i64> = row.get(6)?;
        let verified_at: Option<String> = row.get(14)?;
        let document_kind: Option<String> = row.get(15)?;
        let document_status: Option<String> = row.get(16)?;
        let source = source(conn, item.id)?;
        let evidence = if state == "unverified" {
            "unverified".to_owned()
        } else if document_kind.as_deref() == Some("plan") {
            "plan".to_owned()
        } else if document_status.as_deref() == Some("draft") {
            "draft document".to_owned()
        } else if let Some(date) = verified_at.filter(|_| {
            source
                .as_ref()
                .is_some_and(|source| source.kind == "verified_by")
        }) {
            format!("recorded verification {}", flat(&date))
        } else if let Some(at) = confirmed {
            format!("owner confirmed {}", super::super::date(at))
        } else if author == "owner" {
            "owner note".to_owned()
        } else {
            "recorded claim · current behavior unverified".to_owned()
        };
        let mut provenance = format!("r{} · {evidence}", item.revision);
        if stale.is_some() {
            provenance.push_str(" · stale");
            if relevance < 7 {
                stale_ids.push(item.id);
            }
        }
        if let Some(source) = source {
            let freshness = match (source.status.as_str(), source.checked) {
                ("stale" | "gone" | "moved", _) => source.status.as_str(),
                (_, Some(_)) => "matched index",
                _ => "freshness unverified",
            };
            provenance.push_str(&format!(
                " · {} {} ({freshness})",
                source.target_type,
                flat(&source.target)
            ));
        }
        item.provenance = Some(provenance);
        if mandatory < 4 {
            required.push(item);
        } else {
            relevant.push(item);
        }
    }
    Ok(matched.then(|| Selection {
        sections: vec![
            Section::new("Required context", required),
            Section::new("Task focus", relevant),
        ],
        stale: stale_ids,
    }))
}

/// A stored basis and the status of its anchor in the index.
struct Source {
    kind: String,
    target: String,
    target_type: String,
    status: String,
    checked: Option<String>,
}

/// Select one traceable basis. Historical code anchors are identified by their exact ref.
fn source(conn: &Connection, id: i64) -> Result<Option<Source>> {
    Ok(conn
        .query_row(
            "SELECT kind,target,target_type,status,checked_gen FROM note_links
         WHERE note_id=?1 AND target_type IN ('report','code','file','commit','symbol')
         ORDER BY (kind='verified_by') DESC, (kind='source') DESC,
                  (rev IS NOT NULL) DESC, id LIMIT 1",
            [id],
            |r| {
                Ok(Source {
                    kind: r.get(0)?,
                    target: r.get(1)?,
                    target_type: r.get(2)?,
                    status: r.get(3)?,
                    checked: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// Accept only scoped, literal paths and match component boundaries in SQL.
pub(super) fn valid_path(path: &str) -> bool {
    path.len() <= 4096
        && !path.contains(['\\', '\0'])
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}
