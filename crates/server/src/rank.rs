//! Ranking models: each one scores a torrent from what bbt knows about it, higher first.
//! Add a model by writing a scoring function and listing it in `MODELS`; sorting, the
//! mark-time log and `bbt-server evaluate` all pick it up from there.

use crate::store::Snapshot;
use std::collections::HashMap;

/// What a model may look at. Counts are the ones known at `Ctx::now`.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: u64,
    pub uploaded_at: i64,
    pub seeders: u32,
    pub leechers: u32,
    pub snatched: u32,
    pub size_bytes: u64,
    /// Share of the download the tracker doesn't count: 1.0 for `100%` free, 0 for none.
    pub free: f64,
    pub category: u16,
    pub uploader: Option<String>,
}

pub struct Ctx<'a> {
    /// The moment being ranked for. Models never use anything later.
    pub now: i64,
    /// Snapshots per torrent, oldest first; models only read those up to `now`.
    pub history: &'a HashMap<u64, Vec<Snapshot>>,
    /// Learned from marks made before `now`.
    pub taste: &'a Taste,
}

pub struct Model {
    /// Stable id, used in the API, the sort menu and the log.
    pub name: &'static str,
    pub label: &'static str,
    /// What it is for, shown with the report.
    pub about: &'static str,
    /// `None` when the model has nothing to go on: ranked last.
    pub score: fn(&Item, &Ctx) -> Option<f64>,
    /// Baselines are what bbt already offered; models are judged against them.
    pub baseline: bool,
    /// Whether `score` looks at `Ctx::history` or `Ctx::taste`. Both take a while to
    /// read, so sorting by a model that doesn't leaves them empty.
    pub reads_history: bool,
    pub reads_taste: bool,
}

pub const MODELS: &[Model] = &[
    Model {
        name: "newest",
        label: "Newest",
        about: "Upload time",
        score: newest,
        baseline: true,
        reads_history: false,
        reads_taste: false,
    },
    Model {
        name: "seeders",
        label: "Most seeders",
        about: "Seeders now",
        score: seeders,
        baseline: true,
        reads_history: false,
        reads_taste: false,
    },
    Model {
        name: "hot",
        label: "Hot",
        about: "Seeders plus twice the leechers, sinking with age",
        score: hot,
        baseline: false,
        reads_history: false,
        reads_taste: false,
    },
    Model {
        name: "demand",
        label: "Demand",
        about: "Snatches per day since upload",
        score: demand,
        baseline: false,
        reads_history: false,
        reads_taste: false,
    },
    Model {
        name: "trending",
        label: "Trending",
        about: "New snatches and leechers per hour over the last day",
        score: trending,
        baseline: false,
        reads_history: true,
        reads_taste: false,
    },
    Model {
        name: "value",
        label: "Best grab",
        about: "Hot, raised when free or in demand, lowered by size",
        score: value,
        baseline: false,
        reads_history: false,
        reads_taste: false,
    },
    Model {
        name: "ratio",
        label: "Ratio builder",
        about: "Leechers per seeder and leechers joining, in the first hours, raised when free",
        score: ratio,
        baseline: false,
        reads_history: true,
        reads_taste: false,
    },
    Model {
        name: "taste",
        label: "Your taste",
        about: "How you marked torrents from the same uploader, category and size",
        score: taste,
        baseline: false,
        reads_history: false,
        reads_taste: true,
    },
    Model {
        name: "taste_hot",
        label: "Your taste × Hot",
        about: "Your taste, weighted by Hot",
        score: taste_hot,
        baseline: false,
        reads_history: false,
        reads_taste: true,
    },
];

pub fn model(name: &str) -> Option<&'static Model> {
    MODELS.iter().find(|m| m.name == name)
}

fn age_hours(it: &Item, ctx: &Ctx) -> f64 {
    (ctx.now - it.uploaded_at).max(0) as f64 / 3600.0
}

fn newest(it: &Item, _: &Ctx) -> Option<f64> {
    Some(it.uploaded_at as f64)
}

fn seeders(it: &Item, _: &Ctx) -> Option<f64> {
    Some(it.seeders as f64)
}

/// Leechers count double: they are demand now, seeders partly demand past.
fn hot(it: &Item, ctx: &Ctx) -> Option<f64> {
    let heat = it.seeders as f64 + 2.0 * it.leechers as f64;
    Some(heat / (age_hours(it, ctx) + 2.0).powf(1.5))
}

/// The added constants keep a two-hour-old torrent with a few snatches from topping
/// everything.
fn demand(it: &Item, ctx: &Ctx) -> Option<f64> {
    Some((it.snatched as f64 + 20.0) / (age_hours(it, ctx) / 24.0 + 2.0))
}

/// Hours a trend is measured over.
pub const TREND_WINDOW_SECS: i64 = 24 * 3600;

/// Gain in snatches (and half the gain in leechers) per hour, from the last reading
/// at least a day old (or the first reading) to the latest one. Counts that haven't
/// changed for a day score 0; a single reading scores nothing.
fn trending(it: &Item, ctx: &Ctx) -> Option<f64> {
    let snaps = ctx.history.get(&it.id)?;
    let known = &snaps[..snaps.partition_point(|s| s.at <= ctx.now)];
    let cur = known.last()?;
    let cut = known.partition_point(|s| s.at <= ctx.now - TREND_WINDOW_SECS);
    let base = if cut > 0 { &known[cut - 1] } else { &known[0] };
    if base.at == cur.at {
        return (cut > 0).then_some(0.0);
    }
    let gain = (cur.snatched as f64 - base.snatched as f64)
        + 0.5 * (cur.leechers as f64 - base.leechers as f64).max(0.0);
    let hours = ((cur.at - base.at) as f64 / 3600.0).max(1.0);
    Some(gain / hours)
}

fn value(it: &Item, ctx: &Ctx) -> Option<f64> {
    let free = 1.0 + 0.5 * it.free;
    let wanted = 1.0 + 0.25 * (it.leechers as f64 / (it.seeders as f64 + 1.0)).min(3.0);
    let gb = it.size_bytes as f64 / 1_073_741_824.0;
    Some(hot(it, ctx)? * free * wanted / (1.0 + gb).powf(0.3))
}

/// The tracker's free promo text (`100%`, `5%`) as the share it doesn't count.
pub fn free_share(free: Option<&str>) -> f64 {
    match free.map(str::trim).filter(|f| !f.is_empty()) {
        None => 0.0,
        Some(f) => f
            .trim_end_matches('%')
            .trim()
            .parse::<f64>()
            .map_or(1.0, |p| (p / 100.0).clamp(0.0, 1.0)),
    }
}

/// Hours after upload when the ratio window is half closed: leechers per seeder fall
/// from about 4 in the first hours to under 0.5 by 8 hours.
pub const RATIO_HALF_HOURS: f64 = 4.0;
/// Leechers per seeder below this are no chance to upload, whatever else.
pub const RATIO_MIN_PER_SEEDER: f64 = 0.5;

/// Leechers per seeder, with no seeders counted as one.
pub fn leech_per_seed(seeders: u32, leechers: u32) -> f64 {
    leechers as f64 / seeders.max(1) as f64
}

/// Whether the Ratio list holds a torrent with these counts.
pub fn worth_seeding(seeders: u32, leechers: u32) -> bool {
    leechers > 0 && leech_per_seed(seeders, leechers) >= RATIO_MIN_PER_SEEDER
}

/// Change in leechers over the last hour or so: from the last reading at least
/// 30 minutes old (or the first reading) to the latest. `None` with one reading.
pub fn leech_change(snaps: &[Snapshot], now: i64) -> Option<i64> {
    let known = &snaps[..snaps.partition_point(|s| s.at <= now)];
    let cur = known.last()?;
    let cut = known.partition_point(|s| s.at <= now - 1800);
    let base = if cut > 0 { &known[cut - 1] } else { &known[0] };
    (base.at != cur.at).then(|| cur.leechers as i64 - base.leechers as i64)
}

/// Which torrents are worth downloading to build ratio: many leechers to each seeder
/// (an actual crowd, not one leecher), more joining, early on, free, and a size that
/// uploads a lot but still finishes soon.
fn ratio(it: &Item, ctx: &Ctx) -> Option<f64> {
    if it.leechers == 0 {
        return Some(0.0);
    }
    let per = leech_per_seed(it.seeders, it.leechers).min(10.0);
    let crowd = (1.0 + it.leechers as f64).ln();
    let fresh = 1.0 / (1.0 + (age_hours(it, ctx) / RATIO_HALF_HOURS).powi(3));
    let joining = ctx
        .history
        .get(&it.id)
        .and_then(|s| leech_change(s, ctx.now))
        .map_or(1.0, |d| (1.0 + 0.1 * d as f64).clamp(0.5, 1.5));
    let free = 1.0 + 0.5 * it.free;
    let gb = it.size_bytes as f64 / 1_073_741_824.0;
    let size = if gb < 2.0 {
        (gb / 2.0).sqrt().max(0.3)
    } else if gb > 20.0 {
        (20.0 / gb).sqrt()
    } else {
        1.0
    };
    Some(per * crowd * fresh * joining * free * size)
}

fn taste(it: &Item, ctx: &Ctx) -> Option<f64> {
    ctx.taste.score(it)
}

fn taste_hot(it: &Item, ctx: &Ctx) -> Option<f64> {
    Some(taste(it, ctx)? * hot(it, ctx)?)
}

/// How much you wanted a torrent, from its mark: higher is keener.
pub fn grade(mark: crate::queries::Mark) -> u8 {
    use crate::queries::Mark::*;
    match mark {
        Viewed => 0,
        ViewLater => 1,
        DownloadLater => 2,
        Downloaded => 3,
    }
}
pub const MAX_GRADE: u8 = 3;

/// Your marks, summed per uploader, category and size band. Scores a torrent by
/// combining how keen you were on each of its traits (naive Bayes on log-odds).
#[derive(Debug, Default)]
pub struct Taste {
    n: f64,
    sum: f64,
    uploader: HashMap<String, (f64, f64)>,
    category: HashMap<u16, (f64, f64)>,
    size: HashMap<i32, (f64, f64)>,
}

/// Marks needed before taste scores anything.
pub const TASTE_MIN_MARKS: f64 = 20.0;
/// Pull towards your overall keenness, in marks: a trait seen once says little.
const TASTE_PRIOR_WEIGHT: f64 = 5.0;

fn size_band(bytes: u64) -> i32 {
    let gb = (bytes as f64 / 1_073_741_824.0).max(1e-3);
    (gb.log2().floor() as i32).clamp(-3, 6)
}

impl Taste {
    /// Learn from (torrent, grade) pairs. Keenness is grade / MAX_GRADE.
    pub fn train<'a>(examples: impl IntoIterator<Item = (&'a Item, u8)>) -> Self {
        let mut t = Taste::default();
        for (it, g) in examples {
            let y = g as f64 / MAX_GRADE as f64;
            t.n += 1.0;
            t.sum += y;
            let add = |e: &mut (f64, f64)| {
                e.0 += y;
                e.1 += 1.0;
            };
            if let Some(u) = &it.uploader {
                add(t.uploader.entry(u.clone()).or_default());
            }
            add(t.category.entry(it.category).or_default());
            add(t.size.entry(size_band(it.size_bytes)).or_default());
        }
        t
    }

    pub fn score(&self, it: &Item) -> Option<f64> {
        if self.n < TASTE_MIN_MARKS {
            return None;
        }
        let clamp = |p: f64| p.clamp(0.01, 0.99);
        let logit = |p: f64| (clamp(p) / (1.0 - clamp(p))).ln();
        let prior = self.sum / self.n;
        let lift = |e: Option<&(f64, f64)>| {
            let (sum, n) = e.copied().unwrap_or_default();
            logit((sum + TASTE_PRIOR_WEIGHT * prior) / (n + TASTE_PRIOR_WEIGHT)) - logit(prior)
        };
        let z = logit(prior)
            + it.uploader
                .as_ref()
                .map_or(0.0, |u| lift(self.uploader.get(u)))
            + lift(self.category.get(&it.category))
            + lift(self.size.get(&size_band(it.size_bytes)));
        Some(1.0 / (1.0 + (-z).exp()))
    }
}

/// Order for ranking: `None` below every score.
pub fn key(s: Option<f64>) -> f64 {
    s.unwrap_or(f64::NEG_INFINITY)
}

/// Pairs of torrents you graded differently, and how many of them the scores put in
/// your order (ties count half). `items` are (score, grade); higher score is better.
pub fn pairwise(items: &[(f64, u8)]) -> (f64, f64) {
    let mut by_grade: Vec<Vec<f64>> = vec![Vec::new(); MAX_GRADE as usize + 1];
    for &(s, g) in items {
        by_grade[g as usize].push(s);
    }
    for v in &mut by_grade {
        v.sort_by(f64::total_cmp);
    }
    let (mut wins, mut pairs) = (0.0, 0.0);
    for hi in 1..by_grade.len() {
        for lo in 0..hi {
            let low = &by_grade[lo];
            for &s in &by_grade[hi] {
                let below = low.partition_point(|&x| x < s);
                let equal = low.partition_point(|&x| x <= s) - below;
                wins += below as f64 + 0.5 * equal as f64;
            }
            pairs += (by_grade[hi].len() * low.len()) as f64;
        }
    }
    (wins, pairs)
}

/// How much of the grade total lands in the top `share` of the ranking, and the
/// grade total. Ties at the cut share the places left.
pub fn top_share(items: &[(f64, u8)], share: f64) -> (f64, f64) {
    let mut sorted: Vec<(f64, u8)> = items.to_vec();
    sorted.sort_by(|a, b| b.0.total_cmp(&a.0));
    let k = ((sorted.len() as f64) * share).ceil() as usize;
    let total: f64 = sorted.iter().map(|x| x.1 as f64).sum();
    let mut got = 0.0;
    let mut i = 0;
    while i < sorted.len() && i < k {
        let mut j = i;
        while j < sorted.len() && sorted[j].0 == sorted[i].0 {
            j += 1;
        }
        let places = (k.min(j) - i) as f64 / (j - i) as f64;
        got += sorted[i..j].iter().map(|x| x.1 as f64).sum::<f64>() * places;
        i = j;
    }
    (got, total)
}

/// The place of item `i` when ranked by score: 1-based, ties share the average place.
/// The same as `positions(scores)[i]`, without ranking the rest.
pub fn position(scores: &[f64], i: usize) -> f64 {
    let (mut above, mut same) = (0usize, 0usize);
    for s in scores {
        above += usize::from(*s > scores[i]);
        same += usize::from(*s == scores[i]);
    }
    (2 * above + 1 + same) as f64 / 2.0
}

/// 1-based position of each item when ranked by score (ties share the average place).
pub fn positions(scores: &[f64]) -> Vec<f64> {
    let mut order: Vec<usize> = (0..scores.len()).collect();
    order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
    let mut pos = vec![0.0; scores.len()];
    let mut i = 0;
    while i < order.len() {
        let mut j = i;
        while j < order.len() && scores[order[j]] == scores[order[i]] {
            j += 1;
        }
        let avg = (i + 1 + j) as f64 / 2.0;
        for &o in &order[i..j] {
            pos[o] = avg;
        }
        i = j;
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3600;

    fn item(id: u64, age_h: i64, seeders: u32, leechers: u32, snatched: u32) -> Item {
        Item {
            id,
            uploaded_at: 100 * H - age_h * H,
            seeders,
            leechers,
            snatched,
            size_bytes: 2 << 30,
            free: 0.0,
            category: 1,
            uploader: Some("a".into()),
        }
    }

    fn snap(at: i64, snatched: u32, leechers: u32) -> Snapshot {
        Snapshot {
            at,
            seeders: 0,
            leechers,
            snatched,
        }
    }

    fn with<R>(history: HashMap<u64, Vec<Snapshot>>, f: impl FnOnce(&Ctx) -> R) -> R {
        let taste = Taste::default();
        f(&Ctx {
            now: 100 * H,
            history: &history,
            taste: &taste,
        })
    }

    /// Sorting leaves out what a model says it doesn't read, so what it says must be so.
    #[test]
    fn models_name_everything_they_read() {
        let liked: Vec<Item> = (0..30).map(|i| item(i, 5, 1, 1, 1)).collect();
        let taste = Taste::train(liked.iter().map(|it| (it, 3)));
        let history = HashMap::from([(1, vec![snap(70 * H, 1, 1), snap(100 * H - 60, 50, 9)])]);
        let (no_taste, no_history) = (Taste::default(), HashMap::new());
        let it = item(1, 3, 4, 40, 50);
        let score = |m: &Model, history, taste| {
            let now = 100 * H;
            (m.score)(
                &it,
                &Ctx {
                    now,
                    history,
                    taste,
                },
            )
        };
        for m in MODELS {
            let full = score(m, &history, &taste);
            assert!(full.is_some(), "{}", m.name);
            let bare = score(m, &no_history, &taste);
            assert_eq!(bare != full, m.reads_history, "{} and history", m.name);
            let bare = score(m, &history, &no_taste);
            assert_eq!(bare != full, m.reads_taste, "{} and taste", m.name);
        }
    }

    #[test]
    fn hot_and_demand_favour_activity_and_youth() {
        with(HashMap::new(), |c| {
            let young = hot(&item(1, 2, 10, 5, 0), c).unwrap();
            let old = hot(&item(2, 48, 10, 5, 0), c).unwrap();
            assert!(young > old);
            assert!(
                hot(&item(3, 2, 10, 6, 0), c).unwrap() > young,
                "leechers count"
            );
            assert!(demand(&item(4, 24, 0, 0, 100), c) > demand(&item(5, 24, 0, 0, 10), c));
            assert!(demand(&item(6, 1, 0, 0, 3), c) < demand(&item(7, 48, 0, 0, 100), c));
        });
    }

    #[test]
    fn trending_reads_only_the_past() {
        let mut h = HashMap::new();
        h.insert(
            1,
            vec![
                snap(70 * H, 10, 0),
                snap(90 * H, 40, 4),
                snap(110 * H, 999, 0),
            ],
        );
        h.insert(2, vec![snap(99 * H, 5, 0)]);
        h.insert(3, vec![snap(50 * H, 7, 0)]);
        with(h, |c| {
            // From 70 h (last reading a day before 100 h) to 90 h: 30 snatches + 2.
            assert_eq!(trending(&item(1, 1, 0, 0, 0), c), Some(32.0 / 20.0));
            assert_eq!(trending(&item(2, 1, 0, 0, 0), c), None, "one reading");
            assert_eq!(
                trending(&item(3, 1, 0, 0, 0), c),
                Some(0.0),
                "unchanged for a day"
            );
            assert_eq!(trending(&item(4, 1, 0, 0, 0), c), None, "no history");
        });
    }

    #[test]
    fn value_prefers_free_wanted_and_small() {
        with(HashMap::new(), |c| {
            let base = item(1, 5, 10, 2, 0);
            let v = value(&base, c).unwrap();
            assert!(
                value(
                    &Item {
                        free: 1.0,
                        ..base.clone()
                    },
                    c
                )
                .unwrap()
                    > v
            );
            assert!(
                value(
                    &Item {
                        leechers: 20,
                        seeders: 2,
                        ..base.clone()
                    },
                    c
                )
                .unwrap()
                    > v
            );
            assert!(
                value(
                    &Item {
                        size_bytes: 40 << 30,
                        ..base.clone()
                    },
                    c
                )
                .unwrap()
                    < v
            );
        });
    }

    #[test]
    fn taste_learns_uploaders() {
        let liked = Item {
            uploader: Some("liked".into()),
            ..item(1, 1, 0, 0, 0)
        };
        let other = Item {
            uploader: Some("other".into()),
            ..item(2, 1, 0, 0, 0)
        };
        let few = Taste::train([(&liked, 3)]);
        assert_eq!(few.score(&liked), None, "too few marks");
        let mut ex: Vec<(&Item, u8)> = vec![(&liked, 3); 10];
        ex.extend(vec![(&other, 0); 15]);
        let t = Taste::train(ex);
        assert!(t.score(&liked).unwrap() > t.score(&other).unwrap());
        let unknown = Item {
            uploader: Some("new".into()),
            ..item(3, 1, 0, 0, 0)
        };
        let s = t.score(&unknown).unwrap();
        assert!(s < t.score(&liked).unwrap() && s > t.score(&other).unwrap());
    }

    #[test]
    fn metrics() {
        // Perfect order, reversed order, all tied.
        let good = [(3.0, 2), (2.0, 1), (1.0, 0)];
        assert_eq!(pairwise(&good), (3.0, 3.0));
        let bad = [(1.0, 2), (2.0, 1), (3.0, 0)];
        assert_eq!(pairwise(&bad), (0.0, 3.0));
        let tied = [(1.0, 2), (1.0, 0)];
        assert_eq!(pairwise(&tied), (0.5, 1.0));
        assert_eq!(
            pairwise(&[(1.0, 1), (2.0, 1)]),
            (0.0, 0.0),
            "same grade: no pair"
        );

        let ten: Vec<(f64, u8)> = (0..10).map(|i| (i as f64, (i == 9) as u8 * 3)).collect();
        assert_eq!(top_share(&ten, 0.1), (3.0, 3.0));
        let flat: Vec<(f64, u8)> = (0..10).map(|i| (0.0, (i == 0) as u8)).collect();
        assert_eq!(top_share(&flat, 0.1), (0.1, 1.0), "ties share the place");

        let scores = [5.0, 9.0, 5.0, 1.0, f64::NEG_INFINITY, f64::NEG_INFINITY];
        assert_eq!(positions(&scores), [2.5, 1.0, 2.5, 4.0, 5.5, 5.5]);
        let one_by_one: Vec<f64> = (0..scores.len()).map(|i| position(&scores, i)).collect();
        assert_eq!(one_by_one, positions(&scores));
    }

    #[test]
    fn names_are_unique() {
        for (i, m) in MODELS.iter().enumerate() {
            assert!(MODELS[i + 1..].iter().all(|o| o.name != m.name));
            assert!(model(m.name).is_some());
        }
    }

    #[test]
    fn reads_free_promos_as_a_share() {
        assert_eq!(free_share(None), 0.0);
        assert_eq!(free_share(Some("100%")), 1.0);
        assert_eq!(free_share(Some("5%")), 0.05);
        assert_eq!(free_share(Some("Yes")), 1.0);
    }

    #[test]
    fn ratio_wants_a_crowd_early_and_growing() {
        let history = HashMap::new();
        let taste = Taste::default();
        let ctx = Ctx {
            now: 100 * H,
            history: &history,
            taste: &taste,
        };
        let r = |it: Item| ratio(&it, &ctx).unwrap();
        // Many leechers to few seeders beats the reverse; none at all scores nothing.
        assert!(r(item(1, 1, 2, 20, 0)) > r(item(2, 1, 20, 2, 0)));
        assert_eq!(r(item(3, 1, 2, 0, 0)), 0.0);
        // One leecher alone is no crowd.
        assert!(r(item(4, 1, 0, 1, 0)) < r(item(5, 1, 3, 9, 0)));
        // The window closes: same counts at 1 hour beat 6 hours.
        assert!(r(item(6, 1, 2, 10, 0)) > 3.0 * r(item(7, 6, 2, 10, 0)));
        // Free beats not free.
        let free = Item {
            free: 1.0,
            ..item(8, 1, 2, 10, 0)
        };
        assert!(r(free) > r(item(9, 1, 2, 10, 0)));
        // Leechers joining over the last hour raise it.
        let snap = |at: i64, leechers: u32| Snapshot {
            at,
            seeders: 2,
            leechers,
            snatched: 0,
        };
        let grow = HashMap::from([(10, vec![snap(99 * H, 2), snap(100 * H, 10)])]);
        let ctx2 = Ctx {
            history: &grow,
            ..ctx
        };
        assert!(ratio(&item(10, 1, 2, 10, 0), &ctx2).unwrap() > r(item(10, 1, 2, 10, 0)));
        assert_eq!(leech_change(&grow[&10], 100 * H), Some(8));
        assert_eq!(leech_change(&grow[&10][..1], 100 * H), None);
    }
}
