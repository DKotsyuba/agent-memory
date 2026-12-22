//! Document tests: Markdown parsing, size limits, `mem:` link validation, section anchors,
//! backlinks, section edits, search chunks, the Hub reads and the v3 → v4 store upgrade.

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::{
    Author, Limits, NoteError, TargetType,
    document::{self, headings, links, slug},
    project::fast_path,
    read::show,
    write::{self, Change, Context, Draft, LinkInput},
};
use crate::redact::Redactor;

const NOW: i64 = 1_796_000_000_000;

struct Fixture {
    _dir: tempfile::TempDir,
    notes: Connection,
    index: Connection,
    redactor: Redactor,
    limits: Limits,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let notes = super::open_writable(&dir.path().join("notes.sqlite"))?;
        let index = crate::store::writable(&dir.path().join("index.sqlite"))?;
        Ok(Self {
            _dir: dir,
            notes,
            index,
            redactor: Redactor::with_key(None)?,
            limits: Limits::default(),
        })
    }

    fn forget(&mut self, id: i64) -> Result<()> {
        let ctx = Context {
            redactor: &self.redactor,
            index: Some(&self.index),
            limits: &self.limits,
            now: NOW + 2,
            workspace: "ws",
            batch: None,
        };
        let tx = write::begin(&mut self.notes)?;
        write::forget(&tx, &ctx, &Author::cli(0), id, "obsolete")?;
        tx.commit()?;
        Ok(())
    }

    fn supersede(&mut self, id: i64, draft: &Draft) -> Result<write::Outcome> {
        let ctx = Context {
            redactor: &self.redactor,
            index: Some(&self.index),
            limits: &self.limits,
            now: NOW + 2,
            workspace: "ws",
            batch: None,
        };
        let tx = write::begin(&mut self.notes)?;
        let outcome = write::supersede(&tx, &ctx, &Author::cli(0), id, draft, Some("rewritten"))?;
        tx.commit()?;
        Ok(outcome)
    }

    fn add(&mut self, draft: &Draft) -> Result<write::Outcome> {
        let ctx = Context {
            redactor: &self.redactor,
            index: Some(&self.index),
            limits: &self.limits,
            now: NOW,
            workspace: "ws",
            batch: None,
        };
        let tx = write::begin(&mut self.notes)?;
        let outcome = write::add(&tx, &ctx, &Author::cli(0), draft)?;
        tx.commit()?;
        Ok(outcome)
    }

    fn update(&mut self, id: i64, change: &Change) -> Result<write::Outcome> {
        let ctx = Context {
            redactor: &self.redactor,
            index: Some(&self.index),
            limits: &self.limits,
            now: NOW + 1,
            workspace: "ws",
            batch: None,
        };
        let tx = write::begin(&mut self.notes)?;
        let outcome = write::update(&tx, &ctx, &Author::cli(0), id, change)?;
        tx.commit()?;
        Ok(outcome)
    }

    fn body(&self, id: i64) -> Result<String> {
        Ok(write::snapshot(&self.notes, id)?
            .ok_or_else(|| anyhow::anyhow!("note-{id}"))?
            .body)
    }
}

fn fields(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn doc(title: &str, body: &str) -> Draft {
    Draft {
        category: "document".into(),
        title: title.into(),
        body: body.into(),
        fields: fields(json!({"doc_kind": "plan", "summary": "A short summary."})),
        ..Draft::default()
    }
}

fn fact(title: &str, body: &str) -> Draft {
    Draft {
        category: "fact".into(),
        title: title.into(),
        body: body.into(),
        ..Draft::default()
    }
}

fn error(result: Result<write::Outcome>) -> NoteError {
    match result {
        Ok(outcome) => panic!("expected a refusal, got {outcome:?}"),
        Err(error) => error
            .downcast::<NoteError>()
            .unwrap_or_else(|e| panic!("not a note error: {e:#}")),
    }
}

const PLAN: &str = "Intro text.\n\n# Goals\n\nShip documents.\n\n## Risks\n\nFrame size.\n\n```md\n# Not a heading\n[x](mem:note-999)\n```\n\n# Rollout\n\nStep by step.\n";

/// Slugs: lowercase, Unicode letters kept, whitespace to `-`, punctuation dropped, repeats
/// numbered. Headings inside fences are not sections; spans cover subsections.
#[test]
fn slugs_and_outline() {
    assert_eq!(slug("Risks & Mitigations"), "risks--mitigations");
    assert_eq!(slug("Этап 2: Миграция"), "этап-2-миграция");
    assert_eq!(slug("`memory_show` API"), "memory_show-api");
    assert_eq!(slug("!!!"), "section");
    let all = headings("# A\n## A\n# A ##\n```\n# B\n```\n");
    let names: Vec<_> = all.iter().map(|h| (h.level, h.slug.as_str())).collect();
    assert_eq!(names, [(1, "a"), (2, "a-1"), (1, "a-2")]);
    let plan = headings(PLAN);
    assert_eq!(plan.len(), 3);
    assert_eq!(
        &PLAN[plan[0].start..plan[0].end],
        "# Goals\n\nShip documents.\n\n## Risks\n\nFrame size.\n\n```md\n# Not a heading\n[x](mem:note-999)\n```\n\n"
    );
    assert_eq!(document::path(&plan, 1), ["Goals", "Risks"]);
    let found = links(
        "See [the plan](mem:note-4#goals \"title\") and <https://example.org/a>, \
         `[code](mem:note-1)`, ![img](https://example.org/i.png), [web](https://example.org/b(c)).",
    );
    let targets: Vec<_> = found.iter().map(|l| l.target.as_str()).collect();
    assert_eq!(
        targets,
        [
            "mem:note-4#goals",
            "https://example.org/a",
            "https://example.org/b(c)"
        ]
    );
    assert_eq!(found[0].text, "the plan");
}

/// Explicit suffixes affect later collisions without changing outline boundaries.
#[test]
fn repeated_slugs_keep_first_available_suffix_and_outline_boundaries() {
    let body = "# Repeat\n## Repeat-2\n### Repeat\n## Repeat\n# Repeat-1\n# Repeat\n";
    let all = headings(body);
    let slugs: Vec<_> = all.iter().map(|h| h.slug.as_str()).collect();
    assert_eq!(
        slugs,
        [
            "repeat",
            "repeat-2",
            "repeat-1",
            "repeat-3",
            "repeat-1-1",
            "repeat-4"
        ]
    );
    let parents: Vec<_> = all.iter().map(|h| h.parent).collect();
    assert_eq!(parents, [None, Some(0), Some(1), Some(0), None, None]);
    let ends: Vec<_> = all.iter().map(|h| h.end).collect();
    assert_eq!(
        ends,
        [
            all[4].start,
            all[3].start,
            all[3].start,
            all[4].start,
            all[5].start,
            body.len()
        ]
    );
    for pair in all.windows(2) {
        assert_eq!(pair[0].own_end, pair[1].start);
    }
}

/// A full-size document can have 16,384 flat headings with one base slug.
#[test]
fn full_size_flat_outline() {
    let body = "# X\n".repeat(16_384);
    let all = headings(&body);
    assert_eq!(all.len(), 16_384);
    assert_eq!(all[0].slug, "x");
    assert_eq!(
        all.last().map(|heading| heading.slug.as_str()),
        Some("x-16383")
    );
    for (index, heading) in all.iter().enumerate() {
        assert_eq!(heading.parent, None);
        assert_eq!(heading.end, 4 * (index + 1));
        assert_eq!(heading.own_end, heading.end);
    }
}

/// Body limits differ per category, and document fields are required and bounded.
#[test]
fn size_limits_and_required_fields() -> Result<()> {
    let mut f = Fixture::new()?;
    let big = "x".repeat(5000);
    let refused = error(f.add(&fact("Big fact", &big)));
    assert_eq!(refused.code, "note_too_large");
    assert!(refused.reason.contains("category document"), "{refused}");
    let added = f.add(&doc("Big plan", &format!("# Part\n\n{big}")))?;
    assert_eq!(added.category, "document");
    let snap = write::snapshot(&f.notes, added.id)?.ok_or_else(|| anyhow::anyhow!("doc"))?;
    assert_eq!(snap.fields["status"], "draft", "status defaults to draft");
    let huge = "y ".repeat(40_000);
    let refused = error(f.add(&doc("Huge plan", &huge)));
    assert_eq!(
        (refused.code, refused.field.as_deref()),
        ("note_too_large", Some("body"))
    );
    assert!(refused.reason.contains("65536"), "{refused}");
    let mut missing = doc("No kind", "Body");
    missing.fields = fields(json!({"summary": "s"}));
    let refused = error(f.add(&missing));
    assert_eq!(refused.field.as_deref(), Some("fields.doc_kind"));
    assert!(
        refused.reason.contains("required for document"),
        "{refused}"
    );
    let mut long = doc("Long summary", "Body");
    long.fields = fields(json!({"doc_kind": "spec", "summary": "s".repeat(301)}));
    let refused = error(f.add(&long));
    assert_eq!(
        (refused.code, refused.field.as_deref()),
        ("note_too_large", Some("fields.summary"))
    );
    // A required field cannot be cleared.
    let refused = error(f.update(
        added.id,
        &Change {
            fields: Some(fields(json!({"summary": null}))),
            ..Change::default()
        },
    ));
    assert_eq!(refused.field.as_deref(), Some("fields.summary"));
    // Explicit links keep the note link limit; body links are not counted against it.
    let mut explicit = doc("Explicit mentions", "Body");
    explicit.links = vec![LinkInput {
        kind: "mentions".into(),
        target: format!("note-{}", added.id),
    }];
    let refused = error(f.add(&explicit));
    assert!(
        refused.reason.contains("come from mem: and http(s) links"),
        "{refused}"
    );
    // Notes do not move into or out of the document category.
    let note = f.add(&fact("A fact", "Plain."))?;
    let refused = error(f.update(
        note.id,
        &Change {
            category: Some("document".into()),
            ..Change::default()
        },
    ));
    assert_eq!(refused.field.as_deref(), Some("category"));
    Ok(())
}

/// Unknown notes, malformed refs and missing anchors are refused naming the exact link;
/// valid anchors, web links and self anchors are stored.
#[test]
fn mem_links_are_validated_on_save() -> Result<()> {
    let mut f = Fixture::new()?;
    let target = f.add(&doc("Target plan", PLAN))?;
    let note = f.add(&fact("Plain fact", "Not a document."))?;
    let unknown = error(f.add(&doc("Bad", "See [old](mem:note-999).")));
    assert_eq!(
        (unknown.code, unknown.field.as_deref()),
        ("note_unresolved_ref", Some("body"))
    );
    assert_eq!(
        unknown.reason,
        "link [old](mem:note-999) on line 1: note-999 does not exist"
    );
    let malformed = error(f.add(&doc("Bad", "Intro\n\nSee [x](mem:nonsense).")));
    assert_eq!(malformed.code, "note_invalid");
    assert!(
        malformed
            .reason
            .starts_with("link [x](mem:nonsense) on line 3: "),
        "{malformed}"
    );
    let anchor = format!("note-{}", target.id);
    let missing = error(f.add(&doc("Bad", &format!("[r](mem:{anchor}#nope)"))));
    assert_eq!(missing.code, "note_unresolved_ref");
    assert!(
        missing.reason.contains(&format!(
            "{anchor} has no section #nope; sections: goals, risks, rollout"
        )),
        "{missing}"
    );
    let not_doc = error(f.add(&doc("Bad", &format!("[r](mem:note-{}#x)", note.id))));
    assert!(
        not_doc.reason.contains("only documents have sections"),
        "{not_doc}"
    );
    let glob = error(f.add(&doc("Bad", "[g](mem:repo:src/**)")));
    assert!(glob.reason.contains("not a mem: target"), "{glob}");

    let body = format!(
        "# Overview\n\nBuilds on [risks](mem:{anchor}#risks), [fact](mem:note-{}) and \
         [the RFC](https://example.org/rfc). Twice: [again](mem:{anchor}#risks).\n",
        note.id
    );
    let added = f.add(&doc("Linking plan", &body))?;
    let snap = write::snapshot(&f.notes, added.id)?.ok_or_else(|| anyhow::anyhow!("doc"))?;
    let rows: Vec<_> = snap
        .links
        .iter()
        .map(|l| {
            (
                l.kind.as_str(),
                l.target_type,
                l.target.as_str(),
                l.label.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                "mentions",
                TargetType::Note,
                anchor.as_str(),
                Some(format!("{anchor}#risks").as_str())
            ),
            (
                "mentions",
                TargetType::Note,
                format!("note-{}", note.id).as_str(),
                Some(format!("note-{}", note.id).as_str())
            ),
            (
                "source",
                TargetType::Url,
                "https://example.org/rfc",
                Some("the RFC")
            ),
        ]
    );
    // A document may link its own sections once it exists.
    f.update(
        added.id,
        &Change {
            append: Some(
                "Back to [the overview](#overview) and [self](mem:note-SELF#overview)."
                    .replace("SELF", &added.id.to_string()),
            ),
            ..Change::default()
        },
    )?;
    Ok(())
}

/// `memory_show` of a linked note lists the documents linking to it, with the section.
#[test]
fn backlinks_and_section_show() -> Result<()> {
    let mut f = Fixture::new()?;
    let target = f.add(&doc("Target plan", PLAN))?;
    let note = f.add(&fact("Plain fact", "Not a document."))?;
    let linking = f.add(&doc(
        "Linking plan",
        &format!(
            "See [risks](mem:note-{}#risks) and [fact](mem:note-{}).",
            target.id, note.id
        ),
    ))?;
    let text = show(&f.notes, note.id, None)?;
    assert!(
        text.contains(&format!(
            "Linked from: note-{} document \"Linking plan\"",
            linking.id
        )),
        "{text}"
    );
    let text = show(&f.notes, target.id, None)?;
    assert!(
        text.contains(&format!(
            "Linked from: note-{} document \"Linking plan\" #risks",
            linking.id
        )),
        "{text}"
    );
    assert!(text.starts_with(&format!("note-{} · document · plan · draft", target.id)));
    assert!(text.contains("summary: A short summary."), "{text}");
    assert!(
        text.contains("  #goals Goals\n    #risks Risks\n  #rollout Rollout"),
        "{text}"
    );
    let outline = text.find("Outline").unwrap_or(usize::MAX);
    assert!(
        outline < text.find("Ship documents.").unwrap_or(0),
        "outline first"
    );
    let text = show(&f.notes, linking.id, None)?;
    assert!(text.contains("Links in the body: 2 mem:, 0 web"), "{text}");

    let section = document::show_section(&f.notes, target.id, "risks")?;
    assert!(section.contains("path: Goals › Risks"), "{section}");
    assert!(section.contains("nearby: up #goals Goals"), "{section}");
    assert!(section.contains("## Risks\n\nFrame size."), "{section}");
    assert!(!section.contains("Step by step"), "{section}");
    let goals = document::show_section(&f.notes, target.id, "goals")?;
    assert!(
        goals.contains("next #rollout Rollout") && goals.contains("## Risks"),
        "{goals}"
    );
    assert!(document::show_section(&f.notes, target.id, "nope").is_err());
    assert_eq!(
        document::parse_section_ref("note-7#risks/2"),
        Some((7, "risks".into()))
    );
    // A forgotten linking document no longer counts.
    f.forget(linking.id)?;
    assert!(!show(&f.notes, note.id, None)?.contains("Linked from"));
    Ok(())
}

/// `section` with `body` replaces one section's text (subsections included); with
/// `append` it adds a paragraph at the section's end; other sections stay as they were.
#[test]
fn section_replace_and_append() -> Result<()> {
    let mut f = Fixture::new()?;
    let added = f.add(&doc("Plan", PLAN))?;
    f.update(
        added.id,
        &Change {
            section: Some("risks".into()),
            append: Some("Also: quotas.".into()),
            ..Change::default()
        },
    )?;
    let body = f.body(added.id)?;
    assert!(
        body.contains("[x](mem:note-999)\n```\n\nAlso: quotas.\n\n# Rollout\n\nStep by step."),
        "{body}"
    );
    let updated = f.update(
        added.id,
        &Change {
            section: Some("goals".into()),
            body: Some("Ship documents first.".into()),
            ..Change::default()
        },
    )?;
    assert_eq!(updated.revision, 3);
    let body = f.body(added.id)?;
    assert_eq!(
        body,
        "Intro text.\n\n# Goals\n\nShip documents first.\n\n# Rollout\n\nStep by step."
    );
    let last = f.update(
        added.id,
        &Change {
            section: Some("#rollout".into()),
            body: Some("Done.".into()),
            ..Change::default()
        },
    )?;
    assert_eq!(last.action, "updated");
    assert!(f.body(added.id)?.ends_with("# Rollout\n\nDone."));
    let missing = error(f.update(
        added.id,
        &Change {
            section: Some("risks".into()),
            body: Some("x".into()),
            ..Change::default()
        },
    ));
    assert_eq!(missing.field.as_deref(), Some("section"));
    assert!(
        missing.reason.contains("sections: goals, rollout"),
        "{missing}"
    );
    let bare = error(f.update(
        added.id,
        &Change {
            section: Some("goals".into()),
            ..Change::default()
        },
    ));
    assert!(bare.reason.contains("use with body"), "{bare}");
    let note = f.add(&fact("Plain fact", "Not a document."))?;
    let not_doc = error(f.update(
        note.id,
        &Change {
            section: Some("goals".into()),
            body: Some("x".into()),
            ..Change::default()
        },
    ));
    assert!(
        not_doc.reason.contains("only documents have sections"),
        "{not_doc}"
    );
    // Superseding a document marks the old one's status.
    let replaced = f.supersede(added.id, &doc("Plan v2", "# Goals\n\nNew plan."))?;
    let old = write::snapshot(&f.notes, added.id)?.ok_or_else(|| anyhow::anyhow!("old"))?;
    assert_eq!(
        (old.state.as_str(), &old.fields["status"]),
        ("superseded", &json!("superseded"))
    );
    assert_eq!(replaced.replaced, Some(added.id));
    Ok(())
}

/// Each section is its own chunk `note-N#slug` titled with its heading path, found by
/// search; a section removed by an edit leaves the index.
#[test]
fn search_hits_a_section() -> Result<()> {
    let mut f = Fixture::new()?;
    let added = f.add(&doc(
        "Rollout plan",
        "Intro.\n\n# Goals\n\nShip documents.\n\n## Quokka migration\n\nThe quokka storage moves to sqlite in phase two.\n",
    ))?;
    fast_path(&mut f.index, &f.notes, None)?;
    let refs: Vec<(String, String)> = f
        .index
        .prepare("SELECT ref,title FROM chunks WHERE ref LIKE 'note-%' ORDER BY ref")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let id = added.id;
    assert_eq!(
        refs,
        [
            (format!("note-{id}"), "[document] Rollout plan".into()),
            (
                format!("note-{id}#goals"),
                "[document] Rollout plan — Goals".into()
            ),
            (
                format!("note-{id}#quokka-migration"),
                "[document] Rollout plan — Goals › Quokka migration".into()
            ),
        ]
    );
    let mut engine = crate::search::Search::new(&f.index, None, &f.redactor)?;
    let hits = engine.query("quokka storage migration note", 5)?;
    assert_eq!(
        hits.first().map(|hit| hit.hit.reference.as_str()),
        Some(format!("note-{id}#quokka-migration").as_str()),
        "{:?}",
        hits.iter().map(|h| &h.hit.reference).collect::<Vec<_>>()
    );
    drop(engine);
    f.update(
        id,
        &Change {
            section: Some("goals".into()),
            body: Some("Ship documents.".into()),
            ..Change::default()
        },
    )?;
    fast_path(&mut f.index, &f.notes, None)?;
    let left: i64 = f.index.query_row(
        "SELECT count(*) FROM chunks WHERE ref LIKE 'note-%#quokka%'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(left, 0, "a removed section leaves the index");
    let bound: i64 = f.index.query_row(
        "SELECT count(*) FROM chunk_nodes j JOIN chunks c ON c.id=j.chunk_id WHERE c.ref LIKE 'note-%'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(bound, 2, "every chunk is bound to the document node");
    Ok(())
}

/// The Hub reads: list with filters and cursor, a whole document and one revision.
#[test]
fn hub_reads() -> Result<()> {
    let mut f = Fixture::new()?;
    let first = f.add(&doc("First plan", PLAN))?;
    let mut research = doc("Research", "# Findings\n\nSee [plan](mem:note-1#goals).");
    research.fields = fields(json!({"doc_kind": "research", "status": "current", "summary": "R."}));
    research.labels = vec!["memory".into()];
    let second = f.add(&research)?;
    f.add(&fact("Plain fact", "Not listed."))?;
    let all = document::list(&f.notes, &document::DocumentQuery::default(), None)?;
    assert_eq!(all.total, 2);
    let page = document::list(
        &f.notes,
        &document::DocumentQuery {
            limit: Some(1),
            ..Default::default()
        },
        None,
    )?;
    assert_eq!((page.items.len(), page.cursor.as_deref()), (1, Some("o1")));
    let filtered = document::list(
        &f.notes,
        &document::DocumentQuery {
            kind: Some("research".into()),
            status: Some("current".into()),
            label: Some("memory".into()),
            ..Default::default()
        },
        None,
    )?;
    assert_eq!(filtered.items[0].id, format!("note-{}", second.id));
    assert!(
        document::list(
            &f.notes,
            &document::DocumentQuery {
                kind: Some("poem".into()),
                ..Default::default()
            },
            None
        )
        .is_err()
    );
    f.update(
        first.id,
        &Change {
            section: Some("rollout".into()),
            body: Some("Later.".into()),
            ..Change::default()
        },
    )?;
    let got = document::get(&f.notes, first.id)?;
    assert_eq!(got.markdown, f.body(first.id)?);
    assert_eq!(got.outline.len(), 3);
    assert_eq!(got.backlinks[0].section.as_deref(), Some("goals"));
    assert_eq!(
        got.revisions.iter().map(|r| r.revision).collect::<Vec<_>>(),
        [2, 1]
    );
    let old = document::revision(&f.notes, first.id, 1)?;
    assert_eq!(old.markdown, PLAN.trim());
    assert_eq!(old.fields["doc_kind"], "plan");
    assert!(document::revision(&f.notes, first.id, 9).is_err());
    let json = serde_json::to_value(&got)?;
    assert_eq!(json["outline"][1]["slug"], "risks");
    Ok(())
}

/// A version 3 store upgrades through the document schema migration: links keep their rows (without a label), a
/// backup copy of the old store is written first, and documents with web links work.
#[test]
fn notes_store_v3_upgrades_to_documents() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite");
    {
        let mut options = std::fs::OpenOptions::new();
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.write(true).create_new(true).open(&path)?;
        let conn = Connection::open(&path)?;
        conn.execute_batch(include_str!("schema.sql"))?;
        conn.execute_batch(include_str!("v2.sql"))?;
        conn.execute_batch(include_str!("v3.sql"))?;
        conn.execute_batch(
            "PRAGMA application_id=1095585364; PRAGMA user_version=3;
             INSERT INTO notes(category,title,body,text_digest,created_at,updated_at,author_kind,
                 author_uid,workspace,seq,external_id)
             VALUES('fact','Old fact','Written by 0.8.16.',x'00',1,1,'cli',0,'ws',1,'AB-1'),
                   ('task','Old task','Linked.',x'01',1,1,'cli',0,'ws',2,NULL);
             INSERT INTO note_fact(note_id) VALUES(1);
             INSERT INTO note_task(note_id,status) VALUES(2,'open');
             INSERT INTO note_links(note_id,kind,target_type,target) VALUES(2,'see','note','note-1');",
        )?;
    }
    let mut notes = super::open_writable(&path)?;
    let version: i32 = notes.pragma_query_value(None, "user_version", |r| r.get(0))?;
    assert_eq!(version, 6);
    let backup = Connection::open(dir.path().join("notes.sqlite.v3.bak"))?;
    let old_version: i32 = backup.pragma_query_value(None, "user_version", |r| r.get(0))?;
    assert_eq!(old_version, 3, "the backup is the store before the upgrade");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("notes.sqlite.v3.bak"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "the backup is private");
    }
    let task = write::snapshot(&notes, 2)?.ok_or_else(|| anyhow::anyhow!("task"))?;
    assert_eq!(
        (
            task.links[0].target.as_str(),
            task.links[0].label.as_deref()
        ),
        ("note-1", None)
    );
    assert_eq!(
        write::snapshot(&notes, 1)?
            .and_then(|s| s.external_id)
            .as_deref(),
        Some("AB-1")
    );
    let index_dir = tempfile::tempdir()?;
    let index = crate::store::writable(&index_dir.path().join("index.sqlite"))?;
    let redactor = Redactor::with_key(None)?;
    let limits = Limits::default();
    let ctx = Context {
        redactor: &redactor,
        index: Some(&index),
        limits: &limits,
        now: NOW,
        workspace: "ws",
        batch: None,
    };
    let tx = write::begin(&mut notes)?;
    let added = write::add(
        &tx,
        &ctx,
        &Author::cli(0),
        &doc(
            "Upgraded",
            "See [the fact](mem:note-1) and <https://example.org>.",
        ),
    )?;
    tx.commit()?;
    let text = show(&notes, 1, None)?;
    assert!(
        text.contains(&format!("Linked from: note-{} document", added.id)),
        "{text}"
    );
    let views: i64 = notes.query_row("SELECT count(*) FROM v_document", [], |r| r.get(0))?;
    assert_eq!(views, 1);
    drop(notes);
    // A second open neither upgrades nor rewrites the backup.
    let reopened = super::open_readable(&path)?.ok_or_else(|| anyhow::anyhow!("store"))?;
    let version: i32 = reopened.pragma_query_value(None, "user_version", |r| r.get(0))?;
    assert_eq!(version, 6);
    Ok(())
}

/// The header of a document ends at its first empty line, whatever its summary holds.
#[test]
fn a_summary_is_shown_on_one_line() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut draft = doc("Plan", PLAN);
    let summary = "First.\n\nOutline (memory_show note-77) x";
    draft.fields = fields(json!({"doc_kind": "plan", "summary": summary}));
    let id = f.add(&draft)?.id;
    let shown = crate::notes::read::show(&f.notes, id, None)?;
    assert!(
        shown.contains("\nsummary: First. Outline (memory_show note-77) x\n"),
        "{shown}"
    );
    Ok(())
}
