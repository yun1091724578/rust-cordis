use rsi_substrate::t3_loop::{discover_or_build_worker_artifacts, run_closed_loop, RsiPolicy};

#[tokio::main]
async fn main() {
    let artifacts = match discover_or_build_worker_artifacts() {
        Ok(a) => a,
        Err(err) => {
            eprintln!("failed discovering T3 worker binaries: {err}");
            std::process::exit(1);
        }
    };
    match run_closed_loop(artifacts, RsiPolicy::default()).await {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("serialize RsiLoopReport")
            );
        }
        Err(err) => {
            eprintln!("rsi-t3-loop failed: {err}");
            std::process::exit(1);
        }
    }
}
