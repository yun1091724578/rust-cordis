#[path = "../t3_worker.rs"]
mod t3_worker;

use t3_worker::{run_worker, WorkerVariant};

fn main() {
    run_worker(WorkerVariant::SilentRegression);
}
