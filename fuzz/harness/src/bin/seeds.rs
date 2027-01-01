//! Writes the seed dumps into `<dir>/<target>/` for every fuzz target (default `fuzz/corpus`).

use std::path::PathBuf;

const TARGETS: &[&str] = &["records", "sub_records", "walker", "front", "index"];

fn main() -> std::io::Result<()> {
    let dir = std::env::args_os()
        .nth(1)
        .map_or_else(|| PathBuf::from("fuzz/corpus"), PathBuf::from);
    let seeds = verne_fuzz_harness::seeds::all();
    for t in TARGETS {
        let d = dir.join(t);
        std::fs::create_dir_all(&d)?;
        for (name, bytes) in &seeds {
            std::fs::write(d.join(format!("seed-{name}")), bytes)?;
        }
    }
    println!(
        "{} seeds for {} targets in {}",
        seeds.len(),
        TARGETS.len(),
        dir.display()
    );
    Ok(())
}
