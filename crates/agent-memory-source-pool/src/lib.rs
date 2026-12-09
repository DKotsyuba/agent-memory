//! Import workspace Pool conversations and decisions from the authenticated observer.

mod conversation;
#[cfg(test)]
mod health;

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};

use agent_memory_core::{
    archive::{Record, RecordSource, RecordState, valid_id},
    redact::Redactor,
    source::{SourceBatch, SourcePlugin},
    work::{PoolHealth, SourceState},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const FRAME: usize = 1024 * 1024;
const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
const MAX_PAGES: usize = 1024;
/// Repeat a read this many times when the observer reports a moved fence.
const STALE_RETRIES: usize = 3;

/// Owner-approved Pool endpoint and workspace selection.
pub struct PoolSource<'a> {
    /// Path of the Pool observer, never the mutation socket.
    pub socket: &'a Path,
    /// Expected server effective UID. Defaults to the current user.
    pub peer_uid: Option<u32>,
    /// Discover pools whose public Run bindings match known workspace lineages.
    pub auto: bool,
    /// Exact pool IDs selected for this workspace.
    pub pool_ids: &'a BTreeSet<String>,
    /// Source IDs whose content may never be indexed.
    pub excluded_ids: &'a BTreeSet<String>,
}

impl SourcePlugin for PoolSource<'_> {
    /// Identify the observed content, not the observer's global source revision, which
    /// advances with unrelated Pool bookkeeping and would defeat every unchanged check.
    fn stamp(&self) -> Result<Option<String>> {
        let (current, entries) = self.settled(|| self.enumerate())?;
        let mut digest = Sha256::new();
        digest.update(string(&current, "store_id")?.as_bytes());
        for entry in &entries {
            let pool = &entry["pool"];
            digest.update(
                json!([
                    string(pool, "pool_id")?,
                    number(pool, "revision")?,
                    pool["closed"],
                    entry["completion_id"]
                ])
                .to_string(),
            );
        }
        Ok(Some(format!("{:x}", digest.finalize())))
    }

    fn collect(&self, redactor: &Redactor) -> Result<SourceBatch> {
        self.collect_pools(redactor, None)
    }

    fn collect_work(&self, redactor: &Redactor, known: &SourceState) -> Result<SourceBatch> {
        self.collect_pools(redactor, Some(known))
    }
}

impl PoolSource<'_> {
    /// Read the whole inventory first, under one source fence, before any per-pool work.
    ///
    /// The source revision advances with unrelated Pool activity, often more than once a
    /// second, so a fence held across slow history reads could never be satisfied.
    fn enumerate(&self) -> Result<(Value, Vec<Value>)> {
        let mut cursor = Value::Null;
        let mut fence: Option<Value> = None;
        let mut entries = Vec::new();
        for _ in 0..MAX_PAGES {
            let page = self.inventory(&cursor)?;
            let current = source(&page)?;
            ensure!(
                fence.get_or_insert_with(|| current.clone()) == current,
                "Pool inventory changed mid-read"
            );
            entries.extend_from_slice(items(&page, "pools")?);
            if !more(&page)? {
                return Ok((current.clone(), entries));
            }
            let next = &page["next_cursor"];
            ensure!(
                next.is_object() && next != &cursor,
                "invalid Pool inventory continuation"
            );
            cursor = next.clone();
        }
        bail!("Pool inventory exceeded its pagination limit")
    }

    /// Run `read`, repeating it when the observer reports that a fenced page or pool moved.
    fn settled<T>(&self, mut read: impl FnMut() -> Result<T>) -> Result<T> {
        let mut retries = 0;
        loop {
            match read() {
                Err(error) if retries < STALE_RETRIES && is_stale(&error) => retries += 1,
                other => return other,
            }
        }
    }

    fn collect_pools(
        &self,
        redactor: &Redactor,
        known: Option<&SourceState>,
    ) -> Result<SourceBatch> {
        self.settled(|| self.collect_once(redactor, known))
    }

    fn collect_once(
        &self,
        redactor: &Redactor,
        known: Option<&SourceState>,
    ) -> Result<SourceBatch> {
        let mut batch = SourceBatch::default();
        let mut records = Vec::new();
        let mut selected = BTreeSet::new();
        let mut health = PoolHealth {
            reachable: true,
            ..PoolHealth::default()
        };
        let mut seen = BTreeSet::new();
        let (current, entries) = self.enumerate()?;
        let store = string(&current, "store_id")?;
        for entry in &entries {
            let pool = &entry["pool"];
            let id = string(pool, "pool_id")?;
            health.pools_seen += 1;
            seen.insert(id.to_owned());
            if self.excluded_ids.contains(id) || !valid_id(id) {
                continue;
            }
            let mut members = Vec::new();
            if let Some(known) = known {
                members = self.workspace_members(entry, id, store, known)?;
            }
            if !self.pool_ids.contains(id) && (!self.auto || members.is_empty()) {
                continue;
            }
            health.pools_linked += usize::from(!members.is_empty());
            health.seats_linked += members.len();
            batch.work_members.extend(members);
            ensure!(
                selected.insert(id.to_owned()),
                "duplicate Pool inventory record"
            );
            let title = string(pool, "name")?;
            let revision = number(pool, "revision")?;
            let kind = entry["kind"].as_str();
            match kind {
                Some("managed") | None => {
                    self.decisions(id, title, revision, redactor, &mut records)?
                }
                Some("chat") => {
                    records.push(self.chat_summary(id, title, revision, pool, redactor)?)
                }
                Some(_) => bail!("unknown Pool kind"),
            }
            if let Some(completion) = entry["completion_id"].as_str() {
                let record = if kind == Some("chat") {
                    self.chat_completion(id, title, completion, redactor)?
                } else {
                    self.completion(id, title, completion, redactor)?
                };
                records.push(record);
            }
            if let Some(known) = known {
                let history = conversation::History {
                    pool: id,
                    title,
                    revision,
                    redactor,
                };
                conversation::archive(self, &history, known, &mut batch, &mut records)?;
            }
        }
        health.pools_in_scope = selected.len();
        if let Some(known) = known {
            attestations(known, store, &seen, &mut health);
        }
        batch.work_pool_health = Some(health);
        batch.records = Some((RecordSource::Pool, records));
        batch.work_present = Some((RecordSource::Pool, selected));
        Ok(batch)
    }
}

impl PoolSource<'_> {
    fn read(&self, operation: &str, kind: &str, params: Value) -> Result<Value> {
        let expected = self
            .peer_uid
            .unwrap_or_else(|| rustix::process::geteuid().as_raw());
        let mut stream = agent_memory_core::source::connect_peer(self.socket, expected)
            .context("authenticate Agent Pool observer")?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let request = json!({"schema_version":1,"operation":operation,"params":params});
        serde_json::to_writer(&mut stream, &request)?;
        stream.write_all(b"\n")?;
        let mut bytes = Vec::new();
        BufReader::new(&stream)
            .take(FRAME as u64 + 1)
            .read_until(b'\n', &mut bytes)?;
        ensure!(
            bytes.len() <= FRAME && bytes.last() == Some(&b'\n'),
            "invalid Agent Pool response frame"
        );
        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid Agent Pool response"))?;
        ensure!(
            body["schema_version"] == 1 && body["kind"] == kind,
            "unexpected Agent Pool response"
        );
        if !body["error"].is_null() {
            if body["error"]["code"] == "unauthorized" {
                bail!("Agent Pool observer denied access");
            }
            // The code is a closed observer enum, never request content.
            let code = body["error"]["code"].as_str().unwrap_or("unknown");
            let code: String = code
                .chars()
                .filter(|c| c.is_ascii_lowercase() || *c == '_')
                .take(32)
                .collect();
            bail!("Agent Pool observer request {operation} could not be completed ({code})");
        }
        body.get("data")
            .filter(|data| data.is_object())
            .cloned()
            .context("missing Agent Pool response data")
    }

    fn inventory(&self, cursor: &Value) -> Result<Value> {
        self.read(
            "inventory_snapshot",
            "inventory_snapshot",
            json!({"filter":"all","limit":10,"cursor":cursor}),
        )
    }

    fn decisions(
        &self,
        pool: &str,
        title: &str,
        revision: u64,
        redactor: &Redactor,
        out: &mut Vec<Record>,
    ) -> Result<()> {
        let mut after = 0;
        for _ in 0..MAX_PAGES {
            let page = self.read(
                "get",
                "pool_detail",
                json!({
                    "pool_id":pool,"section":"decisions","after":after,"expected_revision":revision
                }),
            )?;
            ensure!(
                page["section"] == "decisions",
                "unexpected Pool decision section"
            );
            for decision in items(&page, "decisions")? {
                if decision["state"] != "accepted" {
                    continue;
                }
                let id = string(decision, "proposal_id")?;
                let result = string(decision, "result")?;
                let criteria = string(decision, "criteria")?;
                let body = format!(
                    "Pool {pool}\nProposal {id}\n\n## Accepted result\n{result}\n\n## Criteria\n{criteria}"
                );
                let body = if let Some(size) = decision["snapshot_bytes"].as_u64() {
                    let snapshot = self.read_content(pool, revision, "snapshot", Some(id))?;
                    ensure!(
                        snapshot.len() as u64 == size,
                        "Pool decision snapshot length changed"
                    );
                    format!("{body}\n\n## Snapshot\n{snapshot}")
                } else {
                    body
                };
                out.push(record(
                    pool,
                    "decision",
                    id,
                    &format!("{title} decision"),
                    body,
                    redactor,
                ));
            }
            if !more(&page)? {
                return Ok(());
            }
            after = next_offset(&page, after)?;
        }
        bail!("Pool decision archive exceeded its pagination limit")
    }

    fn chat_summary(
        &self,
        pool: &str,
        title: &str,
        revision: u64,
        row: &Value,
        redactor: &Redactor,
    ) -> Result<Record> {
        let closed = row["closed"]
            .as_bool()
            .context("missing chat lifecycle state")?;
        let purpose = if row["purpose_bytes"].is_u64() {
            self.read_content(pool, revision, "purpose", None)?
        } else {
            string(row, "purpose")?.to_owned()
        };
        // The overview remains retrievable alongside separately archived prose posts.
        let body = format!(
            "Pool {pool}\nRevision {revision}\nState {}\n\n## Chat purpose\n{purpose}",
            if closed { "closed" } else { "open" }
        );
        Ok(record(
            pool,
            "chat-summary",
            pool,
            &format!("{title} chat summary"),
            body,
            redactor,
        ))
    }

    fn read_content(
        &self,
        pool: &str,
        revision: u64,
        field: &str,
        proposal: Option<&str>,
    ) -> Result<String> {
        let mut text = String::new();
        for _ in 0..MAX_PAGES {
            let page = self.read("get", "pool_detail", json!({
                "pool_id":pool,"section":"content","field":field,"after":text.len(),"expected_revision":revision,"proposal_id":proposal
            }))?;
            let content = &page["view"]["content"];
            ensure!(
                page["section"] == "content"
                    && page["view"]["pool"]["pool_id"] == pool
                    && content["field"] == field
                    && number(content, "offset")? == text.len() as u64,
                "unexpected Pool long content page"
            );
            let previous = text.len();
            text.push_str(string(content, "text")?);
            let total = number(content, "total_bytes")?;
            ensure!(
                text.len() <= MAX_PAYLOAD && text.len() as u64 <= total,
                "invalid Pool long content length"
            );
            if !more(&page)? {
                ensure!(text.len() as u64 == total, "incomplete Pool long content");
                return Ok(text);
            }
            ensure!(
                text.len() > previous && next_offset(&page, previous as u64)? == text.len() as u64,
                "invalid Pool long content continuation"
            );
        }
        bail!("Pool long content exceeded its pagination limit")
    }

    /// Archive the observer's frozen chat agreement, whose projection has no external digest.
    fn chat_completion(
        &self,
        pool: &str,
        title: &str,
        id: &str,
        redactor: &Redactor,
    ) -> Result<Record> {
        let page = self.read(
            "completion_get",
            "completion_page",
            json!({
                "pool_id":pool,"completion_id":id,"section":"header","limit":10
            }),
        )?;
        ensure!(
            page["pool_id"] == pool && page["completion_id"] == id && page["version"] == 1,
            "unexpected Pool chat agreement"
        );
        let mut body = format!(
            "Pool {pool}\nCompletion {id}\nProposal {}\n\n## Agreement\n{}",
            string(&page, "proposal_id")?,
            string(&page, "result")?
        );
        for ballot in items(&page, "ballots")? {
            // The complete vote prose comes from the history projection.
            if let (Some(member), Some(choice)) =
                (ballot["member_id"].as_str(), ballot["choice"].as_str())
            {
                body.push_str(&format!("\n- {member}: {choice}"));
            }
        }
        Ok(record(
            pool,
            "completion",
            id,
            &format!("{title} completion"),
            body,
            redactor,
        ))
    }

    fn completion(&self, pool: &str, title: &str, id: &str, redactor: &Redactor) -> Result<Record> {
        let header = self.completion_page(pool, id, "header", &Value::Null)?;
        let digest = string(&header, "record_digest")?;
        ensure!(valid_digest(digest), "invalid Pool completion digest");
        let metadata = &header["header"];
        let mut fields = BTreeMap::new();
        for field in items(metadata, "content")? {
            let name = string(field, "field")?;
            ensure!(valid_id(name), "invalid Pool completion field name");
            if field["present"]
                .as_bool()
                .context("missing Pool completion presence")?
            {
                let total = number(field, "length")?;
                let hash = string(field, "sha256")?;
                ensure!(
                    total <= MAX_PAYLOAD as u64 && valid_digest(hash),
                    "invalid Pool completion field proof"
                );
                ensure!(
                    fields
                        .insert(name.to_owned(), (total, hash.to_owned(), String::new()))
                        .is_none(),
                    "duplicate Pool completion field"
                );
            }
        }
        let mut cursor = Value::Null;
        let mut collected = 0;
        for _ in 0..MAX_PAGES {
            let page = self.completion_page(pool, id, "content", &cursor)?;
            ensure!(
                page["record_digest"] == digest,
                "Pool completion digest changed mid-read"
            );
            for item in items(&page, "items")? {
                let name = string(item, "field")?;
                let (total, hash, text) = fields
                    .get_mut(name)
                    .context("unexpected Pool completion field")?;
                ensure!(
                    item["item"] == "content"
                        && item["sha256"] == hash.as_str()
                        && number(item, "total_bytes")? == *total
                        && number(item, "offset")? == text.len() as u64,
                    "invalid Pool completion content position"
                );
                let fragment = string(item, "text")?;
                collected += fragment.len();
                ensure!(
                    collected <= MAX_PAYLOAD && (text.len() + fragment.len()) as u64 <= *total,
                    "Pool completion exceeded its payload limit"
                );
                text.push_str(fragment);
            }
            if !more(&page)? {
                let mut body = format!(
                    "Pool {pool}\nCompletion {id}\nProposal {}",
                    string(metadata, "proposal_id")?
                );
                for (name, (total, hash, text)) in fields {
                    ensure!(
                        text.len() as u64 == total
                            && format!("{:x}", Sha256::digest(text.as_bytes())) == hash,
                        "Pool completion field failed digest verification"
                    );
                    body.push_str(&format!("\n\n## {name}\n{text}"));
                }
                let mut record = record(
                    pool,
                    "completion",
                    id,
                    &format!("{title} completion"),
                    body,
                    redactor,
                );
                record.digest = digest.into();
                record.digest_kind = "pool-record-sha256";
                return Ok(record);
            }
            let next = &page["next_cursor"];
            ensure!(
                next.is_object()
                    && next != &cursor
                    && next["record_digest"] == digest
                    && next["completion_id"] == id
                    && next["section"] == "content",
                "invalid Pool completion continuation"
            );
            cursor = next.clone();
        }
        bail!("Pool completion exceeded its pagination limit")
    }

    fn completion_page(
        &self,
        pool: &str,
        id: &str,
        section: &str,
        cursor: &Value,
    ) -> Result<Value> {
        let page = self.read(
            "completion_get",
            "completion_page",
            json!({
                "pool_id":pool,"completion_id":id,"section":section,"after":cursor,"limit":10
            }),
        )?;
        ensure!(
            page["pool_id"] == pool
                && page["completion_id"] == id
                && page["section"] == section
                && page["record_version"] == 1
                && page["integrity_algorithm"] == "sha256/c1/agent-mcp/pool/completion/v1"
                && (section != "header" || !more(&page)?),
            "unexpected Pool completion page"
        );
        Ok(page)
    }
}

/// Whether a Run-recorded Pool store ID names the observer's store.
///
/// The observer spells its store as a UUID. Run records the same store as
/// `store_` followed by the UUID's 32 hex digits, so exact comparison would
/// never match a chat seat admission.
pub(crate) fn same_store(recorded: &str, observed: &str) -> bool {
    let canonical = |id: &str| {
        id.strip_prefix("store_")
            .unwrap_or(id)
            .replace('-', "")
            .to_ascii_lowercase()
    };
    !observed.is_empty() && canonical(recorded) == canonical(observed)
}

/// Explain, from Run's seat admissions alone, why a workspace may have no linked pool.
fn attestations(
    known: &SourceState,
    store: &str,
    seen: &BTreeSet<String>,
    health: &mut PoolHealth,
) {
    let mut missing = BTreeSet::new();
    for binding in &known.pool_bindings {
        health.run_attestations += 1;
        if !same_store(&binding.store, store) {
            health.run_attestations_other_store += 1;
        } else if !seen.contains(&binding.member.pool) {
            missing.insert(binding.member.pool.as_str());
        }
    }
    health.run_attestations_missing_pool = missing.len();
}

/// Whether the observer refused a request because the pool or inventory page had moved.
fn is_stale(error: &anyhow::Error) -> bool {
    error.to_string().ends_with("(stale)")
}

fn source(page: &Value) -> Result<&Value> {
    let source = &page["source"];
    string(source, "store_id")?;
    string(source, "read_epoch")?;
    string(source, "revision")?.parse::<u64>()?;
    Ok(source)
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("missing Pool {key}"))
}

fn number(value: &Value, key: &str) -> Result<u64> {
    value[key]
        .as_u64()
        .with_context(|| format!("missing Pool {key}"))
}

fn items<'a>(value: &'a Value, key: &str) -> Result<&'a [Value]> {
    let rows = value[key]
        .as_array()
        .with_context(|| format!("missing Pool {key}"))?;
    if let Some(returned) = value["returned"].as_u64() {
        ensure!(returned == rows.len() as u64, "invalid Pool page row count");
    }
    Ok(rows)
}

fn more(page: &Value) -> Result<bool> {
    page["has_more"]
        .as_bool()
        .context("missing Pool pagination state")
}

fn next_offset(page: &Value, previous: u64) -> Result<u64> {
    let next = string(page, "cursor")?.parse::<u64>()?;
    ensure!(next > previous, "Pool cursor did not advance");
    Ok(next)
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn record(
    pool: &str,
    kind: &str,
    external: &str,
    title: &str,
    body: String,
    redactor: &Redactor,
) -> Record {
    let key = format!(
        "{:x}",
        Sha256::digest(format!("{pool}\0{kind}\0{external}").as_bytes())
    );
    let digest = format!("{:x}", Sha256::digest(body.as_bytes()));
    Record {
        source: RecordSource::Pool,
        id: format!("pool-{kind}-{key}"),
        agent_id: Some(pool.into()),
        kind: kind.into(),
        digest,
        digest_kind: "pool-projection-sha256",
        completed_at: None,
        title: redactor.text(title),
        body: Arc::from(redactor.text(&body)),
        repo: None,
        state: RecordState::Live,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixListener, thread, time::Instant};

    /// Exercise the actual observer framing, archived record selection, and verified split text.
    #[test]
    fn observer_archives_selected_records() -> Result<()> {
        let temp = tempfile::Builder::new().prefix("p").tempdir()?;
        let socket = temp.path().join("s");
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let pools = BTreeSet::from(["example".into(), "chat".into()]);
        let excluded = BTreeSet::new();
        let plugin = PoolSource {
            socket: &socket,
            peer_uid: None,
            pool_ids: &pools,
            auto: false,
            excluded_ids: &excluded,
        };
        thread::scope(|scope| {
            let fixture = scope.spawn(|| fixture(&listener));
            let result = plugin.collect(&Redactor::with_key(None)?);
            fixture
                .join()
                .map_err(|_| anyhow::anyhow!("Pool observer fixture panicked"))??;
            let batch = result?;
            let (_, payloads) = batch.records.context("missing pool records")?;
            assert_eq!(payloads.len(), 3);
            let records: BTreeMap<_, _> = payloads
                .iter()
                .map(|record| (record.kind.as_str(), record))
                .collect();
            assert!(records["decision"].body.contains("Run smoke tests"));
            assert!(records["chat-summary"].body.contains("Task discussion"));
            assert!(records["completion"].body.contains("Pass ✓"));
            assert_eq!(records["completion"].digest, "a".repeat(64));
            let mut store =
                agent_memory_core::store::writable(&temp.path().join("archive.sqlite"))?;
            let tx = store.transaction()?;
            agent_memory_core::archive::refresh(
                &tx,
                RecordSource::Pool,
                &payloads,
                &BTreeSet::new(),
            )?;
            agent_memory_core::archive::refresh(&tx, RecordSource::Pool, &[], &BTreeSet::new())?;
            let id = &records["completion"].id;
            let stored = agent_memory_core::archive::get(&tx, RecordSource::Pool, id)?
                .context("missing retired completion")?;
            assert_eq!(stored.state, RecordState::Retired);
            assert_eq!(stored.digest_kind, "pool-record-sha256");
            assert!(stored.body.contains("Pass ✓"));
            let archived = agent_memory_core::archive::all(&tx)?;
            assert_eq!(archived.len(), 3);
            let chunks = agent_memory_core::archive::report_chunks(&tx, &archived)?;
            assert!(
                chunks
                    .iter()
                    .all(|chunk| chunk.source.as_str() == "pool" && chunk.record_id.is_some())
            );
            Ok(())
        })
    }

    fn fixture(listener: &UnixListener) -> Result<()> {
        let inventory = json!({
            "source":{"store_id":"fixture","read_epoch":"fixture","revision":"7"},
            "has_more":false,"returned":3,"pools":[
              {"kind":"chat","pool":{"pool_id":"chat","name":"Chat","purpose":"Task discussion","closed":false,"revision":7}},
              {"kind":"managed","completion_id":"done","pool":{"pool_id":"example","name":"Example","revision":4}},
              {"kind":"managed","pool":{"pool_id":"unrelated","name":"Foreign","revision":2}}
            ]
        });
        let digest = "a".repeat(64);
        let text = "Pass ✓";
        let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
        let mut prior = None;
        for _ in 0..5 {
            let deadline = Instant::now() + Duration::from_secs(3);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request)?;
            let request: Value = serde_json::from_str(&request)?;
            let params = &request["params"];
            let (kind, data) = match request["operation"].as_str() {
                Some("inventory_snapshot") => ("inventory_snapshot", inventory.clone()),
                Some("get") => {
                    assert_eq!(params["pool_id"], "example");
                    assert_eq!(params["expected_revision"], 4);
                    (
                        "pool_detail",
                        json!({
                            "section":"decisions","returned":2,"has_more":false,"decisions":[
                                {"proposal_id":"accepted","result":"Run smoke tests","criteria":"Green","state":"accepted"},
                                {"proposal_id":"pending","result":"Draft only","state":"open"}
                            ]
                        }),
                    )
                }
                Some("completion_get") => {
                    assert_eq!(params["pool_id"], "example");
                    assert_eq!(params["completion_id"], "done");
                    let section = string(params, "section")?;
                    let (header, items, next) = if section == "header" {
                        (
                            json!({"proposal_id":"accepted","content":[
                                {"field":"result","present":true,"length":text.len(),"sha256":hash}
                            ]}),
                            vec![],
                            Value::Null,
                        )
                    } else {
                        let after = &params["after"];
                        let (offset, part, next) = if after.is_null() {
                            let next = json!({"completion_id":"done","record_digest":digest,"section":"content","position":1});
                            prior = Some(next.clone());
                            (0, "Pass ", next)
                        } else {
                            assert_eq!(Some(after), prior.as_ref());
                            (5, "✓", Value::Null)
                        };
                        (
                            Value::Null,
                            vec![json!({"item":"content","field":"result","offset":offset,
                            "total_bytes":text.len(),"sha256":hash,"text":part})],
                            next,
                        )
                    };
                    (
                        "completion_page",
                        json!({"pool_id":"example","completion_id":"done","record_version":1,
                        "integrity_algorithm":"sha256/c1/agent-mcp/pool/completion/v1",
                        "section":section,"record_digest":digest,"header":header,"returned":items.len(),
                        "items":items,"has_more":!next.is_null(),"next_cursor":next}),
                    )
                }
                _ => bail!("unexpected Pool fixture operation"),
            };
            serde_json::to_writer(
                &mut stream,
                &json!({"schema_version":1,"kind":kind,"data":data}),
            )?;
            stream.write_all(b"\n")?;
        }
        Ok(())
    }
}
