//! Explicit Markdown migration. Extraction is untrusted. Only reviewed,
//! unchanged proposals can cross the ordinary notes writer boundary.
mod apply;
mod checkpoint;
mod classify;
mod cleanup;
pub(crate) mod coverage;
mod inventory;
mod matching;
pub(crate) mod nightly;

use crate::{config::Workspace, dupes::CheckContext};
use agent_memory_core::{notes, redact::Redactor, store};
use agent_memory_mcp::{MarkdownMigrationArgs, Page};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::PathBuf,
};

/// Inspect the current local checkout without changing the saved plan or admitting jobs.
pub(crate) fn inspect(ws: &Workspace) -> Result<Value> {
    let sources = inventory::scan(ws)?;
    let (sections, batches) =
        classify::prepare(&sources, &std::sync::atomic::AtomicBool::new(false))?;
    let models = crate::agents::migration_chain(ws.agents.as_ref())?;
    Ok(json!({
        "workspace": ws.name,
        "files": sources.len(),
        "sections": sections.len(),
        "skipped_files": sources.iter().filter(|s| s.sections.is_empty()).count(),
        "classification_total": batches.len(),
        "models": models.iter().map(|m| m.key()).collect::<Vec<_>>(),
    }))
}

/// One pinned version of a tracked source, or a protected omission.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Source {
    pub(crate) repo: String,
    pub(crate) path: String,
    pub(crate) head: String,
    pub(crate) digest: String,
    pub(crate) protected: Vec<String>,
    pub(crate) sections: Vec<Section>,
}
/// Exact Markdown unit. Bodies stay in the checkout, never in the preview cache.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Section {
    pub(crate) key: String,
    pub(crate) heading: String,
    pub(crate) body: String,
    pub(crate) line: usize,
}
/// Category and title suggested for a checked unit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Proposal {
    pub(crate) key: String,
    pub(crate) category: String,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) status: Option<String>,
    pub(crate) reason: String,
    pub(crate) review: bool,
}
/// Existing matches are pinned to an exact note revision.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Match {
    pub(crate) action: String,
    pub(crate) note: Option<i64>,
    pub(crate) revision: Option<i64>,
    pub(crate) reason: String,
}
/// One deterministic decision for the reviewed source version.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub(crate) proposal: Proposal,
    pub(crate) matched: Match,
}

/// Metadata of the most recent preview. A committed receipt remains in the notes DB.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Plan {
    scope: String,
    phase: String,
    #[serde(default)]
    failure: Option<String>,
    #[serde(default)]
    observed_files: usize,
    #[serde(default)]
    observed_sections: usize,
    #[serde(default)]
    scan_pending: bool,
    #[serde(default)]
    checkpoint: Option<checkpoint::Checkpoint>,
    #[serde(default)]
    legacy_reconciliation: Option<LegacyReconciliation>,
    #[serde(default)]
    ordinary_live_capacity: Option<LiveCapacity>,
    token: Option<String>,
    snapshot: String,
    sources: Vec<Source>,
    entries: Vec<Entry>,
    applied: Vec<Entry>,
}

/// Estimate the ordinary note capacity after this approved addition set.
#[derive(Serialize, Deserialize)]
struct LiveCapacity {
    limit: u32,
    projected: u64,
    reached: bool,
}

/// Retain the identity of the interrupted marker and the broker checked by the owner.
#[derive(Serialize, Deserialize)]
struct LegacyReconciliation {
    previous_phase: String,
    previous_plan_sha256: String,
    run_store_id: String,
    checked_at_ms: i64,
    uid: u32,
}

/// Identify a rolled-back note quota refusal without parsing provider prose.
fn quota_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<notes::NoteError>()
        .is_some_and(|e| e.code == "note_quota")
}

/// Hash the original JSON representation without allocating a second copy.
fn json_digest(value: &impl Serialize) -> Result<sha2::digest::Output<Sha256>> {
    let mut sha = Sha256::new();
    serde_json::to_writer(&mut sha, value)?;
    Ok(sha.finalize())
}

fn digest(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", json_digest(value)?))
}

/// Refuse state inherited from a replacement directory or a different project.
fn location(ws: &Workspace) -> Result<PathBuf> {
    let _ = crate::limit_settings::scope(ws)?;
    Ok(ws.db.with_file_name("markdown-migration.json"))
}

/// Serialize explicit scan, import and offline cleanup across processes.
pub(crate) fn acquire(ws: &Workspace) -> Result<File> {
    let path = location(ws)?.with_extension("lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    private(&file, false)?;
    fs2::FileExt::try_lock_exclusive(&file).context("migration busy")?;
    Ok(file)
}

fn private(file: &File, opened_snapshot: bool) -> Result<()> {
    let m = file.metadata()?;
    ensure!(
        m.is_file()
            && m.uid() == rustix::process::geteuid().as_raw()
            && (m.nlink() == 1 || opened_snapshot && m.nlink() == 0)
            && m.mode() & 0o077 == 0,
        "unsafe migration state"
    );
    Ok(())
}

/// Strip source and draft bodies before persisting any preview or receipt.
fn stripped(mut entry: Entry) -> Entry {
    entry.proposal.body = String::new();
    entry
}

/// Keep the same ordered source metadata without copying Markdown bodies.
fn source_pins(sources: &[Source]) -> Vec<Source> {
    sources
        .iter()
        .map(|s| Source {
            repo: s.repo.clone(),
            path: s.path.clone(),
            head: s.head.clone(),
            digest: s.digest.clone(),
            protected: s.protected.clone(),
            sections: s
                .sections
                .iter()
                .map(|section| Section {
                    key: section.key.clone(),
                    heading: section.heading.clone(),
                    line: section.line,
                    body: String::new(),
                })
                .collect(),
        })
        .collect()
}

impl Plan {
    /// A preview contains only metadata. Rebuild source bodies after checking the inventory.
    fn token(&self) -> Result<String> {
        digest(&(
            "markdown-v1",
            &self.scope,
            &self.snapshot,
            &self.sources,
            &self.entries,
        ))
    }

    pub(crate) fn load(ws: &Workspace) -> Result<Self> {
        let path = location(ws)?;
        let scope = crate::limit_settings::scope(ws)?;
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    scope,
                    phase: "idle".into(),
                    ..Self::default()
                });
            }
            Err(e) => return Err(e.into()),
        };
        // Atomic publication can unlink this already-open snapshot before stat.
        private(&file, true)?;
        let plan: Self = serde_json::from_reader(BufReader::new(file))?;
        ensure!(scope == plan.scope, "migration scope changed");
        if let Some(token) = &plan.token {
            ensure!(token == &plan.token()?, "damaged migration plan");
        }
        Ok(plan)
    }

    pub(crate) fn save(&self, ws: &Workspace) -> Result<()> {
        let path = location(ws)?;
        ensure!(
            self.scope == crate::limit_settings::scope(ws)?,
            "migration scope changed"
        );
        let parent = path.parent().context("missing state")?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        {
            let mut output = BufWriter::new(tmp.as_file_mut());
            serde_json::to_writer(&mut output, self)?;
            output.flush()?;
        }
        private(tmp.as_file(), false)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn begin(&mut self, ws: &Workspace, args: &MarkdownMigrationArgs) -> Result<()> {
        if args.action == "scan" {
            ensure!(args.plan.is_none(), "unexpected plan");
            ensure!(
                self.phase != "running" || self.scan_pending || self.token.is_some(),
                "an older interrupted scan has no saved Agent Run receipts"
            );
            *self = Self {
                scope: self.scope.clone(),
                scan_pending: true,
                checkpoint: self.checkpoint.take(),
                legacy_reconciliation: self.legacy_reconciliation.take(),
                ..Self::default()
            };
        } else {
            ensure!(
                args.action == "apply"
                    && matches!(self.phase.as_str(), "ready" | "running")
                    && self.token.is_some()
                    && self.token == args.plan
                    && !self.needs_reparse(),
                "stale migration plan"
            );
        }
        self.failure = None;
        self.phase = "running".into();
        self.save(ws)
    }

    /// Retire an empty, pre-checkpoint interrupted scan under the workspace lock.
    /// An owner must explicitly reconcile before a separate scan can start.
    pub(crate) fn reconcile_legacy(
        &mut self,
        ws: &Workspace,
        check: &CheckContext,
        uid: u32,
        verify_latest: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.phase == "idle" && self.legacy_reconciliation.is_some() {
            return Ok(());
        }
        ensure!(
            self.phase == "running"
                && !self.scan_pending
                && self.token.is_none()
                && self.checkpoint.is_none()
                && self.failure.is_none()
                && self.snapshot.is_empty()
                && self.sources.is_empty()
                && self.entries.is_empty()
                && self.applied.is_empty()
                && self.observed_files == 0
                && self.observed_sections == 0,
            "expected an empty legacy interrupted Markdown scan"
        );
        let run = check.run.as_deref().context("missing Agent Run access")?;
        let store = run.store_id()?;
        ensure!(
            !run.active_markdown()?,
            "Agent Run still has an active Markdown classifier"
        );
        ensure!(
            run.store_id()? == store,
            "Agent Run store changed during reconciliation"
        );
        verify_latest()?;
        self.legacy_reconciliation = Some(LegacyReconciliation {
            previous_phase: self.phase.clone(),
            previous_plan_sha256: digest(self)?,
            run_store_id: store,
            checked_at_ms: notes::now_ms(),
            uid,
        });
        self.phase = "idle".into();
        self.save(ws)
    }

    fn needs_reparse(&self) -> bool {
        self.checkpoint
            .as_ref()
            .is_some_and(checkpoint::Checkpoint::needs_reparse)
    }

    /// Persist only a stable stage code, never input data or a provider error.
    pub(crate) fn failed(&mut self, ws: &Workspace, error: &anyhow::Error) -> Result<()> {
        if error.is::<checkpoint::Paused>() {
            self.failure = Some("interrupted".into());
        }
        if quota_error(error) {
            self.failure = Some("quota".into());
        }
        // The approval survives failed or interrupted application. A retry
        // rechecks the exact source and either verifies the durable SQL receipt
        // or commits the unchanged approval through the normal writer.
        self.phase = if self.token.is_some() {
            "ready"
        } else {
            "failed"
        }
        .into();
        if self.failure.is_none() {
            self.failure = Some("storage".into());
        }
        self.save(ws)
    }

    /// Build a review page bounded by serialized bytes, including escaped characters.
    pub(crate) fn page(&self, ws: &Workspace, enabled: bool, offset: usize) -> Result<Page> {
        // The worker may have finished between reading "running" and probing
        // the lock. Only a second snapshot under the lock proves interruption.
        if self.phase == "running"
            && let Ok(_guard) = acquire(ws)
        {
            let mut latest = Self::load(ws)?;
            if latest.phase == "running" {
                latest.phase = if latest.token.is_some() {
                    "ready"
                } else {
                    "failed"
                }
                .into();
                latest.failure = Some(
                    if latest.scan_pending || latest.token.is_some() {
                        "interrupted"
                    } else {
                        "legacy_interrupted"
                    }
                    .into(),
                );
            }
            return latest.render_page(ws, enabled, offset);
        }
        self.render_page(ws, enabled, offset)
    }

    /// Render one immutable snapshot without probing the writer again.
    fn render_page(&self, ws: &Workspace, enabled: bool, offset: usize) -> Result<Page> {
        let items = if self.phase == "applied" {
            &self.applied
        } else {
            &self.entries
        };
        let by_key: BTreeMap<_, _> = items.iter().map(|e| (&e.proposal.key, e)).collect();
        let mut rows = Vec::new();
        let mut used = 0;
        let mut total = 0;
        let mut full = false;
        let mut push = |row: &dyn Fn() -> Value| -> Result<()> {
            if total >= offset && !full && used < 36_000 {
                let row = row();
                let size = row.to_string().len();
                ensure!(size <= 54_000, "migration row exceeds display budget");
                if !rows.is_empty() && used + size > 36_000 {
                    full = true;
                } else {
                    used += size;
                    rows.push(row);
                }
            }
            total += 1;
            Ok(())
        };
        for source in &self.sources {
            let protected = !source.protected.is_empty();
            if source.sections.is_empty() {
                push(
                    &|| json!({"repo":source.repo,"path":source.path,"line":1,"heading":"","category":"document","title":source.path,"action":"review","reason":source.protected.join(", "),"note":null,"protected":true}),
                )?;
            }
            for section in &source.sections {
                let Some(entry) = by_key.get(&section.key) else {
                    continue;
                };
                let p = &entry.proposal;
                let m = &entry.matched;
                let action = if m.action == "added" {
                    "add"
                } else {
                    &m.action
                };
                let reason = if m.reason.is_empty() || m.reason == "proposal requires review" {
                    &p.reason
                } else {
                    &m.reason
                };
                push(&|| {
                    json!({"repo":source.repo,"path":source.path,"line":section.line,"heading":section.heading,
                "category":p.category,"status":p.status,"title":p.title,"action":action,"reason":reason,
                "note":m.note.map(|id|format!("note-{id}")),"protected":protected})
                })?;
            }
        }
        let count = |name: &str| items.iter().filter(|e| e.matched.action == name).count();
        let adds = count("add") + count("added");
        let duplicates = count("duplicate");
        let next = offset.saturating_add(rows.len());
        let state = self.phase.as_str();
        let failure = if state == "running" {
            None
        } else if self.needs_reparse() {
            Some("classification_recheck")
        } else {
            self.failure.as_deref()
        };
        let section_count = items.len().max(self.observed_sections);
        let progress = self
            .checkpoint
            .as_ref()
            .filter(|_| section_count > 0)
            .map(|checkpoint| checkpoint.status_totals(&ws.db));
        let classified = progress
            .map_or(0, |p| p.classified_sections)
            .max(items.len());
        let eta = progress
            .filter(|_| state == "running" && classified < section_count)
            .and_then(|p| p.remaining_seconds);
        let data = json!({"failure":failure,"workspace":ws.name,"state":state,"plan":self.token,
            "can_scan":enabled && state!="running" && failure!=Some("legacy_interrupted"),"can_apply":enabled && state=="ready" && adds+duplicates>0 && !self.needs_reparse(),
            "classification_total":progress.map(|p|p.total),"classification_admitted":progress.map_or(0,|p|p.admitted),
            "classification_finished":progress.map_or(0,|p|p.finished),"classification_sections_done":classified.min(section_count),
            "classification_eta_seconds":eta,"legacy_reconciled":self.legacy_reconciliation.is_some(),
            "files":self.sources.len().max(self.observed_files),"sections":section_count,"adds":adds,"planned_writes":adds,"duplicates":duplicates,
            "write_rate_scope":self.token.as_ref().map(|_|"approved_migration"),
            "ordinary_live_capacity":self.ordinary_live_capacity,
            "review":total.saturating_sub(adds+duplicates),"protected":self.sources.iter().filter(|s|!s.protected.is_empty()).count(),
            "rows":rows,"rows_total":total,"next":(next<total).then_some(next),"error":null});
        ensure!(data.to_string().len() < 60_000, "migration page too large");
        Ok(Page {
            text: "Markdown migration".into(),
            cursor: None,
            data: Some(data),
        })
    }
}

/// Preserve the authenticated actor for the ordinary writer and journal.
fn actor(uid: u32, owner: u32) -> notes::Author {
    notes::Author {
        uid,
        kind: "session".into(),
        client: Some("markdown-migration/1".into()),
        id: Some("markdown-migration".into()),
        exempt: uid == owner,
        ..Default::default()
    }
}

fn sections(sources: &[Source]) -> BTreeMap<&str, (&Source, &Section)> {
    sources
        .iter()
        .flat_map(|src| src.sections.iter().map(move |s| (s.key.as_str(), (src, s))))
        .collect()
}

/// Inputs shared by the read-only preview and the explicitly approved commit.
pub(crate) struct Job<'a> {
    pub ws: &'a Workspace,
    pub check: &'a CheckContext,
    pub writer: &'a crate::notes::Writer,
    pub uid: u32,
    pub owner: u32,
    pub retired: &'a std::sync::atomic::AtomicBool,
}

impl Plan {
    /// Drop every body from the cached metadata. Reconstruct only from a new
    /// scan matching the entire reviewed snapshot (including protected files).
    fn hydrate(&self, sources: &[Source], snapshot: &str) -> Result<Vec<Entry>> {
        ensure!(snapshot == self.snapshot, "stale migration source");
        let index = sections(sources);
        let mut entries = self.entries.clone();
        for entry in &mut entries {
            let (_, s) = index
                .get(entry.proposal.key.as_str())
                .context("migration section missing")?;
            entry.proposal.body = s.body.clone();
        }
        Ok(entries)
    }

    /// Publish applied coverage only for exact, current receipt pins.
    fn finish_apply(
        &mut self,
        ws: &Workspace,
        conn: &Connection,
        sources: &[Source],
        verified: Vec<Entry>,
        limit: u32,
    ) -> Result<()> {
        self.failure = Some("coverage".into());
        coverage::record(conn, sources, &verified)?;
        self.applied = verified.into_iter().map(stripped).collect();
        self.phase = "applied".into();
        self.set_live_capacity(conn, 0, limit)?;
        self.failure = None;
        self.save(ws)
    }

    /// Report ordinary capacity with the actual notes DB and exact addition count.
    fn set_live_capacity(&mut self, conn: &Connection, additions: usize, limit: u32) -> Result<()> {
        let projected = u64::from(notes::write::live_note_count(conn)?)
            .checked_add(u64::try_from(additions)?)
            .context("migration write count overflow")?;
        self.ordinary_live_capacity = Some(LiveCapacity {
            limit,
            projected,
            reached: projected >= u64::from(limit),
        });
        Ok(())
    }

    /// The long model phase never holds the notes writer. The final validation,
    /// dry run and explicit commit all use the current limits and live note pins.
    pub(crate) fn execute(
        &mut self,
        job: Job<'_>,
        setup: impl Fn() -> Result<(Redactor, notes::Limits)>,
    ) -> Result<()> {
        let ws = job.ws;
        let applying = self.token.is_some();
        self.failure = Some("inventory".into());
        let sources = inventory::scan(ws)?;
        self.observed_files = sources.len();
        self.observed_sections = sources.iter().map(|s| s.sections.len()).sum();
        let total = self.observed_sections;
        ensure!(
            sections(&sources).len() == total,
            "duplicate Markdown section identity"
        );
        self.failure = Some("policy".into());
        let redactor = setup()?.0;
        ensure!(
            sources.iter().all(|s| s
                .sections
                .iter()
                .all(|part| redactor.text(&part.body) == part.body)),
            "sensitive Markdown"
        );
        let snapshot = digest(&sources)?;
        let (original, proposals) = if applying {
            self.failure = Some("source_changed".into());
            let original = self.hydrate(&sources, &snapshot)?;
            ensure!(original.len() == total, "incomplete migration analysis");
            (Some(original), None)
        } else {
            self.failure = Some("classification".into());
            self.save(ws)?;
            let admission = digest(&("markdown-v1", &self.scope, &snapshot))?;
            let mut checkpoint = self
                .checkpoint
                .take()
                .unwrap_or_else(|| checkpoint::Checkpoint::new(admission.clone()));
            if checkpoint.snapshot != admission && checkpoint.can_replace(job.check, job.retired) {
                checkpoint = checkpoint::Checkpoint::new(admission.clone());
            }
            if checkpoint.snapshot != admission {
                self.checkpoint = Some(checkpoint);
                self.failure = Some("source_changed".into());
                anyhow::bail!("Markdown changed during an incomplete classification");
            }
            let outcome = classify::classify(
                job.check,
                &sources,
                &mut checkpoint,
                |saved| {
                    self.checkpoint = Some(saved.clone());
                    self.save(ws)
                },
                job.retired,
            );
            self.checkpoint = Some(checkpoint);
            let proposals = outcome?;
            ensure!(proposals.len() == total, "incomplete migration analysis");
            (None, Some(proposals))
        };
        ensure!(
            !job.retired.load(std::sync::atomic::Ordering::Acquire),
            checkpoint::Paused
        );

        self.failure = Some("storage".into());
        job.writer
            .with_connection(ws, setup, |conn, redactor, limits| {
                ensure!(
                    !job.retired.load(std::sync::atomic::Ordering::Acquire),
                    checkpoint::Paused
                );
                ensure!(
                    self.scope == crate::limit_settings::scope(ws)?,
                    "migration scope changed"
                );
                let index = store::readable(&ws.db).ok();
                let ctx = notes::write::Context {
                    redactor,
                    index: index.as_ref(),
                    limits,
                    now: notes::now_ms(),
                    workspace: &ws.name,
                    batch: None,
                };
                if let Some(original) = &original {
                    let token = self.token.as_deref().context("missing approval")?;
                    self.failure = Some("commit".into());
                    if let Some(verified) = apply::restore(conn, &ctx, token, &sources, original)? {
                        self.failure = Some("source_changed".into());
                        ensure!(
                            digest(&inventory::scan(ws)?)? == snapshot,
                            "migration sources changed"
                        );
                        return self.finish_apply(
                            ws,
                            conn,
                            &sources,
                            verified,
                            ctx.limits.max_live,
                        );
                    }
                }
                let author = actor(job.uid, job.owner);
                let keyed = sections(&sources);
                self.failure = Some("matching".into());
                let proposals = if let Some(proposals) = proposals {
                    proposals
                } else {
                    original
                        .as_ref()
                        .context("missing approved entries")?
                        .iter()
                        .map(|e| e.proposal.clone())
                        .collect()
                };
                let mut entries = matching::resolve(conn, &sources, proposals, !applying)?;
                for e in &mut entries {
                    let (src, part) = keyed
                        .get(e.proposal.key.as_str())
                        .context("unknown migration unit")?;
                    ensure!(part.body == e.proposal.body, "changed migration text");
                    if e.matched.action == "add"
                        && (part.body.len() > ctx.limits.body_max_for(&e.proposal.category)
                            || e.proposal.title.chars().count() > ctx.limits.title_max_chars)
                    {
                        e.matched = Match {
                            action: "review".into(),
                            note: None,
                            revision: None,
                            reason: "Section exceeds the note size limit".into(),
                        };
                    }
                    if part.body.trim() != part.body.trim_matches(['\r', '\n']) {
                        e.matched = Match {
                            action: "review".into(),
                            note: None,
                            revision: None,
                            reason: "Boundary whitespace needs manual review".into(),
                        };
                    }
                    if e.matched.action == "duplicate"
                        && !apply::duplicate_ok(conn, &ctx, src, part, e)
                    {
                        e.matched = Match {
                            action: "review".into(),
                            note: None,
                            revision: None,
                            reason: "Existing note needs manual comparison".into(),
                        };
                    }
                }
                self.failure = Some("source_changed".into());
                // Recheck after acquiring the writer and resolving current matches.
                ensure!(
                    digest(&inventory::scan(ws)?)? == snapshot,
                    "migration sources changed"
                );
                if let Some(original) = &original {
                    let token = self.token.as_deref().context("missing approval")?;
                    self.failure = Some("commit".into());
                    ensure!(
                        digest(&entries)? == digest(original)?,
                        "migration decisions changed"
                    );
                    let verified =
                        apply::commit(conn, &ctx, &author, token, &sources, original, false)?;
                    return self.finish_apply(ws, conn, &sources, verified, ctx.limits.max_live);
                } else {
                    self.snapshot = snapshot;
                    self.sources = source_pins(&sources);
                    self.entries = entries.iter().cloned().map(stripped).collect();
                    let token = self.token()?;
                    if entries.iter().any(|e| e.matched.action != "review") {
                        self.failure = Some("validation".into());
                        if let Err(error) =
                            apply::commit(conn, &ctx, &author, &token, &sources, &entries, true)
                        {
                            if !quota_error(&error) {
                                return Err(error);
                            }
                            self.failure = Some("quota".into());
                        }
                    }
                    self.token = Some(token);
                    self.phase = "ready".into();
                    self.scan_pending = false;
                }
                let additions = self
                    .entries
                    .iter()
                    .filter(|e| e.matched.action == "add")
                    .count();
                self.set_live_capacity(conn, additions, ctx.limits.max_live)?;
                if self.failure.as_deref() != Some("quota") {
                    self.failure = None;
                }
                self.save(ws)
            })
    }
}

/// Offline owner operation. Only files with complete, verified coverage
/// and no protection reasons can enter the dedicated Git cleanup commit.
#[cfg(feature = "source-git")]
pub(crate) fn cleanup_plan(
    ws: &Workspace,
    repo: &str,
    token: &str,
    commit: bool,
    redactor: &Redactor,
    limits: &notes::Limits,
) -> Result<Value> {
    let _guard = acquire(ws)?;
    let plan = Plan::load(ws)?;
    ensure!(
        plan.phase == "applied" && plan.token.as_deref() == Some(token),
        "expected applied migration token"
    );
    let sources = inventory::scan(ws)?;
    let entries = plan.hydrate(&sources, &digest(&sources)?)?;
    let root = &ws
        .repos
        .iter()
        .find(|r| r.name == repo)
        .context("unknown migration repository")?
        .path;
    let notes_path = notes::path_for(&ws.db);
    ensure!(notes_path.is_file(), "missing notes");
    let mut store_conn = notes::open_writable(&notes_path)?;
    // Reserve the writer through Git publication so the only covering pins
    // cannot be invalidated between readback and the cleanup commit.
    let conn = notes::write::begin(&mut store_conn)?;
    let index = store::readable(&ws.db).ok();
    let ctx = notes::write::Context {
        redactor,
        index: index.as_ref(),
        limits,
        now: notes::now_ms(),
        workspace: &ws.name,
        batch: None,
    };
    let verified = apply::verify(&conn, &ctx, token, &sources, &entries)?;
    let pins: BTreeMap<_, _> = verified
        .iter()
        .map(|e| (&e.proposal.key, &e.matched))
        .collect();
    let mut files = Vec::new();
    let mut head = None;
    for s in sources
        .iter()
        .filter(|s| s.repo == repo && s.protected.is_empty() && !s.sections.is_empty())
    {
        if s.sections.iter().all(|part| {
            pins.get(&part.key).is_some_and(|m| {
                matches!(m.action.as_str(), "added" | "duplicate")
                    && m.note.is_some()
                    && m.revision.is_some()
            })
        }) {
            if let Some(old) = head {
                ensure!(old == &s.head, "mixed repository snapshots");
            }
            head = Some(&s.head);
            files.push((s.path.clone(), s.digest.clone()));
        }
    }
    cleanup::run(root, head.context("no eligible files")?, &files, commit)
}
#[cfg(test)]
mod tests;
