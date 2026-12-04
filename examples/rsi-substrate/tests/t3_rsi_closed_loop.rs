use rsi_substrate::t3_loop::{run_closed_loop, CandidateArtifacts, DecisionKind, RsiPolicy};
use std::collections::HashSet;
use std::path::PathBuf;

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t3_rsi_closed_loop_gate_canary_rollback_and_promote() {
    // Use Cargo-injected `CARGO_BIN_EXE_*` paths so integration tests never invoke nested `cargo build`.
    let artifacts = CandidateArtifacts {
        v1: PathBuf::from(env!("CARGO_BIN_EXE_t3-worker-v1")),
        bad_contract: PathBuf::from(env!("CARGO_BIN_EXE_t3-worker-bad-contract")),
        regressed: PathBuf::from(env!("CARGO_BIN_EXE_t3-worker-regressed")),
        silent_wrong: PathBuf::from(env!("CARGO_BIN_EXE_t3-worker-silent-wrong")),
        v3: PathBuf::from(env!("CARGO_BIN_EXE_t3-worker-v3")),
    };
    let report = run_closed_loop(artifacts, RsiPolicy::default())
        .await
        .expect("run_closed_loop");

    assert_eq!(report.baseline_version, "v1");
    assert!(is_sha256_hex(&report.baseline_sha256));
    assert_eq!(report.baseline_eval.total, 8);
    assert_eq!(report.baseline_eval.passed, 7);

    assert_eq!(report.decisions.len(), 4, "{report:?}");

    let mut distinct_shas = HashSet::new();
    distinct_shas.insert(report.baseline_sha256.clone());
    for d in &report.decisions {
        assert!(is_sha256_hex(&d.variant_sha256), "{d:?}");
        distinct_shas.insert(d.variant_sha256.clone());
    }
    assert_eq!(
        distinct_shas.len(),
        5,
        "all 5 variants must have distinct SHA-256"
    );

    // 1. Candidate 1: rejected at MethodIoSchema staging gate
    let d0 = &report.decisions[0];
    assert_eq!(d0.decision, DecisionKind::RejectAtGate);
    assert!(d0.staging_eval.schema_errors > 0, "{d0:?}");
    assert!(d0.canary_attribution.is_empty(), "{d0:?}");

    // 2. Candidate 2: passed staging, rolled back during canary via variant_sha256 error attribution
    let d1 = &report.decisions[1];
    assert_eq!(d1.decision, DecisionKind::Rollback);
    assert_eq!(d1.staging_eval.passed, 8);
    let reg_stats = &d1.canary_attribution[&d1.variant_sha256];
    let v1_canary_stats = &d1.canary_attribution[&report.baseline_sha256];
    assert!(reg_stats.err_calls > 0, "{reg_stats:?}");
    assert_eq!(v1_canary_stats.err_calls, 0, "{v1_canary_stats:?}");

    // 3. Candidate 3: passed staging & canary error_rate == 0.0, caught by Shadow Semantic Diff
    let d2 = &report.decisions[2];
    assert_eq!(d2.decision, DecisionKind::Rollback);
    assert_eq!(d2.staging_eval.passed, 8);
    let silent_stats = &d2.canary_attribution[&d2.variant_sha256];
    assert_eq!(silent_stats.err_calls, 0, "{silent_stats:?}");
    let silent_shadow = d2.shadow_diff.as_ref().expect("shadow_diff present");
    assert!(
        silent_shadow.semantic_regressions > 0,
        "expected shadow diff to catch silent semantic regressions: {silent_shadow:?}"
    );

    // 4. Candidate 4: passed staging (8/8 > 7/8), pre-warmed canary (p95_us < 50ms), clean shadow diff -> promoted
    let d3 = &report.decisions[3];
    assert_eq!(d3.decision, DecisionKind::Promote);
    assert_eq!(d3.staging_eval.passed, 8);
    let v3_stats = &d3.canary_attribution[&d3.variant_sha256];
    assert!(v3_stats.total_calls >= 3, "{v3_stats:?}");
    assert_eq!(v3_stats.err_calls, 0, "{v3_stats:?}");
    assert!(
        v3_stats.p95_us < 50_000,
        "eager_start pre-warmed canary p95_us should avoid 700ms+ cold-start distortion: {v3_stats:?}"
    );
    let v3_shadow = d3.shadow_diff.as_ref().expect("shadow_diff present");
    assert_eq!(v3_shadow.semantic_regressions, 0, "{v3_shadow:?}");
    assert!(v3_shadow.valid_improvements > 0, "{v3_shadow:?}");

    // 5. Post-promote: 100% traffic on v3-improved with 0 errors
    assert_eq!(report.active_version, "v3-improved");
    assert_eq!(report.active_sha256, d3.variant_sha256);
    assert_eq!(report.post_promote_attribution.len(), 1);
    let post = &report.post_promote_attribution[&report.active_sha256];
    assert_eq!(post.total_calls, 8);
    assert_eq!(post.err_calls, 0);
}
