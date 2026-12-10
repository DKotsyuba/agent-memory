use std::collections::BTreeMap;

use agent_memory_core::{
    archive::{Record, RecordSource, valid_id},
    redact::Redactor,
    source::SourceBatch,
    work::{self, Excerpt, PoolMember, PoolPost, SourceState},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::{MAX_PAGES, MAX_PAYLOAD, PoolSource, more, next_offset, number, string, valid_digest};

impl PoolSource<'_> {
    /// Resolve only bindings attested by the observer or retained from a prior observation.
    pub(super) fn workspace_members(
        &self,
        entry: &Value,
        pool: &str,
        store: &str,
        known: &SourceState,
    ) -> Result<Vec<PoolMember>> {
        let lineages: BTreeMap<_, _> = known
            .runs
            .iter()
            .flat_map(|run| {
                [
                    (run.execution.as_str(), run.lineage.as_str()),
                    (run.lineage.as_str(), run.lineage.as_str()),
                ]
            })
            .collect();
        let direct_admissions = known.pool_bindings.iter().filter(|binding| {
            super::same_store(&binding.store, store)
                && binding.member.pool == pool
                && lineages.contains_key(binding.member.lineage.as_str())
        });
        let mut bindings = BTreeMap::new();
        for binding in direct_admissions {
            bindings.insert(
                binding.member.member.clone(),
                binding.member.lineage.clone(),
            );
        }
        for row in entry["roster"].as_array().into_iter().flatten() {
            if let (Some(member), Some(run)) =
                (row["member_id"].as_str(), row["run_agent_id"].as_str())
            {
                bindings.insert(member.to_owned(), run.to_owned());
            }
        }
        // Managed completions freeze canonical roots, including seats gone from the roster.
        if entry["kind"] == "managed"
            && let Some(id) = entry["completion_id"].as_str()
        {
            binding_facts(self, pool, id, &mut bindings)?;
        }
        let direct = bindings.into_iter().filter_map(|(member, run)| {
            let lineage = lineages.get(run.as_str())?;
            valid_id(&member).then(|| PoolMember {
                pool: pool.into(),
                member,
                lineage: (*lineage).into(),
            })
        });
        let saved = known.members.iter().filter(|binding| {
            binding.pool == pool && lineages.contains_key(binding.lineage.as_str())
        });
        Ok(direct
            .chain(saved.map(|binding| PoolMember {
                pool: binding.pool.clone(),
                member: binding.member.clone(),
                lineage: binding.lineage.clone(),
            }))
            .collect())
    }
}

fn binding_facts(
    source: &PoolSource<'_>,
    pool: &str,
    id: &str,
    bindings: &mut BTreeMap<String, String>,
) -> Result<()> {
    let mut cursor = Value::Null;
    let mut digest = None;
    for _ in 0..MAX_PAGES {
        let page = source.completion_page(pool, id, "run_facts", &cursor)?;
        let observed = string(&page, "record_digest")?;
        ensure!(
            valid_digest(observed) && digest.get_or_insert_with(|| observed.to_owned()) == observed,
            "Pool membership proof changed between pages"
        );
        for item in super::items(&page, "items")? {
            if item["item"] == "target" && item["entry"] == "target" {
                bindings.insert(
                    string(item, "member_id")?.into(),
                    string(item, "canonical_root")?.into(),
                );
            }
        }
        if !more(&page)? {
            return Ok(());
        }
        let next = &page["next_cursor"];
        ensure!(
            next.is_object()
                && next != &cursor
                && next["record_digest"] == observed
                && next["completion_id"] == id
                && next["section"] == "run_facts",
            "invalid Pool membership continuation"
        );
        cursor = next.clone();
    }
    bail!("Pool membership exceeded its pagination limit")
}

/// Revision-fenced context shared across an observer history read.
pub(super) struct History<'a> {
    pub pool: &'a str,
    pub title: &'a str,
    pub revision: u64,
    pub redactor: &'a Redactor,
}

pub(super) fn archive(
    observer: &PoolSource<'_>,
    history: &History<'_>,
    known: &SourceState,
    batch: &mut SourceBatch,
    records: &mut Vec<Record>,
) -> Result<()> {
    let History { pool, revision, .. } = *history;
    let mut after = known.pool_cursors.get(pool).copied().unwrap_or(0);
    let mut position = after;
    let mut partial: Option<(String, usize, usize, Value, String)> = None;
    for _ in 0..MAX_PAGES {
        let page = observer.read(
            "get",
            "pool_detail",
            json!({
                "pool_id":pool,"section":"history","direction":"forward","after":after.to_string(),
                "expected_revision":revision
            }),
        )?;
        ensure!(
            page["section"] == "history" && page["view"]["pool"]["pool_id"] == pool,
            "unexpected Pool history page"
        );
        for event in super::items(&page["view"], "events")? {
            let event_id = if let Some(id) = event["event_id_exact"].as_str() {
                id.parse()?
            } else {
                number(event, "event_id")?
            };
            ensure!(event_id > position, "Pool events out of order");
            position = event_id;
            let part = event["part_index"].as_u64().unwrap_or(0) as usize;
            if part == 1 {
                ensure!(partial.is_none(), "overlapping Pool post fragments");
                let count = number(event, "part_count")? as usize;
                ensure!(
                    (2..=MAX_PAGES).contains(&count),
                    "invalid Pool fragment count"
                );
                partial = Some((
                    string(event, "message_event_id")?.to_owned(),
                    1,
                    count,
                    event.clone(),
                    string(event, "body")?.to_owned(),
                ));
            } else if part > 1 {
                let (id, seen, count, first, text) =
                    partial.as_mut().context("missing Pool post fragment")?;
                ensure!(
                    event["kind"] == "message_part"
                        && event["message_event_id"] == id.as_str()
                        && part == *seen + 1
                        && part <= *count
                        && number(event, "part_count")? as usize == *count
                        && first["author"] == event["author"],
                    "invalid Pool post fragment"
                );
                text.push_str(string(event, "body")?);
                ensure!(text.len() <= MAX_PAYLOAD, "Pool post too large");
                *seen = part;
                if part == *count {
                    let (id, _, _, first, text) = partial.take().context("missing Pool post")?;
                    capture(history, &id, &first, &text, batch, records);
                }
            } else {
                ensure!(partial.is_none(), "incomplete Pool post");
                capture(
                    history,
                    &event_id.to_string(),
                    event,
                    string(event, "body")?,
                    batch,
                    records,
                );
            }
        }
        if !more(&page)? {
            ensure!(partial.is_none(), "incomplete Pool post");
            batch.work_pool_cursors.push((pool.to_owned(), position));
            return Ok(());
        }
        after = next_offset(&page, after)?;
    }
    bail!("Pool history exceeded its pagination limit")
}

fn capture(
    history: &History<'_>,
    id: &str,
    event: &Value,
    text: &str,
    batch: &mut SourceBatch,
    records: &mut Vec<Record>,
) {
    let History {
        pool,
        title,
        redactor,
        ..
    } = *history;
    let kind = match event["kind"].as_str() {
        Some("proposal_opened") => "proposal",
        Some("proposal_accepted" | "pool_completed" | "agreement_recorded") => "decision",
        Some("vote_recorded" | "vote_check") => "vote",
        Some("message" | "direct_message" | "owner_message") => {
            match event["author"]["kind"].as_str() {
                Some("leader") => "leader",
                Some("member") => "member",
                _ => return,
            }
        }
        _ => return,
    };
    if text.trim().is_empty() {
        return;
    }
    let record = work::record(
        Excerpt {
            source: RecordSource::Pool,
            owner: pool,
            position: id,
            kind,
            title: &format!("{title} · {kind}"),
            text,
            at: event["recorded_at_ms"]
                .as_u64()
                .map(|ms| ms as f64 / 1000.0),
            repo: None,
        },
        redactor,
    );
    if let Some(member) = event["author"]["member_id"]
        .as_str()
        .filter(|id| valid_id(id))
    {
        batch.work_pool_posts.push(PoolPost {
            record: record.id.clone(),
            pool: pool.into(),
            member: member.into(),
        });
    }
    records.push(record);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeSet,
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn discovers_work_pool_and_redacts_a_split_credential() -> Result<()> {
        let temp = tempfile::Builder::new().prefix("wp").tempdir()?;
        let socket = temp.path().join("s");
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let source = PoolSource {
            socket: &socket,
            peer_uid: None,
            auto: true,
            pool_ids: &BTreeSet::new(),
            excluded_ids: &BTreeSet::new(),
        };
        let known = SourceState {
            runs: vec![work::RunWindow {
                execution: "execution".into(),
                lineage: "lineage".into(),
                workdir: "/example".into(),
                repo: None,
                started: 0.0,
                finished: None,
                cursor: 0,
            }],
            pool_bindings: vec![
                work::PoolBinding {
                    store: "fixture".into(),
                    member: PoolMember {
                        pool: "workspace".into(),
                        member: "seat".into(),
                        lineage: "lineage".into(),
                    },
                },
                work::PoolBinding {
                    store: "unrelated-store".into(),
                    member: PoolMember {
                        pool: "foreign".into(),
                        member: "elsewhere".into(),
                        lineage: "lineage".into(),
                    },
                },
            ],
            ..SourceState::default()
        };
        let batch = thread::scope(|scope| {
            let handler = scope.spawn(|| serve_fixture(&listener));
            let collected = agent_memory_core::source::SourcePlugin::collect_work(
                &source,
                &Redactor::with_key(None)?,
                &known,
            );
            handler
                .join()
                .map_err(|_| anyhow::anyhow!("observer fixture panicked"))??;
            collected
        })?;
        let (_, records) = batch.records.context("missing records")?;
        assert_eq!(batch.work_members.len(), 1);
        assert_eq!(batch.work_members[0].lineage, "lineage");
        assert_eq!(batch.work_pool_cursors, [("workspace".into(), 5)]);
        assert_eq!(batch.work_pool_posts.len(), 2);
        let post = records
            .iter()
            .find(|r| r.kind == "conversation-member")
            .context("missing post")?;
        assert!(post.body.contains("Authorization: [REDACTED]"));
        assert!(!post.body.contains("first-half"));
        assert!(!post.body.contains("second-half"));
        assert!(records.iter().any(|r| r.kind == "conversation-decision"));
        assert!(records.iter().any(|r| r.kind == "conversation-proposal"));
        assert!(records.iter().any(|r| r.kind == "conversation-vote"));
        Ok(())
    }

    fn serve_fixture(listener: &UnixListener) -> Result<()> {
        let inventory = json!({
            "source":{"store_id":"fixture","read_epoch":"fixture","revision":"7"},
            "has_more":false,"returned":2,"pools":[
              {"kind":"chat","pool":{"pool_id":"workspace","name":"Work","purpose":"Design","closed":false,"revision":7},
                "roster":[{"member_id":"seat"}]},
              {"kind":"chat","pool":{"pool_id":"foreign","name":"Other","revision":7},
                "roster":[{"run_agent_id":"other","member_id":"elsewhere"}]}
            ]
        });
        let member = json!({"kind":"member","member_id":"seat"});
        let leader = json!({"kind":"leader"});
        let first = json!({"event_id":1,"kind":"message","author":member,"body":"Plan\nAuthorization: Bearer first-half",
            "message_event_id":"1","part_count":2,"part_index":1});
        let second = json!({"event_id":2,"kind":"message_part","author":member,"body":"-second-half",
            "message_event_id":"1","part_count":2,"part_index":2});
        let proposal = json!({"event_id":3,"kind":"proposal_opened","author":leader,"body":"Choose compact vectors"});
        let vote = json!({"event_id":4,"kind":"vote_recorded","author":member,"body":"Verify cosine parity"});
        let accepted =
            json!({"event_id":5,"kind":"proposal_accepted","author":leader,"body":"Adopt int8"});
        for index in 0..3 {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line)?;
            let request: Value = serde_json::from_str(&line)?;
            let (kind, data) = if index == 0 {
                assert_eq!(request["operation"], "inventory_snapshot");
                ("inventory_snapshot", inventory.clone())
            } else {
                assert_eq!(request["params"]["pool_id"], "workspace");
                assert_eq!(request["params"]["direction"], "forward");
                let (events, cursor, has_more) = if index == 1 {
                    assert_eq!(request["params"]["after"], "0");
                    (vec![first.clone()], "1", true)
                } else {
                    assert_eq!(request["params"]["after"], "1");
                    (
                        vec![
                            second.clone(),
                            proposal.clone(),
                            vote.clone(),
                            accepted.clone(),
                        ],
                        "5",
                        false,
                    )
                };
                (
                    "pool_detail",
                    json!({
                        "section":"history","cursor":cursor,"has_more":has_more,
                        "view":{"pool":{"pool_id":"workspace"},"events":events},
                    }),
                )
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
