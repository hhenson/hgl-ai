use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io;
use std::rc::Rc;
use std::time::Duration;

use super::ask::{BUSY, held};
use super::entry::Entry;
use super::names::{
    Files, Name, Names, OLD_PREFIX, PREFIX, decode_stem, encode_file, existing_canonical,
    parse_sockets, parse_sockets_with_legacy, peek_tmp,
};
use super::room::{Growth, Hold, SharesSummary, Wait, held_summary, tenths};
use super::*;
use crate::{Admitted, SLICED, cap_level};
use hgl_ai_kit::cap::{Ask, DEFAULT_RANK};

const G: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
const SETTINGS: Settings = Settings {
    count: Count::Size,
    total: 70 * G,
    reserve: 20 * G,
    count_percent: 100,
    start_percent: 25,
    growth_percent: DEFAULT_GROWTH_PERCENT,
    growth_largest_percent: DEFAULT_GROWTH_LARGEST_PERCENT,
    small: DEFAULT_SMALL,
    alone_percent: DEFAULT_ALONE_PERCENT,
    alone_wait: DEFAULT_ALONE_WAIT,
    block_for: Duration::from_secs(300),
    recheck: Duration::from_secs(2),
    report_every: Duration::from_secs(60),
    slice_wait: Duration::from_secs(1),
    held_step: DEFAULT_HELD_STEP,
};

const HELD_SETTINGS: Settings = Settings {
    count: Count::Held,
    ..SETTINGS
};

#[derive(Clone, Copy, Debug)]
enum Kind {
    Memory,
    Files,
}

const BACKENDS: [Kind; 2] = [Kind::Memory, Kind::Files];

enum Backend {
    Memory(Rc<RefCell<HashSet<String>>>),
    Files(Rc<tempfile::TempDir>),
}

impl Backend {
    fn names(&self) -> Rc<dyn Names> {
        match self {
            Backend::Memory(set) => Rc::new(Memory(set.clone())),
            Backend::Files(dir) => Rc::new(Files::new(dir.path())),
        }
    }
}

struct Memory(Rc<RefCell<HashSet<String>>>);

impl Names for Memory {
    fn bind(&self, name: &str) -> io::Result<Name> {
        if !self.0.borrow_mut().insert(name.into()) {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        Ok(Box::new(Taken(self.0.clone(), name.into())))
    }

    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.0.borrow().iter().cloned().collect())
    }
}

/// Hosts of one test share its memory, clock and names.
struct Lab {
    backend: Backend,
    available: Rc<Cell<u64>>,
    settings: Rc<Cell<Option<Settings>>>,
    now: Rc<Cell<u64>>,
}

impl Lab {
    fn new(kind: Kind) -> Lab {
        let backend = match kind {
            Kind::Memory => Backend::Memory(Rc::default()),
            Kind::Files => Backend::Files(Rc::new(tempfile::tempdir().unwrap())),
        };
        Lab {
            backend,
            available: Rc::new(Cell::new(90 * G)),
            settings: Rc::default(),
            now: Rc::new(Cell::new(1_000_000)),
        }
    }

    /// A caller; `pause` runs in place of each pause, with its number from 1.
    fn host(&self, pause: impl Fn(u32) + 'static) -> Host {
        let (available, now) = (self.available.clone(), self.now.clone());
        let (settings, clock) = (self.settings.clone(), self.now.clone());
        let pauses = Cell::new(0);
        Host {
            names: self.backend.names(),
            ram: 100 * G,
            settings: Cell::new(SETTINGS),
            read: Box::new(move || settings.get()),
            available: Box::new(move || Ok(available.get())),
            now: Box::new(move || now.get()),
            pause: Box::new(move |d| {
                clock.set(clock.get() + d.as_millis() as u64);
                pauses.set(pauses.get() + 1);
                pause(pauses.get());
            }),
            stopped: Box::new(|| false),
        }
    }

    fn never(&self) -> Host {
        self.host(|_| panic!("waited"))
    }

    /// A cap that asked `age` ago and still waits.
    fn waiter(&self, gib: u64, age: Duration) -> Share {
        let bytes = gib * G;
        self.never()
            .hold(Entry {
                running: false,
                rank: DEFAULT_RANK,
                limit: bytes,
                expect: bytes,
                held: 0,
                most: 0,
                pid: 1,
                n: 0,
                since: self.now.get() - age.as_millis() as u64,
            })
            .unwrap()
    }
}

struct Taken(Rc<RefCell<HashSet<String>>>, String);

impl Drop for Taken {
    fn drop(&mut self) {
        self.0.borrow_mut().remove(&self.1);
    }
}

impl Nested {
    fn inside(self) -> Option<Inside> {
        match self {
            Nested::Inside(inside) => Some(inside),
            _ => None,
        }
    }
}

fn silent(line: String) {
    panic!("said {line}");
}

#[test]
fn a_cap_that_does_not_fit_beside_another_waits_until_it_ends() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        // 70 for all caps: 40 and 40 do not fit together.
        let first = lab.never().admit(40 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let limits = "[cap: recheck 2s, report_every 1m, block_for 5m]";
        let host = lab.host(move |n| {
            if n == 40 {
                drop(first.borrow_mut().take().expect("still running"));
            }
            assert!(n <= 40, "waits though the first cap ended");
        });
        let mut said = Vec::new();
        let second = host.admit(40 * G, |l| said.push(l)).unwrap();
        assert_eq!(second.entry.limit, 40 * G);
        let me = std::process::id();
        assert_eq!(
            said,
            [
                format!(
                    "waiting for memory for 0s: this cap needs 40G and 1 running cap(s) have 40G of 70G (cap.total_gib): 40G pid {me} {limits}"
                ),
                format!(
                    "waiting for memory for 1m: this cap needs 40G and 1 running cap(s) have 40G of 70G (cap.total_gib): 40G pid {me} {limits}"
                ),
                "the host has room; waited 80s, which --time does not count".into(),
            ]
        );
    }
}

#[test]
fn caps_that_fit_together_run_together() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let _first = lab.never().admit(40 * G, silent).unwrap();
        let _second = lab.never().admit(30 * G, silent).unwrap();
        assert_eq!(lab.never().entries().unwrap().len(), 2);
    }
}

#[test]
fn caps_count_at_their_share_of_the_total() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let half = Settings {
            count_percent: 50,
            ..SETTINGS
        };
        let host = || {
            let host = lab.never();
            host.settings.set(half);
            host
        };
        // 60 + 50 + 30 of 70, each at half: exactly full. The size itself stays the limit.
        let first = host().admit(60 * G, silent).unwrap();
        assert_eq!(first.entry.limit, 60 * G);
        let _second = host().admit(50 * G, silent).unwrap();
        let _third = host().admit(30 * G, silent).unwrap();
        let said = host().admit_now(2 * G, silent).unwrap_err().to_string();
        assert!(
            said.contains("have 70G of 70G (cap.total_gib, each counted at 50% cap.count_percent)"),
            "{said}"
        );
        // One that reads 100 counts the same caps whole.
        assert!(lab.never().admit_now(G, silent).is_err());
    }
}

#[test]
fn a_cap_starts_with_the_reserve_and_a_quarter_of_its_size_available() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        lab.available.set(30 * G - 1);
        let available = lab.available.clone();
        let host = lab.host(move |n| {
            assert_eq!(n, 1);
            available.set(30 * G);
        });
        let mut said = Vec::new();
        let _first = host.admit(40 * G, |l| said.push(l)).unwrap();
        assert!(
            said[0].contains("a cap of 40G needs 30G available (20G cap.reserve_gib and 25% cap.start_percent) and the host has 29.9G"),
            "{said:?}"
        );
        // What the first may still take is not held back.
        let _second = lab.never().admit(30 * G, silent).unwrap();
    }
}

#[test]
fn a_shortfall_shows_in_the_message_and_a_part_of_a_byte_counts() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let refused = |bytes, available| {
            lab.available.set(available);
            let refused = lab.never().admit_now(bytes, silent);
            refused.unwrap_err().to_string()
        };
        let said = refused(40 * G, 59 * G / 2);
        assert!(
            said.starts_with("a cap of 40G needs 30G available ")
                && said.contains(" and the host has 29.5G;"),
            "{said}"
        );
        // A quarter of this is 10 GiB and a quarter of a byte.
        assert_eq!(SETTINGS.needs(40 * G + 1), 30 * G + 1);
        let said = refused(40 * G + 1, 30 * G);
        assert!(
            said.starts_with("a cap of 40.1G needs 30.1G available ")
                && said.contains(" and the host has 30G;"),
            "{said}"
        );
        lab.available.set(30 * G + 1);
        lab.never().admit(40 * G + 1, silent).unwrap();
    }
    assert_eq!(tenths(1023, true), "1023");
    assert_eq!(tenths(G - 1, false), "1023.9M");
    assert_eq!(tenths(G - 1, true), "1024M");
    assert_eq!(tenths(u64::MAX, false), "16383.9P");
}

#[test]
fn a_waiting_cap_reports_on_time_when_checks_are_further_apart() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let first = lab.never().admit(70 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let host = lab.host(move |n| {
            assert!(n <= 3);
            if n == 3 {
                first.borrow_mut().take();
            }
        });
        host.settings.set(Settings {
            recheck: Duration::from_secs(300),
            ..SETTINGS
        });
        let mut said = Vec::new();
        host.admit(10 * G, |line| said.push(line)).unwrap();
        assert_eq!(said.len(), 4, "{said:?}");
        for (line, waited) in said.iter().zip(["0s", "1m", "2m"]) {
            assert!(
                line.starts_with(&format!("waiting for memory for {waited}: ")),
                "{said:?}"
            );
        }
        assert!(said[3].contains("; waited 3m, "), "{said:?}");
    }
}

#[test]
fn a_cap_looks_again_by_its_place_in_the_line() {
    let recheck = Duration::from_secs(2);
    let first = Entry {
        running: false,
        rank: DEFAULT_RANK,
        limit: G,
        expect: G,
        held: 0,
        most: 0,
        pid: 1,
        n: 0,
        since: 0,
    };
    let behind = |ahead| {
        Wait::Behind {
            first,
            ahead,
            available: 0,
            counted: 0,
            total: 0,
        }
        .pause(recheck)
    };
    assert_eq!(behind(1), crate::POLL);
    assert_eq!(behind(10), crate::POLL * 10);
    assert_eq!(behind(1000), recheck);
    assert_eq!(behind(u32::MAX), recheck);
    assert_eq!(
        Wait::Memory {
            available: 0,
            need: 0,
            counted: 0,
            total: 0,
            alone: false,
            holdback: 0,
        }
        .pause(recheck),
        recheck
    );
    assert_eq!(
        Wait::Sum {
            running: Vec::new(),
            counted: 0,
            total: 0,
        }
        .pause(recheck),
        recheck
    );
}

#[test]
fn a_slow_reader_does_not_put_off_the_next_report() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let first = lab.never().admit(70 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let host = lab.host(move |n| {
            assert!(n <= 3);
            if n == 3 {
                first.borrow_mut().take();
            }
        });
        host.settings.set(Settings {
            recheck: Duration::from_secs(300),
            ..SETTINGS
        });
        // Seconds until each line is read: less than `report_every`, then more.
        let mut slow = [30, 90].into_iter();
        let mut said = Vec::new();
        host.admit(10 * G, |line| {
            lab.now.set(lab.now.get() + slow.next().unwrap_or(0) * 1000);
            said.push(line);
        })
        .unwrap();
        assert_eq!(said.len(), 4, "{said:?}");
        // The third is overdue when the second is read, and comes at once.
        for (line, waited) in said.iter().zip(["0s", "1m", "150s"]) {
            assert!(
                line.starts_with(&format!("waiting for memory for {waited}: ")),
                "{said:?}"
            );
        }
        assert!(said[3].contains("; waited 210s, "), "{said:?}");
    }
}

#[test]
fn an_admitted_cap_leaves_the_queue_before_it_says_so() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let first = lab.never().admit(70 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let host = lab.host(move |n| {
            assert_eq!(n, 1);
            first.borrow_mut().take();
        });
        let mut later = None;
        let _second = host
            .admit(10 * G, |line| {
                if line.starts_with("the host has room") {
                    let entries = lab.never().entries().unwrap();
                    assert!(entries.iter().all(|e| e.running), "{entries:?}");
                    // The clock stands still, so the later one asks after the second.
                    lab.now.set(lab.now.get() + 1);
                    later = Some(lab.never().admit(10 * G, silent).unwrap());
                }
            })
            .unwrap();
        assert!(later.is_some());
        assert_eq!(lab.never().entries().unwrap().len(), 2);
    }
}

#[test]
fn a_waiting_cap_takes_up_changed_settings() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let settings = lab.settings.clone();
        let changed = Settings {
            total: 80 * G,
            recheck: Duration::from_secs(7),
            report_every: Duration::from_secs(14),
            ..SETTINGS
        };
        let first = lab.never().admit(40 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        // Unreadable, then changed, then unreadable again: the last good ones hold.
        let host = lab.host(move |n| match n {
            3 => settings.set(Some(changed)),
            4 => settings.set(None),
            8 => drop(first.borrow_mut().take()),
            _ => assert!(n < 8),
        });
        let mut said = Vec::new();
        let _second = host.admit(50 * G, |line| said.push(line)).unwrap();
        assert_eq!(said.len(), 4, "{said:?}");
        assert!(said[0].contains("of 70G (cap.total_gib)"), "{said:?}");
        assert!(said[0].contains("recheck 2s"), "{said:?}");
        for (line, waited) in said[1..3].iter().zip(["14s", "28s"]) {
            assert!(line.contains(&format!("for {waited}: ")), "{said:?}");
            assert!(line.contains("of 80G (cap.total_gib)"), "{said:?}");
            assert!(line.contains("recheck 7s, report_every 14s"), "{said:?}");
        }
    }
}

#[test]
fn settings_changed_while_another_cap_is_checked_hold_at_the_next_check() {
    for kind in BACKENDS {
        for nested in [false, true] {
            let lab = Lab::new(kind);
            let _running = lab.never().admit(30 * G, silent).unwrap();
            let outer = lab.never().admit(G, silent).unwrap();
            let (share, slice) = names(&outer);
            let held = RefCell::new(Some((outer, lab.never().gate().unwrap())));
            let settings = lab.settings.clone();
            let host = lab.host(move |n| match n {
                2 => settings.set(Some(Settings {
                    total: 60 * G,
                    ..SETTINGS
                })),
                3 => settings.set(None),
                4 => drop(held.borrow_mut().take()),
                _ => assert!(n < 4),
            });
            if nested {
                let joined = host.join(Some(&share), Some(&slice), silent).unwrap();
                assert!(matches!(joined, Nested::Outside));
            }
            // 30 and 40 fit in the old total of 70.
            let e = host.admit_now(40 * G, silent).unwrap_err().to_string();
            assert!(e.contains("have 30G of 60G"), "{e}");
        }
    }
}

#[test]
fn a_changed_total_can_refuse_a_waiting_cap() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let _first = lab.never().admit(40 * G, silent).unwrap();
        lab.settings.set(Some(Settings {
            total: 59 * G,
            ..SETTINGS
        }));
        let e = lab.host(|n| assert_eq!(n, 1)).admit(60 * G, |_| ());
        let e = e.unwrap_err().to_string();
        assert!(e.contains("all caps together have 59G"), "{e}");
    }
}

#[test]
fn caps_inside_a_running_one_are_held_to_it_and_need_no_share() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let host = lab.never();
        let outer = host.admit(60 * G, silent).unwrap();
        let Admitted { share, id, .. } = outer.admitted();
        let sliced = format!("{share}{SLICED}");
        let slice = |level: &str| format!("app-hgl_ai_turn_x-{level}.slice");
        let own = slice(&cap_level(&id));
        let inside =
            |share: &str, slice: Option<&str>| host.join(Some(share), slice, silent).unwrap();
        let inside = |share: &str, slice: Option<&str>| inside(share, slice).inside().is_some();
        assert!(inside(&sliced, Some(&own)));
        // A recorded command's slice inside it, too.
        assert!(inside(
            &sliced,
            Some(&slice(&format!("{}-hgl_ai_rec_0", cap_level(&id))))
        ));
        // A turn started in the cap has a slice of its own, beside it.
        assert!(!inside(&sliced, Some("app-hgl_ai_turn_y.slice")));
        assert!(!inside(
            &sliced,
            Some(&slice(&format!("{}1", cap_level(&id))))
        ));
        assert!(!inside(&sliced, None));
        assert!(!inside("nonsense", None));
        let join = |share: Option<&str>| host.join(share, Some(&own), silent).unwrap();
        assert!(matches!(join(None), Nested::Outside));
        assert!(matches!(join(Some(&share)), Nested::Loose));
        drop(outer);
        assert!(matches!(join(Some(&sliced)), Nested::Outside));
        assert!(matches!(join(Some(&share)), Nested::Outside));
    }
}

#[test]
fn caps_inside_one_without_a_slice_take_shares_of_their_own_or_are_refused() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let host = lab.never();
        let outer = host.admit(20 * G, silent).unwrap();
        let _first = host.admit_now(30 * G, silent).unwrap();
        let refused = host.admit_now(30 * G, silent).unwrap_err().to_string();
        assert!(
            refused.starts_with("this cap needs 30G and 2 running cap(s) have 50G of 70G"),
            "{refused}"
        );
        // It does not pass an older waiting cap either.
        let waiter = lab.waiter(60, Duration::from_secs(120));
        let refused = host.admit_now(20 * G, silent).unwrap_err().to_string();
        assert!(
            refused.contains("the 60G cap of pid 1 has waited 2m and goes first until 5m"),
            "{refused}"
        );
        drop(waiter);
        let _second = host.admit_now(20 * G, silent).unwrap();
        // The two that outlive the outer cap both count.
        drop(outer);
        let sizes: u64 = host.entries().unwrap().iter().map(|e| e.limit).sum();
        assert_eq!(sizes, 50 * G);
    }
}

#[test]
fn a_share_lasts_until_the_last_cap_inside_ends() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let host = lab.never();
        let outer = host.admit(60 * G, silent).unwrap();
        let (share, slice) = names(&outer);
        let join = || {
            let nested = host.join(Some(&share), Some(&slice), silent).unwrap();
            nested.inside().expect("still held")
        };
        let (first, second) = (join(), join());
        // One share, however many hold it.
        assert_eq!(host.entries().unwrap(), [outer.entry]);
        drop(outer);
        drop(first);
        let third = join();
        drop(second);
        let third = RefCell::new(Some(third));
        let waits = lab.host(move |n| {
            assert!(n <= 3);
            if n == 3 {
                third.borrow_mut().take();
            }
        });
        let mut said = 0;
        let _next = waits.admit(60 * G, |_| said += 1).unwrap();
        assert_eq!(said, 2);
        let nested = host.join(Some(&share), Some(&slice), silent).unwrap();
        assert!(matches!(nested, Nested::Outside));
    }
}

/// The [`crate::SHARE_ENV`] and [`crate::SLICE_ENV`] inside a cap with a slice.
fn names(outer: &Share) -> (String, String) {
    let Admitted { share, id, .. } = outer.admitted();
    (
        format!("{share}{SLICED}"),
        format!("app-{}.slice", cap_level(&id)),
    )
}

#[test]
fn a_reused_pid_does_not_find_an_earlier_slice() {
    let old = Entry::parse("run/1/7/0/100").unwrap();
    let new = Entry::parse("run/1/7/0/200").unwrap();
    assert_ne!(cap_level(&old.id()), cap_level(&new.id()));
}

#[test]
fn a_cap_inside_says_that_it_waits_for_a_check() {
    let polls = |time: Duration| (time.as_millis() / crate::POLL.as_millis()) as u32;
    for kind in BACKENDS {
        let run = |checked_for: Duration, now: bool| {
            let lab = Lab::new(kind);
            let outer = lab.never().admit(60 * G, silent).unwrap();
            let (share, slice) = names(&outer);
            let gate = RefCell::new(lab.never().gate().unwrap());
            let host = lab.host(move |n| {
                assert!(n <= polls(checked_for));
                if n == polls(checked_for) {
                    gate.borrow_mut().take();
                }
            });
            let mut said = Vec::new();
            let say = |line: String| {
                // Nobody waits for the reader of the last line.
                let free = lab.never().gate().unwrap().is_some();
                assert_eq!(free, !line.starts_with("waiting"), "{line}");
                said.push(line);
            };
            if now {
                host.admit_now(G, say).unwrap();
            } else {
                let nested = host.join(Some(&share), Some(&slice), say).unwrap();
                assert!(nested.inside().is_some());
            }
            said
        };
        for now in [false, true] {
            assert!(run(Duration::from_secs(59), now).is_empty());
            let said = run(Duration::from_secs(130), now);
            assert_eq!(said.len(), 3, "{said:?}");
            for (line, waited) in said.iter().zip(["1m", "2m"]) {
                assert!(
                    line.starts_with(&format!("waiting for memory for {waited}: ")),
                    "{said:?}"
                );
                assert!(line.contains(BUSY), "{said:?}");
            }
            let how = if now {
                "the host has room"
            } else {
                "joined the cap this one is in"
            };
            assert_eq!(
                said[2],
                format!("{how}; waited 130s, which --time does not count")
            );
        }
    }
}

#[test]
fn a_cap_inside_says_so_when_the_outer_one_ended_meanwhile() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let outer = lab.never().admit(60 * G, silent).unwrap();
        let (share, slice) = names(&outer);
        let held = RefCell::new(Some((outer, lab.never().gate().unwrap())));
        let polls = (90_000 / crate::POLL.as_millis()) as u32;
        let host = lab.host(move |n| {
            if n == polls {
                held.borrow_mut().take();
            }
        });
        let mut said = Vec::new();
        let nested = host.join(Some(&share), Some(&slice), |line| said.push(line));
        assert!(matches!(nested.unwrap(), Nested::Outside));
        assert_eq!(
            said[1..],
            ["the cap this one was in has ended; waited 90s, which --time does not count"]
        );
    }
}

#[test]
fn a_waiting_cap_blocks_later_ones_for_the_time_set() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let small = Entry {
            running: false,
            rank: DEFAULT_RANK,
            limit: G,
            expect: G,
            held: 0,
            most: 0,
            pid: 2,
            n: 0,
            since: lab.now.get(),
        };
        let blocked = |block_for, age| {
            let _older = lab.waiter(60, age);
            // One that asked later blocks nobody before it.
            let _later = lab
                .never()
                .names
                .bind(&Entry { pid: 3, ..small }.name())
                .unwrap();
            let host = lab.never();
            host.settings.set(Settings {
                block_for,
                ..SETTINGS
            });
            match host.check(small).unwrap() {
                Ok(_) => false,
                Err(Wait::Behind { first, ahead, .. }) => first.limit == 60 * G && ahead == 1,
                Err(why) => panic!("{why:?}"),
            }
        };
        let (minute, ms) = (Duration::from_secs(60), Duration::from_millis(1));
        assert!(blocked(minute, minute - ms));
        assert!(!blocked(minute, minute));
        assert!(!blocked(Duration::ZERO, ms));
    }
}

#[test]
fn a_cap_with_room_checks_again_after_50_ms_per_cap_ahead_up_to_recheck() {
    for kind in BACKENDS {
        for (ahead, report_ms, expected_ms) in [
            (1, 60_000, 50),
            (3, 60_000, 150),
            (19, 60_000, 950),
            (41, 60_000, 2000),
            (19, 100, 100),
            (19, 10, 50),
        ] {
            let lab = Lab::new(kind);
            let start = lab.now.get();
            let older = (1..=ahead)
                .map(|age| lab.waiter(1, Duration::from_millis(age)))
                .collect::<Vec<_>>();
            let older = RefCell::new(older);
            let host = lab.host(move |n| {
                assert_eq!(n, 1);
                older.borrow_mut().clear();
            });
            host.settings.set(Settings {
                report_every: Duration::from_millis(report_ms),
                ..SETTINGS
            });
            host.admit(G, |_| ()).unwrap();
            assert_eq!(lab.now.get() - start, expected_ms);
        }
    }
}

#[test]
fn waiting_caps_start_oldest_first() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let start = lab.now.get();
        let running = lab.never().admit(70 * G, silent).unwrap();
        let older = lab.waiter(60, Duration::from_secs(10));
        let held = RefCell::new((Some(running), Some(older)));
        // There is room for the later, smaller one from the first pause on.
        let host = lab.host(move |n| match n {
            1 => drop(held.borrow_mut().0.take()),
            5 => drop(held.borrow_mut().1.take()),
            _ => assert!(n < 5),
        });
        let mut said = Vec::new();
        let _later = host.admit(G, |line| said.push(line)).unwrap();
        assert_eq!(lab.now.get() - start, 2000 + 4 * 50);
        assert!(said[1].starts_with("the host has room"), "{said:?}");
    }
}

#[test]
fn a_cap_behind_another_waits_for_recheck_when_free_memory_is_short() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let start = lab.now.get();
        let older = RefCell::new(Some(lab.waiter(1, Duration::from_secs(1))));
        lab.available.set(20 * G);
        let available = lab.available.clone();
        let host = lab.host(move |n| {
            assert_eq!(n, 1);
            older.borrow_mut().take();
            available.set(90 * G);
        });
        host.admit(G, |_| ()).unwrap();
        assert_eq!(lab.now.get() - start, 2000);
    }
}

#[test]
fn one_check_at_a_time() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let gate = RefCell::new(Some(lab.never().names.bind("gate").unwrap()));
        let host = lab.host(move |n| {
            assert!(n <= 3);
            if n == 3 {
                gate.borrow_mut().take();
            }
        });
        // A short wait for another check is not worth a line.
        host.admit(G, silent).unwrap();
    }
}

#[test]
fn a_signal_ends_a_wait_and_leaves_nothing_behind() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let running = lab.never().admit(40 * G, silent).unwrap();
        let signal = Rc::new(Cell::new(false));
        let stopping = || {
            let (sent, seen) = (signal.clone(), signal.clone());
            let mut host = lab.host(move |n| {
                assert!(n <= 3);
                sent.set(n == 3);
            });
            host.stopped = Box::new(move || seen.get());
            host
        };
        let e = stopping().admit(40 * G, |_| ()).unwrap_err();
        assert_eq!(e.to_string(), "stopped while it waited for the host");
        assert_eq!(lab.never().entries().unwrap(), [running.entry]);
        // While it waits for another cap's check, too.
        let (share, slice) = names(&running);
        let _gate = lab.never().gate().unwrap();
        let joined = stopping().join(Some(&share), Some(&slice), silent);
        assert!(joined.is_err());
        assert_eq!(lab.never().entries().unwrap(), [running.entry]);
    }
}

#[test]
fn a_signal_during_the_last_check_admits_nothing() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let outer = lab.never().admit(40 * G, silent).unwrap();
        let signal = Rc::new(Cell::new(false));
        // The settings read after the first pause make room, and the signal comes then.
        let (sent, seen) = (signal.clone(), signal.clone());
        let mut host = lab.host(|n| assert_eq!(n, 1));
        host.read = Box::new(move || {
            sent.set(true);
            Some(Settings {
                total: 80 * G,
                ..SETTINGS
            })
        });
        host.stopped = Box::new(move || seen.get());
        let mut said = 0;
        let e = host.admit(40 * G, |_| said += 1).unwrap_err();
        assert_eq!(e.to_string(), "stopped while it waited for the host");
        // It did not say that the host has room.
        assert_eq!(said, 1);
        assert_eq!(lab.never().entries().unwrap(), [outer.entry]);

        // A cap inside, when the check it waits for ends as the settings are read.
        signal.set(false);
        let (share, slice) = names(&outer);
        let gate = RefCell::new(lab.never().gate().unwrap());
        let (sent, seen) = (signal.clone(), signal);
        let mut host = lab.host(|n| assert_eq!(n, 1));
        host.read = Box::new(move || {
            gate.borrow_mut().take();
            sent.set(true);
            None
        });
        host.stopped = Box::new(move || seen.get());
        assert!(host.join(Some(&share), Some(&slice), silent).is_err());
        assert_eq!(lab.never().names.list().unwrap(), [outer.entry.name()]);
    }
}

#[test]
fn a_cap_in_a_sandbox_needs_the_slice_of_a_cap_with_a_share_around_it() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let outer = lab.never().admit(60 * G, silent).unwrap();
        let running = lab.never().entries().unwrap();
        let level = cap_level(&outer.admitted().id);
        let own = format!("/user.slice/app.slice/app-{level}.slice");
        let inside = [
            format!("{own}/run-u1.scope"),
            format!("{own}/app-{level}-hgl_ai_rec_0.slice/run-u2.scope"),
        ];
        for group in &inside {
            assert!(held(group, &running), "{group}");
            // The slice outlived its cap, and its share is free.
            assert!(!held(group, &[]), "{group}");
        }
        // A scope may have a limit of its own; the host's sum does not have it.
        for group in [
            "",
            "/user.slice/app.slice/run-u1.scope",
            &format!("/user.slice/app-{level}1.slice/run-u1.scope"),
            &format!("/user.slice/{level}.scope"),
        ] {
            assert!(!held(group, &running), "{group}");
        }
        // A cap that still waits has no share.
        let waiter = lab.waiter(60, Duration::from_secs(1));
        let group = format!("/app-{}.slice/a.scope", cap_level(&waiter.admitted().id));
        assert!(!held(&group, &lab.never().entries().unwrap()));
    }
}

#[test]
fn a_cap_no_host_state_can_hold_is_refused() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let refused = |host: Host, gib| host.admit(gib * G, silent).unwrap_err().to_string();
        assert_eq!(
            refused(lab.never(), 71),
            "a cap of 71G never fits this host: all caps together have 70G (cap.total_gib)"
        );
        let mut host = lab.never();
        host.ram = 36 * G;
        assert_eq!(
            refused(host, 68),
            "a cap of 68G never fits this host: it needs 37G available (20G cap.reserve_gib and 25% cap.start_percent) and the host has 36G"
        );
    }
}

#[test]
fn an_unreadable_host_admits_nothing() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let mut host = lab.never();
        host.available = Box::new(|| Err(io::Error::other("no figure")));
        assert_eq!(host.admit(G, silent).unwrap_err().to_string(), "no figure");
        let _stray = lab.never().names.bind("run/many").unwrap();
        let e = lab.never().admit(G, silent).unwrap_err();
        assert_eq!(e.to_string(), "cannot read the running cap \"run/many\"");
    }
}

#[test]
fn host_figures() {
    let table = b"Num RefCount Protocol Flags Type St Inode Path\n\
        0: 00000002 00000000 00000000 0002 01 42 @x/run/5/7/0/9\n\
        0: 00000002 00000000 00000000 0002 01 43 @x/gate\n\
        0: 00000002 00000000 00000000 0002 01 44 @xy/run/5/7/0/9\n\
        0: 00000002 00000000 00000000 0002 01 45 /x/run/5/7/0/9\n\
        0: 00000002 00000000 00000000 0002 01 46\n\
        0: 00000002 00000000 00000000 0002 01 47 @other/\xff\xfe\n";
    assert_eq!(parse_sockets(table, "x/"), ["run/5/7/0/9", "gate"]);
    let entry = Entry::parse("run/5/7/0/9").unwrap();
    assert_eq!((entry.running, entry.limit, entry.pid), (true, 5, 7));
    assert_eq!(entry.held, 5);
    assert_eq!(entry.most, 5);
    assert_eq!(Entry::parse(&entry.name()), Some(entry));
    assert_eq!(Entry::parse("run/5/7/0"), None);
    for name in [
        "gate",
        "run/5/7/0/9",
        "in/run/5/7/0/9/8/1",
        ".hidden",
        "a%2fb",
    ] {
        let encoded = encode_file(name).unwrap();
        let stem = encoded.strip_suffix(".lock").unwrap();
        assert_eq!(decode_stem(stem), name, "{name} -> {encoded}");
    }
    for name in [entry.name(), format!("in/{}/8/1", entry.base_name())] {
        let encoded = encode_file(&name).unwrap();
        let stem = encoded.strip_suffix(".share").unwrap();
        assert_eq!(decode_stem(stem), name, "{name} -> {encoded}");
    }
    assert!(encode_file("").is_err());
    assert!(encode_file("bad\0name").is_err());
}

#[test]
fn lock_files_ignore_and_clean_stale_shares_but_keep_gate_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::new(dir.path());

    // Dotfiles and non-.lock files are ignored.
    std::fs::write(dir.path().join(".DS_Store"), b"").unwrap();
    std::fs::write(dir.path().join(".tmp.1.0"), b"").unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"").unwrap();

    // Unlocked stale share file (simulating a crashed process).
    let stale_name = encode_file("run/100/7/0/10").unwrap();
    let stale_path = dir.path().join(&stale_name);
    std::fs::write(&stale_path, b"").unwrap();

    // Readonly list ignores stale without removing it.
    assert!(files.list_readonly().unwrap().is_empty());
    assert!(stale_path.exists());

    // Normal list ignores stale and cleans it up.
    assert!(files.list().unwrap().is_empty());
    assert!(!stale_path.exists());

    // Re-binding over a stale share file takes it over instead of AddrInUse.
    std::fs::write(&stale_path, b"").unwrap();
    let held = files.bind("run/100/7/0/10").unwrap();
    assert_eq!(files.list().unwrap(), ["run/100/7/0/10"]);
    assert_eq!(
        files.bind("run/100/7/0/10").unwrap_err().kind(),
        io::ErrorKind::AddrInUse
    );
    drop(held);
    assert!(!stale_path.exists());

    // `gate.lock` stays on disk after drop so its inode never churns.
    let gate = files.bind("gate").unwrap();
    assert_eq!(files.list().unwrap(), ["gate"]);
    drop(gate);
    assert!(dir.path().join("gate.lock").exists());
    assert!(files.list().unwrap().is_empty());
    assert!(dir.path().join("gate.lock").exists());

    // Symlink or directory ending in `.lock` fails closed.
    let bad_dir = dir.path().join("bad.lock");
    std::fs::create_dir(&bad_dir).unwrap();
    assert!(files.list().is_err());
    std::fs::remove_dir(&bad_dir).unwrap();

    let link = dir.path().join("link.lock");
    std::os::unix::fs::symlink(dir.path().join("notes.txt"), &link).unwrap();
    assert!(files.list().is_err());
    std::fs::remove_file(&link).unwrap();
    assert!(files.list().unwrap().is_empty());
}

#[test]
fn preview_nested_in_and_in_sandbox_share_reflect_lock_files() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::new(dir.path());
    let share = "run/1024/42/0/1000";
    let held = files.bind(share).unwrap();
    assert_eq!(
        preview_nested_in(dir.path(), Some(share), None).unwrap(),
        PreviewNested::Loose
    );
    assert_eq!(
        preview_nested_in(dir.path(), None, None).unwrap(),
        PreviewNested::Outside
    );
    drop(held);
    assert_eq!(
        preview_nested_in(dir.path(), Some(share), None).unwrap(),
        PreviewNested::Outside
    );

    assert!(in_sandbox_share(Some(share)).is_ok());
    assert!(in_sandbox_share(Some(&format!("{share}{SLICED}"))).is_ok());
    assert!(in_sandbox_share(Some("wait/1024/42/0/1000")).is_err());
    assert!(in_sandbox_share(Some("nonsense")).is_err());
    assert!(in_sandbox_share(None).is_err());

    let missing = dir.path().join("missing");
    assert!(Host::native_in(missing, SETTINGS, || None).is_err());
    let file = dir.path().join("regular");
    std::fs::write(&file, b"").unwrap();
    assert!(Host::native_in(file, SETTINGS, || None).is_err());
}

#[test]
fn macos_decision_handles_confinement_pooling_and_missing_or_denied_host_file() {
    use std::path::PathBuf;

    let valid = Some("run/1024/42/0/1000");
    let invalid = Some("wait/1024/42/0/1000");
    let shares = PathBuf::from("/shares");

    // POOLED_ENV takes precedence even over invalid or denied host files.
    for state in [
        SharesDir::Invalid("bad".into()),
        SharesDir::Denied("denied".into()),
        SharesDir::Missing,
        SharesDir::Set(shares.clone()),
    ] {
        assert_eq!(
            macos_decision(true, state, true, |_| true, SandboxAdmission::None, None),
            MacOsDecision::Pooled
        );
    }

    // Unconfined: Missing and Unset disable admission; Denied and Invalid fail closed.
    for state in [SharesDir::Missing, SharesDir::Unset] {
        assert_eq!(
            macos_decision(false, state, false, |_| false, SandboxAdmission::None, None),
            MacOsDecision::Unset
        );
    }
    for state in [
        SharesDir::Denied("perm".into()),
        SharesDir::Invalid("bad".into()),
    ] {
        assert!(matches!(
            macos_decision(
                false,
                state,
                false,
                |_| false,
                SandboxAdmission::None,
                valid
            ),
            MacOsDecision::Invalid(_)
        ));
    }

    // Confined with hidden (Missing) or denied (Denied) host file:
    // - outer cap held a share (marker or valid HGL_AI_CAP_SHARE) -> InsideSandbox (survives env -i)
    // - outer cap had shares_dir unset (Unset marker) -> Unset ("unset is as today")
    // - no outer cap marker and no valid share -> SandboxRefused (fail closed)
    for state in [SharesDir::Missing, SharesDir::Denied("perm".into())] {
        assert_eq!(
            macos_decision(false, state, true, |_| true, SandboxAdmission::None, valid),
            MacOsDecision::InsideSandbox
        );
    }
    for share in [None, invalid] {
        for make in [|| SharesDir::Missing, || SharesDir::Denied("perm".into())] {
            assert_eq!(
                macos_decision(false, make(), true, |_| true, SandboxAdmission::Held, share),
                MacOsDecision::InsideSandbox
            );
            assert_eq!(
                macos_decision(
                    false,
                    make(),
                    true,
                    |_| true,
                    SandboxAdmission::Unset,
                    share
                ),
                MacOsDecision::Unset
            );
            assert!(matches!(
                macos_decision(false, make(), true, |_| true, SandboxAdmission::None, share),
                MacOsDecision::SandboxRefused(_)
            ));
        }
    }

    // Confined with readable host file where shares_dir is unset: nested share stays inside-sandbox,
    // unshared stays unset.
    assert_eq!(
        macos_decision(
            false,
            SharesDir::Unset,
            true,
            |_| true,
            SandboxAdmission::None,
            valid
        ),
        MacOsDecision::InsideSandbox
    );
    assert_eq!(
        macos_decision(
            false,
            SharesDir::Unset,
            true,
            |_| true,
            SandboxAdmission::Held,
            None
        ),
        MacOsDecision::InsideSandbox
    );
    assert_eq!(
        macos_decision(
            false,
            SharesDir::Unset,
            true,
            |_| true,
            SandboxAdmission::Unset,
            None
        ),
        MacOsDecision::Unset
    );

    // Set shares_dir: accessible dir runs active admission; denied dir requires outer share
    // (an Unset marker from an outer host does not bypass an explicit denied shares_dir).
    assert_eq!(
        macos_decision(
            false,
            SharesDir::Set(shares.clone()),
            true,
            |_| false,
            SandboxAdmission::Unset,
            None
        ),
        MacOsDecision::Active(shares.clone())
    );
    assert_eq!(
        macos_decision(
            false,
            SharesDir::Set(shares.clone()),
            true,
            |_| true,
            SandboxAdmission::Held,
            None
        ),
        MacOsDecision::InsideSandbox
    );
    assert_eq!(
        macos_decision(
            false,
            SharesDir::Set(shares.clone()),
            true,
            |_| true,
            SandboxAdmission::None,
            valid
        ),
        MacOsDecision::InsideSandbox
    );
    for marker in [SandboxAdmission::None, SandboxAdmission::Unset] {
        assert!(matches!(
            macos_decision(
                false,
                SharesDir::Set(shares.clone()),
                true,
                |_| true,
                marker,
                None
            ),
            MacOsDecision::SandboxRefused(_)
        ));
    }
}

#[test]
fn stale_cleanup_never_resurrects_dead_share_and_retries_temp_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::new(dir.path());

    // Simulate another cleaner holding LOCK_SH on a stale share file: concurrent list and
    // list_readonly must still treat it as dead (not live).
    let stale_path = dir.path().join(encode_file("run/100/7/0/10").unwrap());
    std::fs::write(&stale_path, b"").unwrap();
    let reader = std::fs::File::open(&stale_path).unwrap();
    reader.try_lock_shared().unwrap();
    assert!(files.list_readonly().unwrap().is_empty());
    // While `.gc.lock` is held by another cleaner, list() still sees the share as dead and
    // skips cleanup without blocking.
    let gc_path = dir.path().join(".gc.lock");
    let gc = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&gc_path)
        .unwrap();
    gc.try_lock().unwrap();
    assert!(files.list().unwrap().is_empty());
    assert!(stale_path.exists());
    drop(gc);
    drop(reader);
    // Once uncontended, list() cleans up the stale share.
    assert!(files.list().unwrap().is_empty());
    assert!(!stale_path.exists());

    // Pre-existing `.tmp.<pid>.<n>` leftovers from a reused PID must not fail bind().
    let pid = std::process::id();
    let base = peek_tmp();
    for offset in 0..64 {
        let path = dir
            .path()
            .join(format!(".tmp.{pid}.{}", base.wrapping_add(offset)));
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path);
    }
    let held = files.bind("run/200/8/0/20").unwrap();
    assert_eq!(files.list().unwrap(), ["run/200/8/0/20"]);
    drop(held);

    // existing_canonical resolves symlinked parent of a missing leaf directory.
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let missing = link.join("missing/nested");
    assert_eq!(
        existing_canonical(&missing).unwrap(),
        real.canonicalize().unwrap()
    );
}

#[test]
fn share_holds_updates_held_and_most_without_losing_nested_joins() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let host = lab.never();
        let ask = Ask {
            limit: 40 * G,
            expect: Some(12 * G),
            rank: 20,
            time: None,
        };
        let (mut outer, waited_ms) = host.admit_ask(ask, |_| panic!("waited")).unwrap();
        assert_eq!(waited_ms, 0);
        assert_eq!((outer.held(), outer.most()), (0, 0));
        let base_name = outer.entry.base_name();
        let (share_env, slice) = names(&outer);

        // Publish held growth, then drop: `most` never shrinks and `_base` stays bound
        // continuously alongside the replaceable held binding.
        outer.holds(8 * G, 8 * G).unwrap();
        assert_eq!((outer.held(), outer.most()), (8 * G, 8 * G));
        let raw_names = host.names.list().unwrap();
        assert!(raw_names.contains(&base_name), "{raw_names:?}");
        assert!(raw_names.contains(&outer.entry.name()), "{raw_names:?}");
        assert_eq!(raw_names.len(), 2, "{raw_names:?}");
        let list = host.entries().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            (
                list[0].limit,
                list[0].expect,
                list[0].rank,
                list[0].held,
                list[0].most
            ),
            (40 * G, 12 * G, 20, 8 * G, 8 * G)
        );

        // Nested cap carrying the initial HGL_AI_CAP_SHARE still joins after `holds()`.
        let inside = host
            .join(Some(&share_env), Some(&slice), silent)
            .unwrap()
            .inside()
            .expect("nested join survives holds()");
        // One deduplicated share, preserving the outer cap's live held/most.
        let list = host.entries().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].held, list[0].most), (8 * G, 8 * G));

        outer.holds(3 * G, 5 * G).unwrap();
        assert_eq!((outer.held(), outer.most()), (3 * G, 8 * G));
        let raw_names = host.names.list().unwrap();
        assert!(raw_names.contains(&base_name), "{raw_names:?}");
        assert!(raw_names.contains(&outer.entry.name()), "{raw_names:?}");
        let list = host.entries().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].held, list[0].most), (3 * G, 8 * G));

        // Dropping the outer cap leaves only the inner holder keeping the share alive;
        // dropping the inner holder clears all share names.
        drop(outer);
        let list = host.entries().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].limit, 40 * G);
        drop(inside);
        assert!(host.entries().unwrap().is_empty());
        assert!(host.names.list().unwrap().is_empty());
    }
}

#[test]
fn new_and_legacy_names_coexist_and_unknown_future_versions_count_at_full_limit() {
    // Linux socket table with both new (`hgl-ai-cap2/`) and legacy (`hgl-ai-cap/`) entries.
    let v2 = Entry {
        running: true,
        rank: 10,
        limit: 16 * G,
        expect: 6 * G,
        held: 4 * G,
        most: 5 * G,
        pid: 42,
        n: 0,
        since: 1000,
    };
    let table = format!(
        "Num RefCount Protocol Flags Type St Inode Path\n\
         0: 00000002 00000000 00000000 0002 01 1 @{PREFIX}{}\n\
         0: 00000002 00000000 00000000 0002 01 2 @{PREFIX}gate\n\
         0: 00000002 00000000 00000000 0002 01 3 @{OLD_PREFIX}run/{}/99/0/500\n\
         0: 00000002 00000000 00000000 0002 01 4 @{OLD_PREFIX}gate\n",
        v2.name(),
        20 * G
    );
    // An old cap reading only OLD_PREFIX never sees the new v2 share.
    assert_eq!(
        parse_sockets(table.as_bytes(), OLD_PREFIX),
        [format!("run/{}/99/0/500", 20 * G), "gate".into()]
    );
    // A new cap reads both prefixes and counts them together.
    let all = super::entry::entries(parse_sockets_with_legacy(
        table.as_bytes(),
        PREFIX,
        OLD_PREFIX,
    ))
    .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0], v2);
    assert_eq!(
        (all[1].limit, all[1].pid, all[1].held),
        (20 * G, 99, 20 * G)
    );

    // macOS lock files: old `.lock` filter ignores `.share`, while `Files::list()` reads both.
    let dir = tempfile::tempdir().unwrap();
    let files = Files::new(dir.path());
    let _legacy = files.bind(&format!("run/{}/7/0/10", 30 * G)).unwrap();
    let _modern = files.bind(&v2.name()).unwrap();
    let lock_only: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') && n.ends_with(".lock"))
        .collect();
    assert_eq!(lock_only.len(), 1);
    let listed = super::entry::entries(files.list().unwrap()).unwrap();
    assert_eq!(listed.len(), 2);
    let total_limit: u64 = listed.iter().map(|e| e.limit).sum();
    assert_eq!(total_limit, 46 * G);

    // Unknown future version (`v3/run/<limit_hex>/...`) counts at its whole limit instead of
    // failing every cap on the host; distinct unknown shares are kept separate, while an `in/`
    // wrapper of the same outer unknown share deduplicates.
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let _future_a = lab
            .never()
            .names
            .bind(&format!("v3/run/{:x}/extra/fields/a", 40 * G))
            .unwrap();
        let _future_a_in = lab
            .never()
            .names
            .bind(&format!("in/v3/run/{:x}/extra/fields/a/99/0", 40 * G))
            .unwrap();
        let _future_b = lab
            .never()
            .names
            .bind(&format!("v3/run/{:x}/extra/fields/b", 10 * G))
            .unwrap();
        let entries = lab.never().entries().unwrap();
        assert_eq!(entries.len(), 2);
        let limits: u64 = entries.iter().map(|e| e.limit).sum();
        assert_eq!(limits, 50 * G);
        // 50G running out of 70G total: 20G fits, 21G does not.
        assert!(lab.never().admit_now(21 * G, silent).is_err());
        let _ok = lab.never().admit_now(20 * G, silent).unwrap();
    }

    // Malformed v2 shares and leading-zero version tags fail closed instead of falling back.
    for bad in [
        format!("v2/run/{:x}/bad", 40 * G),
        format!("in/v2/run/{:x}/bad/99/0", 40 * G),
        format!("v02/run/{:x}/extra", 40 * G),
        format!("v03/run/{:x}/extra", 40 * G),
    ] {
        assert!(
            super::entry::entries(vec![bad.clone()]).is_err(),
            "accepted malformed share {bad:?}"
        );
    }

    // Legacy v1 running share in the same host counts against total for new caps.
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let _old = lab
            .never()
            .names
            .bind(&format!("run/{}/123/0/500", 50 * G))
            .unwrap();
        assert!(lab.never().admit_now(21 * G, silent).is_err());
        let _ok = lab.never().admit_now(20 * G, silent).unwrap();
    }

    // v2 names (and `in/` wrappers) stay comfortably within Linux's 107-byte abstract socket cap.
    let huge = Entry {
        running: true,
        rank: 255,
        limit: 1024 * 1024 * MIB,
        expect: 1024 * 1024 * MIB,
        held: 1024 * 1024 * MIB,
        most: 1024 * 1024 * MIB,
        pid: 4_194_304,
        n: 99,
        since: 100_000_000_000,
    };
    assert!(PREFIX.len() + huge.name().len() <= 107);
    let inside = format!("in/{}/4194304/99", huge.base_name());
    assert!(PREFIX.len() + inside.len() <= 107);
}

#[test]
fn v3_admit_ask_emits_structured_wait_notices_and_distinguishes_refusal_from_error() {
    for kind in BACKENDS {
        // 1. Waiting on total, then available, then line -> structured WaitNotice fields.
        let lab = Lab::new(kind);
        let first = lab.never().admit(50 * G, silent).unwrap();
        let first = RefCell::new(Some(first));
        let waiter = RefCell::new(None);
        let available = lab.available.clone();
        let now_clock = lab.now.clone();
        let lab_backend = lab.backend.names();
        let host = lab.host(move |n| match n {
            1 => {
                // Free the 50G running cap, make available memory short.
                first.borrow_mut().take();
                available.set(25 * G);
            }
            2 => {
                // Restore available memory, place an older waiter ahead.
                available.set(90 * G);
                let older = Entry {
                    running: false,
                    rank: DEFAULT_RANK,
                    limit: 60 * G,
                    expect: 60 * G,
                    held: 0,
                    most: 0,
                    pid: 1,
                    n: 0,
                    since: now_clock.get() - 5000,
                };
                *waiter.borrow_mut() = Some(lab_backend.bind(&older.name()).unwrap());
            }
            3 => {
                waiter.borrow_mut().take();
            }
            _ => panic!("unexpected pause {n}"),
        });
        host.settings.set(Settings {
            report_every: Duration::from_millis(1),
            ..SETTINGS
        });
        let ask = Ask {
            limit: 40 * G,
            expect: Some(60 * G), // exceeds limit -> capped at 40G in `ask`
            rank: 15,
            time: None,
        };
        let mut notices = Vec::new();
        let (share, waited_ms) = host.admit_ask(ask, |n| notices.push(n.clone())).unwrap();
        assert_eq!(share.entry.expect, 40 * G);
        assert_eq!(share.entry.rank, 15);
        assert!(waited_ms > 0);
        assert_eq!(notices.len(), 3, "{notices:?}");
        assert_eq!(notices[0].why, WaitWhy::Total);
        assert_eq!(
            (
                notices[0].ask,
                notices[0].counted,
                notices[0].total,
                notices[0].available,
                notices[0].ahead
            ),
            (40 * G, 50 * G, 70 * G, 0, 0)
        );
        assert_eq!(notices[1].why, WaitWhy::Available);
        assert_eq!(
            (
                notices[1].ask,
                notices[1].counted,
                notices[1].total,
                notices[1].available,
                notices[1].ahead
            ),
            (40 * G, 0, 70 * G, 25 * G, 0)
        );
        assert_eq!(notices[2].why, WaitWhy::Line);
        assert_eq!(
            (
                notices[2].ask,
                notices[2].counted,
                notices[2].total,
                notices[2].available,
                notices[2].ahead
            ),
            (40 * G, 0, 70 * G, 90 * G, 1)
        );
        drop(share);

        // 2. Never fits -> AdmitError::Refused (waited_ms = 0).
        let err = lab
            .never()
            .admit_ask(Ask::new(80 * G), |_| panic!("waited"))
            .unwrap_err();
        assert!(
            matches!(err, AdmitError::Refused { waited_ms: 0, .. }),
            "{err:?}"
        );

        // 3. Loose cap with no room -> AdmitError::Refused.
        let _full = lab.never().admit(60 * G, silent).unwrap();
        let err = lab
            .never()
            .admit_ask_now(Ask::new(20 * G), |_| panic!("waited"))
            .unwrap_err();
        assert!(
            matches!(err, AdmitError::Refused { waited_ms: 0, .. }),
            "{err:?}"
        );

        // 4. Signal during wait -> AdmitError::Error (not Refused).
        let signal = Rc::new(Cell::new(false));
        let (sent, seen) = (signal.clone(), signal.clone());
        let mut host = lab.host(move |n| sent.set(n == 1));
        host.stopped = Box::new(move || seen.get());
        let err = host.admit_ask(Ask::new(20 * G), |_| ()).unwrap_err();
        assert!(matches!(err, AdmitError::Error(_)), "{err:?}");
    }
}

/// Moved from builder (`units/builder/src/driver/capacity.rs`): a running share holds
/// its current memory, expects growth up to its expectation beyond its peak (`most`),
/// and expects regrowth from what it holds now for available memory.
#[test]
fn a_share_holds_its_residency_and_expects_the_rest_of_its_expectation() {
    let parts = |expect, held, most| {
        let h = Hold::new(expect, held, most);
        (h.charged, h.growth, h.regrowth)
    };
    // Newly started or holding below held_step_mib (held == 0 && most == 0):
    // holds 0 and expects growth/regrowth up to expect (governed by Growth::held).
    assert_eq!(parts(12, 0, 0), (0, 12, 12));
    // Rising: holds 5, expects 7 more for both total and available.
    assert_eq!(parts(12, 5, 5), (5, 7, 7));
    // Reached 11 of its 12 and fell back to 3: total expects 1 more,
    // available memory still expects regrowth of 9 up to 12.
    assert_eq!(parts(12, 3, 11), (3, 1, 9));
    // Reached 11 and fell back to 0: holds 0, expects 1 / 12.
    assert_eq!(parts(12, 0, 11), (0, 1, 12));
    // Above its expectation (rule 7): counts what it holds, and no growth.
    assert_eq!(parts(12, 14, 14), (14, 0, 0));
    // Peaked above its expectation (14) and fell back to 3: total expects 0, available 9.
    assert_eq!(parts(12, 3, 14), (3, 0, 9));
    // Legacy v1 and unknown future version shares have expect == held == most == limit.
    let legacy = Entry::parse("run/20/7/0/100").unwrap();
    assert_eq!(
        Hold::from_entry(&legacy),
        Hold {
            charged: 20,
            growth: 0,
            regrowth: 0,
        }
    );
}

// Moved from builder (`units/builder/src/driver/capacity.rs`): running shares hold back
// `growth_percent` of total remaining growth and at least `growth_largest_percent` of
// the largest single growth.
// new-copy: exception: ported Growth test from builder::driver::capacity before builder drops its pool (C4)
#[test]
fn running_shares_hold_back_a_share_of_their_growth_and_at_least_the_largest() {
    let held = |steps: &[u64], percent| {
        let mut growth = Growth::default();
        steps.iter().for_each(|&bytes| growth.add(bytes));
        growth.held(percent, 100)
    };
    for (percent, bytes) in [(0, 20), (25, 25), (50, 50), (100, 100)] {
        assert_eq!(held(&[20; 5], percent), bytes, "{percent}");
    }
    // One share can always reach its expectation.
    assert_eq!(held(&[60], 0), 60);
    assert_eq!(held(&[60, 10, 10], 25), 60);
    assert_eq!(held(&[], 100), 0);
    // Rounded up: a quarter of 9 is 3. The largest sum does not overflow.
    assert_eq!(held(&[1; 9], 25), 3);
    assert_eq!(held(&[u64::MAX, u64::MAX], 100), u64::MAX);
    // The floor is a figure too: half of the largest, and none.
    let mut growth = Growth::default();
    [60, 11].iter().for_each(|&bytes| growth.add(bytes));
    assert_eq!((growth.held(0, 50), growth.held(0, 0)), (30, 0));
    assert_eq!(growth.held(100, 0), 71);
}

#[test]
fn held_mode_counts_held_plus_growth_and_deducts_regrowth_from_available() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let held_host = || {
            let h = lab.never();
            h.settings.set(HELD_SETTINGS);
            h
        };
        let ask = |limit_g, expect_g| Ask {
            limit: limit_g * G,
            expect: Some(expect_g * G),
            rank: DEFAULT_RANK,
            time: None,
        };

        // 1. Shares holding below held_step_mib (held=0, most=0) count 0 held plus
        // Growth::held of their remaining growth (max(25% sum, 100% largest)).
        let mut s1 = held_host()
            .admit_ask(ask(60, 30), |_| panic!("waited"))
            .unwrap()
            .0;
        let mut s2 = held_host()
            .admit_ask(ask(60, 30), |_| panic!("waited"))
            .unwrap()
            .0;
        // Two shares at held=0, expect=30G: growth sum = 60G (25% = 15G), largest = 30G ->
        // counted = 0 + 30G = 30G (out of 70G: 40G fits, 41G does not).
        assert!(held_host().admit_ask_now(ask(50, 41), |_| ()).is_err());
        // Available check with reserve 20G and 30G regrowth holdback: needs 20 + 30 + expect.
        lab.available.set(89 * G);
        let err = held_host().admit_ask_now(ask(50, 40), |_| ()).unwrap_err();
        assert!(
            matches!(&err, AdmitError::Refused { why, .. } if why.contains("held-back growth")),
            "{err:?}"
        );
        lab.available.set(90 * G);
        // Crossing held_step_mib (0 -> 64M) causes no downward jump in counted or holdback.
        let before_step = held_summary(&held_host().entries().unwrap(), &HELD_SETTINGS);
        assert_eq!(
            (
                before_step.charged,
                before_step.growth,
                before_step.counted,
                before_step.regrowth
            ),
            (0, 30 * G, 30 * G, 30 * G)
        );
        s1.holds(64 * MIB, 64 * MIB).unwrap();
        let after_step = held_summary(&held_host().entries().unwrap(), &HELD_SETTINGS);
        assert_eq!(
            (
                after_step.charged,
                after_step.growth,
                after_step.counted,
                after_step.regrowth
            ),
            (64 * MIB, 30 * G, 30 * G + 64 * MIB, 30 * G)
        );

        // 2. As running shares hold more, total counts held + growth_held.
        // s1 holds 5G of 30G (growth 25G); s2 holds 10G of 30G (growth 20G).
        // Total growth sum = 45G -> 25% = 11.25G; largest = 25G -> 100% = 25G -> growth_held = 25G.
        // Counted = 5 + 10 + 25 = 40G (out of 70G), so 30G fits!
        s1.holds(5 * G, 5 * G).unwrap();
        s2.holds(10 * G, 10 * G).unwrap();
        assert!(held_host().admit_ask_now(ask(50, 31), |_| ()).is_err());
        // Available check: 90 - 20 reserve - 25 regrowth = 45G >= 30G -> fits!
        let mut s3 = held_host().admit_ask_now(ask(50, 30), |_| ()).unwrap().0;

        // 3. Peak vs current held: s1 peaks at 26G then drops back to 4G.
        // Total growth for s1 = 30 - 26 = 4G; regrowth for available = 30 - 4 = 26G!
        s1.holds(26 * G, 26 * G).unwrap();
        s1.holds(4 * G, 26 * G).unwrap();
        s3.holds(10 * G, 10 * G).unwrap();
        // Running:
        // s1: held=4, most=26, expect=30 -> growth=4, regrowth=26
        // s2: held=10, most=10, expect=30 -> growth=20, regrowth=20
        // s3: held=10, most=10, expect=30 -> growth=20, regrowth=20
        // Total: charged=24, growth=max(25%*44=11, 20)=20 -> counted=44G (26G room in 70G).
        // Available: regrowth=max(25%*66=16.5, 26)=26G -> needs 20 reserve + 26 + expect.
        let entries = held_host().entries().unwrap();
        let summary = held_summary(&entries, &HELD_SETTINGS);
        assert_eq!(
            (
                summary.charged,
                summary.growth,
                summary.counted,
                summary.regrowth
            ),
            (24 * G, 20 * G, 44 * G, 26 * G)
        );

        // With available = 70G: 70 - 20 reserve - 26 regrowth = 24G -> 25G waits on available, 24G fits!
        lab.available.set(70 * G);
        let err = held_host().admit_ask_now(ask(40, 25), |_| ()).unwrap_err();
        assert!(
            matches!(&err, AdmitError::Refused { why, .. } if why.contains("available")),
            "{err:?}"
        );
        let _s4 = held_host().admit_ask_now(ask(40, 24), |_| ()).unwrap().0;
        drop(_s4);

        // 4. Rule 7: growing past expectation counts what it holds, with 0 remaining growth.
        s3.holds(45 * G, 45 * G).unwrap();
        // Now s3: held=45 (> expect=30), growth=0, regrowth=0.
        // charged = 4 + 10 + 45 = 59G; growth = max(25%*24=6, 20) = 20G -> counted = 79G > 70G!
        // Nothing new starts until memory drops.
        let err = held_host().admit_ask_now(ask(10, 1), |_| ()).unwrap_err();
        assert!(
            matches!(&err, AdmitError::Refused { why, .. } if why.contains("cap.count=held")),
            "{err:?}"
        );
    }
}

#[test]
fn held_mode_caps_ceiling_at_min_of_total_and_ram_less_reserve() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let mut host = lab.never();
        host.ram = 60 * G;
        host.settings.set(Settings {
            total: 400 * G,
            reserve: 20 * G,
            ..HELD_SETTINGS
        });
        // min(400G, 60G - 20G) = 40G!
        // Expecting 41G never fits this host (refused immediately, waited_ms = 0).
        let err = host
            .admit_ask(
                Ask {
                    limit: 80 * G,
                    expect: Some(41 * G),
                    rank: DEFAULT_RANK,
                    time: None,
                },
                |_| panic!("waited"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, AdmitError::Refused { why, waited_ms: 0 } if why.contains("never fits") && why.contains("40G")),
            "{err:?}"
        );
        // Limit may exceed 40G as long as expectation is <= 40G.
        let mut s1 = host
            .admit_ask(
                Ask {
                    limit: 80 * G,
                    expect: Some(25 * G),
                    rank: DEFAULT_RANK,
                    time: None,
                },
                |_| panic!("waited"),
            )
            .unwrap()
            .0;
        s1.holds(25 * G, 25 * G).unwrap();
        // 25G held + 16G = 41G > 40G -> refused (notice reports total = 40G).
        let err = host
            .admit_ask_now(
                Ask {
                    limit: 40 * G,
                    expect: Some(16 * G),
                    rank: DEFAULT_RANK,
                    time: None,
                },
                |_| (),
            )
            .unwrap_err();
        assert!(
            matches!(&err, AdmitError::Refused { why, .. } if why.contains("of 40G")),
            "{err:?}"
        );
        // 25G + 15G = 40G <= 40G -> fits!
        let _s2 = host
            .admit_ask_now(
                Ask {
                    limit: 40 * G,
                    expect: Some(15 * G),
                    rank: DEFAULT_RANK,
                    time: None,
                },
                |_| (),
            )
            .unwrap()
            .0;
    }
}

#[test]
fn held_mode_orders_by_rank_then_age_and_small_skips_the_line() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let held_host = || {
            let h = lab.never();
            h.settings.set(HELD_SETTINGS);
            h
        };
        let bind_waiter = |rank: u8, expect: u64, age: Duration, pid: u32| {
            lab.never()
                .hold(Entry {
                    running: false,
                    rank,
                    limit: expect.max(4 * G),
                    expect,
                    held: 0,
                    most: 0,
                    pid,
                    n: 0,
                    since: lab.now.get() - age.as_millis() as u64,
                })
                .unwrap()
        };

        // Older waiter with rank 50 (age 60s < 300s block_for).
        let _old_low_prio = bind_waiter(50, 20 * G, Duration::from_secs(60), 10);

        // 1. Newer cap with LOWER rank (10 < 50) goes FIRST, not blocked by older rank-50 waiter!
        let higher_prio = Ask {
            limit: 20 * G,
            expect: Some(10 * G),
            rank: 10,
            time: None,
        };
        let s = held_host().admit_ask_now(higher_prio, |_| ()).unwrap().0;
        drop(s);

        // 2. Cap with SAME rank (50) and newer age IS blocked by older rank-50 waiter.
        let same_prio = Ask {
            limit: 20 * G,
            expect: Some(10 * G),
            rank: 50,
            time: None,
        };
        let err = held_host().admit_ask_now(same_prio, |_| ()).unwrap_err();
        assert!(
            matches!(&err, AdmitError::Refused { why, .. } if why.contains("rank 50") && why.contains("pid 10")),
            "{err:?}"
        );

        // 3. Cap with HIGHER rank (100 > 50) IS blocked by rank-50 waiter, and when a
        // newer rank-20 waiter also exists, `first` is the rank-20 waiter (ahead = 2).
        let _new_high_prio = bind_waiter(20, 20 * G, Duration::from_secs(5), 20);
        let me_entry = Entry {
            running: false,
            rank: 100,
            limit: 10 * G,
            expect: 10 * G,
            held: 0,
            most: 0,
            pid: 99,
            n: 0,
            since: lab.now.get(),
        };
        match held_host().check(me_entry).unwrap() {
            Err(Wait::Behind { first, ahead, .. }) => {
                assert_eq!((first.rank, first.pid, ahead), (20, 20, 2));
            }
            other => panic!("expected Behind, got {other:?}"),
        }

        // 4. Small cap (expect <= small_mib = 1024 MiB) skips the line despite worse rank!
        let small = Ask {
            limit: 4 * G,
            expect: Some(1024 * MIB),
            rank: 255,
            time: None,
        };
        let _small_share = held_host().admit_ask_now(small, |_| ()).unwrap().0;
        drop(_small_share);

        // 1024 MiB + 1 byte does NOT skip the line.
        let just_over = Ask {
            limit: 4 * G,
            expect: Some(1024 * MIB + 1),
            rank: 255,
            time: None,
        };
        assert!(held_host().admit_ask_now(just_over, |_| ()).is_err());

        // Setting small_mib = 0 disables skipping.
        let no_small = held_host();
        no_small.settings.set(Settings {
            small: 0,
            ..HELD_SETTINGS
        });
        assert!(no_small.admit_ask_now(small, |_| ()).is_err());

        // 5. After block_for elapses, waiters no longer block later caps.
        let expired = held_host();
        expired.settings.set(Settings {
            block_for: Duration::from_secs(5),
            ..HELD_SETTINGS
        });
        let _ok = expired.admit_ask_now(same_prio, |_| ()).unwrap().0;
    }
}

#[test]
fn held_mode_alone_rule_starts_at_alone_percent_and_times_out_after_alone_wait() {
    for kind in BACKENDS {
        // 1. Alone on the host (0 running): starts with alone_percent (50%) of expect
        // available beyond reserve (#4491 case where expect == RAM - reserve).
        let lab = Lab::new(kind);
        let mut host = lab.never();
        host.ram = 32 * G;
        host.settings.set(Settings {
            total: 400 * G,
            reserve: 8 * G,
            alone_percent: 50,
            alone_wait: Duration::from_secs(60),
            ..HELD_SETTINGS
        });
        // Effective total = 32 - 8 = 24G. Expect = 24G -> alone needs 8 + 12 = 20G available.
        lab.available.set(20 * G);
        let ask_whole = Ask {
            limit: 44 * G,
            expect: Some(24 * G),
            rank: DEFAULT_RANK,
            time: None,
        };
        let share = host
            .admit_ask(ask_whole, |_| panic!("should start alone"))
            .unwrap()
            .0;
        drop(share);

        // 2. Below alone_percent (20G - 1): waits alone and refuses (status 125) at alone_wait.
        lab.available.set(20 * G - 1);
        let start = lab.now.get();
        let mut host = lab.host(|_| {});
        host.ram = 32 * G;
        host.settings.set(Settings {
            total: 400 * G,
            reserve: 8 * G,
            alone_percent: 50,
            alone_wait: Duration::from_secs(60),
            recheck: Duration::from_secs(2),
            report_every: Duration::from_secs(30),
            ..HELD_SETTINGS
        });
        let mut notices = Vec::new();
        let err = host
            .admit_ask(ask_whole, |n| notices.push(n.clone()))
            .unwrap_err();
        assert_eq!(lab.now.get() - start, 60_000);
        match err {
            AdmitError::Refused { why, waited_ms } => {
                assert_eq!(waited_ms, 60_000);
                assert!(why.contains("alone on the host"), "{why}");
                assert!(why.contains("cap.alone_percent"), "{why}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert!(notices.iter().all(|n| n.why == WaitWhy::Available));
        // Waiter was cleaned up on refusal.
        assert!(lab.never().entries().unwrap().is_empty());

        // 3. Recovery right at alone_wait starts the cap instead of refusing.
        let available = lab.available.clone();
        let clock = lab.now.clone();
        let start = lab.now.get();
        let mut host = lab.host(move |_| {
            if clock.get() - start >= 60_000 {
                available.set(20 * G);
            }
        });
        host.ram = 32 * G;
        host.settings.set(Settings {
            total: 400 * G,
            reserve: 8 * G,
            alone_percent: 50,
            alone_wait: Duration::from_secs(60),
            recheck: Duration::from_secs(25),
            report_every: Duration::from_secs(300),
            ..HELD_SETTINGS
        });
        let (share, waited_ms) = host.admit_ask(ask_whole, |_| ()).unwrap();
        // Pause was capped to wake up right at alone_wait (60s), not 75s.
        assert_eq!(waited_ms, 60_000);
        drop(share);

        // 4. Another running cap resets alone_since, so the 60s timer restarts once alone again.
        lab.available.set(20 * G - 1);
        let running_holder: RefCell<Option<Name>> = RefCell::new(None);
        let backend_names = lab.backend.names();
        let clock = lab.now.clone();
        let start = lab.now.get();
        let mut host = lab.host(move |_| {
            let elapsed = clock.get() - start;
            if elapsed == 40_000 {
                // Another cap runs briefly at t=40s, resetting alone_since.
                let other = Entry {
                    running: true,
                    rank: DEFAULT_RANK,
                    limit: 2 * G,
                    expect: 2 * G,
                    held: G,
                    most: G,
                    pid: 77,
                    n: 0,
                    since: clock.get(),
                };
                *running_holder.borrow_mut() = Some(backend_names.bind(&other.name()).unwrap());
            } else if elapsed == 50_000 {
                running_holder.borrow_mut().take();
            }
        });
        host.ram = 32 * G;
        host.settings.set(Settings {
            total: 400 * G,
            reserve: 8 * G,
            alone_percent: 50,
            alone_wait: Duration::from_secs(60),
            recheck: Duration::from_secs(10),
            report_every: Duration::from_secs(300),
            ..HELD_SETTINGS
        });
        let err = host.admit_ask(ask_whole, |_| ()).unwrap_err();
        // Reset at t=40s, alone again at t=50s, expires 60s later at t=110s.
        assert!(
            matches!(
                err,
                AdmitError::Refused {
                    waited_ms: 110_000,
                    ..
                }
            ),
            "{err:?}"
        );
    }
}

#[test]
fn held_mode_counts_unknown_future_and_legacy_shares_at_full_limit_and_live_switches() {
    for kind in BACKENDS {
        let lab = Lab::new(kind);
        let held_host = || {
            let h = lab.never();
            h.settings.set(Settings {
                count_percent: 40,
                ..HELD_SETTINGS
            });
            h
        };
        // Rule 9: unknown future v3 share counts at its whole limit (30G), NOT 40%.
        let _future = lab
            .never()
            .names
            .bind(&format!("v3/run/{:x}/opaque", 30 * G))
            .unwrap();
        // Legacy v1 share also counts at its whole limit (20G).
        let _legacy = lab
            .never()
            .names
            .bind(&format!("run/{}/42/0/100", 20 * G))
            .unwrap();
        // 30 + 20 = 50G out of 70G: expecting 21G does not fit, expecting 20G does.
        assert!(
            held_host()
                .admit_ask_now(
                    Ask {
                        limit: 40 * G,
                        expect: Some(21 * G),
                        rank: DEFAULT_RANK,
                        time: None,
                    },
                    |_| (),
                )
                .is_err()
        );
        let _ok = held_host()
            .admit_ask_now(
                Ask {
                    limit: 40 * G,
                    expect: Some(20 * G),
                    rank: DEFAULT_RANK,
                    time: None,
                },
                |_| (),
            )
            .unwrap()
            .0;
        drop(_ok);

        // Live switch from count = "size" to count = "held" unblocks a waiting cap whose
        // running peer actually holds much less than its limit.
        let lab2 = Lab::new(kind);
        let mut peer = lab2
            .never()
            .admit_ask(
                Ask {
                    limit: 60 * G,
                    expect: Some(20 * G),
                    rank: DEFAULT_RANK,
                    time: None,
                },
                |_| panic!("waited"),
            )
            .unwrap()
            .0;
        peer.holds(5 * G, 5 * G).unwrap();
        let settings = lab2.settings.clone();
        let host = lab2.host(move |n| {
            assert_eq!(n, 1);
            settings.set(Some(HELD_SETTINGS));
        });
        // In size mode (count_percent=100), 60G + 30G = 90G > 70G waits.
        // After flipping to held mode, peer counts 5G + 15G growth = 20G, and 20 + 30 = 50G <= 70G!
        let _admitted = host
            .admit_ask(
                Ask {
                    limit: 30 * G,
                    expect: Some(30 * G),
                    rank: DEFAULT_RANK,
                    time: None,
                },
                |_| (),
            )
            .unwrap()
            .0;
    }
}

#[test]
fn shares_summary_computes_size_and_held_sums_side_by_side() {
    let settings = Settings {
        count: Count::Size,
        total: 400 * G,
        count_percent: 40,
        reserve: 20 * G,
        growth_percent: 25,
        growth_largest_percent: 100,
        ..SETTINGS
    };
    let entries = vec![
        // Running sampled share: limit 50G, expect 20G, held 6G, most 10G -> growth 10G, regrowth 14G.
        Entry {
            running: true,
            rank: 10,
            limit: 50 * G,
            expect: 20 * G,
            held: 6 * G,
            most: 10 * G,
            pid: 1,
            n: 0,
            since: 100,
        },
        // Running share below held_step_mib: limit 50G, expect 12G, held 0, most 0 ->
        // charged 0, growth 12G, regrowth 12G.
        Entry {
            running: true,
            rank: 20,
            limit: 50 * G,
            expect: 12 * G,
            held: 0,
            most: 0,
            pid: 2,
            n: 0,
            since: 200,
        },
        // Waiting share: counted in `waiting`, not in running sums.
        Entry {
            running: false,
            rank: 30,
            limit: 100 * G,
            expect: 40 * G,
            held: 0,
            most: 0,
            pid: 3,
            n: 0,
            since: 300,
        },
    ];
    let summary = SharesSummary::from_entries(&entries, &settings, Some(100 * G));
    assert_eq!(summary.count, Count::Size);
    assert_eq!((summary.running, summary.waiting), (2, 1));
    // size sum: 40% of (50G + 50G) = 40G out of 400G.
    assert_eq!(
        (summary.size_counted, summary.size_total),
        (40 * G, 400 * G)
    );
    // held sum: charged = 6G + 0 = 6G, growth = max(25%*(10+12)=5.5G, 12G) = 12G ->
    // counted = 18G out of min(400G, 100-20=80G).
    assert_eq!(
        (
            summary.held.charged,
            summary.held.growth,
            summary.held.counted,
            summary.held_total
        ),
        (6 * G, 12 * G, 18 * G, 80 * G)
    );
    // available holdback (regrowth): max(25%*(14+12)=6.5G, 14G) = 14G.
    assert_eq!(summary.held.regrowth, 14 * G);
}
