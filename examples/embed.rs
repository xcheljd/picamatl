//! Using picamatl inside a service: a pool of its own, so that one large PDF
//! cannot take every core, and a worker thread for the call itself.
//!
//! ```sh
//! cargo run --release --example embed -- <threads> <file.pdf>...
//! ```
//!
//! Files are optimized at the same time, one call per file, on one shared
//! pool. Nothing is written; each result is one line. See `docs/EMBEDDING.md`.

use std::sync::Arc;
use std::time::Instant;

use picamatl::{optimize_with_report, OptimizeOptions, OptimizeReport};

/// Everything picamatl does in parallel for this call runs on `pool`.
fn optimize_on(pool: &rayon::ThreadPool, pdf: &[u8]) -> (Vec<u8>, OptimizeReport) {
    pool.install(|| optimize_with_report(pdf, OptimizeOptions::default()))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let threads = args.next().ok_or("usage: embed <threads> <file.pdf>...")?;
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads.parse()?)
            .build()?,
    );

    let calls: Vec<_> = args
        .map(|path| {
            let pool = Arc::clone(&pool);
            std::thread::spawn(move || {
                let pdf = match std::fs::read(&path) {
                    Ok(pdf) => pdf,
                    Err(error) => return println!("{path}: {error}"),
                };
                let started = Instant::now();
                let (out, report) = optimize_on(&pool, &pdf);
                println!(
                    "{path}: {} -> {} bytes, rewritten: {}, signatures broken: {}, {:.2} s",
                    pdf.len(),
                    out.len(),
                    report.rewritten,
                    report.signatures.len(),
                    started.elapsed().as_secs_f64(),
                );
            })
        })
        .collect();
    for call in calls {
        call.join().map_err(|_| "a worker panicked")?;
    }
    Ok(())
}
