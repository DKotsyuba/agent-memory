//! Durable provenance for work conversations and their commit evidence.

use std::{collections::BTreeSet, path::PathBuf};

use anyhow::Result;
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    archive::{Record, RecordSource, RecordState},
    redact::Redactor,
};

/// Execution window and acknowledged transcript cursor within the workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunWindow {
    /// Exact Run execution.
    pub execution: String,
    /// Stable Run lineage.
    pub lineage: String,
    /// Workspace-authorized working directory.
    pub workdir: PathBuf,
    /// Member repository when identifiable.
    pub repo: Option<String>,
    /// Execution start or admission time in Unix seconds.
    pub started: f64,
    /// Execution finish time, when known.
    pub finished: Option<f64>,
    /// Last acknowledged message sequence.
    pub cursor: i64,
}

/// A membership seen on the authenticated Pool observer.
pub struct PoolMember {
    /// Pool identity.
    pub pool: String,
    /// Observer-safe membership identity.
    pub member: String,
    /// Verified Run lineage for the seat.
    pub lineage: String,
}

/// A Run-side Pool seat attestation, usable only for the matching observer store.
pub struct PoolBinding {
    /// Pool store identity recorded at admission.
    pub store: String,
    /// Pool, member and workspace lineage.
    pub member: PoolMember,
}

/// Durable read positions and membership observations shared by source plug-ins.
#[derive(Default)]
pub struct SourceState {
    /// Previously archived execution windows.
    pub runs: Vec<RunWindow>,
    /// Scoped seat attestations from the current Run metadata read.
    pub pool_bindings: Vec<PoolBinding>,
    /// Proven Pool bindings, including retired seats.
    pub members: Vec<PoolMember>,
    /// Last completely archived event per Pool.
    pub pool_cursors: std::collections::BTreeMap<String, u64>,
}

/// Attribution of an archived Pool post to a verified seat.
pub struct PoolPost {
    /// Durable external record identifier.
    pub record: String,
    /// Pool identifier.
    pub pool: String,
    /// Observer's author seat.
    pub member: String,
}

/// A commit observed in an execution's worktree reflog.
#[derive(Serialize, Deserialize)]
pub struct WorkCommit {
    /// Indexed repository name.
    pub repo: String,
    /// Exact commit object ID.
    pub commit: String,
    /// Execution whose window matched the reflog.
    pub execution: String,
    /// Matching Run lineage.
    pub lineage: String,
    /// Reflog timestamp in Unix seconds.
    pub at: f64,
    /// Exact first parent, if present.
    pub parent: Option<String>,
    /// Redacted commit subject.
    pub subject: String,
    /// Redacted ref, worktree and time evidence.
    pub evidence: String,
    /// Confidence based on worktree and temporal provenance.
    pub confidence: f64,
}

/// One text-only observation ready to archive.
pub struct Excerpt<'a> {
    /// Source namespace.
    pub source: RecordSource,
    /// Lineage or pool identity.
    pub owner: &'a str,
    /// Stable source cursor or role identifier.
    pub position: &'a str,
    /// Conversation role.
    pub kind: &'a str,
    /// Short display title.
    pub title: &'a str,
    /// User or agent prose.
    pub text: &'a str,
    /// Source timestamp in Unix seconds.
    pub at: Option<f64>,
    /// Configured repository.
    pub repo: Option<String>,
}

/// Construct one stable, independently retrievable conversation excerpt.
pub fn record(excerpt: Excerpt<'_>, redactor: &Redactor) -> Record {
    let Excerpt {
        source,
        owner,
        position,
        kind,
        title,
        text,
        at,
        repo,
    } = excerpt;
    let body = redactor.text(text);
    Record {
        source,
        id: excerpt_id(source, owner, position),
        agent_id: Some(owner.into()),
        kind: format!("conversation-{kind}"),
        title: redactor.text(title),
        digest: format!("{:x}", Sha256::digest(body.as_bytes())),
        digest_kind: "redacted-conversation-sha256",
        completed_at: at,
        body: body.into(),
        repo,
        state: RecordState::Live,
    }
}

fn excerpt_id(source: RecordSource, owner: &str, position: &str) -> String {
    let identity = Sha256::digest(format!("{owner}\0{position}").as_bytes());
    let prefix = match source {
        RecordSource::Report => "ag-turn",
        RecordSource::Pool => "pool-turn",
    };
    format!("{prefix}-{identity:x}")
}

/// Stored execution windows survive source retention and seed incremental reads.
pub fn windows(conn: &Connection) -> Result<Vec<RunWindow>> {
    let mut stmt=conn.prepare_cached("SELECT execution,lineage,workdir,repo,started,finished,cursor FROM work_runs w WHERE NOT EXISTS (SELECT 1 FROM forgotten_records f WHERE f.source='report' AND f.external_id IN (w.execution,w.lineage)) ORDER BY execution")?;
    Ok(stmt
        .query_map([], |r| {
            Ok(RunWindow {
                execution: r.get(0)?,
                lineage: r.get(1)?,
                workdir: PathBuf::from(r.get::<_, String>(2)?),
                repo: r.get(3)?,
                started: r.get(4)?,
                finished: r.get(5)?,
                cursor: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Load prior observations to resume source reads after a successful publication.
pub fn source_state(conn: &Connection) -> Result<SourceState> {
    let mut members = conn.prepare_cached("SELECT pool,member,lineage FROM work_pool_members")?;
    let mut cursors = conn.prepare_cached("SELECT pool,event FROM work_pool_cursors")?;
    Ok(SourceState {
        runs: windows(conn)?,
        pool_bindings: Vec::new(),
        members: members
            .query_map([], |r| {
                Ok(PoolMember {
                    pool: r.get(0)?,
                    member: r.get(1)?,
                    lineage: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?,
        pool_cursors: cursors
            .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?
            .collect::<rusqlite::Result<_>>()?,
    })
}

/// Publish Pool read positions and post authors with the corresponding archive writes.
pub fn save_pool(
    tx: &Transaction<'_>,
    cursors: &[(String, u64)],
    posts: &[PoolPost],
) -> Result<()> {
    let mut save = tx.prepare_cached(
        "INSERT INTO work_pool_cursors VALUES(?,?)
        ON CONFLICT(pool) DO UPDATE SET event=max(event,excluded.event)",
    )?;
    for (pool, event) in cursors {
        save.execute(params![pool, i64::try_from(*event)?])?;
    }
    let mut save = tx.prepare_cached("INSERT OR IGNORE INTO work_pool_posts VALUES(?,?,?)")?;
    for post in posts {
        save.execute(params![post.record, post.pool, post.member])?;
    }
    Ok(())
}

/// Publish cursors only in the same transaction as the archived message text.
pub fn save_windows(tx: &Transaction<'_>, windows: &[RunWindow]) -> Result<()> {
    let mut stmt=tx.prepare_cached("INSERT INTO work_runs VALUES(?,?,?,?,?,?,?)
        ON CONFLICT(execution) DO UPDATE SET finished=excluded.finished,cursor=max(work_runs.cursor,excluded.cursor)")?;
    for w in windows {
        stmt.execute(params![
            w.execution,
            w.lineage,
            w.workdir.to_str(),
            w.repo,
            w.started,
            w.finished,
            w.cursor
        ])?;
    }
    Ok(())
}

/// Persist observed membership without losing an earlier retained binding.
pub fn save_members(tx: &Transaction<'_>, members: &[PoolMember]) -> Result<()> {
    let mut stmt = tx.prepare_cached("INSERT OR IGNORE INTO work_pool_members VALUES(?,?,?)")?;
    for member in members {
        stmt.execute(params![member.pool, member.member, member.lineage])?;
    }
    Ok(())
}

/// Retire conversations only after a complete source inventory.
pub fn reconcile(
    tx: &Transaction<'_>,
    source: RecordSource,
    present: &BTreeSet<String>,
) -> Result<()> {
    tx.execute_batch("CREATE TEMP TABLE live_work_owner(id TEXT PRIMARY KEY) WITHOUT ROWID;")?;
    {
        let mut add = tx.prepare_cached("INSERT INTO live_work_owner VALUES(?)")?;
        for id in present {
            add.execute([id])?;
        }
    }
    tx.execute("UPDATE source_records SET source_state=CASE WHEN agent_id IN (SELECT id FROM live_work_owner) THEN 'live' ELSE 'retired' END
      WHERE source=? AND kind LIKE 'conversation-%'
        AND source_state IS NOT CASE WHEN agent_id IN (SELECT id FROM live_work_owner) THEN 'live' ELSE 'retired' END",
        [source.as_str()])?;
    tx.execute_batch("DROP TABLE live_work_owner;")?;
    Ok(())
}

/// Retain verified provenance if Git later expires its reflog.
pub fn save_commits(tx: &Transaction<'_>, observed: &[WorkCommit]) -> Result<Vec<WorkCommit>> {
    let mut save = tx.prepare_cached(
        "INSERT INTO work_commits VALUES(?,?,?)
        ON CONFLICT(repo,commit_id) DO UPDATE SET payload=excluded.payload",
    )?;
    for row in observed {
        save.execute(params![row.repo, row.commit, serde_json::to_string(row)?])?;
    }
    let mut rows = tx.prepare_cached("SELECT payload FROM work_commits ORDER BY repo,commit_id")?;
    rows.query_map([], |row| row.get::<_, String>(0))?
        .map(|row| Ok(serde_json::from_str(&row?)?))
        .collect()
}

/// What one Pool observer collection saw, so an empty link set stays explainable.
///
/// Present in a build report only when the Pool source ran; a failed collection fails
/// the build instead of producing a health record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolHealth {
    /// The observer answered and its inventory was read completely.
    pub reachable: bool,
    /// Pools in the observer's retained inventory.
    pub pools_seen: usize,
    /// Pools selected by explicit ID or by a verified workspace seat.
    pub pools_in_scope: usize,
    /// Selected pools with at least one seat proven to a workspace Run lineage.
    pub pools_linked: usize,
    /// Proven seats across all linked pools.
    pub seats_linked: usize,
    /// Run-side seat admissions for workspace lineages.
    pub run_attestations: usize,
    /// Admissions naming another Pool store than the one observed.
    pub run_attestations_other_store: usize,
    /// Admissions for this store whose pool the observer no longer retains.
    pub run_attestations_missing_pool: usize,
}

/// Build coverage counters for durable work records.
#[derive(Default, Serialize, Deserialize)]
pub struct Coverage {
    /// Distinct Run lineages with archived conversation text.
    pub lineages: usize,
    /// Distinct pools with archived prose.
    pub pools: usize,
    /// Number of excerpts per conversation role.
    pub messages: std::collections::BTreeMap<String, usize>,
    /// Unavailable or incomplete transcript captures encountered this refresh.
    pub unavailable: usize,
    /// Verified commit attribution edges published this refresh.
    pub produced_by: usize,
    /// Grounded discussion edges published this refresh.
    pub discussed_in: usize,
}

/// Populate graph links after the staged nodes and historical changes are available.
pub fn link(
    tx: &Transaction<'_>,
    commits: &[WorkCommit],
    archive: &[crate::archive::StoredRecord],
    unavailable: usize,
) -> Result<Coverage> {
    use std::collections::BTreeMap;

    let mut coverage = Coverage {
        unavailable,
        ..Coverage::default()
    };
    let mut by_owner = BTreeMap::<(RecordSource, &str), Vec<&Record>>::new();
    for row in archive {
        let row = &row.record;
        let Some(role) = row.kind.strip_prefix("conversation-") else {
            continue;
        };
        let Some(owner) = row.agent_id.as_deref() else {
            continue;
        };
        *coverage.messages.entry(role.to_owned()).or_default() += 1;
        by_owner.entry((row.source, owner)).or_default().push(row);
    }
    let mut anchors = BTreeMap::new();
    for (&(source, owner), excerpts) in &by_owner {
        match source {
            RecordSource::Report => coverage.lineages += 1,
            RecordSource::Pool => coverage.pools += 1,
        }
        let anchor = excerpts.iter().max_by_key(|row| match row.kind.as_str() {
            "conversation-brief" | "conversation-decision" => 2,
            "conversation-orchestrator" | "conversation-proposal" => 1,
            _ => 0,
        });
        if let Some(record) = anchor {
            anchors.insert((source, owner), record.id.as_str());
        }
    }

    let mut edges = tx.prepare_cached(
        "INSERT OR IGNORE INTO edges(src,dst,type,confidence,evidence)
         SELECT a.id,b.id,?3,?4,?5 FROM nodes a,nodes b WHERE a.ref=?1 AND b.ref=?2 AND a.id<>b.id",
    )?;
    let mut sources = tx.prepare_cached(
        "SELECT DISTINCT b.ref,coalesce(b.path,''),b.title
           FROM nodes a JOIN edges e ON e.src=a.id AND e.type='changes' JOIN nodes b ON b.id=e.dst
          WHERE a.ref=? ORDER BY b.ref",
    )?;
    let mut memberships =
        tx.prepare_cached("SELECT DISTINCT pool FROM work_pool_members WHERE lineage=?")?;
    for commit in commits {
        let Some(&anchor) = anchors.get(&(RecordSource::Report, commit.lineage.as_str())) else {
            continue;
        };
        let brief = excerpt_id(
            RecordSource::Report,
            &commit.lineage,
            &format!("{}:brief", commit.execution),
        );
        let anchor = if by_owner[&(RecordSource::Report, commit.lineage.as_str())]
            .iter()
            .any(|row| row.id == brief)
        {
            brief.as_str()
        } else {
            anchor
        };
        let reference = format!("{}@{}", commit.repo, commit.commit);
        coverage.produced_by += edges.execute(params![
            reference,
            anchor,
            "produced_by",
            commit.confidence,
            commit.evidence
        ])?;
        let pools: Vec<String> = memberships
            .query_map([&commit.lineage], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for pool in &pools {
            if let Some(&anchor) = anchors.get(&(RecordSource::Pool, pool)) {
                let proof = format!("{}; observer-confirmed Pool membership", commit.evidence);
                coverage.produced_by += edges.execute(params![
                    reference,
                    anchor,
                    "produced_by",
                    commit.confidence * 0.85,
                    proof
                ])?;
            }
        }
        let changed: Vec<_> = sources
            .query_map([&reference], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let topics = terms(&commit.subject);
        let mut discussions = Vec::new();
        let same_run = by_owner[&(RecordSource::Report, commit.lineage.as_str())]
            .iter()
            .copied();
        let same_pool = pools.iter().flat_map(|pool| {
            by_owner
                .get(&(RecordSource::Pool, pool))
                .into_iter()
                .flatten()
                .copied()
        });
        for row in same_run.chain(same_pool).filter(|row| {
            matches!(
                row.kind.as_str(),
                "conversation-orchestrator"
                    | "conversation-brief"
                    | "conversation-leader"
                    | "conversation-proposal"
                    | "conversation-decision"
                    | "conversation-member"
                    | "conversation-agent"
            )
        }) {
            let at = row.completed_at.unwrap_or(f64::INFINITY);
            if at > commit.at + 15.0 * 60.0 {
                continue;
            }
            let excerpt = terms(&row.body);
            let overlap = topics.intersection(&excerpt).take(7).count();
            let technical = topics
                .intersection(&excerpt)
                .any(|word| technical_term(word));
            let paths: Vec<_> = changed
                .iter()
                .filter(|(_, path, title)| {
                    (!path.is_empty() && row.body.contains(path))
                        || (overlap >= 2
                            && terms(title).intersection(&excerpt).take(2).count() >= 2)
                })
                .collect();
            if overlap >= 2 || technical || !paths.is_empty() {
                let weight = overlap
                    + 2 * usize::from(technical)
                    + 2 * paths.len().min(4)
                    + usize::from(row.kind == "conversation-orchestrator");
                discussions.push((weight, row, paths, overlap));
            }
        }
        discussions
            .sort_by(|(a, left, ..), (b, right, ..)| b.cmp(a).then_with(|| left.id.cmp(&right.id)));
        for (_, row, paths, overlap) in discussions.into_iter().take(3) {
            let proof = format!(
                "corresponding work conversation; {overlap} distinct commit terms and {} matching changed paths or symbols",
                paths.len()
            );
            let confidence = if paths.is_empty() { 0.72 } else { 0.89 };
            coverage.discussed_in += edges.execute(params![
                reference,
                row.id,
                "discussed_in",
                confidence,
                proof
            ])?;
            for (changed, _, _) in paths.into_iter().take(12) {
                coverage.discussed_in +=
                    edges.execute(params![changed, row.id, "discussed_in", confidence, proof])?;
            }
        }
    }
    let mut authorship = tx.prepare_cached(
        "SELECT p.record,min(m.lineage) FROM work_pool_posts p
         JOIN work_pool_members m ON m.pool=p.pool AND m.member=p.member
         GROUP BY p.record HAVING count(DISTINCT m.lineage)=1",
    )?;
    let posts =
        authorship.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in posts {
        let (record, lineage) = row?;
        if let Some(&anchor) = anchors.get(&(RecordSource::Report, lineage.as_str())) {
            edges.execute(params![
                record,
                anchor,
                "authored_by",
                1.0,
                "observer-attested Pool author seat and Run lineage"
            ])?;
        }
    }
    Ok(coverage)
}

fn terms(body: &str) -> BTreeSet<String> {
    body.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|s| (s.len() >= 4 || technical_term(s)) && !s.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_ascii_lowercase)
        .filter(|word| {
            !matches!(
                word.as_str(),
                "that"
                    | "this"
                    | "with"
                    | "from"
                    | "have"
                    | "then"
                    | "when"
                    | "were"
                    | "will"
                    | "only"
                    | "into"
                    | "must"
                    | "make"
                    | "keep"
                    | "work"
                    | "agent"
                    | "memory"
                    | "feat"
                    | "fixed"
                    | "docs"
                    | "chore"
                    | "update"
                    | "build"
                    | "commit"
                    | "should"
                    | "before"
                    | "after"
                    | "change"
                    | "changes"
                    | "changeset"
                    | "remaining"
            )
        })
        .collect()
}

fn technical_term(word: &str) -> bool {
    word.len() >= 3
        && !word.starts_with(['v', 'V'])
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| b.is_ascii_alphabetic())
        && !word.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{archive, store};

    /// Keep a retired steer retrievable and link only the matching lineage and commit.
    #[test]
    fn retired_decision_retains_commit_and_symbol_evidence() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut store = store::writable(&temp.path().join("archive.sqlite"))?;
        let tx = store.transaction()?;
        let redactor = Redactor::with_key(None)?;
        let decision = record(
            Excerpt {
                source: RecordSource::Report,
                owner: "ag-work",
                position: "execution:brief",
                kind: "orchestrator",
                title: "Quantization decision",
                text: "Use int8 vectors in crates/store.rs and keep the probe in f32.",
                at: Some(10.0),
                repo: Some("example".into()),
            },
            &redactor,
        );
        archive::refresh(&tx, RecordSource::Report, &[decision], &BTreeSet::new())?;
        reconcile(&tx, RecordSource::Report, &BTreeSet::new())?;
        let archive = archive::all(&tx)?;
        let stored = &archive[0].record;
        assert_eq!(stored.state, RecordState::Retired);
        assert!(stored.body.contains("keep the probe in f32"));
        tx.execute(
            "INSERT INTO nodes(id,ref,kind,title,path) VALUES(1,'example@0123456789ab','commit','Store int8 vectors',NULL),
             (2,?,'agent report','Quantization decision',NULL),
             (3,'example@0123456789ab:crates/store.rs:1-4','symbol','int8 vectors','crates/store.rs')",
            [&stored.id],
        )?;
        tx.execute("INSERT INTO edges(src,dst,type,confidence,evidence) VALUES(1,3,'changes',1,'commit diff')", [])?;
        let rows = save_commits(
            &tx,
            &[WorkCommit {
                repo: "example".into(),
                commit: "0123456789ab".into(),
                execution: "execution".into(),
                lineage: "ag-work".into(),
                at: 15.0,
                parent: None,
                subject: "Store int8 vectors".into(),
                evidence: "verified worktree commit".into(),
                confidence: 0.98,
            }],
        )?;
        let coverage = link(&tx, &rows, &archive, 0)?;
        assert_eq!(coverage.produced_by, 1);
        assert_eq!(coverage.discussed_in, 2);
        assert_eq!(coverage.messages["orchestrator"], 1);
        assert_eq!(archive::forget(&tx, RecordSource::Report, "ag-work")?, 1);
        assert!(archive::all(&tx)?.is_empty());
        Ok(())
    }
}
