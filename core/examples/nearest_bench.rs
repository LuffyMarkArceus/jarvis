//! How long recall by meaning takes when it compares the question against
//! every stored vector, by memory size. Answers "why no vector database?"
//! with a measurement (docs/findings/why-no-vector-database.md).
//!
//! cargo run --release -p jarvis-core --example nearest_bench [-- --max 1000000]

use jarvis_core::embed::nearest;
use std::time::Instant;

const DIM: usize = 768; // nomic-embed-text
const QUERIES: usize = 50;
const K: usize = 20; // recall::CANDIDATES
const BUDGET_MS: f64 = 50.0;

/// A small deterministic generator, so runs are comparable (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let x = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (x >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0
    }

    fn vector(&mut self) -> Vec<f32> {
        (0..DIM).map(|_| self.next()).collect()
    }
}

fn main() {
    let max = std::env::args()
        .skip_while(|a| a != "--max")
        .nth(1)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(500_000);
    let sizes: Vec<usize> = [1_000, 10_000, 100_000, 500_000, 1_000_000]
        .into_iter()
        .filter(|n| *n <= max)
        .collect();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let queries: Vec<Vec<f32>> = (0..QUERIES).map(|_| rng.vector()).collect();
    println!("{DIM}-dimensional vectors, {QUERIES} queries each, top {K}:");
    println!(
        "{:>10}  {:>10}  {:>10}  {:>9}",
        "vectors", "median ms", "p95 ms", "memory MB"
    );
    let mut crossover = None;
    for n in sizes {
        let items: Vec<(i64, Vec<f32>)> = (0..n as i64).map(|id| (id, rng.vector())).collect();
        let mut times: Vec<f64> = queries
            .iter()
            .map(|q| {
                let start = Instant::now();
                let found = nearest(q, &items, K);
                std::hint::black_box(found);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        times.sort_by(f64::total_cmp);
        let median = times[times.len() / 2];
        let p95 = times[times.len() * 95 / 100];
        let mb = (n * DIM * 4) as f64 / 1_048_576.0;
        println!("{n:>10}  {median:>10.2}  {p95:>10.2}  {mb:>9.0}");
        if crossover.is_none() && median > BUDGET_MS {
            crossover = Some(n);
        }
    }
    match crossover {
        Some(n) => println!("First size over {BUDGET_MS} ms per query (median): {n} vectors"),
        None => println!("No size over {BUDGET_MS} ms per query (median) up to {max} vectors"),
    }
}
