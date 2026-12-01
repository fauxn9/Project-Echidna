//! Diagnostics: how long the card itself works on our submissions, by its own
//! timestamps (`LEONIDA_CARD_SPANS=1`). The clock of the frame line
//! (`card_clock_line`) counts from the call that sends a submission to the
//! moment a thread of ours wakes behind its last signal: the time the system
//! takes to hand a submission to the card and to report it done is in it, 40
//! times a frame. Here lists made once, of nothing but a timestamp, stand
//! around each submission and between its lists, so that the card's time is
//! told apart by what ran ([`Kind`]): our copies up and their hashes, our
//! preludes, the title's lists, our compares, our fetches back.

use std::collections::VecDeque;
use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Host;

/// Timestamps, and the lists that write them, used in turn: a stamp is read
/// when its slot is wanted again, some frames later.
const STAMPS: usize = 2048;

/// What ran on the card between two stamps of a submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Title bytes copied up to copies in the card's memory, and their
    /// hashes (`Host::card_before`).
    Up = 0,
    /// Our lists ahead of a title list (refreshes, uploads).
    Prelude = 1,
    /// The title's lists.
    Title = 2,
    /// The compare of what shaders may have written.
    Compare = 3,
    /// Fetches of what shaders wrote, on their way back to title memory.
    Back = 4,
    /// Anything else (the timeline's own stamps).
    Other = 5,
}

const KINDS: usize = 6;

/// The stamps of one queue's submissions.
pub(super) struct Spans {
    _allocator: ID3D12CommandAllocator,
    _heap: ID3D12QueryHeap,
    _back: ID3D12Resource,
    /// The mapped results, one a stamp.
    data: usize,
    lists: Vec<ID3D12CommandList>,
    ticks_per_ms: f64,
    ring: Ring,
    sums: Sums,
}

// SAFETY: free-threaded objects and a mapping only read behind a lock.
unsafe impl Send for Spans {}

/// Which stamps the submissions not read yet hold.
#[derive(Debug, Default)]
struct Ring {
    /// The next stamp handed out.
    next: usize,
    /// Stamps held, the oldest submissions' first.
    used: usize,
    /// Each submission not read yet: its first stamp, and what ran between
    /// its stamps (one fewer than it has).
    pending: VecDeque<(usize, Vec<Kind>)>,
}

impl Ring {
    /// The first of `kinds.len() + 1` stamps in a row (modulo [`STAMPS`]) for
    /// a new submission, and the submissions to read first: those whose
    /// stamps it takes over, the oldest.
    fn take(&mut self, kinds: &[Kind]) -> (usize, Vec<(usize, Vec<Kind>)>) {
        let n = kinds.len() + 1;
        let mut read = Vec::new();
        while self.used + n > STAMPS {
            let Some(old) = self.pending.pop_front() else { break };
            self.used -= old.1.len() + 1;
            read.push(old);
        }
        let first = self.next;
        self.next = (first + n) % STAMPS;
        self.used += n;
        self.pending.push_back((first, kinds.to_vec()));
        (first, read)
    }
}

/// What the stamps read so far add up to.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Sums {
    /// Submissions, ticks the card worked on them, ticks between them.
    count: u64,
    busy: u64,
    between: u64,
    /// Ticks of the longest one, and the last one's end.
    longest: u64,
    last: u64,
    /// Ticks by what ran ([`Kind`]).
    kinds: [u64; KINDS],
}

impl Sums {
    /// A submission that ran from `start` to `end` (card ticks), after those
    /// before it. The start's stamp may be of before the last one's end: the
    /// part before that end is the last one's.
    fn add(&mut self, start: u64, end: u64) {
        if start == 0 || end < start {
            return;
        }
        let start = start.max(self.last);
        let took = end.saturating_sub(start);
        if self.last != 0 {
            self.between += start - self.last;
        }
        self.count += 1;
        self.busy += took;
        self.longest = self.longest.max(took);
        self.last = end.max(self.last);
    }

    /// A submission's stamps in order, and what ran between them. One never
    /// written (0) or out of order: the submission is left out.
    fn add_stamps(&mut self, stamps: &[u64], kinds: &[Kind]) {
        if stamps.len() != kinds.len() + 1 || stamps.contains(&0) || stamps.windows(2).any(|w| w[1] < w[0]) {
            return;
        }
        for (w, &kind) in stamps.windows(2).zip(kinds) {
            self.kinds[kind as usize] += w[1] - w[0];
        }
        self.add(stamps[0], stamps[stamps.len() - 1]);
    }
}

fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LEONIDA_CARD_SPANS").is_some_and(|v| v == "1"))
}

static SPANS_MADE: Mutex<Option<Option<Spans>>> = Mutex::new(None);

impl Spans {
    /// Reads (and clears) the stamps of a submission handed out earlier.
    fn read(&mut self, first: usize, kinds: &[Kind]) {
        let at = self.data as *mut u64;
        let stamps: Vec<u64> = (0..=kinds.len())
            .map(|j| {
                // SAFETY: inside the mapping; written by the card at whole
                // words, long ago (the slot is wanted again).
                unsafe {
                    let p = at.add((first + j) % STAMPS);
                    let v = p.read_volatile();
                    p.write_volatile(0);
                    v
                }
            })
            .collect();
        self.sums.add_stamps(&stamps, kinds);
    }
}

impl Host {
    /// With stamps asked for: the lists to put in front of each list of a
    /// submission about to be sent to the drawing queue, and one more
    /// behind the last; `kinds` says what each list of it is.
    pub(crate) fn span_lists(&self, kinds: &[Kind]) -> Option<Vec<ID3D12CommandList>> {
        if !on() || kinds.is_empty() || kinds.len() + 1 > STAMPS / 8 {
            return None;
        }
        let mut made = SPANS_MADE.lock().unwrap_or_else(|e| e.into_inner());
        let spans = made
            .get_or_insert_with(|| {
                self.make_spans()
                    .inspect_err(|e| tracing::warn!(error = %e, "no stamps around submissions"))
                    .ok()
            })
            .as_mut()?;
        let (first, read) = spans.ring.take(kinds);
        for (at, kinds) in read {
            spans.read(at, &kinds);
        }
        Some((0..=kinds.len()).map(|j| spans.lists[(first + j) % STAMPS].clone()).collect())
    }

    /// `lists` (what each is: `kinds`) with a stamp in front of each and one
    /// behind, if stamps are asked for; `firsts` and `compare_at`, places
    /// in `lists`, moved along (a run's first takes the stamp in front of
    /// it).
    pub(super) fn stamp_between(
        &self,
        lists: &mut Vec<Option<ID3D12CommandList>>,
        kinds: &[Kind],
        firsts: &mut [usize],
        compare_at: Option<usize>,
    ) -> Option<usize> {
        if kinds.len() != lists.len() {
            return compare_at;
        }
        let Some(stamps) = self.span_lists(kinds) else {
            return compare_at;
        };
        let mut with = Vec::with_capacity(2 * lists.len() + 1);
        for (stamp, list) in stamps.iter().zip(lists.drain(..)) {
            with.push(Some(stamp.clone()));
            with.push(list);
        }
        with.extend(stamps.last().cloned().map(Some));
        *lists = with;
        firsts.iter_mut().for_each(|first| *first *= 2);
        compare_at.map(|at| 2 * at)
    }

    /// `lists`, all of one kind, with a stamp in front and one behind if
    /// stamps are asked for.
    pub(super) fn stamped_alone(&self, mut lists: Vec<Option<ID3D12CommandList>>, kind: Kind) -> Vec<Option<ID3D12CommandList>> {
        if let Some([front, behind]) = self.span_lists(&[kind]).as_deref() {
            lists.insert(0, Some(front.clone()));
            lists.push(Some(behind.clone()));
        }
        lists
    }

    fn make_spans(&self) -> windows::core::Result<Spans> {
        let device = &self.device;
        // SAFETY: plain object creation; lists of one allocator recorded one
        // after the other.
        unsafe {
            let mut heap: Option<ID3D12QueryHeap> = None;
            device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: STAMPS as u32,
                    NodeMask: 0,
                },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let back = self.read_back_buffer(8 * STAMPS as u64).ok_or_else(windows::core::Error::empty)?;
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data))?;
            std::ptr::write_bytes(data.cast::<u8>(), 0, 8 * STAMPS);
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let mut lists = Vec::with_capacity(STAMPS);
            for i in 0..STAMPS as u32 {
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                list.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, i);
                list.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, i, 1, &back, u64::from(i) * 8);
                list.Close()?;
                lists.push(list.cast()?);
            }
            Ok(Spans {
                _allocator: allocator,
                _heap: heap,
                _back: back,
                data: data as usize,
                lists,
                ticks_per_ms: self.queue.GetTimestampFrequency()? as f64 / 1000.0,
                ring: Ring::default(),
                sums: Sums::default(),
            })
        }
    }
}

/// The GPU timestamps the title was given since the last frame-rate line:
/// how many, how often a later one was 1 ms or more after the one before
/// (written with another submission), and where the first few lie.
static STAMPED: Mutex<(u64, u64, u64, Vec<usize>)> = Mutex::new((0, 0, 0, Vec::new()));

/// The title's GPU timestamp at `at` was given the value `now` (ticks of 10
/// ns).
pub(crate) fn stamped(at: usize, now: u64) {
    if !on() {
        return;
    }
    let mut s = STAMPED.lock().unwrap_or_else(|e| e.into_inner());
    s.0 += 1;
    s.1 += u64::from(now.saturating_sub(s.2) > 100_000);
    s.2 = now;
    if s.3.len() < 64 && !s.3.contains(&at) {
        s.3.push(at);
        tracing::info!(address = format_args!("{at:#x}"), now, "a GPU timestamp of the title");
    }
}

/// The viewports' sizes seen (each said once): whether the title draws its
/// scene at sizes of its choice.
pub(crate) fn viewport(width: u32, height: u32) {
    if !on() || width < 1024 || height < 576 {
        return;
    }
    static SEEN: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 200 && !seen.contains(&(width, height)) {
        seen.push((width, height));
        tracing::info!(width, height, "a viewport of the title");
    }
}

/// For the frame-rate line: what the stamps read since the last one say, per
/// frame (they are of some frames ago: [`STAMPS`]).
pub(super) fn line(frames: f64) {
    {
        let mut s = STAMPED.lock().unwrap_or_else(|e| e.into_inner());
        if s.0 > 0 {
            tracing::info!(
                "GPU timestamps the title asked for per frame: {:.1}, in {:.1} groups written at one time",
                s.0 as f64 / frames,
                s.1 as f64 / frames
            );
        }
        (s.0, s.1) = (0, 0);
    }
    let mut made = SPANS_MADE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(spans)) = made.as_mut() else {
        return;
    };
    let last = spans.sums.last;
    let s = std::mem::replace(&mut spans.sums, Sums { last, ..Sums::default() });
    let ms = |ticks: u64| ticks as f64 / spans.ticks_per_ms / frames;
    tracing::info!(
        "the card's own stamps per frame: {:.1} submissions, working {:.1} ms, idle between them {:.1} ms, the longest {:.1} ms",
        s.count as f64 / frames,
        ms(s.busy),
        ms(s.between),
        s.longest as f64 / spans.ticks_per_ms
    );
    let k = s.kinds.map(ms);
    tracing::info!(
        "the card's own stamps per frame by what ran: copies up and their hashes {:.1} ms, preludes {:.1} ms, the title's lists {:.1} ms, compares {:.1} ms, fetches back {:.1} ms, else {:.1} ms",
        k[Kind::Up as usize],
        k[Kind::Prelude as usize],
        k[Kind::Title as usize],
        k[Kind::Compare as usize],
        k[Kind::Back as usize],
        k[Kind::Other as usize]
    );
}

#[cfg(test)]
mod tests {
    use super::{Kind, Ring, STAMPS, Sums};

    #[test]
    fn submissions_add_up_without_counting_anything_twice() {
        let mut s = Sums::default();
        s.add(100, 150);
        s.add(140, 200); // began before the last one ended
        s.add(260, 270);
        assert_eq!((s.count, s.busy, s.between, s.longest, s.last), (3, 110, 60, 50, 270));
        // Never written, or nonsense: nothing.
        s.add(0, 0);
        s.add(300, 290);
        assert_eq!(s.count, 3);
        // Whole inside the last one.
        s.add(265, 268);
        assert_eq!((s.count, s.busy, s.between), (4, 110, 60));
    }

    #[test]
    fn the_time_between_stamps_goes_to_what_ran_there() {
        let mut s = Sums::default();
        s.add_stamps(&[100, 110, 150, 160], &[Kind::Prelude, Kind::Title, Kind::Compare]);
        s.add_stamps(&[200, 230], &[Kind::Up]);
        assert_eq!(s.kinds, [30, 10, 40, 10, 0, 0]);
        assert_eq!((s.count, s.busy, s.between), (2, 90, 40));
        // A stamp never written, out of order, or a count that does not
        // fit: the submission is left out whole.
        s.add_stamps(&[300, 0, 320], &[Kind::Title, Kind::Compare]);
        s.add_stamps(&[300, 290, 320], &[Kind::Title, Kind::Compare]);
        s.add_stamps(&[300, 320], &[Kind::Title, Kind::Compare]);
        assert_eq!((s.count, s.kinds[Kind::Title as usize]), (2, 40));
    }

    #[test]
    fn stamps_are_read_before_they_are_handed_out_again() {
        let mut r = Ring::default();
        let three = [Kind::Prelude, Kind::Title, Kind::Compare];
        let mut handed = 0;
        let mut read = 0;
        for _ in 0..STAMPS {
            let (first, old) = r.take(&three);
            assert_eq!(first, handed % STAMPS);
            handed += 4;
            for (at, kinds) in old {
                assert_eq!((at, kinds.len()), (read % STAMPS, 3));
                read += 4;
            }
            // Never more held than there are, and none handed out twice.
            assert!(r.used <= STAMPS && handed - read == r.used);
        }
        assert!(read > 0);
    }
}
