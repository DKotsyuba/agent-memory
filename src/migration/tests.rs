//! Integration rehearsal with real Git and SQLite and a deterministic offline Run peer.
use super::*;
use crate::{
    agents::{AgentsConfig, JobConfig},
    config,
    dupes::{Pace, Poll, RunClient, StartError},
};
use std::{
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

struct Offline {
    answer: String,
    starts: Mutex<Vec<Value>>,
    stop: Arc<AtomicBool>,
    pending: AtomicBool,
    active_markdown: AtomicBool,
}
impl RunClient for Offline {
    fn store_id(&self) -> Result<String> {
        Ok("fixture-run-store".into())
    }
    fn active_markdown(&self) -> Result<bool> {
        Ok(self.active_markdown.load(Ordering::Acquire))
    }
    fn start_batch(&self, spec: &Value) -> std::result::Result<Vec<String>, StartError> {
        assert_eq!(spec["jobs"][0]["profile"], "review");
        assert_eq!(spec["expected_store_id"], "fixture-run-store");
        let mut starts = self
            .starts
            .lock()
            .map_err(|_| StartError::Unknown("lock".into()))?;
        let first = starts.first();
        if let Some(first) = first {
            assert_eq!(spec, first);
        }
        starts.push(spec.clone());
        if starts.len() == 1 {
            return Err(StartError::Unknown("receipt lost after admission".into()));
        }
        Ok(vec!["ag-fake-289".into()])
    }
    fn poll(&self, agent_id: &str) -> Result<Poll> {
        assert_eq!(agent_id, "ag-fake-289");
        if self.pending.swap(false, Ordering::AcqRel) {
            self.stop.store(true, Ordering::Release);
            return Ok(Poll::Pending);
        }
        Ok(Poll::Answer(self.answer.clone()))
    }
}

#[test]
fn large_plan_can_be_reopened_and_paged_past_the_previous_limits() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    config::init(
        Some(&root),
        None,
        config::InitOptions {
            name: Some("md-large"),
            embeddings: Some(false),
            exclude: false,
        },
    )?;
    let ws = config::discover(Some(&root), None, Some("md-large"))?;
    let mut plan = Plan::load(&ws)?;
    let heading_suffix = " Heading context".repeat(10);
    let reason_suffix = " Candidate review material.".repeat(8);
    const FILES: usize = 900;
    const PER_FILE: usize = 50;
    const TOTAL: usize = FILES * PER_FILE;
    for file in 0..FILES {
        let sections = (0..PER_FILE)
            .map(|line| {
                let id = file * PER_FILE + line;
                let key = format!("{id:064x}");
                let heading = format!("Section {id}{heading_suffix}");
                plan.entries.push(Entry {
                    proposal: Proposal {
                        key: key.clone(),
                        category: "document".into(),
                        title: heading.clone(),
                        body: String::new(),
                        status: None,
                        reason: reason_suffix.clone(),
                        review: true,
                    },
                    matched: Match {
                        action: "review".into(),
                        note: None,
                        revision: None,
                        reason: "proposal requires review".into(),
                    },
                });
                Section {
                    key,
                    heading,
                    body: String::new(),
                    line: line + 1,
                }
            })
            .collect();
        plan.sources.push(Source {
            repo: "example".into(),
            path: format!("notes/{file}.md"),
            head: "a".repeat(40),
            digest: format!("{file:064x}"),
            protected: Vec::new(),
            sections,
        });
    }
    plan.phase = "ready".into();
    plan.token = Some(plan.token()?);
    plan.save(&ws)?;
    assert!(fs::metadata(location(&ws)?)?.len() > 32 * 1024 * 1024);
    drop(plan);
    let plan = Plan::load(&ws)?;
    let first = plan.page(&ws, true, 0)?.data.context("first page")?;
    let first_count = first["rows"].as_array().context("first rows")?.len();
    assert_eq!(first["next"], first_count);
    assert_eq!(first["rows_total"], TOTAL);
    let late = plan.page(&ws, true, TOTAL - 2)?.data.context("last page")?;
    assert_eq!(late["next"], Value::Null);
    assert_eq!(late["plan"], first["plan"]);
    assert_eq!(late["rows_total"], TOTAL);
    assert_eq!(late["rows"].as_array().context("last rows")?.len(), 2);
    assert_eq!(
        late["rows"][1]["title"],
        format!("Section {}{heading_suffix}", TOTAL - 1)
    );
    Ok(())
}

#[test]
fn reviewed_snapshot_round_trip() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let repo = root.join("guide");
    fs::create_dir(&repo)?;
    let git = |args: &[&str]| -> Result<()> {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    };
    git(&["init", "--quiet", "--template=", "-b", "main"])?;
    git(&["config", "user.name", "Fixture"])?;
    git(&["config", "user.email", "fixture@example.invalid"])?;
    let path = repo.join("storage.md");
    let body = "# Storage constraints\n\nHistorical reference for the fixture. The archive stores keys separately.\n";
    fs::write(&path, body)?;
    fs::write(repo.join("README.md"), "# Setup\n\nProject entry point.\n")?;
    git(&["add", "."])?;
    git(&["commit", "--no-gpg-sign", "-qm", "fixture"])?;
    config::init(
        Some(&root),
        None,
        config::InitOptions {
            name: Some("md-lab"),
            embeddings: Some(false),
            exclude: false,
        },
    )?;
    let ws = config::discover(Some(&root), None, Some("md-lab"))?;
    let sources = inventory::scan(&ws)?;
    assert_eq!(sources.len(), 2);
    let report = inspect(&ws)?;
    assert_eq!(report["files"], 2);
    assert_eq!(report["classification_total"], 1);
    assert!(!location(&ws)?.exists());
    let labels: Vec<_> = sources.iter().flat_map(|src| src.sections.iter().map(move |_| src)).enumerate().map(|(index, src)| json!({
        "id":index + 1,"category":"document","status":"spec","title":src.path,"reason":"Structured description","review":false
    })).collect();
    let retired = Arc::new(AtomicBool::new(false));
    let offline = Arc::new(Offline {
        answer: json!({"labels":labels}).to_string(),
        starts: Mutex::new(Vec::new()),
        stop: retired.clone(),
        pending: AtomicBool::new(true),
        active_markdown: AtomicBool::new(true),
    });
    let check = CheckContext {
        db: ws.db.clone(),
        root: root.clone(),
        workspace: ws.name.clone(),
        agents: Some(AgentsConfig {
            jobs: [(
                "markdown_migration".into(),
                JobConfig {
                    enabled: true,
                    models: None,
                },
            )]
            .into(),
            ..Default::default()
        }),
        run: Some(offline.clone()),
        pace: Pace {
            poll: Duration::ZERO,
            ..Pace::default()
        },
    };
    let writer = crate::notes::Writer::default();
    let run = |plan: &mut Plan| {
        plan.execute(
            Job {
                ws: &ws,
                check: &check,
                writer: &writer,
                uid: 100,
                owner: 101,
                retired: &retired,
            },
            || {
                Ok((
                    Redactor::with_key(None)?,
                    notes::Limits {
                        adds_per_hour: 0,
                        mutations_per_hour: 0,
                        adds_per_day: 0,
                        max_live: 1,
                        ..notes::Limits::default()
                    },
                ))
            },
        )
    };
    let _guard = acquire(&ws)?;
    assert!(acquire(&ws).is_err());
    let mut plan = Plan::load(&ws)?;
    let scan = MarkdownMigrationArgs {
        action: "scan".into(),
        plan: None,
        offset: None,
    };
    plan.phase = "running".into();
    plan.save(&ws)?;
    let interrupted = fs::read(location(&ws)?)?;
    assert!(plan.begin(&ws, &scan).is_err());
    assert!(plan.reconcile_legacy(&ws, &check, 101, || Ok(())).is_err());
    assert_eq!(fs::read(location(&ws)?)?, interrupted);
    offline.active_markdown.store(false, Ordering::Release);
    assert!(
        plan.reconcile_legacy(&ws, &check, 101, || anyhow::bail!("registration changed"))
            .is_err()
    );
    assert_eq!(fs::read(location(&ws)?)?, interrupted);
    plan.reconcile_legacy(&ws, &check, 101, || Ok(()))?;
    plan = Plan::load(&ws)?;
    let reconciled = plan
        .page(&ws, true, 0)?
        .data
        .context("reconciled legacy scan")?;
    assert_eq!(reconciled["state"], "idle");
    assert_eq!(reconciled["legacy_reconciled"], true);
    assert_eq!(reconciled["can_scan"], true);
    assert!(
        offline
            .starts
            .lock()
            .map_err(|_| anyhow::anyhow!("starts lock"))?
            .is_empty()
    );
    plan.begin(&ws, &scan)?;
    assert!(plan.legacy_reconciliation.is_some());
    let lost = run(&mut plan)
        .err()
        .context("missing uncertain admission failure")?;
    assert!(lost.to_string().contains("unknown outcome"));
    plan.failed(&ws, &lost)?;
    plan = Plan::load(&ws)?;
    plan.begin(&ws, &scan)?;
    let paused = run(&mut plan)
        .err()
        .context("missing interrupted polling")?;
    assert!(paused.is::<checkpoint::Paused>());
    plan.failed(&ws, &paused)?;
    retired.store(false, Ordering::Release);
    plan = Plan::load(&ws)?;
    assert_eq!(plan.failure.as_deref(), Some("interrupted"));
    plan.begin(&ws, &scan)?;
    run(&mut plan)?;
    let mut previous_schema = serde_json::to_value(&plan)?;
    previous_schema["checkpoint"]["result_version"] = json!(1);
    plan = serde_json::from_value(previous_schema)?;
    plan.save(&ws)?;
    assert_eq!(
        plan.page(&ws, true, 0)?.data.context("old cached result")?["can_apply"],
        false
    );
    assert!(
        plan.begin(
            &ws,
            &MarkdownMigrationArgs {
                action: "apply".into(),
                plan: plan.token.clone(),
                offset: None,
            }
        )
        .is_err()
    );
    plan.begin(&ws, &scan)?;
    run(&mut plan)?;
    let starts = offline
        .starts
        .lock()
        .map_err(|_| anyhow::anyhow!("starts lock"))?
        .len();
    assert_eq!(starts, 2, "one admission and one exact receipt replay");
    assert_eq!(plan.phase, "ready");
    assert!(plan.reconcile_legacy(&ws, &check, 101, || Ok(())).is_err());
    assert!(!fs::read_to_string(location(&ws)?)?.contains("Historical reference"));
    let data = plan.page(&ws, true, 0)?.data.context("preview")?;
    assert_eq!(data["failure"], Value::Null);
    assert_eq!(data["can_apply"], true, "{data}");
    assert_eq!(data["protected"], 1, "{data}");
    let planned = data["planned_writes"]
        .as_i64()
        .context("missing write count")?;
    assert!(planned > 0);
    assert_eq!(data["write_rate_scope"], "approved_migration");
    assert_eq!(data["ordinary_live_capacity"]["reached"], true);
    let count = || -> Result<i64> {
        let db = notes::open_readable(&notes::path_for(&ws.db))?.context("no notes")?;
        Ok(db.query_row("SELECT count(*) FROM notes", [], |r| r.get(0))?)
    };
    assert_eq!(count()?, 0);
    let token = plan.token.clone().context("missing plan")?;
    let mut args = MarkdownMigrationArgs {
        action: "apply".into(),
        plan: Some("wrong".into()),
        offset: None,
    };
    assert!(plan.begin(&ws, &args).is_err());
    args.plan = Some(token.clone());
    plan.begin(&ws, &args)?;
    retired.store(true, Ordering::Release);
    let paused_apply = run(&mut plan)
        .err()
        .context("expected apply interruption")?;
    assert!(paused_apply.is::<checkpoint::Paused>());
    plan.failed(&ws, &paused_apply)?;
    assert_eq!(count()?, 0);
    retired.store(false, Ordering::Release);
    plan = Plan::load(&ws)?;
    plan.begin(&ws, &args)?;
    fs::write(&path, "Changed")?;
    let changed = run(&mut plan).err().context("changed source should fail")?;
    plan.failed(&ws, &changed)?;
    assert_eq!(count()?, 0);
    fs::write(&path, body)?;
    let notes_db = notes::open_writable(&notes::path_for(&ws.db))?;
    coverage::record(&notes_db, &[], &[])?;
    notes_db.execute_batch(
        "CREATE TRIGGER fail_coverage BEFORE INSERT ON migration_coverage
         BEGIN SELECT RAISE(ABORT, 'fixture coverage fault'); END;",
    )?;
    plan.begin(&ws, &args)?;
    let coverage = run(&mut plan)
        .err()
        .context("expected post-commit coverage failure")?;
    assert_eq!(plan.failure.as_deref(), Some("coverage"));
    plan.failed(&ws, &coverage)?;
    let written = count()?;
    assert_eq!(written, planned);
    notes_db.execute_batch("DROP TRIGGER fail_coverage")?;
    plan = Plan::load(&ws)?;
    assert_eq!(plan.token.as_ref(), Some(&token));
    assert_eq!(
        plan.page(&ws, true, 0)?.data.context("retry")?["can_apply"],
        true
    );
    plan.begin(&ws, &args)?;
    run(&mut plan)?;
    assert_eq!(plan.phase, "applied");
    assert_eq!(count()?, written);
    drop(_guard);
    let stale = Plan {
        phase: "running".into(),
        ..Plan::default()
    };
    let latest = stale
        .page(&ws, true, 0)?
        .data
        .context("missing completed plan")?;
    assert_eq!(latest["state"], "applied");
    assert_eq!(latest["failure"], Value::Null);
    let cleanup = |commit| {
        cleanup_plan(
            &ws,
            "guide",
            &token,
            commit,
            &Redactor::with_key(None)?,
            &notes::Limits::default(),
        )
    };
    assert_eq!(cleanup(false)?["files"][0]["path"], "storage.md");
    assert!(path.exists());
    cleanup(true)?;
    assert!(!path.exists() && repo.join("README.md").exists());
    git(&["revert", "--no-edit", "HEAD"])?;
    assert_eq!(fs::read_to_string(path)?, body);
    Ok(())
}
