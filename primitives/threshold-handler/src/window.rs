//! Two adjacent processing-time windows. Queue entries move exactly twice.
//! Only groups touched at a transition need their predicate re-evaluated.

use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    hash::Hash,
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    rc::Rc,
    str::FromStr,
};

/// Compare integer counts without rounding a decimal growth factor.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Growth {
    numerator: NonZeroU64,
    denominator: u64,
}

#[derive(Debug)]
pub(crate) struct InvalidGrowth;

impl fmt::Display for InvalidGrowth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected a positive decimal with at most six fractional digits")
    }
}

impl std::error::Error for InvalidGrowth {}

impl FromStr for Growth {
    type Err = InvalidGrowth;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (whole, fraction) = match value.split_once('.') {
            Some((_, "")) => return Err(InvalidGrowth),
            Some(parts) => parts,
            None => (value, ""),
        };
        if whole.is_empty()
            || fraction.len() > 6
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(InvalidGrowth);
        }
        Ok(Self {
            numerator: format!("{whole}{fraction}")
                .parse()
                .map_err(|_| InvalidGrowth)?,
            denominator: 10_u64.pow(fraction.len() as u32),
        })
    }
}

#[derive(Debug, Clone, Copy, clap::Args)]
pub(crate) struct Rule {
    /// Width of each adjacent processing-time window, in milliseconds.
    #[arg(long)]
    pub window_ms: NonZeroU32,
    /// Required count in the current window.
    #[arg(long)]
    pub min_count: NonZeroUsize,
    /// Also require this multiple of the previous count, e.g. 1.5.
    #[arg(long)]
    pub growth_factor: Option<Growth>,
}

impl Rule {
    pub fn width(self) -> u64 {
        u64::from(self.window_ms.get())
    }

    pub fn matches(self, current: usize, previous: usize) -> bool {
        current >= self.min_count.get()
            && self.growth_factor.is_none_or(|factor| {
                current as u128 * u128::from(factor.denominator)
                    >= previous as u128 * u128::from(factor.numerator.get())
            })
    }
}

pub(crate) type Key = Rc<[Value]>;

#[derive(Debug, Clone)]
pub(crate) struct Sample {
    pub key: Key,
    pub contributor: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    Input,
    Expiry,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Crossing<C> {
    pub key: Key,
    pub current: usize,
    pub previous: usize,
    pub end_ms: u64,
    pub trigger: Trigger,
    pub context: C,
}

// A large burst can otherwise leave queues and hash tables at their peak
// allocation for as long as a trickle keeps the detector alive.
fn trim_map<K: Eq + Hash, V>(map: &mut HashMap<K, V>) {
    if map.capacity() / 4 > map.len().max(32) {
        map.shrink_to(2 * map.len());
    }
}

#[derive(Default)]
struct Count {
    total: usize,
    // Distinct and ordinary modes never mix within one detector.
    contributors: HashMap<Value, usize>,
}

impl Count {
    fn add(&mut self, sample: &Sample) {
        self.total += 1;
        if let Some(item) = &sample.contributor {
            *self.contributors.entry(item.clone()).or_default() += 1;
        }
    }

    fn remove(&mut self, sample: &Sample) {
        self.total -= 1;
        if let Some(item) = &sample.contributor
            && let Some(count) = self.contributors.get_mut(item)
        {
            *count -= 1;
            if *count == 0 {
                self.contributors.remove(item);
                trim_map(&mut self.contributors);
            }
        }
    }

    fn len(&self) -> usize {
        if self.contributors.is_empty() {
            self.total
        } else {
            self.contributors.len()
        }
    }
}

struct Group<C> {
    current: Count,
    previous: Count,
    above: bool,
    latest: C,
}

struct Entry {
    at: u64,
    sample: Sample,
}

/// The runtime supplies nondecreasing receipt times and a small provenance
/// record for each item. No payload, history of closed keys or clock lives here.
pub(crate) struct Detector<C> {
    rule: Rule,
    current: VecDeque<Entry>,
    previous: VecDeque<Entry>,
    groups: HashMap<Key, Group<C>>,
}

impl<C: Clone> Detector<C> {
    pub fn new(rule: Rule) -> Self {
        Self {
            rule,
            current: VecDeque::new(),
            previous: VecDeque::new(),
            groups: HashMap::new(),
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        let width = self.rule.width();
        let shift = self.current.front().map(|entry| entry.at + width);
        let expire = self.previous.front().map(|entry| entry.at + 2 * width);
        shift.into_iter().chain(expire).min()
    }

    /// One message is a batch. Evaluate each key with its final counts.
    pub fn ingest(
        &mut self,
        now: u64,
        items: impl IntoIterator<Item = (Sample, C)>,
    ) -> Vec<Crossing<C>> {
        let mut out = self.advance(now);
        let mut touched = Vec::new();
        for (sample, context) in items {
            let group = self
                .groups
                .entry(sample.key.clone())
                .and_modify(|g| g.latest = context.clone())
                .or_insert_with(|| Group {
                    current: Count::default(),
                    previous: Count::default(),
                    above: false,
                    latest: context,
                });
            group.current.add(&sample);
            touched.push(sample.key.clone());
            self.current.push_back(Entry { at: now, sample });
        }
        self.evaluate(touched, now, Trigger::Input, &mut out);
        out
    }

    /// Visit every boundary even if the process woke late. Group simultaneous
    /// removals and transfers so a transient intermediate count cannot fire.
    pub fn advance(&mut self, now: u64) -> Vec<Crossing<C>> {
        let mut out = Vec::new();
        let width = self.rule.width();
        while let Some(at) = self.next_deadline().filter(|at| *at <= now) {
            let mut touched = Vec::new();
            while let Some(entry) = self.previous.pop_front_if(|e| e.at + 2 * width == at) {
                let key = entry.sample.key.clone();
                if let Some(group) = self.groups.get_mut(&key) {
                    group.previous.remove(&entry.sample);
                    touched.push(key);
                }
            }
            while let Some(entry) = self.current.pop_front_if(|e| e.at + width == at) {
                let key = entry.sample.key.clone();
                if let Some(group) = self.groups.get_mut(&key) {
                    group.current.remove(&entry.sample);
                    group.previous.add(&entry.sample);
                    touched.push(key);
                }
                self.previous.push_back(entry);
            }
            self.evaluate(touched, at, Trigger::Expiry, &mut out);
        }
        trim_map(&mut self.groups);
        for queue in [&mut self.current, &mut self.previous] {
            if queue.capacity() / 4 > queue.len().max(32) {
                queue.shrink_to(2 * queue.len());
            }
        }
        out
    }

    fn evaluate(
        &mut self,
        touched: Vec<Key>,
        at: u64,
        trigger: Trigger,
        out: &mut Vec<Crossing<C>>,
    ) {
        for key in touched {
            let Some(group) = self.groups.get_mut(&key) else {
                continue;
            };
            let current = group.current.len();
            let previous = group.previous.len();
            if current == 0 && previous == 0 {
                self.groups.remove(&key);
                continue;
            }
            let above = self.rule.matches(current, previous);
            if above && !group.above {
                out.push(Crossing {
                    key,
                    current,
                    previous,
                    end_ms: at,
                    trigger,
                    context: group.latest.clone(),
                });
            }
            group.above = above;
        }
    }
}
