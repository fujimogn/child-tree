//! Measure `spawn` and `close` per backend.
//!
//! `cargo run --release --example latency -- <iterations> <command...>`
//! (default `true`) prints the median and p90 of spawn and of close in microseconds for the
//! cgroup policy `Auto` and for `Off`, after a baseline of std's `spawn`
//! and `kill` + `wait` without a tree.

use std::{
    process::Command,
    time::{Duration, Instant},
};

use child_tree::{Options, linux::CgroupPolicy};

fn main() {
    let mut args = std::env::args().skip(1);
    let iterations: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(200);
    let program: Vec<String> = args.collect();
    let program = if program.is_empty() {
        vec!["true".to_owned()]
    } else {
        program
    };
    let mut spawn = Vec::with_capacity(iterations);
    let mut close = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let mut command = Command::new(&program[0]);
        command.args(&program[1..]);
        let start = Instant::now();
        let mut child = command.spawn().unwrap();
        spawn.push(start.elapsed());
        let start = Instant::now();
        let _ = child.kill();
        child.wait().unwrap();
        close.push(start.elapsed());
    }
    println!(
        "std baseline: spawn {} kill+wait {}",
        summary(&mut spawn),
        summary(&mut close)
    );
    for (label, policy) in [("auto", CgroupPolicy::Auto), ("off", CgroupPolicy::Off)] {
        let options = Options::new().cgroup(policy);
        let mut spawn = Vec::with_capacity(iterations);
        let mut close = Vec::with_capacity(iterations);
        let mut backend = None;
        for _ in 0..iterations {
            let mut command = Command::new(&program[0]);
            command.args(&program[1..]);
            let start = Instant::now();
            let (mut child, tree) = child_tree::spawn_with(&mut command, &options).unwrap();
            spawn.push(start.elapsed());
            backend = Some(tree.containment().backend);
            let start = Instant::now();
            tree.close(&mut child).unwrap();
            close.push(start.elapsed());
            child.wait().unwrap();
        }
        println!(
            "{label} {backend:?}: spawn {} close {}",
            summary(&mut spawn),
            summary(&mut close)
        );
    }
}

fn summary(samples: &mut [Duration]) -> String {
    samples.sort();
    let at = |q: usize| samples[(samples.len() - 1) * q / 100].as_micros();
    format!("p50 {}us p90 {}us", at(50), at(90))
}
