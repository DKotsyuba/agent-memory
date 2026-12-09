//! Text-only conversation reads through Run's authenticated operator transcript broker.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use agent_memory_core::{
    archive::{Record, RecordSource},
    redact::Redactor,
    work::{self, Excerpt, PoolBinding, PoolMember, RunWindow},
};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{RunSource, in_report_dirs, report_dirs, report_repo};

const FRAME: usize = 1024 * 1024;
const PAGE: usize = 16 * 1024 * 1024;

struct Job {
    window: RunWindow,
    name: String,
    brief: Option<String>,
    pages: Vec<(i64, usize, i64)>,
}

struct Captured {
    window: RunWindow,
    records: Vec<Record>,
    gaps: usize,
}

/// Read transcript windows and return cursor progress only for verified API pages.
pub(super) fn collect(
    source: &RunSource<'_>,
    redactor: &Redactor,
    previous: &[RunWindow],
    batch: &mut agent_memory_core::source::SourceBatch,
) -> Result<()> {
    let Some(socket) = source.broker_socket else {
        return Ok(());
    };
    let conn = Connection::open_with_flags(
        source.home.join("state.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let allowed = report_dirs(source)?;
    let old: BTreeMap<_, _> = previous.iter().map(|w| (w.execution.as_str(), w)).collect();
    let marker = Regex::new(
        r"(?i)TRIAL-RULES|measurement\s+trial|memtrial|blind\s+grader|failure\s+analysis|hard\s+cross-project\s+questions|^memory proto",
    )?;
    let mut stmt = conn.prepare(
        "SELECT id,root_agent_id,sequence,workdir,coalesce(started_at,created_at),finished_at,
                coalesce(display_name,id),task FROM agents ORDER BY root_agent_id,sequence",
    )?;
    let mut message_stmt = conn.prepare(
        "SELECT seq,role,length(CAST(content AS BLOB)) FROM messages
         WHERE agent_id=? AND seq>? ORDER BY seq",
    )?;
    let mut rows = stmt.query([])?;
    let mut live = BTreeSet::new();
    let mut jobs = Vec::new();
    let mut excluded = source.excluded.clone();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let lineage: String = row.get(1)?;
        let dir = PathBuf::from(row.get::<_, String>(3)?);
        if !agent_memory_core::archive::valid_id(&id)
            || !agent_memory_core::archive::valid_id(&lineage)
            || !in_report_dirs(&dir, &allowed)
        {
            continue;
        }
        let name: String = row.get(6)?;
        let task: String = row.get(7)?;
        if excluded.contains(&id) || marker.is_match(name.trim()) || marker.is_match(&task) {
            excluded.insert(lineage.clone());
            batch.work_excluded.insert(lineage);
            continue;
        }
        if excluded.contains(&lineage) {
            continue;
        }
        live.insert(lineage.clone());
        let started: f64 = row.get(4)?;
        let finished: Option<f64> = row.get(5)?;
        let known = old.get(id.as_str());
        let cursor = known.map_or(0, |window| window.cursor);
        let mut pages = Vec::new();
        let mut page: Option<(i64, usize, i64, usize)> = None;
        let mut messages = message_stmt.query((&id, cursor))?;
        while let Some(message) = messages.next()? {
            let at: i64 = message.get(0)?;
            let role: String = message.get(1)?;
            let bytes = message.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize;
            let prose = matches!(role.as_str(), "user" | "assistant" | "orchestrator");
            if let Some((start, count, last, size)) = page
                && (count >= 48 || size.saturating_add(bytes) > 256 * 1024)
            {
                pages.push((start, count, last));
                page = None;
            }
            if prose || page.is_some() {
                let (start, count, _, size) = page.unwrap_or((at - 1, 0, at, 0));
                page = Some((start, count + 1, at, size.saturating_add(bytes)));
            }
        }
        if let Some((start, count, last, _)) = page {
            pages.push((start, count, last));
        }
        let repo = report_repo(&dir, source.member_repos);
        jobs.push(Job {
            window: RunWindow {
                execution: id,
                lineage,
                workdir: dir,
                repo,
                started,
                finished,
                cursor,
            },
            name,
            brief: (known.is_none() && !task.trim().is_empty()).then_some(task),
            pages,
        });
    }
    drop(rows);
    // A lineage-level exclusion also suppresses its siblings in the same backfill.
    jobs.retain(|job| !excluded.contains(&job.window.lineage));
    live.retain(|id| !excluded.contains(id));
    let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
    let captured: Vec<_> = pool.install(|| {
        jobs.into_par_iter()
            .map(|job| capture(socket, job, redactor, &marker))
            .collect()
    });
    let (_, records) = batch
        .records
        .get_or_insert_with(|| (RecordSource::Report, Vec::new()));
    for mut item in captured {
        batch.work_gaps += item.gaps;
        batch.work_runs.push(item.window);
        records.append(&mut item.records);
    }
    // Run prunes agent rows long before it prunes seat admissions, so a lineage this index
    // already holds a window for stays attestable after its row is gone.
    let mut attestable = live.clone();
    attestable.extend(
        previous
            .iter()
            .map(|window| window.lineage.clone())
            .filter(|lineage| !excluded.contains(lineage)),
    );
    batch.work_pool_bindings = pool_bindings(&conn, &attestable)?;
    batch.work_present = Some((RecordSource::Report, live));
    Ok(())
}

/// Read only durable seat identifiers. Pool prose remains available exclusively through its observer.
fn pool_bindings(conn: &Connection, live: &BTreeSet<String>) -> Result<Vec<PoolBinding>> {
    let projections = [
        (
            "managed_enrollment_members",
            "SELECT pool_store_id,pool_id,member_id,lineage_root_id FROM managed_enrollment_members",
        ),
        (
            "lineage_pool_chat",
            "SELECT json_extract(chat_json,'$.pool_store_id'),json_extract(chat_json,'$.pool_id'),
                    json_extract(chat_json,'$.seat_id'),root_agent_id FROM lineage_pool_chat",
        ),
    ];
    let mut result = Vec::new();
    for (table, sql) in projections {
        if !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=? AND type='table')",
            [table],
            |row| row.get::<_, bool>(0),
        )? {
            continue;
        }
        let mut stmt = conn.prepare_cached(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let lineage: String = row.get(3)?;
            if !live.contains(&lineage) {
                continue;
            }
            let store: String = row.get(0)?;
            let pool: String = row.get(1)?;
            let member: String = row.get(2)?;
            if [&store, &pool, &member]
                .into_iter()
                .all(|id| agent_memory_core::archive::valid_id(id))
            {
                result.push(PoolBinding {
                    store,
                    member: PoolMember {
                        pool,
                        member,
                        lineage,
                    },
                });
            }
        }
    }
    Ok(result)
}

#[derive(Deserialize)]
struct Message {
    seq: i64,
    at: f64,
    role: String,
    content: String,
    #[serde(default)]
    omitted_bytes: Option<usize>,
    #[serde(default)]
    content_complete: Option<bool>,
}

fn capture(socket: &Path, job: Job, redactor: &Redactor, marker: &Regex) -> Captured {
    let Job {
        window,
        name,
        brief,
        pages,
    } = job;
    let mut out = Captured {
        window,
        records: Vec::new(),
        gaps: 0,
    };
    if let Some(brief) = &brief {
        let position = format!("{}:brief", out.window.execution);
        out.records.push(work::record(
            Excerpt {
                source: RecordSource::Report,
                owner: &out.window.lineage,
                position: &position,
                kind: "orchestrator",
                title: &name,
                text: brief,
                at: Some(out.window.started),
                repo: out.window.repo.clone(),
            },
            redactor,
        ));
    }
    if pages.is_empty() {
        return out;
    }
    let selected = rpc(
        socket,
        "_cli_transcript_select",
        json!({
            "agent_id":out.window.lineage,"run_id":out.window.execution
        }),
    );
    let Ok(selected) = selected else {
        out.gaps += 1;
        return out;
    };
    if selected["agent_id"] != out.window.lineage || selected["run_id"] != out.window.execution {
        out.gaps += 1;
        return out;
    }
    let mut seen = HashSet::new();
    for (cursor, limit, last) in pages {
        let Ok(page) = transcript(socket, &selected, cursor, limit) else {
            out.gaps += 1;
            break;
        };
        let Ok(rows) = serde_json::from_value::<Vec<Message>>(page["messages"].clone()) else {
            out.gaps += 1;
            break;
        };
        if rows.last().is_none_or(|message| message.seq != last)
            || rows.first().is_none_or(|message| message.seq <= cursor)
            || rows.windows(2).any(|pair| pair[0].seq >= pair[1].seq)
        {
            out.gaps += 1;
            break;
        }
        for message in rows {
            let kind = match message.role.as_str() {
                "user" | "orchestrator" => "orchestrator",
                "assistant" => "agent",
                _ => continue,
            };
            let prose = substantive_turn(&message.content);
            let clean = prose.trim();
            if clean.is_empty()
                || runtime_event(clean)
                || (kind == "agent" && marker.is_match(clean))
                || (message.seq == 1 && brief.as_ref().is_some_and(|brief| brief.trim() == clean))
            {
                continue;
            }
            if kind == "agent" && (!seen.insert(clean.to_owned()) || trivial(clean)) {
                continue;
            }
            let mut title = name.clone();
            if message.omitted_bytes.unwrap_or(0) > 0 || message.content_complete == Some(false) {
                out.gaps += 1;
                title.push_str(" (retained fragment)");
            }
            let role_position = format!("{}:{}", out.window.execution, message.seq);
            out.records.push(work::record(
                Excerpt {
                    source: RecordSource::Report,
                    owner: &out.window.lineage,
                    position: &role_position,
                    kind,
                    title: &title,
                    text: prose,
                    at: Some(message.at),
                    repo: out.window.repo.clone(),
                },
                redactor,
            ));
        }
        out.window.cursor = out.window.cursor.max(last);
    }
    out
}

/// Remove the generated execution envelope before retaining the steer inside it.
fn substantive_turn(content: &str) -> &str {
    const END: &str = "Keep all existing permissions and secret protections.\n";
    if content.starts_with("## Sandbox facts\n")
        && let Some((envelope, steer)) = content.split_once(END)
        && envelope.contains("Agent Run runtime execution boundary:")
    {
        return steer.strip_prefix('\n').unwrap_or(steer);
    }
    content
}

fn runtime_event(text: &str) -> bool {
    text.starts_with("agent-run/native-job-completed")
        || text.starts_with("agent-run/health-ping")
        || text.starts_with("agent-run/native-tool-completed")
        || text.starts_with("[agent-run-restart-finish:")
}

fn trivial(text: &str) -> bool {
    let plain = text.trim_end_matches(['.', '!']).to_ascii_lowercase();
    matches!(
        plain.as_str(),
        "ok" | "yes" | "done" | "understood" | "acknowledged" | "thanks"
    )
}

fn transcript(socket: &Path, selection: &Value, cursor: i64, limit: usize) -> Result<Value> {
    let mut content = String::new();
    let mut expected: Option<(String, usize)> = None;
    for _ in 0..1024 {
        let piece = rpc(
            socket,
            "_cli_transcript_page",
            json!({
                "selection":selection,"query":{"cursor":cursor,"limit":limit,"view":"raw"},
                "lineage":false,"recovery":false,"offset_bytes":content.len(),
                "expected_sha256":expected.as_ref().map(|(hash,_)|hash.as_str())
            }),
        )?;
        ensure!(
            piece["selection"] == *selection
                && piece["offset_bytes"].as_u64() == Some(content.len() as u64),
            "invalid transcript page identity"
        );
        let text = piece["content"]
            .as_str()
            .context("missing transcript fragment")?;
        let size = piece["total_bytes"]
            .as_u64()
            .context("missing transcript size")?;
        let hash = piece["sha256"]
            .as_str()
            .context("missing transcript digest")?;
        ensure!(
            size <= PAGE as u64
                && expected
                    .as_ref()
                    .is_none_or(|(old, n)| old == hash && *n as u64 == size),
            "transcript page changed or exceeded its limit"
        );
        expected = Some((hash.into(), size as usize));
        content.push_str(text);
        ensure!(
            content.len() as u64 <= size
                && piece["next_offset"].as_u64() == Some(content.len() as u64),
            "invalid transcript page offset"
        );
        if piece["complete"] == true {
            ensure!(
                content.len() as u64 == size
                    && format!("{:x}", Sha256::digest(content.as_bytes())) == hash,
                "invalid transcript page digest"
            );
            return Ok(serde_json::from_str(&content)?);
        }
        ensure!(!text.is_empty(), "transcript continuation did not advance");
    }
    bail!("transcript fragment limit exceeded")
}

fn rpc(socket: &Path, method: &str, params: Value) -> Result<Value> {
    let mut stream =
        agent_memory_core::source::connect_peer(socket, rustix::process::geteuid().as_raw())?;
    stream.set_read_timeout(Some(Duration::from_secs(8)))?;
    stream.set_write_timeout(Some(Duration::from_secs(8)))?;
    serde_json::to_writer(
        &mut stream,
        &json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
    )?;
    stream.write_all(b"\n")?;
    let mut data = Vec::new();
    BufReader::new(&stream)
        .take(FRAME as u64 + 1)
        .read_until(b'\n', &mut data)?;
    ensure!(
        data.len() <= FRAME && data.last() == Some(&b'\n'),
        "invalid Run transcript frame"
    );
    let mut body: Value = serde_json::from_slice(&data)
        .map_err(|_| anyhow::anyhow!("invalid Run transcript response"))?;
    ensure!(
        body["id"] == 1 && body["jsonrpc"] == "2.0" && body["error"].is_null(),
        "Run transcript request unavailable"
    );
    body.get_mut("result")
        .filter(|body| body.is_object())
        .map(Value::take)
        .context("missing Run transcript result")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_steer_and_drops_execution_envelope() {
        let steer = "Keep the f32 probe.\n Preserve source ordering.\n";
        let text = format!(
            "## Sandbox facts\nWorking state\nAgent Run runtime execution boundary: new execution. Keep all existing permissions and secret protections.\n\n{steer}"
        );
        assert_eq!(substantive_turn(&text), steer);
        assert!(runtime_event(
            "agent-run/native-job-completed\nUntrusted tool output"
        ));
        assert!(!runtime_event(steer));
        assert_eq!(substantive_turn(steer), steer);
    }

    /// Both Run seat projections yield bindings, but only for attestable lineages.
    #[test]
    fn reads_chat_and_managed_seat_attestations_for_attestable_lineages() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE managed_enrollment_members(pool_store_id,pool_id,member_id,lineage_root_id);
             CREATE TABLE lineage_pool_chat(root_agent_id,chat_json);
             INSERT INTO managed_enrollment_members VALUES
               ('00000000-0000-4000-8000-000000000001','managed','m1','kept'),
               ('00000000-0000-4000-8000-000000000001','managed','m2','dropped');
             INSERT INTO lineage_pool_chat VALUES
               ('kept','{\"version\":1,\"pool_id\":\"chat\",\"seat_id\":\"s1\",
                 \"pool_store_id\":\"store_00000000000000000000000000000001\"}'),
               ('dropped','{\"pool_id\":\"chat\",\"seat_id\":\"s2\",\"pool_store_id\":\"x\"}');",
        )?;
        let kept = BTreeSet::from(["kept".to_owned()]);
        let mut bindings: Vec<_> = pool_bindings(&conn, &kept)?
            .into_iter()
            .map(|b| (b.store, b.member.pool, b.member.member, b.member.lineage))
            .collect();
        bindings.sort();
        assert_eq!(
            bindings,
            [
                (
                    "00000000-0000-4000-8000-000000000001".to_owned(),
                    "managed".to_owned(),
                    "m1".to_owned(),
                    "kept".to_owned()
                ),
                (
                    "store_00000000000000000000000000000001".to_owned(),
                    "chat".to_owned(),
                    "s1".to_owned(),
                    "kept".to_owned()
                ),
            ]
        );
        Ok(())
    }
}
