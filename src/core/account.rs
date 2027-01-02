//! How every attempt at an endpoint ended.
//!
//! Two sides that do not know of each other have to agree: the driver notes
//! what it did on the connection (sent, got a head), and the exchange says
//! how far the attempt came. An attempt on which they differ, or which goes
//! away without an ending, counts as unaccounted.

use alloc::sync::Arc;

use crate::core::atomic::{AtomicU64, Ordering};
use crate::core::balance::LoadCount;

/// How the attempts at an endpoint ended, since it joined the configuration
/// (0.10). Every attempt that is over is in exactly one of these.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attempts {
    /// Attempts begun: a request or an upgrade for which the endpoint was
    /// chosen.
    pub started: u64,
    /// Answered in full, or with a status for which the request was tried
    /// again elsewhere.
    pub answered: u64,
    /// The answer began and was not passed on whole: the endpoint broke off,
    /// or the answer was over a limit of the proxy.
    pub cut: u64,
    /// Sent, not answered, and sent again.
    pub repeated: u64,
    /// Sent, not answered, and not sent again. Whether the endpoint worked on
    /// them is not known.
    pub lost: u64,
    /// Nothing of the request was sent.
    pub unsent: u64,
    /// Given up before its end: the client left, or the inbound server ended
    /// the request (a time limit, a malformed body, a stop).
    pub abandoned: u64,
    /// The proxy cannot say how it ended. Always 0, or its account has a
    /// fault.
    pub unaccounted: u64,
}

impl Attempts {
    /// Attempts that are not over.
    pub fn running(&self) -> u64 {
        self.started.saturating_sub(self.over())
    }

    fn over(&self) -> u64 {
        [
            self.answered,
            self.cut,
            self.repeated,
            self.lost,
            self.unsent,
            self.abandoned,
            self.unaccounted,
        ]
        .iter()
        .sum()
    }
}

/// The counters behind [`Attempts`].
#[derive(Default)]
pub(crate) struct AttemptCounts {
    started: AtomicU64,
    answered: AtomicU64,
    cut: AtomicU64,
    repeated: AtomicU64,
    lost: AtomicU64,
    unsent: AtomicU64,
    abandoned: AtomicU64,
    unaccounted: AtomicU64,
}

impl AttemptCounts {
    pub(crate) fn snapshot(&self) -> Attempts {
        let read = |c: &AtomicU64| c.load(Ordering::Acquire);
        let ended = Attempts {
            started: 0,
            answered: read(&self.answered),
            cut: read(&self.cut),
            repeated: read(&self.repeated),
            lost: read(&self.lost),
            unsent: read(&self.unsent),
            abandoned: read(&self.abandoned),
            unaccounted: read(&self.unaccounted),
        };
        // Last, so it is never behind the endings: more endings than starts
        // are a fault.
        let started = read(&self.started);
        let over = ended.over();
        Attempts {
            started,
            unaccounted: ended.unaccounted + over.saturating_sub(started),
            ..ended
        }
    }
}

/// How far an attempt came, as the exchange saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reached {
    /// No connection.
    Nothing,
    /// Connected and told to send, no response head.
    Sending,
    /// The response head.
    Head,
    /// The end of the response.
    Whole,
}

/// What came after an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Then {
    /// The request went to an endpoint again.
    Again,
    /// Nothing: what the client gets is settled.
    Settled,
    /// Nothing: nobody waits for the answer any more.
    GivenUp,
}

/// One attempt at an endpoint. [`end`](Attempt::end) says how it ended;
/// dropped without that, it counts as unaccounted.
#[must_use]
pub(crate) struct Attempt {
    /// Taken when it ends.
    counts: Option<Arc<LoadCount>>,
    sent: bool,
    /// There was a connection and the request could not be written for it.
    not_sent: bool,
    head: bool,
}

impl Attempt {
    pub(crate) fn start(counts: Arc<LoadCount>) -> Attempt {
        let _ = counts.attempts.started.fetch_add(1, Ordering::Release);
        Attempt {
            counts: Some(counts),
            sent: false,
            not_sent: false,
            head: false,
        }
    }

    /// Bytes of the request are about to go out.
    pub(crate) fn sent(&mut self) {
        self.sent = true;
    }

    /// The request could not be written: the connection stays unused.
    pub(crate) fn not_sent(&mut self) {
        self.not_sent = true;
    }

    /// A valid response head arrived.
    pub(crate) fn head(&mut self) {
        self.head = true;
    }

    /// The attempt is over.
    pub(crate) fn end(mut self, reached: Reached, then: Then) {
        let Some(counts) = self.counts.take() else {
            return;
        };
        let c = &counts.attempts;
        let agree = match reached {
            Reached::Nothing => !self.sent && !self.head,
            Reached::Sending => self.sent != self.not_sent && !self.head,
            Reached::Head | Reached::Whole => self.sent && self.head,
        };
        let which = match (reached, then) {
            _ if !agree => &c.unaccounted,
            (Reached::Whole, _) | (Reached::Head, Then::Again) => &c.answered,
            (_, Then::GivenUp) => &c.abandoned,
            (Reached::Head, Then::Settled) => &c.cut,
            _ if !self.sent => &c.unsent,
            (_, Then::Again) => &c.repeated,
            (_, Then::Settled) => &c.lost,
        };
        let _ = which.fetch_add(1, Ordering::Release);
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(counts) = self.counts.take() {
            let _ = counts.attempts.unaccounted.fetch_add(1, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one counter that moved, by name.
    fn ends(sent: bool, head: bool, how: Option<(Reached, Then)>) -> &'static str {
        let counts = Arc::new(LoadCount::default());
        let mut a = Attempt::start(Arc::clone(&counts));
        assert_eq!(counts.attempts.snapshot().running(), 1);
        if sent {
            a.sent();
        }
        if head {
            a.head();
        }
        match how {
            Some((reached, then)) => a.end(reached, then),
            None => drop(a),
        }
        let s = counts.attempts.snapshot();
        assert_eq!((s.started, s.running()), (1, 0));
        let all = [
            (s.answered, "answered"),
            (s.cut, "cut"),
            (s.repeated, "repeated"),
            (s.lost, "lost"),
            (s.unsent, "unsent"),
            (s.abandoned, "abandoned"),
            (s.unaccounted, "unaccounted"),
        ];
        all.iter().find(|(n, _)| *n == 1).expect("one").1
    }

    #[test]
    fn test_every_ending_has_its_counter() {
        use Reached::{Head, Nothing, Sending, Whole};
        use Then::{Again, GivenUp, Settled};
        for (sent, head, reached, then, name) in [
            (false, false, Nothing, Settled, "unsent"),
            (false, false, Nothing, Again, "unsent"),
            (false, false, Nothing, GivenUp, "abandoned"),
            (true, false, Sending, Settled, "lost"),
            (true, false, Sending, Again, "repeated"),
            (true, false, Sending, GivenUp, "abandoned"),
            (true, true, Head, Settled, "cut"),
            (true, true, Head, Again, "answered"),
            (true, true, Head, GivenUp, "abandoned"),
            (true, true, Whole, Settled, "answered"),
        ] {
            let how = Some((reached, then));
            assert_eq!(ends(sent, head, how), name, "{how:?}");
        }
    }

    #[test]
    fn test_sides_that_differ_and_no_ending_are_unaccounted() {
        use Reached::{Head, Nothing, Sending, Whole};
        for (sent, head, reached) in [
            (true, false, Nothing),
            (false, false, Sending),
            (true, true, Nothing),
            (true, true, Sending),
            (true, false, Head),
            (true, false, Whole),
            (false, false, Whole),
        ] {
            let how = Some((reached, Then::Settled));
            assert_eq!(ends(sent, head, how), "unaccounted", "{sent} {how:?}");
        }
        assert_eq!(ends(true, true, None), "unaccounted");
    }

    /// Prints what the account costs a request with one attempt: alone, and
    /// with two threads that do nothing else on one endpoint, which is the
    /// worst case. Run in release:
    /// `cargo test --release --lib cost_of_the_account -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    #[allow(clippy::print_stderr)]
    fn test_cost_of_the_account() {
        const TIMES: u32 = 5_000_000;
        let counts = Arc::new(LoadCount::default());
        #[cfg(feature = "serve")]
        let requests = crate::observe::RequestCounts::default();
        let run = |counts: &Arc<LoadCount>| {
            for _ in 0..TIMES {
                #[cfg(feature = "serve")]
                crate::observe::Counters::add(&requests.started);
                let mut a = Attempt::start(Arc::clone(counts));
                a.sent();
                a.head();
                std::hint::black_box(a).end(Reached::Whole, Then::Settled);
                #[cfg(feature = "serve")]
                requests.end(
                    std::hint::black_box(crate::observe::Verdict::Answered),
                    serve_net::RequestEnd::Replied,
                );
            }
        };
        let took = |threads: u32| {
            let begun = std::time::Instant::now();
            std::thread::scope(|s| {
                for _ in 0..threads {
                    let _ = s.spawn(|| run(&counts));
                }
            });
            begun.elapsed().as_nanos() as f64 / f64::from(TIMES)
        };
        run(&counts);
        let (alone, both) = (took(1), took(2));
        eprintln!("account: {alone:.1} ns per request alone, {both:.1} ns with two threads");
        assert!(alone < 100.0, "{alone} ns");
    }
}
