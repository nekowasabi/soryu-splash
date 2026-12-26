use anyhow::{Result, ensure};
use soryu::{
    types::{HistoryVersion, SessionId},
    vcm::VcmStore,
};
use std::{hint::black_box, time::Instant};
fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = VcmStore::open(dir.path(), SessionId("probe".into()), vec![])?;
    let mut data = Vec::with_capacity(50 * 1024 * 1024);
    for i in 0..1_000_000 {
        data.extend_from_slice(
            format!("test {i:08} passed | output validated successfully\n").as_bytes(),
        );
    }
    data.resize(50 * 1024 * 1024, b' ');
    data.extend_from_slice(b"UNIQUE-TERMINAL-ERROR");
    store.save(HistoryVersion(1), &data)?;
    let mut times = Vec::new();
    for _ in 0..10 {
        let start = Instant::now();
        let found = store.grep(black_box("UNIQUE-TERMINAL-ERROR"), None)?;
        times.push(start.elapsed().as_secs_f64() * 1000.);
        ensure!(found.contains("@52428800"), "missing tail match");
    }
    println!("{times:?}");
    ensure!(times.iter().all(|ms| *ms <= 5.), "grep took over 5ms");
    Ok(())
}
