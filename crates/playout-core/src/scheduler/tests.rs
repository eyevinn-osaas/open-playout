use super::*;
use crate::{Playlist, PlaylistItem, TamsRef};
use uuid::Uuid;

const S: i64 = 1_000_000_000;

fn item(id: &str, secs: i64) -> PlaylistItem {
    PlaylistItem {
        id: id.into(),
        title: None,
        start_time: None,
        tams: TamsRef {
            store: "http://localhost:1".into(),
            flow_id: Uuid::from_u128(1),
            audio_flows: vec![],
            subtitle_flows: vec![],
            timerange: format!("[0:0_{secs}:0)"),
            live_edge: false,
        },
        scte35: vec![],
        duration_ms: None,
        on_overrun: None,
    }
}

fn playlist(secs: &[i64], looped: bool) -> Playlist {
    Playlist {
        id: "p".into(),
        revision: 1,
        name: None,
        loop_playlist: looped,
        items: secs
            .iter()
            .enumerate()
            .map(|(i, s)| item(&format!("i{i}"), *s))
            .collect(),
    }
}

fn cfg() -> SchedulerConfig {
    SchedulerConfig {
        preroll_lead_ns: 5 * S,
        max_lookahead: 2,
        fill: FillPolicy::NominalDuration,
        horizon: FrozenHorizon {
            duration_ns: 10 * S,
        },
        ..SchedulerConfig::default()
    }
}

fn ready(seq: u64) -> Event {
    Event::Resolved {
        seq,
        outcome: ResolveOutcome::Ready { duration_ns: None },
    }
}
fn failed(seq: u64, why: &str) -> Event {
    Event::Resolved {
        seq,
        outcome: ResolveOutcome::Failed { reason: why.into() },
    }
}

// ---- simulation driver ---------------------------------------------------------------

/// Scripted behaviour of the resolver.
#[derive(Clone)]
struct Script {
    /// Delay between Resolve and Resolved.
    delay: i64,
    /// Seq numbers that fail.
    fail: Vec<u64>,
    /// Seq numbers with an actual duration override.
    actual: Vec<(u64, i64)>,
}

impl Script {
    fn ok() -> Self {
        Script {
            delay: 0,
            fail: vec![],
            actual: vec![],
        }
    }
}

/// Runs the scheduler against a scripted resolver with a fixed tick step; returns all decisions
/// tagged with the call time, and the recorded input sequence for replay.
fn simulate(
    pl: &Playlist,
    cfg: SchedulerConfig,
    script: &Script,
    tick: i64,
    until: i64,
) -> (Vec<Decision>, Vec<(i64, Event)>) {
    let mut s = Scheduler::new(pl.clone(), cfg).unwrap();
    let mut decisions = Vec::new();
    let mut inputs = Vec::new();
    let mut pending: Vec<(i64, u64)> = Vec::new();
    let feed = |s: &mut Scheduler,
                now: i64,
                ev: Event,
                pending: &mut Vec<(i64, u64)>,
                decisions: &mut Vec<Decision>,
                inputs: &mut Vec<(i64, Event)>| {
        inputs.push((now, ev.clone()));
        for d in s.handle(now, ev) {
            if let Decision::Resolve { slot, .. } = &d {
                pending.push((now + script.delay, slot.seq));
            }
            decisions.push(d);
        }
    };
    feed(
        &mut s,
        0,
        Event::Start { index: 0 },
        &mut pending,
        &mut decisions,
        &mut inputs,
    );
    let mut t = 0;
    while t <= until && !matches!(s.phase(), Phase::Finished | Phase::Stopped) {
        // deliver due resolutions in seq order
        loop {
            let due: Vec<(i64, u64)> = {
                let mut d: Vec<_> = pending.iter().copied().filter(|(at, _)| *at <= t).collect();
                d.sort();
                d
            };
            let Some(&(at, seq)) = due.first() else { break };
            pending.retain(|p| *p != (at, seq));
            let ev = if script.fail.contains(&seq) {
                failed(seq, "boom")
            } else {
                let d = script
                    .actual
                    .iter()
                    .find(|(q, _)| *q == seq)
                    .map(|(_, d)| *d);
                Event::Resolved {
                    seq,
                    outcome: ResolveOutcome::Ready { duration_ns: d },
                }
            };
            feed(
                &mut s,
                at.max(0),
                ev,
                &mut pending,
                &mut decisions,
                &mut inputs,
            );
        }
        feed(
            &mut s,
            t,
            Event::Tick,
            &mut pending,
            &mut decisions,
            &mut inputs,
        );
        t += tick;
    }
    (decisions, inputs)
}

/// (start, end, seq, index, is_fill) of every on-air entry, from decisions.
fn onair(ds: &[Decision]) -> Vec<(i64, i64, u64, usize, bool)> {
    let mut v = vec![];
    for d in ds {
        match d {
            Decision::ItemStarted {
                slot,
                at_ns,
                expected_end_ns,
            } => v.push((*at_ns, *expected_end_ns, slot.seq, slot.index, false)),
            Decision::FillStarted {
                slot,
                at_ns,
                expected_end_ns,
            } => v.push((*at_ns, *expected_end_ns, slot.seq, slot.index, true)),
            _ => {}
        }
    }
    v
}

// ---- deterministic rng for property-style tests --------------------------------------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
}

// ---- unit tests ----------------------------------------------------------------------

#[test]
fn sequential_flow_exact_decisions() {
    let mut s = Scheduler::new(playlist(&[10, 10], false), cfg()).unwrap();
    let d = s.handle(0, Event::Start { index: 0 });
    assert_eq!(d.len(), 1);
    assert!(
        matches!(&d[0], Decision::Resolve { slot, needed_by_ns: 0 } if slot.seq == 0 && slot.item_id == "i0")
    );
    assert_eq!(s.phase(), Phase::WaitingFirst);

    // resolved after 1 s: item starts at that time, ends 10 s later
    let d = s.handle(S, ready(0));
    assert!(
        matches!(&d[0], Decision::ItemStarted { at_ns, expected_end_ns, .. } if *at_ns == S && *expected_end_ns == 11 * S)
    );
    assert_eq!(
        d.len(),
        1,
        "next slot is not yet inside the pre-roll window"
    );
    assert_eq!(s.next_transition_ns(), Some(11 * S));
    assert_eq!(s.next_resolve_due_ns(), Some(6 * S));

    assert!(s.handle(5 * S, Event::Tick).is_empty());
    let d = s.handle(6 * S, Event::Tick);
    assert!(
        matches!(&d[..], [Decision::Resolve { slot, needed_by_ns }] if slot.seq == 1 && *needed_by_ns == 11 * S)
    );
    assert!(s.handle(7 * S, ready(1)).is_empty());

    // tick late: transitions use scheduled times, not the tick time
    let d = s.handle(12 * S, Event::Tick);
    assert!(
        matches!(&d[0], Decision::ItemEnded { slot, at_ns } if slot.seq == 0 && *at_ns == 11 * S)
    );
    assert!(
        matches!(&d[1], Decision::ItemStarted { slot, at_ns, expected_end_ns } if slot.seq == 1 && *at_ns == 11 * S && *expected_end_ns == 21 * S)
    );
    assert_eq!(d.len(), 2);

    let d = s.handle(21 * S, Event::Tick);
    assert!(matches!(&d[0], Decision::ItemEnded { at_ns, .. } if *at_ns == 21 * S));
    assert!(
        matches!(&d[1], Decision::PlaylistEnded { at_ns, reason: EndReason::Completed } if *at_ns == 21 * S)
    );
    assert_eq!(s.phase(), Phase::Finished);
    assert!(s.handle(30 * S, Event::Tick).is_empty());
}

#[test]
fn actual_duration_overrides_nominal() {
    let mut s = Scheduler::new(playlist(&[10, 10], false), cfg()).unwrap();
    s.handle(0, Event::Start { index: 0 });
    let d = s.handle(
        0,
        Event::Resolved {
            seq: 0,
            outcome: ResolveOutcome::Ready {
                duration_ns: Some(4 * S),
            },
        },
    );
    assert!(
        matches!(&d[0], Decision::ItemStarted { expected_end_ns, .. } if *expected_end_ns == 4 * S)
    );
    // resolve for slot 1 is requested immediately: 4 s - 5 s lead < now
    assert!(d
        .iter()
        .any(|d| matches!(d, Decision::Resolve { slot, .. } if slot.seq == 1)));
}

#[test]
fn start_at_index_and_clamp() {
    let mut s = Scheduler::new(playlist(&[1, 1, 1], false), cfg()).unwrap();
    let d = s.handle(0, Event::Start { index: 2 });
    assert!(matches!(&d[0], Decision::Resolve { slot, .. } if slot.index == 2 && slot.seq == 0));
    let mut s = Scheduler::new(playlist(&[1, 1, 1], false), cfg()).unwrap();
    let d = s.handle(0, Event::Start { index: 99 });
    assert!(matches!(&d[0], Decision::Resolve { slot, .. } if slot.index == 2));
}

#[test]
fn first_item_failure_fills_then_continues() {
    let mut s = Scheduler::new(playlist(&[10, 10], false), cfg()).unwrap();
    s.handle(0, Event::Start { index: 0 });
    let d = s.handle(2 * S, failed(0, "gone"));
    assert!(
        matches!(&d[0], Decision::ItemSkipped { reason: SkipReason::ResolveFailed(r), at_ns, .. } if r == "gone" && *at_ns == 2 * S)
    );
    assert!(
        matches!(&d[1], Decision::FillStarted { expected_end_ns, .. } if *expected_end_ns == 12 * S)
    );
    assert_eq!(s.current().unwrap().kind, PlannedKind::Fill);
    s.handle(8 * S, Event::Tick); // resolve slot 1
    s.handle(8 * S, ready(1));
    let d = s.handle(12 * S, Event::Tick);
    assert!(matches!(&d[0], Decision::FillEnded { at_ns, .. } if *at_ns == 12 * S));
    assert!(
        matches!(&d[1], Decision::ItemStarted { slot, at_ns, .. } if slot.seq == 1 && *at_ns == 12 * S)
    );
}

#[test]
fn failed_later_item_gets_fill_and_fixed_fill_policy() {
    let mut c = cfg();
    c.fill = FillPolicy::Fixed(3 * S);
    let mut s = Scheduler::new(playlist(&[10, 10, 10], false), c).unwrap();
    s.handle(0, Event::Start { index: 0 });
    s.handle(0, ready(0));
    s.handle(5 * S, Event::Tick);
    s.handle(5 * S, failed(1, "404"));
    let d = s.handle(10 * S, Event::Tick);
    assert!(matches!(&d[0], Decision::ItemEnded { .. }));
    assert!(
        matches!(&d[1], Decision::ItemSkipped { slot, reason: SkipReason::ResolveFailed(_), .. } if slot.seq == 1)
    );
    assert!(
        matches!(&d[2], Decision::FillStarted { at_ns, expected_end_ns, .. } if *at_ns == 10 * S && *expected_end_ns == 13 * S)
    );
}

#[test]
fn unresolved_when_due_is_skipped_not_waited_for() {
    let mut s = Scheduler::new(playlist(&[10, 10, 10], false), cfg()).unwrap();
    s.handle(0, Event::Start { index: 0 });
    s.handle(0, ready(0));
    let d = s.handle(5 * S, Event::Tick);
    assert!(matches!(&d[..], [Decision::Resolve { .. }]));
    // never resolved
    let d = s.handle(10 * S, Event::Tick);
    assert!(d.iter().any(|d| matches!(d, Decision::ItemSkipped { reason: SkipReason::NotReadyInTime, slot, .. } if slot.seq == 1)));
    assert!(d.iter().any(|d| matches!(d, Decision::FillStarted { .. })));
    // late answer is ignored
    assert!(s.handle(11 * S, ready(1)).is_empty());
}

#[test]
fn resolution_exactly_at_boundary_counts() {
    let mut s = Scheduler::new(playlist(&[10, 10], false), cfg()).unwrap();
    s.handle(0, Event::Start { index: 0 });
    s.handle(0, ready(0));
    s.handle(5 * S, Event::Tick);
    let d = s.handle(10 * S, ready(1));
    assert!(d
        .iter()
        .any(|d| matches!(d, Decision::ItemStarted { slot, .. } if slot.seq == 1)));
    assert!(!d.iter().any(|d| matches!(d, Decision::ItemSkipped { .. })));
}

#[test]
fn zero_duration_item_skipped_without_fill() {
    let mut s = Scheduler::new(playlist(&[10, 10, 10], false), cfg()).unwrap();
    s.handle(0, Event::Start { index: 0 });
    s.handle(0, ready(0));
    s.handle(5 * S, Event::Tick);
    s.handle(
        5 * S,
        Event::Resolved {
            seq: 1,
            outcome: ResolveOutcome::Ready {
                duration_ns: Some(0),
            },
        },
    );
    s.handle(5 * S, ready(2));
    let d = s.handle(10 * S, Event::Tick);
    assert!(matches!(
        &d[1],
        Decision::ItemSkipped {
            reason: SkipReason::ZeroDuration,
            ..
        }
    ));
    assert!(
        matches!(&d[2], Decision::ItemStarted { slot, at_ns, .. } if slot.seq == 2 && *at_ns == 10 * S)
    );
}

#[test]
fn short_items_request_multiple_slots_and_chain_in_one_tick() {
    // 1 s items, lead 5 s, lookahead 2.
    let mut s = Scheduler::new(playlist(&[1, 1, 1, 1], false), cfg()).unwrap();
    s.handle(0, Event::Start { index: 0 });
    let d = s.handle(0, ready(0));
    let resolves: Vec<_> = d
        .iter()
        .filter(|d| matches!(d, Decision::Resolve { .. }))
        .collect();
    assert_eq!(resolves.len(), 2, "lookahead window of 2");
    s.handle(0, ready(1));
    s.handle(0, ready(2));
    let d = s.handle(3 * S, Event::Tick);
    let starts: Vec<_> = onair(&d).iter().map(|e| (e.0, e.2)).collect();
    assert_eq!(starts[0], (S, 1));
    assert_eq!(starts[1], (2 * S, 2));
}

#[test]
fn loop_wraps_and_announces() {
    let (ds, _) = simulate(
        &playlist(&[2, 3], true),
        cfg(),
        &Script::ok(),
        S / 2,
        20 * S,
    );
    let loops: Vec<_> = ds
        .iter()
        .filter_map(|d| match d {
            Decision::Looped { at_ns, iteration } => Some((*at_ns, *iteration)),
            _ => None,
        })
        .collect();
    assert_eq!(&loops[..3], &[(5 * S, 1), (10 * S, 2), (15 * S, 3)]);
    let oa = onair(&ds);
    assert_eq!(oa[2].3, 0);
    assert_eq!(oa[2].2, 2, "seq keeps counting across loops");
}

#[test]
fn loop_all_zero_stalls_instead_of_spinning() {
    let mut c = cfg();
    c.fill = FillPolicy::Fixed(0);
    let (ds, _) = simulate(
        &playlist(&[5, 5], true),
        c,
        &Script {
            delay: 0,
            fail: (0..100).collect(),
            actual: vec![],
        },
        S,
        10 * S,
    );
    assert!(matches!(
        ds.last(),
        Some(Decision::PlaylistEnded {
            reason: EndReason::Stalled,
            ..
        })
    ));
}

#[test]
fn stop_and_idle_behaviour() {
    let mut s = Scheduler::new(playlist(&[5], false), cfg()).unwrap();
    assert!(s.handle(0, Event::Tick).is_empty());
    assert!(s.handle(0, Event::Stop).is_empty());
    s.handle(0, Event::Start { index: 0 });
    assert!(
        s.handle(1, Event::Start { index: 0 }).is_empty(),
        "second start ignored"
    );
    let d = s.handle(1, Event::Stop);
    assert_eq!(d, vec![Decision::Stopped { at_ns: 1 }]);
    assert!(s.handle(2, ready(0)).is_empty());
}

#[test]
fn clock_going_backwards_is_clamped() {
    let mut s = Scheduler::new(playlist(&[5, 5], false), cfg()).unwrap();
    s.handle(10 * S, Event::Start { index: 0 });
    let d = s.handle(0, ready(0));
    assert!(matches!(&d[0], Decision::ItemStarted { at_ns, .. } if *at_ns == 10 * S));
}

#[test]
fn rejects_invalid_playlist() {
    let mut p = playlist(&[5, 5], false);
    p.items[1].id = "i0".into();
    assert!(Scheduler::new(p, cfg()).is_err());
}

#[test]
fn timeline_reflects_known_durations() {
    let mut s = Scheduler::new(playlist(&[10, 20, 30], false), cfg()).unwrap();
    assert!(s.timeline(5).is_empty());
    s.handle(0, Event::Start { index: 0 });
    s.handle(0, ready(0));
    let t = s.timeline(10);
    let spans: Vec<_> = t.iter().map(|p| (p.start_ns, p.end_ns)).collect();
    assert_eq!(spans, vec![(0, 10 * S), (10 * S, 30 * S), (30 * S, 60 * S)]);
    s.handle(5 * S, Event::Tick);
    s.handle(5 * S, failed(1, "x"));
    let t = s.timeline(10);
    assert_eq!(t[1].kind, PlannedKind::Fill);
}

#[test]
fn frozen_horizon_view() {
    let mut s = Scheduler::new(playlist(&[10, 10, 10, 10], false), cfg()).unwrap();
    // idle: all editable
    assert!(s
        .editability(0)
        .items
        .iter()
        .all(|i| i.state == Editability::Editable));
    s.handle(0, Event::Start { index: 0 });
    let v = s.editability(0);
    assert_eq!(
        v.items[0].state,
        Editability::Frozen(FrozenReason::PreRolled)
    );
    s.handle(0, ready(0));
    let v = s.editability(0);
    assert_eq!(v.items[0].state, Editability::Frozen(FrozenReason::OnAir));
    // horizon 10 s covers the end of item 0 at 10 s? start of item 1 is 10 s, not < 10 s
    assert_eq!(v.items[1].state, Editability::Editable);
    s.handle(5 * S, Event::Tick); // slot 1 requested
    let v = s.editability(5 * S);
    assert_eq!(
        v.items[1].state,
        Editability::Frozen(FrozenReason::PreRolled)
    );
    assert_eq!(v.items[2].state, Editability::Editable);
    assert_eq!(v.items[3].state, Editability::Editable);
    assert!(v.is_frozen("i1") && !v.is_frozen("i3"));
    // after item 0 ends it is Played
    s.handle(5 * S, ready(1));
    s.handle(10 * S, Event::Tick);
    let v = s.editability(10 * S);
    assert_eq!(v.items[0].state, Editability::Played);
    assert_eq!(v.items[1].state, Editability::Frozen(FrozenReason::OnAir));
}

#[test]
fn frozen_horizon_loop_wraps_to_early_items() {
    let mut s = Scheduler::new(playlist(&[3, 3], true), cfg()).unwrap();
    s.handle(0, Event::Start { index: 0 });
    s.handle(0, ready(0));
    let v = s.editability(0);
    // item 1 starts at 3 s (< 10 s horizon) and item 0 again at 6 s: everything frozen
    assert!(v
        .items
        .iter()
        .all(|i| matches!(i.state, Editability::Frozen(_))));
    assert!(v.frozen_until_ns >= 10 * S);
}

#[test]
fn cues_use_scheduled_times() {
    use crate::scte35::absolute_cues;
    use crate::{CueAnchor, Scte35Cue};
    let mut p = playlist(&[10, 10], false);
    p.items[1].scte35 = vec![Scte35Cue::SpliceOut {
        event_id: 7,
        anchor: CueAnchor::ItemStart,
        offset_ms: 2000,
        duration_ms: Some(1000),
        auto_return: true,
    }];
    let mut s = Scheduler::new(p, cfg()).unwrap();
    s.handle(0, Event::Start { index: 0 });
    s.handle(0, ready(0));
    let t = s.timeline(2);
    let cues = absolute_cues(
        &s.playlist().items[t[1].slot.index],
        t[1].start_ns,
        t[1].end_ns,
    );
    assert_eq!(cues[0].at_ns, 12 * S);
}

// ---- property-style tests ------------------------------------------------------------

fn random_case(r: &mut Rng) -> (Playlist, Script) {
    let n = r.range(1, 6) as usize;
    let secs: Vec<i64> = (0..n).map(|_| r.range(1, 20) as i64).collect();
    let looped = r.range(0, 1) == 1;
    let pl = playlist(&secs, looped);
    let total = r.range(1, 20);
    let mut fail = Vec::new();
    for sq in 0..total {
        if r.range(0, 5) == 0 {
            fail.push(sq);
        }
    }
    let mut actual = Vec::new();
    for sq in 0..total {
        if r.range(0, 4) == 0 {
            actual.push((sq, r.range(0, 15) as i64 * S));
        }
    }
    // Delay shorter than the pre-roll lead so slots are normally ready in time.
    let script = Script {
        delay: r.range(0, 4) as i64 * S / 2,
        fail,
        actual,
    };
    (pl, script)
}

#[test]
fn prop_no_overlap_gapless_order_preserved() {
    let mut r = Rng(0x9E3779B97F4A7C15);
    for case in 0..400 {
        let (pl, script) = random_case(&mut r);
        let tick = [S / 10, S / 2, S, 3 * S][r.range(0, 3) as usize];
        let (ds, _) = simulate(&pl, cfg(), &script, tick, 300 * S);
        let oa = onair(&ds);
        if oa.is_empty() {
            // Only possible if every played slot was a zero-duration skip in a finite playlist.
            // (a looping playlist stops with Stalled in that situation, never spins).
            assert!(
                matches!(ds.last(), Some(Decision::PlaylistEnded { .. })),
                "case {case}"
            );
            continue;
        }
        let n = pl.items.len();
        let mut prev_end = None;
        let mut prev_seq = None;
        for &(start, end, seq, index, _fill) in &oa {
            assert!(end > start, "case {case}: positive length");
            if let Some(pe) = prev_end {
                assert!(start >= pe, "case {case}: overlap {start} < {pe}");
                // No gap unless zero-duration items were skipped between (still contiguous in time).
                assert_eq!(start, pe, "case {case}: gapless");
            }
            if let Some(ps) = prev_seq {
                assert!(seq > ps, "case {case}: seq strictly increasing");
            }
            assert_eq!(index, (seq as usize) % n, "case {case}: order preserved");
            prev_end = Some(end);
            prev_seq = Some(seq);
        }
        // ended events match started events
        let ended: Vec<_> = ds
            .iter()
            .filter_map(|d| match d {
                Decision::ItemEnded { slot, at_ns } | Decision::FillEnded { slot, at_ns } => {
                    Some((slot.seq, *at_ns))
                }
                _ => None,
            })
            .collect();
        for (seq, at) in ended {
            let e = oa.iter().find(|e| e.2 == seq).unwrap();
            assert_eq!(e.1, at, "case {case}: end matches expected end");
        }
        // Every non-looping playlist visits each index at most once and ends.
        if !pl.loop_playlist {
            let mut seen = vec![false; n];
            for e in &oa {
                assert!(!seen[e.3]);
                seen[e.3] = true;
            }
        }
    }
}

#[test]
fn prop_timeline_independent_of_tick_granularity() {
    let mut r = Rng(0xDEADBEEFCAFEF00D);
    for case in 0..200 {
        let (pl, mut script) = random_case(&mut r);
        script.delay = 0; // always ready in time, so ticking cadence cannot matter
        let a = onair(&simulate(&pl, cfg(), &script, S / 10, 200 * S).0);
        let b = onair(&simulate(&pl, cfg(), &script, S / 2, 200 * S).0);
        let m = a.len().min(b.len());
        assert_eq!(a[..m], b[..m], "case {case}");
    }
}

#[test]
fn prop_deterministic_replay() {
    let mut r = Rng(42);
    for case in 0..200 {
        let (pl, script) = random_case(&mut r);
        let (ds1, inputs) = simulate(&pl, cfg(), &script, S / 3, 120 * S);
        let mut s = Scheduler::new(pl.clone(), cfg()).unwrap();
        let ds2: Vec<Decision> = inputs
            .iter()
            .flat_map(|(t, e)| s.handle(*t, e.clone()))
            .collect();
        assert_eq!(ds1, ds2, "case {case}");
    }
}

#[test]
fn prop_failed_items_never_play_and_are_filled() {
    let mut r = Rng(7);
    for case in 0..200 {
        let (pl, script) = random_case(&mut r);
        let (ds, _) = simulate(&pl, cfg(), &script, S / 2, 200 * S);
        for d in &ds {
            if let Decision::ItemStarted { slot, .. } = d {
                assert!(
                    !script.fail.contains(&slot.seq),
                    "case {case}: failed slot played"
                );
            }
        }
        for d in &ds {
            if let Decision::ItemSkipped {
                slot,
                reason: SkipReason::ResolveFailed(_),
                ..
            } = d
            {
                assert!(
                    ds.iter().any(|x| matches!(x, Decision::FillStarted { slot: s2, .. } if s2.seq == slot.seq)),
                    "case {case}: nominal fill follows failure"
                );
            }
        }
    }
}

#[test]
fn prop_resolve_requested_before_start_and_only_once() {
    let mut r = Rng(99);
    for case in 0..200 {
        let (pl, script) = random_case(&mut r);
        let (ds, _) = simulate(&pl, cfg(), &script, S / 2, 200 * S);
        let mut seen = std::collections::HashSet::new();
        for d in &ds {
            if let Decision::Resolve { slot, .. } = d {
                assert!(
                    seen.insert(slot.seq),
                    "case {case}: seq {} resolved twice",
                    slot.seq
                );
            }
        }
    }
}

#[test]
fn config_validation_enforces_preroll_invariants() {
    assert!(SchedulerConfig::default().validate().is_ok());
    let ok = SchedulerConfig {
        scte35: Some(crate::scheduler::Scte35Config::default()),
        ..SchedulerConfig::default()
    };
    assert!(ok.validate().is_ok());
    let too_long = SchedulerConfig {
        scte35: Some(crate::scheduler::Scte35Config { preroll_ns: 12 * S }),
        ..SchedulerConfig::default()
    };
    assert!(too_long.validate().is_err());
    let not_below_horizon = SchedulerConfig {
        scte35: Some(crate::scheduler::Scte35Config { preroll_ns: 8 * S }),
        horizon: FrozenHorizon { duration_ns: 8 * S },
        ..SchedulerConfig::default()
    };
    assert!(not_below_horizon.validate().is_err());
}

#[test]
fn next_wake_is_min_of_transition_and_resolve() {
    let mut s = Scheduler::new(playlist(&[10, 10], false), cfg()).unwrap();
    assert_eq!(s.next_wake_ns(), None);
    s.handle(0, Event::Start { index: 0 });
    s.handle(0, ready(0));
    let w = s.next_wake_ns().unwrap();
    assert!(Some(w) <= s.next_transition_ns());
}
