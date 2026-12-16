//! Deterministic recording and independent full-window scan. See README.md.

#[path = "../src/window.rs"]
mod window;

use serde_json::json;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, BufRead, Write},
    time::Instant,
};
use window::{Crossing, Detector, Key, Rule, Sample, Trigger};

const STEP: u64 = 40;
const WIDTH: u64 = 1_000;

// Each recording row is [receipt_ms, [[group, contributor], ...]].
// All transfer/expiry boundaries fall on this same 40 ms grid.
fn record(mut out: impl Write, chunks: u64) -> io::Result<()> {
    let mut seed = 27_u32;
    let mut draw = |limit| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % limit
    };
    for tick in 0..chunks {
        let frames: Vec<_> = (0..96).map(|_| [draw(320_u32), draw(32_u32)]).collect();
        writeln!(out, "{}", json!([tick * STEP, frames]))?;
    }
    Ok(())
}

#[derive(Default)]
struct Reference {
    items: VecDeque<(u64, Sample)>,
    above: HashSet<Key>,
}

impl Reference {
    // Deliberately recompute both sets from all live observations. Use
    // independent boundary arithmetic and the same fixed target of 5 and 2x.
    fn scan(&mut self, at: u64, trigger: Trigger) -> Vec<Crossing<u64>> {
        while self.items.front().is_some_and(|(t, _)| at - t >= 2 * WIDTH) {
            self.items.pop_front();
        }
        let mut groups = HashMap::new();
        for (t, item) in &self.items {
            let (current, previous, latest) = groups
                .entry(&item.key)
                .or_insert_with(|| (HashSet::new(), HashSet::new(), *t));
            if at - t < WIDTH {
                current.insert(&item.contributor);
                *latest = *t;
            } else {
                previous.insert(&item.contributor);
            }
        }
        let mut hits = Vec::new();
        let mut above = HashSet::new();
        for (key, (current, previous, context)) in groups {
            let (current, previous) = (current.len(), previous.len());
            if current >= 5 && current >= 2 * previous {
                above.insert(key.clone());
                if !self.above.contains(key) {
                    hits.push(Crossing {
                        key: key.clone(),
                        current,
                        previous,
                        end_ms: at,
                        trigger,
                        context,
                    });
                }
            }
        }
        self.above = above;
        hits
    }
}

fn replay(input: impl BufRead, mut out: impl Write, reference: bool) -> io::Result<usize> {
    let mut detector = Detector::new(Rule {
        window_ms: (WIDTH as u32).try_into().map_err(io::Error::other)?,
        min_count: 5_usize.try_into().map_err(io::Error::other)?,
        growth_factor: Some("2".parse().map_err(io::Error::other)?),
    });
    let mut scan = Reference::default();
    let mut count = 0;
    let mut rows = input.lines();
    // Continue for two empty windows, including baseline-only crossings.
    let mut drain = 2 * WIDTH / STEP;
    for tick in 0.. {
        let at = tick * STEP;
        let frames = if let Some(line) = rows.next() {
            let (timestamp, frames): (u64, Vec<[u32; 2]>) = serde_json::from_str(&line?)?;
            if timestamp != at {
                return Err(io::Error::other("expected contiguous 40 ms ticks from 0"));
            }
            frames
        } else if drain > 0 {
            drain -= 1;
            Vec::new()
        } else {
            break;
        };
        count += frames.len();
        let items = frames.into_iter().map(|[key, contributor]| Sample {
            key: [json!(key)].into(),
            contributor: Some(json!(contributor)),
        });
        let mut hits = if reference {
            let mut hits = scan.scan(at, Trigger::Expiry);
            scan.items.extend(items.map(|item| (at, item)));
            hits.extend(scan.scan(at, Trigger::Input));
            hits
        } else {
            detector.ingest(at, items.map(|item| (item, at)))
        };
        // Order across keys does not affect crossing semantics.
        hits.sort_unstable_by_key(|hit| (hit.trigger == Trigger::Input, hit.key[0].as_u64()));
        for hit in hits {
            writeln!(
                out,
                "{} {:?} {} {} {} {}",
                hit.end_ms, hit.trigger, hit.key[0], hit.current, hit.previous, hit.context
            )?;
        }
    }
    Ok(count)
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut out = io::BufWriter::new(io::stdout().lock());
    let reference = match args.next().as_deref() {
        Some("record") => {
            let chunks = args
                .next()
                .map(|s| s.parse())
                .transpose()
                .map_err(io::Error::other)?;
            return record(out, chunks.unwrap_or(2_000));
        }
        Some("scan") => true,
        Some("detect") => false,
        _ => return Err(io::Error::other("use record [chunks], scan or detect")),
    };
    let start = Instant::now();
    let count = replay(io::stdin().lock(), &mut out, reference)?;
    out.flush()?;
    let rate = count as f64 / start.elapsed().as_secs_f64();
    eprintln!("{count} items at {rate:.0} items/s");
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(peak) = status.lines().find(|line| line.starts_with("VmHWM:"))
    {
        eprintln!("{peak}");
    }
    Ok(())
}

#[test]
fn replay_matches_an_independent_scan() -> io::Result<()> {
    let mut recording = Vec::new();
    record(&mut recording, 70)?;
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    replay(&recording[..], &mut expected, true)?;
    replay(&recording[..], &mut actual, false)?;
    assert!(!actual.is_empty());
    assert_eq!(actual, expected);
    Ok(())
}
