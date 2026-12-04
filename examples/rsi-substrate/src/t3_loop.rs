//! Autonomous T3 RSI closed-loop controller:
//! Eval baseline -> MethodIoSchema staging gate -> T3 canary with SHA-256 pinning
//! -> `TraceRecord::variant_sha256` attribution -> Auto-Rollback / Auto-Promote + graceful drain.

use crate::router::VersionRouter;
use crate::trace::{attribute_by_variant_sha256, window, AsyncJsonlSink, VariantAttribution};
use cordis_core::{classify_error_code, scope_correlation, App, Config, Fiber, FiberState};
use cordis_process::{
    default_safe_env_allowlist, sha256_file_hex, JobLimits, MethodIoSchema, ProcessPlugin,
    ProcessServiceConfig, WorkerSpec,
};
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Serialize)]
pub struct RsiPolicy {
    pub max_canary_error_rate: f64,
    pub min_canary_calls: usize,
    pub require_non_regression: bool,
    pub max_canary_p95_ratio: f64,
    pub min_baseline_p95_us: u64,
    pub max_shadow_semantic_regressions: usize,
}

impl Default for RsiPolicy {
    fn default() -> Self {
        Self {
            max_canary_error_rate: 0.0,
            min_canary_calls: 3,
            require_non_regression: true,
            max_canary_p95_ratio: 4.0,
            min_baseline_p95_us: 5_000,
            max_shadow_semantic_regressions: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct EvalTask {
    pub task_id: u64,
    pub input: String,
    pub expected: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct EvalSummary {
    pub total: usize,
    pub passed: usize,
    pub pass_rate: f64,
    pub schema_errors: usize,
    pub runtime_errors: usize,
}

#[derive(Clone, Debug)]
pub struct CandidateArtifacts {
    pub v1: PathBuf,
    pub bad_contract: PathBuf,
    pub regressed: PathBuf,
    pub silent_wrong: PathBuf,
    pub v3: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    RejectAtGate,
    Rollback,
    Promote,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ShadowDiffSummary {
    pub total_mirrored: usize,
    pub agreed: usize,
    pub valid_improvements: usize,
    pub baseline_errors: usize,
    pub candidate_errors: usize,
    pub semantic_regressions: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct CandidateDecision {
    pub version: String,
    pub variant_sha256: String,
    pub staging_eval: EvalSummary,
    pub canary_attribution: BTreeMap<String, VariantAttribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_diff: Option<ShadowDiffSummary>,
    pub decision: DecisionKind,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RsiLoopReport {
    pub baseline_version: String,
    pub baseline_sha256: String,
    pub baseline_eval: EvalSummary,
    pub decisions: Vec<CandidateDecision>,
    pub active_version: String,
    pub active_sha256: String,
    pub post_promote_attribution: BTreeMap<String, VariantAttribution>,
    pub trace_path: PathBuf,
}

pub fn solve_io_schema() -> MethodIoSchema {
    let input = json!({
        "type": "object",
        "required": ["session_id", "task_id", "input"],
        "properties": {
            "session_id": { "type": "string", "minLength": 1 },
            "task_id": { "type": "integer", "minimum": 1 },
            "input": { "type": "string", "minLength": 1 },
            "delay_ms": { "type": "integer", "minimum": 0, "maximum": 2000 }
        }
    });
    let output = json!({
        "type": "object",
        "required": ["answer", "confidence", "variant"],
        "properties": {
            "answer": { "type": "string" },
            "confidence": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
            "variant": { "type": "string", "minLength": 1 }
        }
    });
    MethodIoSchema::both(input, output)
}

pub fn golden_eval_tasks() -> Vec<EvalTask> {
    vec![
        EvalTask {
            task_id: 1,
            input: "add:2,3".to_string(),
            expected: "5".to_string(),
        },
        EvalTask {
            task_id: 2,
            input: "add:15,27".to_string(),
            expected: "42".to_string(),
        },
        EvalTask {
            task_id: 3,
            input: "mul:6,7".to_string(),
            expected: "42".to_string(),
        },
        EvalTask {
            task_id: 4,
            input: "mul:9,9".to_string(),
            expected: "81".to_string(),
        },
        EvalTask {
            task_id: 5,
            input: "upper:cordis".to_string(),
            expected: "CORDIS".to_string(),
        },
        EvalTask {
            task_id: 6,
            input: "upper:rsi-t3".to_string(),
            expected: "RSI-T3".to_string(),
        },
        EvalTask {
            task_id: 7,
            input: "reverse:abcdef".to_string(),
            expected: "fedcba".to_string(),
        },
        EvalTask {
            task_id: 8,
            input: "trim_upper:  cordis  ".to_string(),
            expected: "CORDIS".to_string(),
        },
    ]
}

fn canary_live_tasks() -> Vec<(u64, String)> {
    (0..16u64)
        .map(|i| {
            let input = match i % 4 {
                0 => format!("reverse:edge-{i}"),
                1 => format!("add:{},{}", i + 10, i + 20),
                2 => format!("trim_upper:  rsi-{i}  "),
                _ => format!("mul:{},3", i + 2),
            };
            (100 + i, input)
        })
        .collect()
}

pub fn discover_or_build_worker_artifacts() -> Result<CandidateArtifacts, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let parent = exe.parent().ok_or("current_exe has no parent")?;
    // When invoked from `target/debug/deps/<test>.exe`, binaries live in `target/debug/`.
    let bin_dir = if parent.file_name().is_some_and(|n| n == "deps") {
        parent.parent().ok_or("deps has no parent")?
    } else {
        parent
    };

    let names = [
        "t3-worker-v1",
        "t3-worker-bad-contract",
        "t3-worker-regressed",
        "t3-worker-silent-wrong",
        "t3-worker-v3",
    ];
    let paths: Vec<PathBuf> = names
        .iter()
        .map(|name| bin_dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .collect();

    if !paths.iter().all(|p| p.is_file()) {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .ok_or("cannot resolve workspace root")?;
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
        let status = Command::new(cargo)
            .current_dir(workspace_root)
            .args([
                "build",
                "--locked",
                "--offline",
                "-p",
                "rsi-substrate",
                "--bins",
            ])
            .status()
            .map_err(|e| format!("failed invoking cargo build --bins: {e}"))?;
        if !status.success() {
            return Err(
                "cargo build --locked --offline -p rsi-substrate --bins failed".to_string(),
            );
        }
    }

    for path in &paths {
        if !path.is_file() {
            return Err(format!("missing worker binary at {}", path.display()));
        }
    }

    Ok(CandidateArtifacts {
        v1: paths[0].clone(),
        bad_contract: paths[1].clone(),
        regressed: paths[2].clone(),
        silent_wrong: paths[3].clone(),
        v3: paths[4].clone(),
    })
}

async fn mount_t3_variant(
    app: &App,
    version: &str,
    service_name: &str,
    binary_path: &Path,
    work_dir: &Path,
) -> Result<(Arc<Fiber>, String, String), String> {
    let sha256 = sha256_file_hex(binary_path)
        .map_err(|e| format!("sha256_file_hex({}): {e}", binary_path.display()))?;
    let mut spec = WorkerSpec::new(
        binary_path.to_path_buf(),
        work_dir.to_path_buf(),
        default_safe_env_allowlist(),
    );
    spec.expected_sha256 = Some(sha256.clone());
    spec.job_limits = JobLimits {
        job_memory_limit_bytes: Some(256 * 1024 * 1024),
        active_process_limit: Some(4),
    };

    let cfg = ProcessServiceConfig::new(service_name, 1, spec)
        .with_methods(["solve"])
        .with_method_schema("solve", solve_io_schema())
        .with_eager_start(true)
        .with_trace_native_calls(true);
    let service_key = cfg.service_key();
    let plugin = Arc::new(ProcessPlugin::new(format!("t3-solver-{version}"), cfg));
    let fiber = app.root.plugin(plugin, Config::Null);
    fiber.settle().await;
    if fiber.state() != FiberState::Active {
        return Err(format!(
            "failed mounting T3 worker `{version}`: state={:?}",
            fiber.state()
        ));
    }
    Ok((fiber, service_key, sha256))
}

async fn run_eval_against_service(
    app: &App,
    service_key: &str,
    session_prefix: &str,
    tasks: &[EvalTask],
) -> EvalSummary {
    let mut passed = 0usize;
    let mut schema_errors = 0usize;
    let mut runtime_errors = 0usize;

    for task in tasks {
        let session_id = format!("{session_prefix}-{}", task.task_id);
        let args = json!({
            "session_id": session_id,
            "task_id": task.task_id,
            "input": task.input,
        });
        let res = scope_correlation(
            session_id,
            app.root.call_iface(service_key, 1, "solve", args),
        )
        .await;
        match res {
            Ok(reply) => {
                if reply.get("answer").and_then(|v| v.as_str()) == Some(task.expected.as_str()) {
                    passed += 1;
                }
            }
            Err(err) => {
                let code = classify_error_code(err.as_ref(), "unknown");
                if code == "process.schema_violation" {
                    schema_errors += 1;
                } else {
                    runtime_errors += 1;
                }
            }
        }
    }

    let total = tasks.len();
    let pass_rate = if total == 0 {
        0.0
    } else {
        passed as f64 / total as f64
    };
    EvalSummary {
        total,
        passed,
        pass_rate,
        schema_errors,
        runtime_errors,
    }
}

async fn run_staging_gate(
    version: &str,
    binary_path: &Path,
    work_dir: &Path,
    tasks: &[EvalTask],
) -> Result<(String, EvalSummary), String> {
    let staging_app = App::new();
    let (_fiber, service_key, sha256) = mount_t3_variant(
        &staging_app,
        version,
        "staging_solver",
        binary_path,
        work_dir,
    )
    .await?;
    let summary = run_eval_against_service(
        &staging_app,
        &service_key,
        &format!("staging-{version}"),
        tasks,
    )
    .await;
    staging_app.close().await;
    Ok((sha256, summary))
}

async fn run_concurrent_canary_traffic(
    app: &App,
    router: &VersionRouter,
    session_prefix: &str,
    tasks: &[(u64, String)],
) -> Result<(), String> {
    let mut handles = Vec::with_capacity(tasks.len());
    for (idx, (task_id, input)) in tasks.iter().enumerate() {
        let session_id = format!("{session_prefix}-{idx}");
        let lease = router.acquire(&session_id)?.release_session_on_drop();
        let ctx = app.root.clone();
        let task_id = *task_id;
        let input = input.clone();
        handles.push(tokio::spawn(async move {
            let _lease = lease;
            let service_key = _lease.service_key().to_string();
            let args = json!({
                "session_id": session_id,
                "task_id": task_id,
                "input": input,
            });
            let _ =
                scope_correlation(session_id, ctx.call_iface(&service_key, 1, "solve", args)).await;
        }));
    }
    for handle in handles {
        handle
            .await
            .map_err(|e| format!("canary task join failed: {e}"))?;
    }
    Ok(())
}

fn satisfies_domain_invariant(input: &str, answer: &str) -> bool {
    if let Some(rest) = input.strip_prefix("add:") {
        let mut parts = rest.splitn(2, ',');
        if let (Some(Ok(a)), Some(Ok(b))) = (
            parts.next().map(|s| s.trim().parse::<i64>()),
            parts.next().map(|s| s.trim().parse::<i64>()),
        ) {
            return answer == (a + b).to_string();
        }
        return false;
    }
    if let Some(rest) = input.strip_prefix("mul:") {
        let mut parts = rest.splitn(2, ',');
        if let (Some(Ok(a)), Some(Ok(b))) = (
            parts.next().map(|s| s.trim().parse::<i64>()),
            parts.next().map(|s| s.trim().parse::<i64>()),
        ) {
            return answer == (a * b).to_string();
        }
        return false;
    }
    if let Some(rest) = input.strip_prefix("upper:") {
        return answer == rest.to_ascii_uppercase();
    }
    if let Some(rest) = input.strip_prefix("reverse:") {
        return answer == rest.chars().rev().collect::<String>();
    }
    if let Some(rest) = input.strip_prefix("trim_upper:") {
        return answer == rest.trim().to_ascii_uppercase();
    }
    false
}

async fn run_shadow_diff(
    app: &App,
    active_service_key: &str,
    candidate_service_key: &str,
    session_prefix: &str,
    tasks: &[(u64, String)],
) -> Result<ShadowDiffSummary, String> {
    let mut summary = ShadowDiffSummary {
        total_mirrored: tasks.len(),
        ..ShadowDiffSummary::default()
    };
    for (idx, (task_id, input)) in tasks.iter().enumerate() {
        let session_id = format!("{session_prefix}-shadow-{idx}");
        let args = json!({
            "session_id": session_id,
            "task_id": task_id,
            "input": input,
        });
        let (base_res, cand_res) = tokio::join!(
            scope_correlation(
                session_id.clone(),
                app.root
                    .call_iface(active_service_key, 1, "solve", args.clone())
            ),
            scope_correlation(
                session_id,
                app.root.call_iface(candidate_service_key, 1, "solve", args)
            ),
        );
        let cand_val = match cand_res {
            Ok(val) => val,
            Err(_) => {
                summary.candidate_errors += 1;
                summary.semantic_regressions += 1;
                continue;
            }
        };
        let cand_ans = cand_val
            .get("answer")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !satisfies_domain_invariant(input, cand_ans) {
            summary.semantic_regressions += 1;
            continue;
        }
        match base_res {
            Ok(base_val) => {
                let base_ans = base_val
                    .get("answer")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if cand_ans == base_ans {
                    summary.agreed += 1;
                } else {
                    summary.valid_improvements += 1;
                }
            }
            Err(_) => {
                summary.baseline_errors += 1;
                summary.valid_improvements += 1;
            }
        }
    }
    Ok(summary)
}

fn p95_exceeds_policy(
    baseline: Option<&VariantAttribution>,
    candidate: &VariantAttribution,
    policy: &RsiPolicy,
) -> bool {
    let Some(base) = baseline else {
        // Fail-closed: if no baseline calls landed in the canary window, refuse to promote blind.
        return true;
    };
    let floor = base.p95_us.max(policy.min_baseline_p95_us);
    (candidate.p95_us as f64) > (floor as f64) * policy.max_canary_p95_ratio
}

pub async fn run_closed_loop(
    artifacts: CandidateArtifacts,
    policy: RsiPolicy,
) -> Result<RsiLoopReport, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let run_dir =
        std::env::temp_dir().join(format!("cordis-rsi-t3-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&run_dir).map_err(|e| format!("create_dir_all: {e}"))?;
    let trace_path = run_dir.join("trace.jsonl");
    let sink =
        Arc::new(AsyncJsonlSink::open(&trace_path, 4096).map_err(|e| format!("open sink: {e}"))?);

    let prod_app = App::new();
    if !prod_app.set_trace_sink(sink.clone()) {
        return Err("failed to install AsyncJsonlSink on prod App".to_string());
    }

    let tasks = golden_eval_tasks();
    let live_tasks = canary_live_tasks();
    let router = VersionRouter::new();
    let mut decisions = Vec::new();

    // 1. Mount baseline v1 in prod and establish baseline EvalScore.
    let (v1_fiber, v1_service_key, v1_sha256) =
        mount_t3_variant(&prod_app, "v1", "solver_v1", &artifacts.v1, &run_dir).await?;
    router.register("v1", v1_service_key.as_str(), 100);

    sink.marker("baseline-v1");
    let baseline_eval =
        run_eval_against_service(&prod_app, &v1_service_key, "baseline-v1", &tasks).await;
    sink.flush();

    let active_version = "v1".to_string();
    let active_fiber = v1_fiber;

    // 2. Candidate 1: `bad-contract` -> rejected at staging MethodIoSchema gate (never enters prod).
    let (bad_sha256, bad_eval) =
        run_staging_gate("bad-contract", &artifacts.bad_contract, &run_dir, &tasks).await?;
    let bad_gate_ok = bad_eval.schema_errors == 0
        && bad_eval.runtime_errors == 0
        && (!policy.require_non_regression || bad_eval.pass_rate >= baseline_eval.pass_rate);
    assert!(
        !bad_gate_ok,
        "bad-contract must be rejected at staging gate: {bad_eval:?}"
    );
    decisions.push(CandidateDecision {
        version: "bad-contract".to_string(),
        variant_sha256: bad_sha256,
        staging_eval: bad_eval.clone(),
        canary_attribution: BTreeMap::new(),
        shadow_diff: None,
        decision: DecisionKind::RejectAtGate,
        reason: format!(
            "rejected at staging MethodIoSchema gate: schema_errors={}, pass_rate={:.2} < baseline={:.2}",
            bad_eval.schema_errors, bad_eval.pass_rate, baseline_eval.pass_rate
        ),
    });

    // 3. Candidate 2: `v2-regressed` -> passes staging, fails live canary -> auto-rollback via variant_sha256.
    let (reg_sha256, reg_eval) =
        run_staging_gate("v2-regressed", &artifacts.regressed, &run_dir, &tasks).await?;
    if reg_eval.schema_errors > 0
        || (policy.require_non_regression && reg_eval.pass_rate < baseline_eval.pass_rate)
    {
        return Err(format!(
            "v2-regressed unexpectedly failed staging: {reg_eval:?}"
        ));
    }

    let (v2_fiber, v2_service_key, v2_mounted_sha) = mount_t3_variant(
        &prod_app,
        "v2-regressed",
        "solver_v2_regressed",
        &artifacts.regressed,
        &run_dir,
    )
    .await?;
    if v2_mounted_sha != reg_sha256 {
        return Err("v2-regressed sha256 drifted between staging and prod mount".to_string());
    }
    router.set_weight("v1", 50)?;
    router.register("v2-regressed", v2_service_key.as_str(), 50);

    sink.marker("canary-v2-regressed");
    run_concurrent_canary_traffic(&prod_app, &router, "canary-reg", &live_tasks).await?;
    sink.flush();

    let reg_rows = window(&sink.lines(), "canary-v2-regressed");
    let reg_attr = attribute_by_variant_sha256(&reg_rows);
    let cand_stats = reg_attr.get(&reg_sha256).ok_or_else(|| {
        format!("missing variant_sha256 attribution for v2-regressed ({reg_sha256})")
    })?;

    if cand_stats.total_calls < policy.min_canary_calls
        || cand_stats.error_rate > policy.max_canary_error_rate
    {
        router.set_weight(&active_version, 100)?;
        router.begin_drain("v2-regressed")?;
        router.wait_drained("v2-regressed").await?;
        router.unregister("v2-regressed")?;
        v2_fiber.dispose().await;

        decisions.push(CandidateDecision {
            version: "v2-regressed".to_string(),
            variant_sha256: reg_sha256,
            staging_eval: reg_eval,
            canary_attribution: reg_attr.clone(),
            shadow_diff: None,
            decision: DecisionKind::Rollback,
            reason: format!(
                "canary regression detected for variant_sha256: error_rate={:.2} > max={:.2}, err_calls={}",
                cand_stats.error_rate, policy.max_canary_error_rate, cand_stats.err_calls
            ),
        });
    } else {
        return Err("expected v2-regressed to trigger rollback".to_string());
    }

    // 4. Candidate 3: `v2-silent-wrong` -> passes staging AND canary error_rate == 0.0,
    //    but Shadow Semantic Diff catches silent wrong answers -> auto-rollback.
    let (silent_sha256, silent_eval) =
        run_staging_gate("v2-silent-wrong", &artifacts.silent_wrong, &run_dir, &tasks).await?;
    if silent_eval.schema_errors > 0
        || (policy.require_non_regression && silent_eval.pass_rate < baseline_eval.pass_rate)
    {
        return Err(format!(
            "v2-silent-wrong unexpectedly failed staging: {silent_eval:?}"
        ));
    }

    let (silent_fiber, silent_service_key, silent_mounted_sha) = mount_t3_variant(
        &prod_app,
        "v2-silent-wrong",
        "solver_v2_silent_wrong",
        &artifacts.silent_wrong,
        &run_dir,
    )
    .await?;
    if silent_mounted_sha != silent_sha256 {
        return Err("v2-silent-wrong sha256 drifted between staging and prod mount".to_string());
    }
    router.set_weight("v1", 50)?;
    router.register("v2-silent-wrong", silent_service_key.as_str(), 50);

    sink.marker("canary-v2-silent-wrong");
    run_concurrent_canary_traffic(&prod_app, &router, "canary-silent", &live_tasks).await?;
    let silent_shadow = run_shadow_diff(
        &prod_app,
        &v1_service_key,
        &silent_service_key,
        "canary-silent",
        &live_tasks[..8],
    )
    .await?;
    sink.flush();

    let silent_rows = window(&sink.lines(), "canary-v2-silent-wrong");
    let silent_attr = attribute_by_variant_sha256(&silent_rows);
    let silent_stats = silent_attr.get(&silent_sha256).ok_or_else(|| {
        format!("missing variant_sha256 attribution for v2-silent-wrong ({silent_sha256})")
    })?;

    if silent_stats.error_rate <= policy.max_canary_error_rate
        && silent_shadow.semantic_regressions > policy.max_shadow_semantic_regressions
    {
        router.set_weight(&active_version, 100)?;
        router.begin_drain("v2-silent-wrong")?;
        router.wait_drained("v2-silent-wrong").await?;
        router.unregister("v2-silent-wrong")?;
        silent_fiber.dispose().await;

        decisions.push(CandidateDecision {
            version: "v2-silent-wrong".to_string(),
            variant_sha256: silent_sha256,
            staging_eval: silent_eval,
            canary_attribution: silent_attr,
            shadow_diff: Some(silent_shadow.clone()),
            decision: DecisionKind::Rollback,
            reason: format!(
                "shadow semantic diff caught {} silent regressions despite error_rate=0.00",
                silent_shadow.semantic_regressions
            ),
        });
    } else {
        return Err(format!(
            "expected v2-silent-wrong to trigger shadow semantic rollback: stats={silent_stats:?}, shadow={silent_shadow:?}"
        ));
    }

    // 5. Candidate 4: `v3-improved` -> passes staging (8/8 > 7/8), pre-warmed canary (error_rate == 0, p95 within gate),
    //    and shadow semantic diff -> promote + graceful drain.
    let (v3_sha256, v3_eval) =
        run_staging_gate("v3-improved", &artifacts.v3, &run_dir, &tasks).await?;
    if v3_eval.schema_errors > 0
        || (policy.require_non_regression && v3_eval.pass_rate < baseline_eval.pass_rate)
    {
        return Err(format!(
            "v3-improved unexpectedly failed staging: {v3_eval:?}"
        ));
    }

    let (v3_fiber, v3_service_key, v3_mounted_sha) = mount_t3_variant(
        &prod_app,
        "v3-improved",
        "solver_v3_improved",
        &artifacts.v3,
        &run_dir,
    )
    .await?;
    if v3_mounted_sha != v3_sha256 {
        return Err("v3-improved sha256 drifted between staging and prod mount".to_string());
    }
    router.set_weight("v1", 50)?;
    router.register("v3-improved", v3_service_key.as_str(), 50);

    sink.marker("canary-v3-improved");
    run_concurrent_canary_traffic(&prod_app, &router, "canary-v3", &live_tasks).await?;
    let v3_shadow = run_shadow_diff(
        &prod_app,
        &v1_service_key,
        &v3_service_key,
        "canary-v3",
        &live_tasks[..8],
    )
    .await?;
    sink.flush();

    let v3_rows = window(&sink.lines(), "canary-v3-improved");
    let v3_attr = attribute_by_variant_sha256(&v3_rows);
    let v3_stats = v3_attr.get(&v3_sha256).ok_or_else(|| {
        format!("missing variant_sha256 attribution for v3-improved ({v3_sha256})")
    })?;
    let v1_canary_stats = v3_attr.get(&v1_sha256);

    if v3_stats.total_calls >= policy.min_canary_calls
        && v3_stats.error_rate <= policy.max_canary_error_rate
        && !p95_exceeds_policy(v1_canary_stats, v3_stats, &policy)
        && v3_shadow.semantic_regressions <= policy.max_shadow_semantic_regressions
    {
        // Hold an in-flight v1 session across promote + begin_drain to prove zero-interruption drain.
        let inflight_lease = router
            .acquire_version("inflight-v1-drain-check", "v1")?
            .release_session_on_drop();
        let inflight_service = inflight_lease.service_key().to_string();
        let inflight_ctx = prod_app.root.clone();
        let inflight_task = tokio::spawn(async move {
            let _lease = inflight_lease;
            let res = scope_correlation(
                "inflight-v1-drain-check",
                inflight_ctx.call_iface(
                    &inflight_service,
                    1,
                    "solve",
                    json!({
                        "session_id": "inflight-v1-drain-check",
                        "task_id": 999,
                        "input": "add:1,2",
                        "delay_ms": 150
                    }),
                ),
            )
            .await;
            res.map_err(|e| e.to_string())
        });

        router.promote("v3-improved")?;
        router.begin_drain("v1")?;
        router.wait_drained("v1").await?;
        let inflight_res = inflight_task
            .await
            .map_err(|e| format!("inflight join: {e}"))??;
        if inflight_res.get("answer").and_then(|v| v.as_str()) != Some("3") {
            return Err(format!("unexpected inflight v1 answer: {inflight_res}"));
        }
        router.unregister("v1")?;
        active_fiber.dispose().await;

        let active_version = "v3-improved".to_string();
        let active_sha256 = v3_sha256.clone();
        let active_fiber = v3_fiber;

        decisions.push(CandidateDecision {
            version: "v3-improved".to_string(),
            variant_sha256: v3_sha256,
            staging_eval: v3_eval.clone(),
            canary_attribution: v3_attr.clone(),
            shadow_diff: Some(v3_shadow.clone()),
            decision: DecisionKind::Promote,
            reason: format!(
                "promoted after staging improvement ({}/{}), pre-warmed canary ({} calls, 0 errors, p95={}us), and shadow diff (improvements={}, regressions={}); drained v1 cleanly",
                v3_eval.passed, v3_eval.total, v3_stats.total_calls, v3_stats.p95_us, v3_shadow.valid_improvements, v3_shadow.semantic_regressions
            ),
        });

        // 5. Post-promote verification: 100% of new sessions hit active v3-improved with 0 errors.
        let post_tasks: Vec<(u64, String)> = (200..208u64)
            .map(|id| (id, format!("trim_upper:  post-{id}  ")))
            .collect();
        sink.marker("post-promote");
        run_concurrent_canary_traffic(&prod_app, &router, "post-promote", &post_tasks).await?;
        sink.flush();

        let post_rows = window(&sink.lines(), "post-promote");
        let post_promote_attribution = attribute_by_variant_sha256(&post_rows);

        drop(active_fiber);
        prod_app.close().await;

        return Ok(RsiLoopReport {
            baseline_version: "v1".to_string(),
            baseline_sha256: v1_sha256,
            baseline_eval,
            decisions,
            active_version,
            active_sha256,
            post_promote_attribution,
            trace_path,
        });
    }

    Err(format!("expected v3-improved to pass canary: {v3_stats:?}"))
}
