//! Staleness resolver tests: one fixture snapshot per design §7 case, the write-back,
//! re-anchoring through update and undo across refreshes.

use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{
    Author, Limits, State, TargetType,
    project::{NoteMeta, Projection, render},
    stale::{self, BaseCommit, Checked, IndexSources, Outdating, Revisions, Shown},
    write::{self, Change, Context, Draft, LinkInput, LinkRow, UndoTarget, anchor_digest},
};
use crate::{
    redact::Redactor,
    reference::{Labels, Lines},
};

const NOW: i64 = 1_796_000_000_000;
const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TREE_OLD: &str = "cccccccccccccccccccccccccccccccccccccccc";
const TREE_NEW: &str = "dddddddddddddddddddddddddddddddddddddddd";
const SOURCE: &str = "fn alpha() {\n    one();\n}\nfn beta() {\n    two();\n}\n";
const BETA: [&str; 3] = ["fn beta() {", "    two();", "}"];

/// A main index holding snapshot files, declarations and build metadata.
struct Index {
    _dir: tempfile::TempDir,
    conn: Connection,
    redactor: Redactor,
}

impl Index {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let conn = crate::store::writable(&dir.path().join("index.sqlite"))?;
        let redactor = Redactor::with_key(None)?;
        conn.execute(
            "INSERT INTO metadata(key,value) VALUES('source_redaction',?)",
            [redactor.source_tag()],
        )?;
        Ok(Self {
            _dir: dir,
            conn,
            redactor,
        })
    }

    fn file(&self, rev: &str, path: &str, body: &str) -> Result<()> {
        let digest = Sha256::digest(body.as_bytes()).to_vec();
        self.conn.execute(
            "INSERT OR IGNORE INTO source_blobs VALUES(?,?)",
            params![digest, body],
        )?;
        self.conn.execute(
            "INSERT OR REPLACE INTO source_files VALUES('repo',?,?,?)",
            params![rev, path, digest],
        )?;
        Ok(())
    }

    fn symbol(&self, key: &str, rev: &str, path: &str, first: i64, last: i64) -> Result<()> {
        let id: i64 = self.conn.query_row(
            "INSERT INTO nodes(ref,kind,repo,rev,path,symbol_key,title)
             VALUES(?1,'symbol','repo',?2,?3,?4,?4) RETURNING id",
            params![format!("{rev}:{path}#{key}"), rev, path, key],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO spans(node_id,kind,first_line,last_line) VALUES(?,'declaration',?,?)",
            params![id, first, last],
        )?;
        Ok(())
    }

    /// Record the published snapshot: base revision and worktree names.
    fn publish(&self, base: &str, worktrees: serde_json::Value) -> Result<()> {
        let report = json!({"revisions":{"repo":[base]},"worktrees":{"repo":worktrees}});
        self.conn.execute(
            "INSERT INTO metadata(key,value) VALUES('last_build',?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [report.to_string()],
        )?;
        Ok(())
    }

    fn labels(&self) -> Result<Labels> {
        Labels::from_snapshot(&self.conn)
    }
}

fn revisions(base: Option<&str>, worktrees: &[(&str, &str)], previous: Labels) -> Revisions {
    let mut out = Revisions {
        previous,
        ..Revisions::default()
    };
    if let Some(base) = base {
        out.primary.insert("repo".into(), base.into());
    }
    if !worktrees.is_empty() {
        out.worktrees.insert(
            "repo".into(),
            worktrees
                .iter()
                .map(|(rev, name)| ((*rev).to_owned(), (*name).to_owned()))
                .collect(),
        );
    }
    out
}

fn anchor(
    target_type: TargetType,
    path: &str,
    lines: Option<(i64, i64)>,
    text: &[&str],
    symbol: Option<&str>,
) -> LinkRow {
    LinkRow {
        kind: "triggered_by".into(),
        target_type,
        target: match (target_type, symbol) {
            (TargetType::Symbol, Some(key)) => format!("symbol:{key}"),
            _ => format!("repo@{}:{path}", &OLD[..12]),
        },
        repo: Some("repo".into()),
        rev: Some(OLD.into()),
        path: Some(path.into()),
        first_line: lines.map(|(a, _)| a),
        last_line: lines.map(|(_, b)| b),
        symbol_key: symbol.map(str::to_owned),
        anchor_digest: Some(anchor_digest(text)),
        anchor_excerpt: None,
        anchor_base: true,
        status: "fresh".into(),
        label: None,
    }
}

fn link(kind: &str, target_type: TargetType, target: &str, path: Option<&str>) -> LinkRow {
    LinkRow {
        kind: kind.into(),
        target_type,
        target: target.into(),
        repo: Some("repo".into()),
        rev: None,
        path: path.map(str::to_owned),
        first_line: None,
        last_line: None,
        symbol_key: None,
        anchor_digest: None,
        anchor_excerpt: None,
        anchor_base: true,
        status: "fresh".into(),
        label: None,
    }
}

fn note(category: &str, links: Vec<LinkRow>) -> Projection {
    Projection {
        id: 1,
        meta: NoteMeta {
            category: category.into(),
            state: "active".into(),
            seq: 1,
            ..NoteMeta::default()
        },
        links,
        title: "t".into(),
        body: "b\n".into(),
        repo: None,
        verified_at: None,
        external_id: None,
        updated_at: 0,
        parts: Vec::new(),
    }
}

/// Check one note with `reachable` answering for commits outside the graph.
fn check(
    index: &Index,
    revisions: &Revisions,
    projection: &Projection,
    reachable: Option<bool>,
) -> Result<Checked> {
    let answer = move |_: &str, _: &str| reachable;
    let sources = IndexSources {
        conn: &index.conn,
        reachable: &answer,
        merged: &answer,
        base_commits: &[],
        last_change: &|_, _| None,
    };
    stale::check_note(projection, revisions, &sources, &Limits::default(), NOW)
}

fn one(index: &Index, revisions: &Revisions, row: LinkRow) -> Result<(LinkRow, Option<String>)> {
    let checked = check(index, revisions, &note("gotcha", vec![row]), None)?;
    Ok((checked.after[0].clone(), checked.stale))
}

#[test]
fn same_text_advances_and_moved_text_is_repointed() -> Result<()> {
    let index = Index::new()?;
    let base = revisions(Some(NEW), &[], Labels::default());
    let code = anchor(TargetType::Code, "src/lib.rs", Some((4, 6)), &BETA, None);
    // 1. Same text at the anchored lines: fresh, revision advanced.
    index.file(NEW, "src/lib.rs", SOURCE)?;
    let (row, reason) = one(&index, &base, code.clone())?;
    assert_eq!(reason, None);
    assert_eq!(row.status, "fresh");
    assert_eq!(row.rev.as_deref(), Some(NEW));
    assert_eq!(row.target, format!("repo@{}:src/lib.rs:4-6", &NEW[..12]));
    // 2. Text moved (and re-indented): re-pointed, not stale.
    index.file(
        NEW,
        "src/lib.rs",
        &format!(
            "// header\n// more\n{}",
            SOURCE.replace("    two();", "\ttwo();  ")
        ),
    )?;
    let (row, reason) = one(&index, &base, code.clone())?;
    assert_eq!(reason, None);
    assert_eq!(row.status, "moved");
    assert_eq!((row.first_line, row.last_line), (Some(6), Some(8)));
    assert_eq!(row.target, format!("repo@{}:src/lib.rs:6-8", &NEW[..12]));
    // A moved anchor that stays put keeps its status without churn.
    let mut again = row.clone();
    again.rev = Some(OLD.into());
    let (row, _) = one(&index, &base, again)?;
    assert_eq!(row.status, "moved");
    // Whole-file anchors compare the full text.
    let file = anchor(
        TargetType::File,
        "src/lib.rs",
        None,
        &SOURCE.lines().collect::<Vec<_>>(),
        None,
    );
    let (_, reason) = one(&index, &base, file)?;
    assert_eq!(reason.as_deref(), Some(stale::LINES_CHANGED));
    Ok(())
}

#[test]
fn symbols_disambiguate_and_flag_changed_declarations() -> Result<()> {
    let index = Index::new()?;
    let base = revisions(Some(NEW), &[], Labels::default());
    // 3. A symbol whose body changed is stale: symbol-changed.
    index.file(NEW, "src/lib.rs", &SOURCE.replace("two()", "three()"))?;
    index.symbol("beta", NEW, "src/lib.rs", 4, 6)?;
    let symbol = anchor(
        TargetType::Symbol,
        "src/lib.rs",
        Some((4, 6)),
        &BETA,
        Some("beta"),
    );
    let (row, reason) = one(&index, &base, symbol.clone())?;
    assert_eq!(
        (row.status.as_str(), reason.as_deref()),
        ("stale", Some(stale::SYMBOL_CHANGED))
    );
    // A symbol moved unchanged to another file follows it.
    let moved = revisions(Some(TREE_NEW), &[], Labels::default());
    index.file(
        TREE_NEW,
        "src/beta.rs",
        "use x;\nfn beta() {\n    two();\n}\n",
    )?;
    index.symbol("beta", TREE_NEW, "src/beta.rs", 2, 4)?;
    let (row, reason) = one(&index, &moved, symbol)?;
    assert_eq!(reason, None);
    assert_eq!(row.status, "moved");
    assert_eq!(row.path.as_deref(), Some("src/beta.rs"));
    assert_eq!((row.first_line, row.last_line), (Some(2), Some(4)));
    // Duplicated text: the enclosing declaration picks the occurrence.
    let line = anchor(
        TargetType::Code,
        "src/lib.rs",
        Some((5, 5)),
        &["    two();"],
        Some("beta"),
    );
    let duplicated = "fn alpha() {\n    two();\n}\nfn beta() {\n    // note\n    two();\n}\n";
    let twice = revisions(Some(OLD), &[], Labels::default());
    index.file(OLD, "src/lib.rs", duplicated)?;
    index.symbol("beta", OLD, "src/lib.rs", 4, 7)?;
    let (row, reason) = one(&index, &twice, line.clone())?;
    assert_eq!(reason, None);
    assert_eq!((row.status.as_str(), row.first_line), ("moved", Some(6)));
    // Without a declaration duplicated text is ambiguous and stale.
    let mut bare = line;
    bare.symbol_key = None;
    let (row, reason) = one(&index, &twice, bare)?;
    assert_eq!(
        (row.status.as_str(), reason.as_deref()),
        ("stale", Some(stale::LINES_CHANGED))
    );
    Ok(())
}

#[test]
fn changed_removed_and_departed_anchors() -> Result<()> {
    let index = Index::new()?;
    let base = revisions(Some(NEW), &[], Labels::default());
    let code = anchor(TargetType::Code, "src/lib.rs", Some((4, 6)), &BETA, None);
    // 4. Changed lines: stale.
    index.file(NEW, "src/lib.rs", &SOURCE.replace("two()", "three()"))?;
    let (row, reason) = one(&index, &base, code.clone())?;
    assert_eq!(
        (row.status.as_str(), reason.as_deref()),
        ("stale", Some(stale::LINES_CHANGED))
    );
    assert_eq!(
        row.rev.as_deref(),
        Some(OLD),
        "a stale anchor keeps its revision"
    );
    // A later revision restoring the text clears it.
    let restored = revisions(Some(TREE_NEW), &[], Labels::default());
    index.file(TREE_NEW, "src/lib.rs", SOURCE)?;
    let mut flagged = row;
    flagged.status = "stale".into();
    let (row, reason) = one(&index, &restored, flagged)?;
    assert_eq!((row.status.as_str(), reason), ("fresh", None));
    // 5. Path removed from the new base: gone.
    let empty = revisions(
        Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"),
        &[],
        Labels::default(),
    );
    let (row, reason) = one(&index, &empty, code.clone())?;
    assert_eq!(
        (row.status.as_str(), reason.as_deref()),
        ("gone", Some(stale::PATH_REMOVED))
    );
    // A member that left the workspace.
    let none = revisions(None, &[], Labels::default());
    let (_, reason) = one(&index, &none, code)?;
    assert_eq!(reason.as_deref(), Some(stale::REPO_REMOVED));
    Ok(())
}

#[test]
fn worktree_anchors_follow_promote_and_go() -> Result<()> {
    let index = Index::new()?;
    index.publish(OLD, json!({ TREE_OLD: "feature" }))?;
    let previous = || index.labels();
    let mut code = anchor(TargetType::Code, "src/new.rs", Some((1, 3)), &BETA, None);
    code.rev = Some(TREE_OLD.into());
    code.anchor_base = false;
    // 6a. The worktree moved to a new HEAD under the same checkout name.
    index.file(NEW, "src/lib.rs", SOURCE)?;
    index.file(
        TREE_NEW,
        "src/new.rs",
        "// added\nfn beta() {\n    two();\n}\n",
    )?;
    let follow = revisions(Some(NEW), &[(TREE_NEW, "feature")], previous()?);
    let (row, reason) = one(&index, &follow, code.clone())?;
    assert_eq!(reason, None);
    assert_eq!(row.rev.as_deref(), Some(TREE_NEW));
    assert!(!row.anchor_base);
    assert_eq!((row.status.as_str(), row.first_line), ("moved", Some(2)));
    // 6b. The text reached the base: the anchor is promoted.
    index.file(NEW, "src/new.rs", "fn beta() {\n    two();\n}\n")?;
    let (row, reason) = one(&index, &follow, code.clone())?;
    assert_eq!(reason, None);
    assert!(row.anchor_base);
    assert_eq!(row.rev.as_deref(), Some(NEW));
    // 6c. The branch was merged into another active branch and left the index: the anchor
    // follows its text into that branch's overlay.
    index.conn.execute(
        "DELETE FROM source_files WHERE rev=? AND path='src/new.rs'",
        [NEW],
    )?;
    let integration = "ffffffffffffffffffffffffffffffffffffffff";
    index.file(integration, "src/new.rs", "fn beta() {\n    two();\n}\n")?;
    let merged = revisions(Some(NEW), &[(integration, "integration")], previous()?);
    let (row, reason) = one(&index, &merged, code.clone())?;
    assert_eq!(reason, None);
    assert!(!row.anchor_base);
    assert_eq!(row.rev.as_deref(), Some(integration));
    // 6d. The branch left the index and the text is neither in the base nor in a branch.
    let gone = revisions(Some(NEW), &[], previous()?);
    let (row, reason) = one(&index, &gone, code)?;
    assert_eq!(
        (row.status.as_str(), reason.as_deref()),
        ("gone", Some(stale::BRANCH_GONE))
    );
    Ok(())
}

#[test]
fn commits_globs_howtos_and_todos() -> Result<()> {
    let index = Index::new()?;
    let base = revisions(Some(NEW), &[], Labels::default());
    index.file(NEW, "src/lib.rs", SOURCE)?;
    // 7. Commits: indexed or reachable stay fresh; unreachable ones are gone.
    let commit = link("fixed_by", TargetType::Commit, &format!("repo@{OLD}"), None);
    let projection = note("gotcha", vec![commit.clone()]);
    let checked = check(&index, &base, &projection, Some(false))?;
    assert_eq!(checked.after[0].status, "gone");
    assert_eq!(checked.stale.as_deref(), Some(stale::COMMIT_UNREACHABLE));
    assert_eq!(check(&index, &base, &projection, None)?.stale, None);
    index.conn.execute(
        "INSERT INTO nodes(ref,kind,repo,title) VALUES(?,'commit','repo','c')",
        [format!("repo@{OLD}")],
    )?;
    let checked = check(&index, &base, &projection, Some(false))?;
    assert_eq!(
        (checked.after[0].status.as_str(), checked.stale),
        ("fresh", None)
    );
    // 8. Path globs matching nothing: scope-empty.
    let empty = link(
        "applies_to",
        TargetType::PathGlob,
        "repo:src/**/*.sql",
        Some("src/**/*.sql"),
    );
    let full = link(
        "applies_to",
        TargetType::PathGlob,
        "repo:src/*.rs",
        Some("src/*.rs"),
    );
    let checked = check(&index, &base, &note("convention", vec![full, empty]), None)?;
    assert_eq!(checked.after[0].status, "fresh");
    assert_eq!(checked.stale.as_deref(), Some(stale::SCOPE_EMPTY));
    // 9. An old howto verification is a soft flag, hidden from search labels.
    let mut howto = note("howto", Vec::new());
    howto.verified_at = Some("2025-01-02".into());
    let checked = check(&index, &base, &howto, None)?;
    assert_eq!(checked.stale.as_deref(), Some(stale::UNVERIFIED_AGE));
    assert_eq!(stale::visible(checked.stale.as_deref()), None);
    howto.verified_at = Some(super::date(NOW - 86_400_000));
    assert_eq!(check(&index, &base, &howto, None)?.stale, None);
    // 10. A todo whose touched code changed may be done.
    index.file(NEW, "src/lib.rs", &SOURCE.replace("two()", "three()"))?;
    let mut touches = anchor(TargetType::Code, "src/lib.rs", Some((4, 6)), &BETA, None);
    touches.kind = "touches".into();
    let checked = check(&index, &base, &note("todo", vec![touches]), None)?;
    assert_eq!(checked.stale.as_deref(), Some(stale::MAYBE_DONE));
    Ok(())
}

struct Store {
    _dir: tempfile::TempDir,
    notes: Connection,
    limits: Limits,
}

impl Store {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let notes = super::open_writable(&dir.path().join("notes.sqlite"))?;
        Ok(Self {
            _dir: dir,
            notes,
            limits: Limits::default(),
        })
    }

    fn add(&mut self, index: &Index, draft: &Draft) -> Result<i64> {
        let ctx = Context {
            redactor: &index.redactor,
            index: Some(&index.conn),
            limits: &self.limits,
            now: NOW,
            workspace: "ws",
            batch: None,
        };
        let tx = write::begin(&mut self.notes)?;
        let outcome = write::add(&tx, &ctx, &Author::cli(0), draft)?;
        tx.commit()?;
        Ok(outcome.id)
    }

    fn update(&mut self, index: &Index, id: i64, change: &Change, now: i64) -> Result<String> {
        let limits = self.limits.clone();
        let ctx = Context {
            redactor: &index.redactor,
            index: Some(&index.conn),
            limits: &limits,
            now,
            workspace: "ws",
            batch: None,
        };
        let tx = write::begin(&mut self.notes)?;
        let outcome = write::update(&tx, &ctx, &Author::cli(0), id, change)?;
        tx.commit()?;
        Ok(outcome.batch)
    }

    fn snapshot(&self, id: i64) -> Result<write::Snapshot> {
        write::snapshot(&self.notes, id)?.ok_or_else(|| anyhow::anyhow!("note-{id} missing"))
    }

    /// One refresh: check the live note against the index and write the result back.
    fn refresh(&mut self, index: &Index, id: i64, base: &str, now: i64) -> Result<stale::Summary> {
        let snap = self.snapshot(id)?;
        let mut projection = render(&snap, 1);
        let revisions = revisions(Some(base), &[], index.labels()?);
        let none = |_: &str, _: &str| None;
        let sources = IndexSources {
            conn: &index.conn,
            reachable: &none,
            merged: &none,
            base_commits: &[],
            last_change: &|_, _| None,
        };
        let checked = stale::check(
            std::slice::from_ref(&projection),
            &revisions,
            &sources,
            &self.limits,
            now,
        )?;
        stale::apply_to(&mut projection, &checked[0]);
        index.publish(base, json!({}))?;
        // The build records its projection before the write-back.
        self.notes
            .execute("UPDATE notes SET projected_seq=seq WHERE id=?", [id])?;
        stale::write_back(&mut self.notes, &checked, &[projection], now)
    }

    fn journal(&self, id: i64) -> Result<Vec<(i64, String)>> {
        Ok(self
            .notes
            .prepare("SELECT id,op FROM note_journal WHERE note_id=? ORDER BY id")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[test]
fn write_back_journals_flags_and_reanchor_via_update_clears_them() -> Result<()> {
    let index = Index::new()?;
    index.publish(OLD, json!({}))?;
    index.file(OLD, "src/lib.rs", SOURCE)?;
    index.symbol("beta", OLD, "src/lib.rs", 4, 6)?;
    let mut store = Store::new()?;
    let mut draft = Draft {
        category: "gotcha".into(),
        title: "Beta calls two".into(),
        body: "beta must call two exactly once.".into(),
        ..Draft::default()
    };
    draft.links = vec![LinkInput {
        kind: "triggered_by".into(),
        target: format!("repo@{OLD}:src/lib.rs:4-6"),
    }];
    let id = store.add(&index, &draft)?;
    let added = store.snapshot(id)?;
    assert_eq!(added.links[0].symbol_key.as_deref(), Some("beta"));
    // An author edit, to undo later across refreshes.
    let edit = store.update(
        &index,
        id,
        &Change {
            title: Some("Beta calls two once".into()),
            ..Change::default()
        },
        NOW,
    )?;

    // The base moves with unchanged text: the revision advances silently.
    index.file(NEW, "src/lib.rs", SOURCE)?;
    let summary = store.refresh(&index, id, NEW, NOW)?;
    assert_eq!(summary.advanced, 1);
    assert_eq!(summary.journaled(), 0);
    assert_eq!(store.snapshot(id)?.links[0].rev.as_deref(), Some(NEW));
    assert_eq!(store.journal(id)?.len(), 2);

    // Text moved: re-anchored and journaled, still projected (the chunk text is unchanged).
    let third = "cccccccccccccccccccccccccccccccccccccccc";
    index.file(third, "src/lib.rs", &format!("// moved\n{SOURCE}"))?;
    let summary = store.refresh(&index, id, third, NOW)?;
    assert_eq!(summary.reanchored, 1);
    let snap = store.snapshot(id)?;
    assert_eq!(snap.links[0].first_line, Some(5));
    assert_eq!(snap.stale_reason, None);
    let (projected, seq): (i64, i64) = store.notes.query_row(
        "SELECT projected_seq,seq FROM notes WHERE id=?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(
        projected, seq,
        "a re-anchor that the build staged stays projected"
    );

    // The function body changed: the note is flagged in one refresh.
    let fourth = "dddddddddddddddddddddddddddddddddddddddd";
    index.file(
        fourth,
        "src/lib.rs",
        &format!("// moved\n{}", SOURCE.replace("two()", "two(1)")),
    )?;
    index.symbol("beta", fourth, "src/lib.rs", 5, 7)?;
    let summary = store.refresh(&index, id, fourth, NOW + 1000)?;
    assert_eq!(summary.flagged, 1);
    let snap = store.snapshot(id)?;
    assert_eq!(snap.stale_reason.as_deref(), Some(stale::SYMBOL_CHANGED));
    assert_eq!(snap.stale_since, Some(NOW + 1000));
    assert_eq!(snap.links[0].status, "stale");
    assert_eq!(snap.updated_at, NOW, "staleness is not an author change");
    let batch: (String, String) = store.notes.query_row(
        "SELECT b.kind,b.actor_kind FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
         WHERE j.note_id=? AND j.op='stale'",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(batch, ("refresh".into(), "refresh".into()));
    let listed = super::read::list(
        &store.notes,
        &super::read::ListQuery {
            state: Some("stale".into()),
            ..Default::default()
        },
        None,
        "ws",
    )?;
    assert_eq!(listed.total, 1);
    assert_eq!(listed.items[0].stale.as_deref(), Some("symbol-changed"));
    let shown = super::read::show(&store.notes, id, None)?;
    assert!(shown.contains("STALE symbol-changed since"), "{shown}");
    assert_eq!(
        render(&snap, 1).meta.stale.as_deref(),
        Some(stale::SYMBOL_CHANGED)
    );
    // A second refresh over the same snapshot changes nothing.
    let summary = store.refresh(&index, id, fourth, NOW + 2000)?;
    assert_eq!(summary, stale::Summary::default());
    assert_eq!(store.snapshot(id)?.stale_since, Some(NOW + 1000));

    // Undo of the early title edit still applies: refresh-maintained fields do not conflict.
    let report = {
        let tx = write::begin(&mut store.notes)?;
        let report = write::undo(&tx, &Author::cli(0), &UndoTarget::Batch(edit), NOW + 2500)?;
        tx.commit()?;
        report
    };
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_eq!(store.snapshot(id)?.title, "Beta calls two");
    // The restored anchors are checked again by the next refresh.
    assert_eq!(store.refresh(&index, id, fourth, NOW + 2600)?.flagged, 1);

    // The author re-anchors through update: the broken link is replaced and the flag clears.
    store.update(
        &index,
        id,
        &Change {
            add_links: vec![LinkInput {
                kind: "triggered_by".into(),
                target: "repo@origin/main:src/lib.rs:5-7".into(),
            }],
            ..Change::default()
        },
        NOW + 3000,
    )?;
    let snap = store.snapshot(id)?;
    assert_eq!(snap.links.len(), 1, "{:?}", snap.links);
    assert_eq!(snap.links[0].status, "fresh");
    assert_eq!(snap.links[0].rev.as_deref(), Some(fourth));
    assert_eq!((snap.stale_reason, snap.stale_since), (None, None));
    assert_eq!(
        store.refresh(&index, id, fourth, NOW + 4000)?.journaled(),
        0
    );
    let ops: Vec<String> = store.journal(id)?.into_iter().map(|(_, op)| op).collect();
    assert_eq!(
        ops,
        [
            "add", "update", "reanchor", "stale", "undo", "stale", "update"
        ]
    );
    Ok(())
}

#[test]
fn write_back_skips_notes_edited_after_the_check() -> Result<()> {
    let index = Index::new()?;
    index.publish(OLD, json!({}))?;
    index.file(OLD, "src/lib.rs", SOURCE)?;
    let mut store = Store::new()?;
    let mut draft = Draft {
        category: "fact".into(),
        title: "Alpha calls one".into(),
        body: "alpha calls one.".into(),
        ..Draft::default()
    };
    draft.links = vec![LinkInput {
        kind: "about".into(),
        target: format!("repo@{OLD}:src/lib.rs:1-3"),
    }];
    let id = store.add(&index, &draft)?;
    index.file(NEW, "src/lib.rs", "fn gamma() {}\n")?;
    let snap = store.snapshot(id)?;
    let projection = render(&snap, 1);
    let none = |_: &str, _: &str| None;
    let checked = stale::check(
        std::slice::from_ref(&projection),
        &revisions(Some(NEW), &[], Labels::default()),
        &IndexSources {
            conn: &index.conn,
            reachable: &none,
            merged: &none,
            base_commits: &[],
            last_change: &|_, _| None,
        },
        &Limits::default(),
        NOW,
    )?;
    assert_eq!(checked[0].stale.as_deref(), Some(stale::LINES_CHANGED));
    // The author replaces the links meanwhile.
    store.update(
        &index,
        id,
        &Change {
            links: Some(Vec::new()),
            ..Change::default()
        },
        NOW,
    )?;
    let summary = stale::write_back(&mut store.notes, &checked, &[projection], NOW)?;
    assert_eq!(summary.skipped, 1);
    let snap = store.snapshot(id)?;
    assert_eq!((snap.state(), snap.stale_reason), (State::Active, None));
    Ok(())
}

/// A decision links to its ADR file (`decided_in`) and a span of a report (`see`); both are
/// anchored like code and flagged when the file changes.
#[test]
fn decision_file_links_are_anchored_and_go_stale() -> Result<()> {
    let index = Index::new()?;
    index.publish(OLD, json!({}))?;
    index.file(
        OLD,
        "docs/adr/0001-format.md",
        "# ADR 1\nUse CSV.\nBecause tools read it.\n",
    )?;
    index.file(
        OLD,
        "reports/review.md",
        "Intro\nFinding: CSV wins.\nOutro\n",
    )?;
    let mut store = Store::new()?;
    let mut draft = Draft {
        category: "decision".into(),
        title: "Export as CSV".into(),
        body: "The export format is CSV.".into(),
        ..Draft::default()
    };
    draft.links = vec![
        LinkInput {
            kind: "decided_in".into(),
            target: format!("repo@{OLD}:docs/adr/0001-format.md"),
        },
        LinkInput {
            kind: "see".into(),
            target: format!("repo@{OLD}:reports/review.md:2-2"),
        },
    ];
    let id = store.add(&index, &draft)?;
    let snap = store.snapshot(id)?;
    let kinds: Vec<_> = snap
        .links
        .iter()
        .map(|link| (link.kind.as_str(), link.target_type, link.status.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("decided_in", TargetType::File, "fresh"),
            ("see", TargetType::Code, "fresh")
        ]
    );
    assert!(snap.links.iter().all(|link| link.anchor_digest.is_some()));

    // The ADR changes: the decision is flagged by the next refresh.
    index.file(
        NEW,
        "docs/adr/0001-format.md",
        "# ADR 1\nUse Parquet.\nBecause tools read it.\n",
    )?;
    index.file(
        NEW,
        "reports/review.md",
        "Intro\nFinding: CSV wins.\nOutro\n",
    )?;
    let summary = store.refresh(&index, id, NEW, NOW + 1000)?;
    assert_eq!(summary.flagged, 1, "{summary:?}");
    let snap = store.snapshot(id)?;
    assert!(snap.stale_reason.is_some());
    assert_eq!(snap.links[0].status, "stale");
    assert_eq!(snap.links[1].status, "fresh");
    Ok(())
}

/// A document's `mem:` code link is anchored and checked like a note link: it goes stale
/// when the code changes, an edit elsewhere in the body keeps it as written (stale), and
/// rewriting the link to the current ref clears the flag.
#[test]
fn document_code_mentions_go_stale() -> Result<()> {
    let index = Index::new()?;
    index.publish(OLD, json!({}))?;
    index.file(OLD, "src/lib.rs", SOURCE)?;
    let mut store = Store::new()?;
    let link = format!("repo@{OLD}:src/lib.rs:4-6");
    let draft = Draft {
        category: "document".into(),
        title: "Beta analysis".into(),
        body: format!("# Beta\n\n[beta](mem:{link}) calls two.\n\n# Notes\n\nNone yet.\n"),
        fields: json!({"doc_kind": "analysis", "summary": "Why beta calls two."})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        ..Draft::default()
    };
    let id = store.add(&index, &draft)?;
    let added = store.snapshot(id)?;
    assert_eq!(added.links.len(), 1);
    assert_eq!(
        (added.links[0].kind.as_str(), added.links[0].target_type),
        ("mentions", TargetType::Code)
    );
    assert!(added.links[0].anchor_digest.is_some());

    index.file(NEW, "src/lib.rs", "fn alpha() {}\nfn gamma() {}\n")?;
    let summary = store.refresh(&index, id, NEW, NOW + 1)?;
    assert_eq!(summary.flagged, 1);
    let stale = store.snapshot(id)?;
    assert_eq!(stale.stale_reason.as_deref(), Some(stale::LINES_CHANGED));
    assert_eq!(stale.links[0].status, "stale");
    let shown = super::read::show(&store.notes, id, None)?;
    assert!(shown.contains("STALE lines-changed"), "{shown}");
    assert!(
        shown.contains(&format!("not fresh: mem:{link} (stale)")),
        "{shown}"
    );

    // An edit of another section keeps the stale link as written.
    store.update(
        &index,
        id,
        &Change {
            section: Some("notes".into()),
            body: Some("Checked once.".into()),
            ..Change::default()
        },
        NOW + 2,
    )?;
    let kept = store.snapshot(id)?;
    assert_eq!(kept.links[0].status, "stale");
    assert!(kept.stale_reason.is_some());

    // Pointing the link at current code clears the flag.
    index.file(NEW, "src/lib.rs", SOURCE)?;
    store.update(
        &index,
        id,
        &Change {
            section: Some("beta".into()),
            body: Some(format!("[beta](mem:repo@{NEW}:src/lib.rs:4-6) calls two.")),
            ..Change::default()
        },
        NOW + 3,
    )?;
    let fixed = store.snapshot(id)?;
    assert_eq!(fixed.links[0].status, "fresh");
    assert_eq!(fixed.stale_reason, None);
    Ok(())
}

/// A task note with a status and tracker id, as the refresh sees it.
fn task(status: &str, external_id: Option<&str>, links: Vec<LinkRow>) -> Projection {
    let mut note = note("task", links);
    note.id = 12;
    note.meta.status = Some(status.into());
    note.external_id = external_id.map(str::to_owned);
    note.updated_at = NOW;
    note
}

fn base_commit(rev: &str, time: i64, message: &str) -> BaseCommit {
    BaseCommit {
        repo: "repo".into(),
        rev: rev.into(),
        time,
        message: message.into(),
    }
}

/// The evidence for one task against a fixed set of base commits; `done` answers whether
/// its `done_by` commit is in the base.
fn evidence(
    index: &Index,
    note: &Projection,
    commits: &[BaseCommit],
    done: bool,
) -> Result<Option<String>> {
    let known = |_: &str, _: &str| Some(true);
    let merged = move |_: &str, _: &str| Some(done);
    let sources = IndexSources {
        conn: &index.conn,
        reachable: &known,
        merged: &merged,
        base_commits: commits,
        // Touched code last changed just after the task's update.
        last_change: &|_, _| Some(NOW + 1),
    };
    let base = revisions(Some(NEW), &[], Labels::default());
    Ok(stale::check_note(note, &base, &sources, &Limits::default(), NOW)?.stale)
}

/// The strongest evidence wins: a merged `done_by` commit, then a commit naming the task,
/// then changed touched code.
#[test]
fn open_tasks_with_merged_work_are_possibly_done() -> Result<()> {
    let index = Index::new()?;
    index.file(NEW, "src/lib.rs", &SOURCE.replace("two()", "three()"))?;
    let mut touches = anchor(TargetType::Code, "src/lib.rs", Some((4, 6)), &BETA, None);
    touches.kind = "touches".into();
    let done_by = link("done_by", TargetType::Commit, &format!("repo@{OLD}"), None);
    let commits = [
        base_commit(OLD, NOW + 1, "fix(AB-12): handle the retry"),
        base_commit(NEW, NOW + 2, "Refs note-12, part two"),
    ];
    for status in ["open", "in_progress", "blocked"] {
        let note = task(
            status,
            Some("AB-12"),
            vec![touches.clone(), done_by.clone()],
        );
        assert_eq!(
            evidence(&index, &note, &commits, true)?,
            Some(format!("possibly-done: done_by repo@{OLD} is in the base"))
        );
        // Without the merged commit the newest mention counts.
        let reason = evidence(&index, &note, &commits, false)?.unwrap_or_default();
        assert!(
            reason.starts_with(&format!("possibly-done: merged commit repo@{}", &NEW[..12]))
                && reason.ends_with("mentions note-12, a hint only"),
            "{reason}"
        );
        // Without any commit the changed code is the weakest hint.
        let reason = evidence(&index, &note, &[], false)?.unwrap_or_default();
        assert!(
            reason.starts_with("possibly-done: touched code changed") && stale::hint(&reason),
            "{reason}"
        );
    }
    // Closed and backlog tasks are not judged, and their status is never changed.
    for status in ["done", "cancelled", "backlog"] {
        let note = task(status, Some("AB-12"), Vec::new());
        assert_eq!(evidence(&index, &note, &commits, true)?, None);
    }
    Ok(())
}

/// Longer numbers and names, common words, bare numbers and commits older than the task's
/// last update are no evidence.
#[test]
fn task_mentions_do_not_match_by_accident() -> Result<()> {
    let index = Index::new()?;
    let message = "note-120 keynote-12 note-12x AB-120 XAB-12 AB-12.3 AB-12-followup fix 123";
    let note = task("open", Some("AB-12"), Vec::new());
    let commits = [base_commit(OLD, NOW + 1, message)];
    assert_eq!(evidence(&index, &note, &commits, false)?, None);
    for external_id in ["fix", "123", "v2", "auth-rework"] {
        let note = task("open", Some(external_id), Vec::new());
        assert_eq!(stale::task_names(&note), ["note-12"], "{external_id}");
    }
    // A commit the last update already knew about dismisses nothing new.
    let older = [base_commit(OLD, NOW, "Close AB-12 (note-12)")];
    assert_eq!(evidence(&index, &note, &older, false)?, None);
    for text in [
        "(AB-12)",
        "closes ab-12.",
        "note-12: done",
        "x/AB-12 merged",
    ] {
        let commits = [base_commit(OLD, NOW + 1, text)];
        assert!(
            evidence(&index, &note, &commits, false)?.is_some(),
            "{text}"
        );
    }
    Ok(())
}

/// The hint is listable without being staleness, and an update of the task dismisses it.
#[test]
fn possibly_done_tasks_are_listed_until_closed() -> Result<()> {
    let index = Index::new()?;
    index.publish(OLD, json!({}))?;
    let mut store = Store::new()?;
    let id = store.add(
        &index,
        &Draft {
            category: "task".into(),
            title: "Handle the retry".into(),
            body: "Retry once.".into(),
            external_id: Some("AB-12".into()),
            ..Draft::default()
        },
    )?;
    let commits = [base_commit(OLD, NOW + 1, "fix: AB-12")];
    let none = |_: &str, _: &str| None;
    let checked = stale::check(
        &[render(&store.snapshot(id)?, 1)],
        &revisions(Some(OLD), &[], Labels::default()),
        &IndexSources {
            conn: &index.conn,
            reachable: &none,
            merged: &none,
            base_commits: &commits,
            last_change: &|_, _| None,
        },
        &Limits::default(),
        NOW,
    )?;
    // A refresh that judged the task before an edit does not write the hint over it.
    store.update(
        &index,
        id,
        &Change {
            add_labels: vec!["upload".into()],
            ..Change::default()
        },
        NOW + 1,
    )?;
    let summary = stale::write_back(&mut store.notes, &checked, &[], NOW)?;
    assert_eq!((summary.skipped, summary.hinted), (1, 0));
    let checked = stale::check(
        &[render(&store.snapshot(id)?, 1)],
        &revisions(Some(OLD), &[], Labels::default()),
        &IndexSources {
            conn: &index.conn,
            reachable: &none,
            merged: &none,
            base_commits: &[base_commit(OLD, NOW + 2, "fix: AB-12")],
            last_change: &|_, _| None,
        },
        &Limits::default(),
        NOW + 2,
    )?;
    assert_eq!(
        stale::write_back(&mut store.notes, &checked, &[], NOW + 2)?.hinted,
        1
    );
    let listed = |store: &Store| {
        super::read::list(
            &store.notes,
            &super::read::ListQuery {
                category: Some("task".into()),
                state: Some("possibly_done".into()),
                ..Default::default()
            },
            None,
            "ws",
        )
    };
    let page = listed(&store)?;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].status.as_deref(), Some("open"));
    let shown = super::read::show(&store.notes, id, None)?;
    assert_eq!(page.items[0].stale, None);
    assert!(page.items[0].possibly_done.is_some());
    assert!(
        shown.contains("Nothing changes it automatically") && !shown.contains("STALE"),
        "{shown}"
    );
    // Not staleness: no date, no search label, no count and not in the stale list.
    let snap = store.snapshot(id)?;
    assert_eq!(snap.stale_since, None);
    assert_eq!(render(&snap, 1).meta.stale, None);
    assert_eq!(super::read::status(&store.notes)?.1["stale"], 0);
    let stale_only = super::read::ListQuery {
        state: Some("stale".into()),
        ..Default::default()
    };
    assert_eq!(
        super::read::list(&store.notes, &stale_only, None, "ws")?.total,
        0
    );

    // Updating the task dismisses the mention, and the same commit does not raise it again.
    store.update(
        &index,
        id,
        &Change {
            append: Some("Only step one is merged.".into()),
            ..Change::default()
        },
        NOW + 3,
    )?;
    assert_eq!(listed(&store)?.total, 0);
    let commits = [base_commit(OLD, NOW + 2, "fix: AB-12")];
    let checked = stale::check(
        &[render(&store.snapshot(id)?, 1)],
        &revisions(Some(OLD), &[], Labels::default()),
        &IndexSources {
            conn: &index.conn,
            reachable: &none,
            merged: &none,
            base_commits: &commits,
            last_change: &|_, _| None,
        },
        &Limits::default(),
        NOW + 4,
    )?;
    assert_eq!(checked[0].stale, None);
    store.update(
        &index,
        id,
        &Change {
            fields: json!({"status": "done"}).as_object().cloned(),
            ..Change::default()
        },
        NOW + 5,
    )?;
    assert_eq!(listed(&store)?.total, 0);
    Ok(())
}

/// Add an accepted decision at `now` that affects `targets`.
fn decide(
    store: &mut Store,
    index: &Index,
    title: &str,
    decided_at: Option<&str>,
    targets: &[&str],
    now: i64,
) -> Result<i64> {
    let ctx = Context {
        redactor: &index.redactor,
        index: Some(&index.conn),
        limits: &store.limits,
        now,
        workspace: "ws",
        batch: None,
    };
    let mut draft = Draft {
        category: "decision".into(),
        title: title.into(),
        body: format!("{title}."),
        links: targets
            .iter()
            .map(|target| LinkInput {
                kind: "affects".into(),
                target: (*target).to_owned(),
            })
            .collect(),
        ..Draft::default()
    };
    if let Some(day) = decided_at {
        draft.fields.insert("decided_at".into(), day.into());
    }
    let tx = write::begin(&mut store.notes)?;
    let outcome = write::add(&tx, &ctx, &Author::cli(0), &draft)?;
    tx.commit()?;
    Ok(outcome.id)
}

/// Only a decision made after the note was last changed warns; editing the note ends it.
#[test]
fn newer_decisions_outdate_notes_by_date() -> Result<()> {
    const DAY: i64 = 86_400_000;
    let index = Index::new()?;
    index.publish(OLD, json!({}))?;
    let mut store = Store::new()?;
    let earlier = decide(&mut store, &index, "Stand is stopped", None, &[], NOW - DAY)?;
    let guide = store.add(
        &index,
        &Draft {
            category: "fact".into(),
            title: "The test stand works".into(),
            body: "Run tests on the stand.".into(),
            ..Draft::default()
        },
    )?;
    let link = format!("note-{guide}");
    let shown = |store: &Store| stale::outdated_by(&store.notes, Shown::Note(guide));
    assert_eq!(shown(&store)?, None);
    // Recorded before the note was written: not newer.
    store.update(
        &index,
        earlier,
        &Change {
            add_links: vec![LinkInput {
                kind: "affects".into(),
                target: link.clone(),
            }],
            ..Change::default()
        },
        NOW + 1,
    )?;
    assert_eq!(shown(&store)?, None);
    // Recorded later but decided before the note was written: not newer either.
    decide(
        &mut store,
        &index,
        "Old ruling",
        Some("2000-01-01"),
        &[&link],
        NOW + 2,
    )?;
    assert_eq!(shown(&store)?, None);
    let newer = decide(
        &mut store,
        &index,
        "Stop the stand",
        None,
        &[&link],
        NOW + 3,
    )?;
    assert_eq!(
        shown(&store)?,
        Some(Outdating {
            decision: newer,
            date: super::date(NOW + 3)
        })
    );
    store.update(
        &index,
        guide,
        &Change {
            body: Some("The stand is stopped.".into()),
            ..Change::default()
        },
        NOW + 4,
    )?;
    assert_eq!(shown(&store)?, None);
    Ok(())
}

/// A file or glob link warns for the linked lines while their text is unchanged.
#[test]
fn newer_decisions_outdate_linked_files_until_edited() -> Result<()> {
    let index = Index::new()?;
    index.publish(OLD, json!({}))?;
    index.file(OLD, "docs/stand.md", "# Stand\nIt works.\n")?;
    let mut store = Store::new()?;
    let target = format!("repo@{OLD}:docs/stand.md:1-2");
    let id = decide(&mut store, &index, "Stop the stand", None, &[&target], NOW)?;
    let file = |store: &Store, path: &str, lines: Option<Lines>| {
        stale::outdated_by(
            &store.notes,
            Shown::File {
                repo: "repo",
                path,
                lines,
            },
        )
    };
    let found = file(&store, "docs/stand.md", None)?;
    assert_eq!(found.map(|found| found.decision), Some(id));
    assert_eq!(file(&store, "docs/other.md", None)?, None);
    let apart = Lines {
        first: 40,
        last: 50,
    };
    assert_eq!(file(&store, "docs/stand.md", Some(apart))?, None);
    index.file(NEW, "docs/stand.md", "# Stand\nIt is stopped.\n")?;
    store.refresh(&index, id, NEW, NOW + 1)?;
    assert_eq!(file(&store, "docs/stand.md", None)?, None);

    let glob = decide(
        &mut store,
        &index,
        "Guides moved",
        None,
        &["repo:docs/*.md"],
        NOW,
    )?;
    let found = file(&store, "docs/other.md", None)?;
    assert_eq!(found.map(|found| found.decision), Some(glob));
    assert_eq!(file(&store, "src/lib.rs", None)?, None);
    Ok(())
}

/// Changing a document that a decision affects, as the warning asks, marks only that link.
/// The same change behind `about`, or of affected code, still flags the note.
#[test]
fn an_updated_affected_document_does_not_flag_the_decision() -> Result<()> {
    let index = Index::new()?;
    index.publish(OLD, json!({}))?;
    index.file(OLD, "docs/stand.md", "# Stand\nIt works.\n")?;
    index.file(OLD, "src/lib.rs", SOURCE)?;
    let mut store = Store::new()?;
    let document = format!("repo@{OLD}:docs/stand.md:1-2");
    let code = format!("repo@{OLD}:src/lib.rs:4-6");
    let on_document = decide(
        &mut store,
        &index,
        "Stop the stand",
        None,
        &[&document],
        NOW,
    )?;
    let on_code = decide(&mut store, &index, "Keep two calls", None, &[&code], NOW)?;
    index.file(NEW, "docs/stand.md", "# Stand\nIt is stopped.\n")?;
    index.file(NEW, "src/lib.rs", &SOURCE.replace("two()", "three()"))?;
    store.refresh(&index, on_document, NEW, NOW + 1)?;
    let snap = store.snapshot(on_document)?;
    assert_eq!((snap.stale_reason.clone(), snap.stale_since), (None, None));
    assert_eq!(snap.links[0].status, "stale");
    // An edit of the decision does not flag it either.
    store.update(
        &index,
        on_document,
        &Change {
            add_labels: vec!["stand".into()],
            ..Change::default()
        },
        NOW + 2,
    )?;
    assert_eq!(store.snapshot(on_document)?.stale_reason, None);
    store.refresh(&index, on_code, NEW, NOW + 1)?;
    assert_eq!(
        store.snapshot(on_code)?.stale_reason.as_deref(),
        Some(stale::LINES_CHANGED)
    );
    Ok(())
}

/// A task's changed `touches` anchor is its work, not staleness: without a base commit
/// newer than the last update there is no hint either. A backlog task is still flagged.
#[test]
fn changed_touched_code_is_no_task_staleness() -> Result<()> {
    let index = Index::new()?;
    index.file(NEW, "src/lib.rs", &SOURCE.replace("two()", "three()"))?;
    let mut touches = anchor(TargetType::Code, "src/lib.rs", Some((4, 6)), &BETA, None);
    touches.kind = "touches".into();
    let base = revisions(Some(NEW), &[], Labels::default());
    for status in ["open", "in_progress", "done"] {
        let note = task(status, None, vec![touches.clone()]);
        let checked = check(&index, &base, &note, None)?;
        assert_eq!(checked.stale, None, "{status}");
        assert_eq!(checked.after[0].status, "stale");
    }
    let checked = check(&index, &base, &task("backlog", None, vec![touches]), None)?;
    assert_eq!(checked.stale.as_deref(), Some(stale::LINES_CHANGED));
    Ok(())
}
