//! Apply a reviewed migration plan through the ordinary journaled note writer.
//!
//! The plan receipt shares the notes transaction and stores pins and provenance,
//! with the original plan bound by a fingerprint. Review entries produce no writes.

use std::collections::{BTreeMap, BTreeSet};

use agent_memory_core::notes::{
    Author, FieldKind, Limits, State, batch, category, document,
    write::{self, Draft},
};
use agent_memory_core::redact::safe_identifier;
use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Entry, Section, Source, json_digest};

// Ordinary note batches use a decimal UID in this table. Migration receipts in
// a workspace can be verified by any caller authorized by the migration command.
const RECEIPT_ACTOR: &str = batch::MARKDOWN_MIGRATION_PLAN_ACTOR;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Origin {
    repo: String,
    path: String,
    head: String,
    digest: String,
    line: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct Pin {
    note: i64,
    revision: i64,
    origin: Origin,
}

type Receipt = BTreeMap<String, Pin>;

struct Eligible<'a> {
    index: usize,
    entry: &'a Entry,
    source: &'a Source,
    section: &'a Section,
    draft: Option<Draft>,
}

impl Eligible<'_> {
    fn origin(&self) -> Origin {
        Origin {
            repo: self.source.repo.clone(),
            path: self.source.path.clone(),
            head: self.source.head.clone(),
            digest: self.source.digest.clone(),
            line: self.section.line,
        }
    }

    fn key(&self) -> &str {
        &self.entry.proposal.key
    }

    fn adding(&self) -> bool {
        self.draft.is_some()
    }

    /// Check the current live snapshot while the notes transaction is still held.
    fn check(&self, conn: &Connection, workspace: &str, pin: &Pin) -> Result<()> {
        ensure!(pin.origin == self.origin(), "migration provenance changed");
        let Some(draft) = &self.draft else {
            let expected = duplicate_pin(self.entry)?;
            ensure!(
                (pin.note, pin.revision) == expected,
                "migration receipt disagrees with the planned duplicate pin"
            );
            return check_duplicate(conn, workspace, self.source, self.section, self.entry);
        };
        let snap = write::snapshot(conn, pin.note)?.context("migration note is missing")?;
        ensure!(
            snap.workspace == workspace
                && snap.state() == State::Active
                && snap.stale_since.is_none()
                && snap.superseded_by.is_none()
                && snap.revision == pin.revision,
            "note-{} no longer matches the live migration revision {}",
            pin.note,
            pin.revision
        );
        ensure!(
            snap.category == draft.category && snap.title == draft.title && snap.body == draft.body,
            "note-{} does not exactly match the planned migration text",
            pin.note
        );
        ensure!(
            snap.repo == draft.repo
                && draft
                    .fields
                    .iter()
                    .all(|(field, value)| snap.fields.get(field) == Some(value)),
            "note-{} does not match the stored migration fields",
            pin.note
        );
        Ok(())
    }
}

fn duplicate_pin(entry: &Entry) -> Result<(i64, i64)> {
    let matched = &entry.matched;
    let note = matched.note.context("duplicate is missing its note pin")?;
    let revision = matched
        .revision
        .context("duplicate is missing its revision pin")?;
    ensure!(note > 0 && revision > 0, "invalid duplicate pin");
    Ok((note, revision))
}

fn normalized_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn normalized_markdown(body: &str) -> String {
    body.replace("\r\n", "\n").trim_matches('\n').to_owned()
}

fn check_duplicate(
    conn: &Connection,
    workspace: &str,
    source: &Source,
    section: &Section,
    entry: &Entry,
) -> Result<()> {
    let proposal = &entry.proposal;
    ensure!(
        entry.matched.action == "duplicate" && !proposal.review && section.key == proposal.key,
        "invalid duplicate migration entry"
    );
    let (note, revision) = duplicate_pin(entry)?;
    let snap = write::snapshot(conn, note)?.context("pinned duplicate note is missing")?;
    let field = |key| snap.fields.get(key).and_then(Value::as_str);
    let is_document = snap.category == document::CATEGORY;
    ensure!(
        snap.workspace == workspace
            && snap.repo.as_deref().is_none_or(|repo| repo == source.repo)
            && snap.state() == State::Active
            && snap.stale_since.is_none()
            && snap.superseded_by.is_none()
            && field("status") != Some("superseded")
            && snap.revision == revision,
        "note-{note} no longer matches the current migration revision {revision}"
    );
    let default_status = match snap.category.as_str() {
        "task" | "todo" => Some("open"),
        "decision" => Some("accepted"),
        _ => None,
    };
    let compatible = if snap.category == proposal.category {
        if is_document {
            field("doc_kind") == proposal.status.as_deref()
        } else {
            field("status").or(default_status) == proposal.status.as_deref().or(default_status)
        }
    } else {
        is_document
            && proposal.status.is_none()
            && !matches!(proposal.category.as_str(), "task" | "todo")
    };
    ensure!(compatible, "note-{note} has incompatible migration fields");

    // Both the original section and the proposed text must be covered by the
    // same exact body. A document subsection also needs a matching heading.
    let expected = normalized_markdown(&section.body);
    ensure!(
        !expected.is_empty() && expected == normalized_markdown(&proposal.body),
        "duplicate proposal does not cover the source body"
    );
    if normalized_markdown(&snap.body) == expected {
        return Ok(());
    }
    if is_document {
        let source_title = normalized_title(&section.heading);
        let proposal_title = normalized_title(&proposal.title);
        let covers = document::headings(&snap.body).into_iter().any(|heading| {
            let title = normalized_title(&heading.title);
            !title.is_empty()
                && (title == source_title || title == proposal_title)
                && [heading.own_end, heading.end]
                    .into_iter()
                    .any(|end| normalized_markdown(&snap.body[heading.content..end]) == expected)
        });
        if covers {
            return Ok(());
        }
    }
    anyhow::bail!("note-{note} does not cover the exact migration section")
}

/// Check a candidate duplicate's pinned note, section and semantic fields.
pub(super) fn duplicate_ok(
    conn: &Connection,
    ctx: &write::Context<'_>,
    source: &Source,
    section: &Section,
    entry: &Entry,
) -> bool {
    check_duplicate(conn, ctx.workspace, source, section, entry).is_ok()
}

fn digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn draft(
    ctx: &write::Context<'_>,
    source: &Source,
    section: &Section,
    entry: &Entry,
) -> Result<Draft> {
    let proposal = &entry.proposal;
    let title = proposal
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let body = proposal.body.trim();
    ensure!(
        ctx.redactor.text(&title) == title && ctx.redactor.text(body) == body,
        "migration text would change under credential filtering"
    );
    let category = category(&proposal.category).context("unknown migration note category")?;
    let mut draft = Draft {
        category: proposal.category.clone(),
        title,
        body: body.to_owned(),
        repo: Some(source.repo.clone()),
        ..Draft::default()
    };
    if category.name == document::CATEGORY {
        // Outer line endings belong to the section delimiter. Other boundary
        // whitespace can carry Markdown syntax and must survive the writer.
        ensure!(
            body == proposal.body.trim_matches(['\r', '\n'])
                && body == section.body.trim_matches(['\r', '\n']),
            "migration document must preserve the source Markdown body"
        );
        let kind = proposal
            .status
            .as_deref()
            .filter(|kind| document::KINDS.contains(kind))
            .context("migration document requires a valid doc_kind")?;
        draft.fields.insert("doc_kind".into(), Value::from(kind));
        draft.fields.insert("status".into(), Value::from("draft"));
        draft
            .fields
            .insert("summary".into(), Value::from(draft.title.as_str()));
    } else if let Some(status) = &proposal.status {
        ensure!(
            category.field("status").is_some_and(
                |field| matches!(field.kind, FieldKind::Choice(choices) if choices.contains(&status.as_str()))
            ),
            "invalid status for migration note category"
        );
        draft
            .fields
            .insert("status".into(), Value::from(status.as_str()));
    }
    Ok(draft)
}

fn eligible<'a>(
    ctx: &write::Context<'_>,
    sources: &'a [Source],
    entries: &'a [Entry],
) -> Result<Vec<Eligible<'a>>> {
    let mut sections = BTreeMap::new();
    for source in sources {
        for section in &source.sections {
            ensure!(
                digest(&section.key)
                    && sections
                        .insert(section.key.as_str(), (source, section))
                        .is_none(),
                "invalid or repeated migration section key"
            );
        }
    }
    let mut seen = BTreeSet::new();
    let mut eligible = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let key = entry.proposal.key.as_str();
        let &(source, section) = sections.get(key).context("entry has no source section")?;
        ensure!(seen.insert(key), "repeated migration entry");
        match entry.matched.action.as_str() {
            "review" => continue,
            "add" | "duplicate" => {
                ensure!(!entry.proposal.review, "migration entry requires review")
            }
            _ => anyhow::bail!("unknown migration entry action"),
        }
        if entry.matched.action == "add" {
            ensure!(
                entry.matched.note.is_none() && entry.matched.revision.is_none(),
                "new migration note already has a pin"
            );
        }
        ensure!(
            agent_memory_core::reference::valid_repo(&source.repo)
                && agent_memory_core::reference::valid_path(&source.path)
                && [40, 64].contains(&source.head.len())
                && agent_memory_core::reference::valid_oid(&source.head, 40)
                && digest(&source.digest)
                && section.line > 0
                && [&source.repo, &source.path, &source.head, &source.digest]
                    .into_iter()
                    .all(|value| safe_identifier(ctx.redactor, value)),
            "invalid migration source provenance"
        );
        eligible.push(Eligible {
            index,
            entry,
            source,
            section,
            draft: (entry.matched.action == "add")
                .then(|| {
                    draft(ctx, source, section, entry)
                        .with_context(|| format!("migration section {key}"))
                })
                .transpose()?,
        });
    }
    Ok(eligible)
}

fn receipt_key(plan: &str) -> String {
    format!("{:x}", Sha256::digest(plan.as_bytes()))
}

fn fingerprint(
    workspace: &str,
    plan: &str,
    sources: &[Source],
    entries: &[Entry],
) -> Result<[u8; 32]> {
    Ok(json_digest(&(workspace, plan, sources, entries))?.into())
}

fn saved_receipt(conn: &Connection, key: &str, fingerprint: &[u8; 32]) -> Result<Option<Receipt>> {
    let saved: Option<(Vec<u8>, String)> = conn
        .query_row(
            "SELECT fingerprint, receipt FROM note_write_receipts WHERE actor=? AND request_key=?",
            params![RECEIPT_ACTOR, key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    saved
        .map(|(stored, receipt)| {
            ensure!(
                stored.as_slice() == fingerprint,
                "migration plan receipt has a different payload"
            );
            if receipt != "null" {
                return Ok(serde_json::from_str(&receipt)?);
            }
            let mut query = conn.prepare_cached(
                "SELECT section_key, pin FROM markdown_migration_pins WHERE plan_key=?",
            )?;
            let mut rows = query.query([key])?;
            let mut pins = Receipt::new();
            while let Some(row) = rows.next()? {
                let section: String = row.get(0)?;
                let pin: String = row.get(1)?;
                pins.insert(section, serde_json::from_str(&pin)?);
            }
            Ok(pins)
        })
        .transpose()
}

/// Store one pin per row so the plan does not have to fit in one SQL value.
fn save_receipt(
    tx: &Transaction<'_>,
    key: &str,
    fingerprint: &[u8; 32],
    receipt: &Receipt,
) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS markdown_migration_pins (
            plan_key TEXT NOT NULL, section_key TEXT NOT NULL, pin TEXT NOT NULL,
            PRIMARY KEY(plan_key, section_key)
         ) WITHOUT ROWID;",
    )?;
    tx.execute(
        "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt) VALUES(?,?,?,'null')",
        params![RECEIPT_ACTOR, key, fingerprint.as_slice()],
    )?;
    let mut statement = tx.prepare_cached(
        "INSERT INTO markdown_migration_pins(plan_key,section_key,pin) VALUES(?,?,?)",
    )?;
    for (section, pin) in receipt {
        statement.execute(params![key, section, serde_json::to_string(pin)?])?;
    }
    Ok(())
}

fn verified_entries(
    conn: &Connection,
    workspace: &str,
    entries: &[Entry],
    eligible: &[Eligible<'_>],
    receipt: &Receipt,
) -> Result<Vec<Entry>> {
    ensure!(
        receipt.len() == eligible.len(),
        "migration receipt has a different set of entries"
    );
    let mut verified = entries.to_vec();
    for item in eligible {
        let pin = receipt
            .get(item.key())
            .context("migration receipt omitted a pin")?;
        item.check(conn, workspace, pin)?;
        if item.adding() {
            let matched = &mut verified[item.index].matched;
            matched.action = "added".into();
            matched.note = Some(pin.note);
            matched.revision = Some(pin.revision);
        }
    }
    Ok(verified)
}

fn write_chunk(
    tx: &Transaction<'_>,
    ctx: &write::Context<'_>,
    author: &Author,
    request: &str,
    items: Vec<(batch::Item, &Eligible<'_>)>,
    receipt: &mut Receipt,
) -> Result<String> {
    let (items, inputs): (Vec<_>, Vec<_>) = items.into_iter().unzip();
    let result = batch::apply(tx, ctx, author, request, false, items)?;
    ensure!(
        !result.replayed && result.items.len() == inputs.len(),
        "unexpected migration batch receipt"
    );
    for (written, item) in result.items.into_iter().zip(inputs) {
        ensure!(
            written.key == item.key(),
            "migration batch receipt is out of order"
        );
        // The ordinary writer may stage a duplicate merge. Any action other
        // than a fresh add aborts the entire transaction, including that merge.
        ensure!(
            written.action == "added",
            "migration section {} is no longer a new note",
            item.key()
        );
        let pin = Pin {
            note: written.id.context("migration add returned no note")?,
            revision: written
                .revision
                .context("migration add returned no revision")?,
            origin: item.origin(),
        };
        ensure!(
            receipt.insert(written.key, pin).is_none(),
            "note writer repeated a migration key"
        );
    }
    result
        .batch
        .context("migration writes returned no journal batch")
}

fn stage_additions(
    tx: &Transaction<'_>,
    ctx: &write::Context<'_>,
    author: &Author,
    key: &str,
    eligible: &[Eligible<'_>],
    receipt: &mut Receipt,
) -> Result<Vec<String>> {
    let mut chunk = 0;
    let mut batches = Vec::new();
    let mut flush = |items| {
        let request = format!(
            "{:x}",
            Sha256::digest(format!("{RECEIPT_ACTOR}:{key}:{chunk}"))
        );
        chunk += 1;
        batches.push(write_chunk(tx, ctx, author, &request, items, receipt)?);
        Ok::<_, anyhow::Error>(())
    };
    let mut items = Vec::new();
    let mut bytes = 2; // JSON array brackets.
    for (item, draft) in eligible
        .iter()
        .filter_map(|item| item.draft.as_ref().map(|draft| (item, draft)))
    {
        let add = batch::Item {
            key: item.key().to_owned(),
            mutation: batch::Mutation::Add(draft.clone()),
        };
        let size = serde_json::to_vec(&add)?.len();
        ensure!(
            size + 2 <= batch::MAX_BYTES,
            "migration item exceeds batch size limit"
        );
        if items.len() == batch::MAX_ITEMS
            || bytes + size + usize::from(!items.is_empty()) > batch::MAX_BYTES
        {
            flush(std::mem::take(&mut items))?;
            bytes = 2;
        }
        bytes += size + usize::from(!items.is_empty());
        items.push((add, item));
    }
    if !items.is_empty() {
        flush(items)?;
    }
    Ok(batches)
}

/// Count the states charged to the ordinary live-note capacity.
pub(super) fn live_count(conn: &Connection) -> Result<u32> {
    Ok(conn.query_row(
        "SELECT count(*) FROM notes WHERE state IN ('active','unverified')",
        [],
        |r| r.get(0),
    )?)
}

/// Raise only count limits for this verified, fixed-size addition transaction.
/// The real author and all size, access, and validation rules remain in force.
fn limits_for_plan(
    tx: &Transaction<'_>,
    ctx: &write::Context<'_>,
    author: &Author,
    planned: usize,
) -> Result<Limits> {
    let mut limits = ctx.limits.clone();
    if planned == 0 || author.exempt {
        return Ok(limits);
    }
    const HOUR: i64 = 3_600_000;
    const DAY: i64 = HOUR * 24;
    let metered = batch::metered_journal_batch_sql();
    let (hour_adds, hour_changes): (u32, u32) = tx.query_row(
        &format!(
            "SELECT count(*) FILTER (WHERE j.op='add'), count(*)
         FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
         WHERE b.actor_id=? AND j.at>=? AND {metered}"
        ),
        params![author.key(), ctx.now.saturating_sub(HOUR)],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let day_adds: u32 = tx.query_row(
        &format!(
            "SELECT count(*) FROM note_journal j JOIN note_batches b ON b.id=j.batch_id
         WHERE j.op='add' AND j.at>=? AND b.actor_id NOT LIKE 'exempt:%' AND {metered}"
        ),
        [ctx.now.saturating_sub(DAY)],
        |r| r.get(0),
    )?;
    let planned = u32::try_from(planned)?;
    let estimate = |base: u32| {
        base.checked_add(planned)
            .context("migration write count overflow")
    };
    limits.adds_per_hour = limits.adds_per_hour.max(estimate(hour_adds)?);
    limits.mutations_per_hour = limits.mutations_per_hour.max(estimate(hour_changes)?);
    limits.adds_per_day = limits.adds_per_day.max(estimate(day_adds)?);
    limits.max_live = limits.max_live.max(estimate(live_count(tx)?)?);
    Ok(limits)
}

/// Apply the approved plan while the caller owns the workspace writer and has
/// checked its source snapshot. Previews stage the same writes and roll back.
pub(super) fn commit(
    conn: &mut Connection,
    ctx: &write::Context<'_>,
    author: &Author,
    plan: &str,
    sources: &[Source],
    entries: &[Entry],
    dry_run: bool,
) -> Result<Vec<Entry>> {
    let key = receipt_key(plan);
    let fingerprint = fingerprint(ctx.workspace, plan, sources, entries)?;
    let eligible = eligible(ctx, sources, entries)?;
    let tx = write::begin(conn)?;
    if let Some(receipt) = saved_receipt(&tx, &key, &fingerprint)? {
        let verified = verified_entries(&tx, ctx.workspace, entries, &eligible, &receipt)?;
        tx.rollback()?;
        return Ok(verified);
    }
    ensure!(ctx.limits.enabled, "notes are disabled");
    let mut receipt = Receipt::new();
    for item in eligible.iter().filter(|item| !item.adding()) {
        let (note, revision) = duplicate_pin(item.entry)?;
        let pin = Pin {
            note,
            revision,
            origin: item.origin(),
        };
        item.check(&tx, ctx.workspace, &pin)?;
        receipt.insert(item.key().to_owned(), pin);
    }
    let planned = eligible.iter().filter(|item| item.adding()).count();
    let limits = limits_for_plan(&tx, ctx, author, planned)?;
    let scoped = write::Context {
        limits: &limits,
        ..*ctx
    };
    let batches = stage_additions(&tx, &scoped, author, &key, &eligible, &mut receipt)?;
    let verified = verified_entries(&tx, ctx.workspace, entries, &eligible, &receipt)?;
    if dry_run {
        tx.rollback()?;
        return Ok(entries.to_vec());
    }
    save_receipt(&tx, &key, &fingerprint, &receipt)?;
    // Both receipts become visible only after the verified plan commits.
    // The ordinary batch API derives its receipt namespace from the caller UID.
    for batch_id in batches {
        tx.execute(
            "INSERT INTO note_write_receipts(actor,request_key,fingerprint,receipt) VALUES(?,?,?,?)",
            params![
                batch::MARKDOWN_MIGRATION_BATCH_ACTOR,
                batch_id,
                fingerprint.as_slice(),
                key
            ],
        )?;
    }
    tx.commit()?;
    Ok(verified)
}

/// Read the durable receipt and verify all current note pins and text against
/// the original plan. The caller must separately recheck the source snapshot
/// before making any change to the files.
pub(super) fn verify(
    conn: &Connection,
    ctx: &write::Context<'_>,
    plan: &str,
    sources: &[Source],
    entries: &[Entry],
) -> Result<Vec<Entry>> {
    restore(conn, ctx, plan, sources, entries)?.context("no committed migration plan receipt")
}

/// Verify an existing committed receipt. Its absence permits a first commit.
pub(super) fn restore(
    conn: &Connection,
    ctx: &write::Context<'_>,
    plan: &str,
    sources: &[Source],
    entries: &[Entry],
) -> Result<Option<Vec<Entry>>> {
    let key = receipt_key(plan);
    let _snapshot = if conn.is_autocommit() {
        Some(conn.unchecked_transaction()?)
    } else {
        None
    };
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM note_write_receipts WHERE actor=? AND request_key=?)",
        params![RECEIPT_ACTOR, key],
        |row| row.get(0),
    )?;
    if !present {
        return Ok(None);
    }
    let fingerprint = fingerprint(ctx.workspace, plan, sources, entries)?;
    let eligible = eligible(ctx, sources, entries)?;
    let receipt =
        saved_receipt(conn, &key, &fingerprint)?.context("committed migration receipt vanished")?;
    Ok(Some(verified_entries(
        conn,
        ctx.workspace,
        entries,
        &eligible,
        &receipt,
    )?))
}

#[cfg(test)]
#[path = "apply_tests_limits.rs"]
mod limit_tests;

#[cfg(test)]
mod tests {
    use agent_memory_core::{notes::Limits, redact::Redactor};

    use super::*;
    use crate::migration::{Match, Proposal};

    pub(super) fn fixture(count: usize) -> (Source, Vec<Entry>) {
        let sections: Vec<_> = (0..count)
            .map(|index| Section {
                key: format!("{index:064x}"),
                heading: format!("Source section {index}"),
                body: format!("An independent source entry numbered {index}."),
                line: index + 1,
            })
            .collect();
        let entries = sections
            .iter()
            .map(|section| Entry {
                proposal: Proposal {
                    key: section.key.clone(),
                    category: "fact".into(),
                    title: section.heading.clone(),
                    body: section.body.clone(),
                    status: None,
                    reason: String::new(),
                    review: false,
                },
                matched: Match {
                    action: "add".into(),
                    note: None,
                    revision: None,
                    reason: String::new(),
                },
            })
            .collect();
        let source = Source {
            repo: "app".into(),
            path: "AGENTS.md".into(),
            head: "a".repeat(40),
            digest: "b".repeat(64),
            protected: Vec::new(),
            sections,
        };
        (source, entries)
    }

    pub(super) fn context<'a>(redactor: &'a Redactor, limits: &'a Limits) -> write::Context<'a> {
        write::Context {
            redactor,
            limits,
            index: None,
            now: 1_000_000_000,
            workspace: "workspace",
            batch: None,
        }
    }

    #[test]
    fn preview_rolls_back_and_commit_reads_back_exact_document_and_replays() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("notes.sqlite");
        let mut conn = agent_memory_core::notes::open_writable(&path)?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let ctx = context(&redactor, &limits);
        let mut author = Author::cli(123);
        let (mut source, mut entries) = fixture(2);
        let body = "## Evidence\r\n\r\n```text\r\n  indented\r\n```";
        source.sections[0].body = format!("\r\n{body}\r\n");
        entries[0].proposal.body = source.sections[0].body.clone();
        entries[0].proposal.category = "document".into();
        entries[0].proposal.status = Some("research".into());
        entries[1].proposal.review = true;
        entries[1].matched.action = "review".into();
        let sources = [source];
        let count = |conn: &Connection| -> Result<i64> {
            Ok(conn.query_row("SELECT count(*) FROM notes", [], |row| row.get(0))?)
        };
        let preview = commit(&mut conn, &ctx, &author, "plan", &sources, &entries, true)?;
        assert_eq!(preview[0].matched.action, "add");
        assert_eq!(count(&conn)?, 0);
        assert!(verify(&conn, &ctx, "plan", &sources, &entries).is_err());

        let result = commit(&mut conn, &ctx, &author, "plan", &sources, &entries, false)?;
        let id = result[0].matched.note.context("missing committed note")?;
        assert_eq!(result[0].matched.action, "added");
        assert_eq!(result[1].matched.action, "review");
        let snap = write::snapshot(&conn, id)?.context("missing note")?;
        assert_eq!(snap.body, body);
        assert_eq!(snap.fields["doc_kind"], "research");
        assert_eq!(snap.fields["status"], "draft");
        assert_eq!(snap.fields["summary"], entries[0].proposal.title.as_str());
        assert_eq!(snap.repo.as_deref(), Some("app"));
        assert_eq!(count(&conn)?, 1);
        let journaled: i64 = conn.query_row(
            "SELECT count(*) FROM note_journal WHERE note_id=? AND op='add'",
            [id],
            |row| row.get(0),
        )?;
        assert_eq!(journaled, 1);

        // A restart and a different authorized owner still address the workspace receipt.
        drop(conn);
        let mut conn = agent_memory_core::notes::open_writable(&path)?;
        author.uid = 456;
        let replay = commit(&mut conn, &ctx, &author, "plan", &sources, &entries, false)?;
        assert_eq!(replay[0].matched.note, Some(id));
        assert_eq!(
            verify(&conn, &ctx, "plan", &sources, &entries)?[0]
                .matched
                .note,
            Some(id)
        );
        assert_eq!(count(&conn)?, 1);

        // The pre-scale release stored the same verified pins as one JSON value.
        let key = receipt_key("plan");
        let identity = fingerprint(ctx.workspace, "plan", &sources, &entries)?;
        let pins = saved_receipt(&conn, &key, &identity)?.context("missing receipt pins")?;
        conn.execute(
            "UPDATE note_write_receipts SET receipt=? WHERE actor=? AND request_key=?",
            params![serde_json::to_string(&pins)?, RECEIPT_ACTOR, key],
        )?;
        conn.execute(
            "DELETE FROM markdown_migration_pins WHERE plan_key=?",
            [&key],
        )?;
        assert_eq!(
            verify(&conn, &ctx, "plan", &sources, &entries)?[0]
                .matched
                .note,
            Some(id)
        );

        let mut changed_plan = entries.clone();
        changed_plan[0].proposal.title.push_str(" changed");
        assert!(
            commit(
                &mut conn,
                &ctx,
                &author,
                "plan",
                &sources,
                &changed_plan,
                false
            )
            .is_err()
        );

        let tx = write::begin(&mut conn)?;
        write::update(
            &tx,
            &ctx,
            &author,
            id,
            &write::Change {
                body: Some("Other material.".into()),
                expect_revision: result[0].matched.revision,
                ..write::Change::default()
            },
        )?;
        tx.commit()?;
        assert!(verify(&conn, &ctx, "plan", &sources, &entries).is_err());
        Ok(())
    }

    #[test]
    fn second_chunk_write_failure_rolls_back_all_journal_and_receipt_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = agent_memory_core::notes::open_writable(&dir.path().join("notes.sqlite"))?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let ctx = context(&redactor, &limits);
        let author = Author {
            exempt: false,
            ..Author::cli(123)
        };
        let (source, entries) = fixture(batch::MAX_ITEMS + 1);
        conn.execute_batch(&format!(
            "CREATE TRIGGER reject_late_migration BEFORE INSERT ON notes
             WHEN (SELECT count(*) FROM notes) >= {}
             BEGIN SELECT RAISE(ABORT, 'injected late migration failure'); END;",
            batch::MAX_ITEMS
        ))?;
        let failure = commit(
            &mut conn,
            &ctx,
            &author,
            "plan",
            std::slice::from_ref(&source),
            &entries,
            false,
        )
        .err()
        .context("expected the injected failure in the second chunk")?;
        assert!(format!("{failure:#}").contains("injected late migration failure"));
        let counts: (i64, i64, i64) = conn.query_row(
            "SELECT (SELECT count(*) FROM notes), (SELECT count(*) FROM note_journal),
                    (SELECT count(*) FROM note_write_receipts)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(counts, (0, 0, 0));
        assert!(verify(&conn, &ctx, "plan", &[source], &entries).is_err());
        Ok(())
    }

    #[test]
    fn duplicate_can_cover_a_named_section_and_must_pin_the_current_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conn = agent_memory_core::notes::open_writable(&dir.path().join("notes.sqlite"))?;
        let redactor = Redactor::with_key(None)?;
        let limits = Limits::default();
        let ctx = context(&redactor, &limits);
        let author = Author::cli(123);
        let (source, mut entries) = fixture(1);
        let section = &source.sections[0];
        let tx = write::begin(&mut conn)?;
        let existing = write::add(
            &tx,
            &ctx,
            &author,
            &Draft {
                category: "document".into(),
                title: "Larger document with a different title".into(),
                body: format!(
                    "# {}\n\n{}\n\n# Appendix\n\nOther text",
                    section.heading, section.body
                ),
                fields: serde_json::Map::from_iter([
                    ("doc_kind".into(), Value::from("spec")),
                    ("summary".into(), Value::from("The existing document.")),
                    ("status".into(), Value::from("current")),
                ]),
                ..Draft::default()
            },
        )?;
        tx.commit()?;
        let entry = &mut entries[0];
        entry.proposal.title = "Proposed title also differs".into();
        entry.matched.action = "duplicate".into();
        entry.matched.note = Some(existing.id);
        entry.matched.revision = Some(existing.revision);
        assert!(duplicate_ok(&conn, &ctx, &source, section, entry));
        let mut different_heading = section.clone();
        different_heading.heading = "Wrong section".into();
        assert!(!duplicate_ok(
            &conn,
            &ctx,
            &source,
            &different_heading,
            entry
        ));
        let mut different_body = section.clone();
        different_body.body.push_str("\nAdditional information.");
        assert!(!duplicate_ok(&conn, &ctx, &source, &different_body, entry));
        let mut different_revision = entry.clone();
        different_revision.matched.revision = Some(existing.revision + 1);
        assert!(!duplicate_ok(
            &conn,
            &ctx,
            &source,
            section,
            &different_revision
        ));

        let sources = [source];
        let result = commit(
            &mut conn,
            &ctx,
            &author,
            "duplicate",
            &sources,
            &entries,
            false,
        )?;
        assert_eq!(result[0].matched.action, "duplicate");
        assert_eq!(result[0].matched.revision, Some(existing.revision));
        assert_eq!(
            verify(&conn, &ctx, "duplicate", &sources, &entries)?[0]
                .matched
                .note,
            Some(existing.id)
        );
        Ok(())
    }
}
