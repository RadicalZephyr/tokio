#![allow(dead_code)]
//! Experiment: same-tick firing order, save/load, stale handles, and throughput
//! for tick-resolution timers. Each "tick" first fires everything due, then
//! runs "mod code" that may schedule new timers (always for a later tick).
//!
//! Run with `cargo run --release`. Experiment 3 takes a few minutes, most of
//! it at k=1000.

mod tokio_util_wheel;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use hierarchical_hash_wheel_timer::wheels::quad_wheel::QuadWheelWithOverflow;
use hierarchical_hash_wheel_timer::IdOnlyTimerEntry;
use timer_queue::TimerQueue;
use tokio_util_wheel::{Stack, Wheel};

trait Engine {
    type Handle: Copy;
    fn name(&self) -> &'static str;
    fn insert(&mut self, due: u64, id: u64) -> Self::Handle;
    fn cancel(&mut self, h: Self::Handle);
    fn fire_due(&mut self, now: u64, out: &mut Vec<u64>);
}

// ---------- baseline: BTreeMap keyed by (tick, seq); the handle IS the key ----------
#[derive(Default)]
struct BTree {
    seq: u64,
    map: BTreeMap<(u64, u64), u64>,
}
impl Engine for BTree {
    type Handle = (u64, u64);
    fn name(&self) -> &'static str { "BTreeMap<(tick,seq)>" }
    fn insert(&mut self, due: u64, id: u64) -> (u64, u64) {
        let k = (due, self.seq);
        self.seq += 1;
        self.map.insert(k, id);
        k
    }
    fn cancel(&mut self, h: (u64, u64)) { self.map.remove(&h); }
    fn fire_due(&mut self, now: u64, out: &mut Vec<u64>) {
        while let Some(e) = self.map.first_entry() {
            if e.key().0 > now { break; }
            out.push(e.remove());
        }
    }
}

// ---------- BinaryHeap of (tick, seq) + live map, lazy deletion ----------
#[derive(Default)]
struct Heap {
    seq: u64,
    heap: BinaryHeap<Reverse<(u64, u64)>>,
    live: HashMap<u64, u64>,
}
impl Engine for Heap {
    type Handle = u64;
    fn name(&self) -> &'static str { "BinaryHeap + lazy cancel" }
    fn insert(&mut self, due: u64, id: u64) -> u64 {
        let s = self.seq;
        self.seq += 1;
        self.heap.push(Reverse((due, s)));
        self.live.insert(s, id);
        s
    }
    fn cancel(&mut self, h: u64) { self.live.remove(&h); }
    fn fire_due(&mut self, now: u64, out: &mut Vec<u64>) {
        while let Some(&Reverse((due, s))) = self.heap.peek() {
            if due > now { break; }
            self.heap.pop();
            if let Some(id) = self.live.remove(&s) { out.push(id); }
        }
    }
}

// ---------- timer-queue (Ralith): slab + hierarchical wheel ----------
#[derive(Default)]
struct TQ(TimerQueue<u64>);
impl Engine for TQ {
    type Handle = timer_queue::Timer;
    fn name(&self) -> &'static str { "timer-queue 0.1.1" }
    fn insert(&mut self, due: u64, id: u64) -> timer_queue::Timer { self.0.insert(due, id) }
    fn cancel(&mut self, h: timer_queue::Timer) { self.0.remove(h); }
    fn fire_due(&mut self, now: u64, out: &mut Vec<u64>) {
        while let Some(id) = self.0.poll(now) { out.push(id); }
    }
}

// ---------- hierarchical_hash_wheel_timer: relative delays, tick() per unit ----------
struct Hhwt { now: u64, w: QuadWheelWithOverflow<IdOnlyTimerEntry<u64>> }
impl Default for Hhwt { fn default() -> Self { Hhwt { now: 0, w: QuadWheelWithOverflow::default() } } }
impl Engine for Hhwt {
    type Handle = ();
    fn name(&self) -> &'static str { "hierarchical_hash_wheel_timer 1.4.0" }
    fn insert(&mut self, due: u64, id: u64) {
        let d = Duration::from_millis(due - self.now);
        self.w.insert(IdOnlyTimerEntry { id, delay: d }).expect("insert");
    }
    fn cancel(&mut self, _: ()) { unimplemented!("needs the Rc-based cancellable wheel") }
    fn fire_due(&mut self, now: u64, out: &mut Vec<u64>) {
        while self.now < now {
            self.now += 1;
            out.extend(self.w.tick().into_iter().map(|e| e.id));
        }
    }
}

// ---------- tokio-util's wheel, copied verbatim, with two slot-list policies ----------
#[derive(Default)]
struct VecStack<const FIFO: bool> { items: VecDeque<u64> }
impl<const FIFO: bool> Stack for VecStack<FIFO> {
    type Owned = u64;
    type Borrowed = u64;
    type Store = HashMap<u64, u64>; // id -> due
    fn is_empty(&self) -> bool { self.items.is_empty() }
    fn push(&mut self, item: u64, _: &mut Self::Store) { self.items.push_back(item) }
    fn pop(&mut self, _: &mut Self::Store) -> Option<u64> {
        if FIFO { self.items.pop_front() } else { self.items.pop_back() }
    }
    fn peek(&self) -> Option<u64> {
        if FIFO { self.items.front().copied() } else { self.items.back().copied() }
    }
    fn peek_earliest(&self, store: &Self::Store) -> Option<u64> {
        self.items.iter().copied().min_by_key(|i| store[i])
    }
    fn remove(&mut self, item: &u64, _: &mut Self::Store) {
        if let Some(p) = self.items.iter().position(|x| x == item) { self.items.remove(p); }
    }
    fn when(item: &u64, store: &Self::Store) -> u64 { store[item] }
}
struct TokioUtil<const FIFO: bool> { w: Wheel<VecStack<FIFO>>, store: HashMap<u64, u64>, payload: HashMap<u64, u64>, next: u64 }
impl<const FIFO: bool> Default for TokioUtil<FIFO> {
    fn default() -> Self { TokioUtil { w: Wheel::new(), store: HashMap::new(), payload: HashMap::new(), next: 0 } }
}
impl<const FIFO: bool> Engine for TokioUtil<FIFO> {
    type Handle = u64;
    fn name(&self) -> &'static str {
        if FIFO { "tokio-util wheel, FIFO slots" } else { "tokio-util wheel, LIFO slots (as DelayQueue)" }
    }
    fn insert(&mut self, due: u64, id: u64) -> u64 {
        let h = self.next;
        self.next += 1;
        self.store.insert(h, due);
        self.w.insert(due, h, &mut self.store).map_err(|_| ()).expect("insert");
        self.payload.insert(h, id);
        h
    }
    fn cancel(&mut self, h: u64) {
        self.w.remove(&h, &mut self.store);
        self.store.remove(&h);
        self.payload.remove(&h);
    }
    fn fire_due(&mut self, now: u64, out: &mut Vec<u64>) {
        while let Some(h) = self.w.poll(now, &mut self.store) {
            self.store.remove(&h);
            out.push(self.payload.remove(&h).unwrap());
        }
    }
}

// ---------- experiment 1: firing order of timers due on the same tick ----------
fn run_plan<E: Engine + Default>(plan: &[(u64, u64, u64)], end: u64) -> (String, String) {
    let mut e = E::default();
    let name = e.name().to_string();
    let mut fired = Vec::new();
    for now in 0..=end {
        e.fire_due(now, &mut fired);
        for &(at, due, id) in plan {
            if at == now { e.insert(due, id); }
        }
    }
    let s: String = fired.iter().map(|&i| (b'A' + i as u8) as char).collect();
    (name, s)
}

fn ordering() {
    let plans: [(&str, Vec<(u64, u64, u64)>, u64); 3] = [
        ("due 100; A,B,C set at 0, D,E set at 99",
         vec![(0, 100, 0), (0, 100, 1), (0, 100, 2), (99, 100, 3), (99, 100, 4)], 100),
        ("due 5000; A,B,C set at 0, D at 4000, E at 4990",
         vec![(0, 5000, 0), (0, 5000, 1), (0, 5000, 2), (4000, 5000, 3), (4990, 5000, 4)], 5000),
        ("due 300000; A,B at 0, C at 70000, D at 299000, E at 299999",
         vec![(0, 300_000, 0), (0, 300_000, 1), (70_000, 300_000, 2), (299_000, 300_000, 3), (299_999, 300_000, 4)], 300_000),
    ];
    println!("== Experiment 1: fire order for timers due on the same tick (scheduling order is ABCDE)");
    for (label, plan, end) in &plans {
        println!("  {label}");
        for (n, s) in [
            run_plan::<BTree>(plan, *end),
            run_plan::<Heap>(plan, *end),
            run_plan::<TQ>(plan, *end),
            run_plan::<Hhwt>(plan, *end),
            run_plan::<TokioUtil<false>>(plan, *end),
            run_plan::<TokioUtil<true>>(plan, *end),
        ] {
            println!("    {s}  {n}");
        }
    }
}

// ---------- experiment 2: timer-queue save/load and stale handles ----------
fn timer_queue_handles() {
    println!("\n== Experiment 2: timer-queue save/load (serde) and stale handles");
    let save_load = |q: &TimerQueue<u8>| -> TimerQueue<u8> {
        serde_json::from_str(&serde_json::to_string(q).unwrap()).unwrap()
    };
    let drain = |q: &mut TimerQueue<u8>, now: u64| {
        let mut s = String::new();
        while let Some(c) = q.poll(now) { s.push(c as char); }
        s
    };

    // Fire order across a save/load: A,B,C set at tick 0, D,E at tick 99, all due at 100.
    let mut q = TimerQueue::new();
    for c in *b"ABC" { q.insert(100, c); }
    for t in 1..=99 { assert!(q.poll(t).is_none()); }
    for c in *b"DE" { q.insert(100, c); }
    let mut loaded = save_load(&q);
    println!("  fire order at tick 100, no save/load:        {}", drain(&mut q.clone(), 100));
    println!("  fire order at tick 100, saved+loaded at 99:  {}", drain(&mut loaded, 100));

    // Handles held by mods across a save/load, after B was cancelled.
    let mut q = TimerQueue::new();
    let handles: Vec<_> = b"ABCDE".iter().map(|&c| q.insert(100, c)).collect();
    q.remove(handles[1]);
    let loaded = save_load(&q);
    let lookup = |q: &TimerQueue<u8>, h| {
        std::panic::set_hook(Box::new(|_| {}));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| *q.get(h)));
        let _ = std::panic::take_hook();
        r.map_or("nothing".to_string(), |c| (c as char).to_string())
    };
    for i in [3, 4] {
        println!("  handle for {} points at {} after load",
                 *q.get(handles[i]) as char, lookup(&loaded, handles[i]));
    }

    // Stale handle aliasing: handles are bare slab indices.
    let mut q = TimerQueue::new();
    let x = q.insert(10, b'X');
    assert_eq!(q.poll(10), Some(b'X')); // X fires; its mod still holds `x`
    let _y = q.insert(20, b'Y'); // another mod schedules Y, reusing the slot
    let removed = q.remove(x); // first mod "cancels" its already-fired timer
    println!("  cancelling X after it fired removed {} instead", removed as char);
}

// ---------- experiment 3: throughput at game-ish loads ----------
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 { lo + self.next() % (hi - lo + 1) }
}

/// Per tick: run scheduled cancels, insert `k` timers (98%: 1..=600 ticks, 2%: 601..=36000),
/// cancel 25% of them at a random earlier tick, then fire everything due.
fn bench<E: Engine + Default>(k: u64, ticks: u64) -> (String, Duration, u64, u64, u64) {
    let mut e = E::default();
    let name = e.name().to_string();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let horizon = 36_001usize;
    let mut cancels: Vec<Vec<E::Handle>> = (0..horizon).map(|_| Vec::new()).collect();
    let mut fired = Vec::with_capacity(1 << 16);
    let (mut inserted, mut cancelled, mut nfired, mut checksum) = (0u64, 0u64, 0u64, 0u64);
    let start = Instant::now();
    for now in 1..=ticks {
        let slot = (now as usize) % horizon;
        for h in std::mem::take(&mut cancels[slot]) {
            e.cancel(h);
            cancelled += 1;
        }
        for _ in 0..k {
            let delay = if rng.range(1, 100) <= 98 { rng.range(1, 600) } else { rng.range(601, 36_000) };
            let id = inserted;
            let h = e.insert(now + delay, id);
            inserted += 1;
            if delay >= 2 && rng.range(1, 4) == 1 {
                let at = now + rng.range(1, delay - 1);
                cancels[(at as usize) % horizon].push(h);
            }
        }
        fired.clear();
        e.fire_due(now, &mut fired);
        for &id in &fired {
            checksum = checksum.wrapping_mul(31).wrapping_add(id);
        }
        nfired += fired.len() as u64;
    }
    let _ = cancelled;
    (name, start.elapsed(), inserted, nfired, checksum)
}

fn throughput() {
    println!("\n== Experiment 3: throughput (release build, single thread)");
    let ticks = 100_000; // ~28 minutes at 60 ticks/s
    for k in [10u64, 100, 1000] {
        println!("  k={k} new timers/tick for {ticks} ticks (~{} live at steady state)", approx_live(k));
        for (n, t, ins, fired, ck) in [
            bench::<BTree>(k, ticks),
            bench::<Heap>(k, ticks),
            bench::<TQ>(k, ticks),
        ] {
            println!(
                "    {:>8.1} ms  {:>6.1} ns/timer  fired={fired} order-checksum={ck:016x}  {n}",
                t.as_secs_f64() * 1e3,
                t.as_nanos() as f64 / ins as f64
            );
        }
    }
}
fn approx_live(k: u64) -> u64 {
    // 75% survive to fire; mean delay ≈ 0.98*300 + 0.02*18300
    (k as f64 * (0.98 * 300.0 + 0.02 * 18_300.0) * 0.85) as u64
}

fn main() {
    ordering();
    timer_queue_handles();
    throughput();
}
