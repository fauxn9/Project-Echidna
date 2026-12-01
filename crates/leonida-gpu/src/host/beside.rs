//! Kachow, chantier A, step 4 (`docs/learnings/calcul-asynchrone.md`): the title's compute queue runs beside
//! its direct queue on the card (`LEONIDA_COMPUTE_QUEUE=2`), not behind it.
//!
//! With `LEONIDA_COMPUTE_QUEUE=1` every stretch of compute lists waits for all the direct queue was given
//! before it, and the direct queue for the stretch ([`super::Host::send_lists`]): one queue's order, nothing
//! side by side. Here a flight whose lists are all of the compute type (the title's, ours ahead of them and
//! its compare) goes to the compute queue whole, and each flight, on either queue, waits on the card only
//! for what it needs of the other queue's flights still in the air:
//!
//! - the flight whose bottom-of-pipe write meets a wait for a memory value of its title queue (the title's
//!   way of ordering its two queues: ~22 such waits a frame, no fence waits; [`wait_behind`]);
//! - those whose shaders may write title memory (by 64 KiB pieces, as the card's compare cuts it) that it
//!   may write too, or that its sends up write: the compare after each flight flags what changed since the
//!   compare before it, which holds only if two flights never write a piece at the same time;
//! - those that name a texture it names, where one of the two moves that texture to another state;
//! - all of them, for a flight that does steps on the card (they read what flights in the air write, in
//!   their order) and for the present's copy;
//! - and the sends up to copies in the card's memory, which go to a queue of their own in the order they
//!   were taken (`ComputeSide::upload`): every flight waits for those taken up to it, as on one queue, and
//!   each send waits for the flights in the air that may write what it sends.
//!
//! What the relay does with flights is unchanged: they land in the order they were sent, each once the card
//! has run it on its queue.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Which of the host's queues a flight runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Direct,
    Compute,
}

impl Side {
    pub(crate) fn other(self) -> Side {
        match self {
            Side::Direct => Side::Compute,
            Side::Compute => Side::Direct,
        }
    }

    fn at(self) -> usize {
        match self {
            Side::Direct => 0,
            Side::Compute => 1,
        }
    }
}

/// Whether the compute queue runs beside the direct one (`LEONIDA_COMPUTE_QUEUE=2`, which is
/// `LEONIDA_COMPUTE_QUEUE=1` and this).
pub(crate) fn beside() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("LEONIDA_COMPUTE_QUEUE").is_some_and(|v| v == "2") && super::compute_queue();
        if on {
            tracing::info!("the title's compute queue runs beside its direct queue on the card (LEONIDA_COMPUTE_QUEUE=2)");
        }
        on
    })
}

/// The pieces of title memory `[from, to)` lies in, as the card's compare cuts them (64 KiB of title
/// memory each), as a range of title memory.
fn pieces(from: usize, to: usize) -> (usize, usize) {
    (from & !0xffff, to.saturating_add(0xffff) & !0xffff)
}

/// `ranges` of title memory as whole pieces, sorted and joined.
pub(crate) fn in_pieces(ranges: impl IntoIterator<Item = (usize, usize)>) -> Vec<(usize, usize)> {
    let mut all: Vec<(usize, usize)> = ranges.into_iter().filter(|r| r.0 < r.1).map(|(a, b)| pieces(a, b)).collect();
    all.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::with_capacity(all.len());
    for (a, b) in all {
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    joined
}

/// Whether two sorted, joined lists of ranges overlap.
fn meet(a: &[(usize, usize)], b: &[(usize, usize)]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].1 <= b[j].0 {
            i += 1;
        } else if b[j].1 <= a[i].0 {
            j += 1;
        } else {
            return true;
        }
    }
    false
}

/// Whether two sorted lists share an element.
fn share(a: &[usize], b: &[usize]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => return true,
        }
    }
    false
}

/// What a flight in the air does that a flight on the other queue, or a send up, may have to wait for.
pub(crate) struct Aired {
    pub(crate) side: Side,
    /// The value its queue's fence reaches behind it.
    pub(crate) value: u64,
    /// Title memory its shaders may write, in pieces ([`in_pieces`]).
    pub(crate) writes: Vec<(usize, usize)>,
    /// Textures its lists name (host copies' addresses, sorted), and those of them it moves to another
    /// state (sorted).
    pub(crate) textures: Vec<usize>,
    pub(crate) moved: Vec<usize>,
    /// Every later flight on the other queue waits for it (a list of ours alone, the present's copy, steps on
    /// the card).
    pub(crate) all: bool,
}

/// The flights in the air, in the order they were sent; each goes once the card has run it ([`prune`]).
/// Touched under the submission lock.
static AIR: Mutex<Vec<Aired>> = Mutex::new(Vec::new());

fn air() -> std::sync::MutexGuard<'static, Vec<Aired>> {
    AIR.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a submission about to go to the card does, to be weighed against the flights in the air.
pub(crate) struct Does<'a> {
    pub(crate) side: Side,
    /// Title memory its shaders may write, in pieces.
    pub(crate) writes: &'a [(usize, usize)],
    pub(crate) textures: &'a [usize],
    pub(crate) moved: &'a [usize],
    /// Title memory its steps on the card read (in pieces): what flights in the air may still write.
    pub(crate) reads: &'a [(usize, usize)],
    /// It waits for every flight in the air on the other queue: a list of ours alone, the present's copy.
    pub(crate) all: bool,
}

/// The flights in the air on the other queue that a submission doing `does` waits for on the card: the
/// highest fence value of them, if any (the queue's flights reach their values in order). `done`: the
/// values the two queues' fences have reached (direct, compute).
pub(crate) fn waits_for(does: &Does, done: [u64; 2]) -> Option<u64> {
    let mut air = air();
    air.retain(|a| a.value > done[a.side.at()]);
    let mut most: Option<u64> = None;
    // (Why, for the frame-rate line: the reasons of the flight waited for last, the newest.)
    let mut why = 0;
    for a in air.iter().filter(|a| a.side == does.side.other()) {
        let reasons = u32::from(does.all)
            | u32::from(a.all) << 1
            | u32::from(meet(&a.writes, does.writes) || meet(&a.writes, does.reads)) << 2
            | u32::from(share(&a.moved, does.textures) || share(&a.textures, does.moved)) << 3;
        if reasons != 0 && most.is_none_or(|m| a.value > m) {
            most = Some(a.value);
            why = reasons;
        }
    }
    for (bit, at) in [(1, 6), (2, 7), (4, 8), (8, 9)] {
        if why & bit != 0 {
            count(at);
        }
    }
    // How far behind the newest flight of the other queue in the air the one waited for is.
    let newest = air.iter().filter(|a| a.side == does.side.other()).map(|a| a.value).max();
    if let (Some(m), Some(n)) = (most, newest) {
        count(if m == n { 10 } else { 11 });
    }
    most
}

/// The flights in the air, on either queue, that a send up of `sent` (title memory, in pieces) waits for on
/// the card: those whose shaders may write it. The highest value on each queue (direct, compute).
pub(crate) fn sends_wait_for(sent: &[(usize, usize)], done: [u64; 2]) -> [Option<u64>; 2] {
    let mut air = air();
    air.retain(|a| a.value > done[a.side.at()]);
    let mut most = [None, None];
    for a in air.iter().filter(|a| meet(&a.writes, sent)) {
        let at = &mut most[a.side.at()];
        *at = Some(at.map_or(a.value, |v: u64| v.max(a.value)));
    }
    most
}

/// A flight goes to the card: later ones weigh against it until the card has run it.
pub(crate) fn sent(aired: Aired) {
    let mut air = air();
    STATS[13].fetch_add(air.len() as u64, Relaxed);
    air.push(aired);
}

/// The waits of the title's queues met by a flight's bottom-of-pipe write, by queue, for the queue's next
/// submission ([`wait_behind`]).
static PENDING: Mutex<Vec<(usize, Side, u64)>> = Mutex::new(Vec::new());

/// A wait of title queue `queue` for a memory value is met by the write of a flight in the air
/// (`crate::host::writer_of`): the queue's next submission waits on the card for that flight.
pub(crate) fn wait_behind(queue: usize, side: Side, value: u64) {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).push((queue, side, value));
}

/// What title queue `queue`'s next submission waits for on the card for its met waits ([`wait_behind`]):
/// the highest value on each queue (direct, compute).
pub(crate) fn take_behind(queue: usize) -> [Option<u64>; 2] {
    let mut most = [None, None];
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).retain(|&(q, side, value)| {
        if q != queue {
            return true;
        }
        let at = &mut most[side.at()];
        *at = Some(at.map_or(value, |v: u64| v.max(value)));
        false
    });
    most
}

/// Since the last frame-rate line: flights sent to the compute queue beside the direct one, those of them
/// that waited on the card for the direct queue, direct flights that waited for the compute queue, sends up
/// that waited for a flight, flights behind a wait of their title queue met by a flight on the other queue,
/// and flights behind all of the other queue's for their steps on the card or as a list of ours alone.
/// Then (diagnostics of what makes flights wait): the newest flight waited for, because the submission waits
/// for all of them, because that flight is one all wait for, for a piece both may write, for a texture one
/// of them moves; the flight waited for was the newest of the other queue's in the air, or an older one;
/// microseconds spent weighing; flights in the air weighed against.
pub(crate) static STATS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];

pub(crate) fn count(at: usize) {
    STATS[at].fetch_add(1, Relaxed);
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    if !beside() {
        return;
    }
    let [beside_n, tied, behind, sends, met, all] = [0, 1, 2, 3, 4, 5].map(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    let [w_all, w_theirs, w_pieces, w_textures, newest, older, us, weighed] =
        [6, 7, 8, 9, 10, 11, 12, 13].map(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "compute queue beside the direct one, why flights wait per frame: the newest waited for as the submission waits \
         for all {w_all:.1}, as one all wait for {w_theirs:.1}, for a piece {w_pieces:.1}, for a texture {w_textures:.1}; \
         it was the newest of the other queue's in the air {newest:.1}, an older one {older:.1}; weighing took {:.2} ms \
         ({weighed:.0} flights in the air weighed)",
        us / 1000.0
    );
    tracing::info!(
        "compute queue beside the direct one per frame (LEONIDA_COMPUTE_QUEUE=2): {beside_n:.1} flights on it, {tied:.1} \
         of them waited on the card for a direct flight, {behind:.1} direct flights waited for it; {sends:.1} sends up \
         waited for a flight; {met:.1} flights waited for the other queue's write a wait of theirs was met by, {all:.1} \
         for all of its flights (steps on the card, lists of ours alone)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_weighed_by_whole_pieces() {
        let a = in_pieces([(0x1_0010, 0x1_0020), (0x3_0000, 0x3_0001)]);
        assert_eq!(a, vec![(0x1_0000, 0x2_0000), (0x3_0000, 0x4_0000)]);
        // Another byte of the same piece meets; the next piece does not.
        assert!(meet(&a, &in_pieces([(0x1_ff00, 0x1_ff10)])));
        assert!(!meet(&a, &in_pieces([(0x2_0000, 0x2_0010)])));
        // Touching pieces are joined.
        assert_eq!(in_pieces([(0x0, 0x10), (0x1_0000, 0x1_0010)]), vec![(0x0, 0x2_0000)]);
        assert!(share(&[1, 5, 9], &[2, 9]));
        assert!(!share(&[1, 5], &[2, 6]));
    }

    #[test]
    fn a_flight_waits_only_for_what_it_needs_on_the_other_queue() {
        air().clear();
        sent(Aired { side: Side::Direct, value: 10, writes: in_pieces([(0x10_0000, 0x10_0100)]), textures: vec![7], moved: vec![], all: false });
        sent(Aired { side: Side::Direct, value: 11, writes: vec![], textures: vec![8], moved: vec![8], all: false });
        sent(Aired { side: Side::Compute, value: 3, writes: in_pieces([(0x20_0000, 0x20_0100)]), textures: vec![], moved: vec![], all: false });
        let nothing: [(usize, usize); 0] = [];
        let quiet = Does { side: Side::Compute, writes: &nothing, textures: &[7], moved: &[], reads: &nothing, all: false };
        // Reads texture 7 as flight 10 leaves it: no wait.
        assert_eq!(waits_for(&quiet, [0, 0]), None);
        // Writes a piece flight 10 may write.
        let writing = in_pieces([(0x10_0080, 0x10_0090)]);
        let writes = Does { writes: &writing, ..quiet };
        assert_eq!(waits_for(&writes, [0, 0]), Some(10));
        // Names texture 8, which flight 11 moves; or moves texture 7, which flight 10 names.
        assert_eq!(waits_for(&Does { textures: &[8], ..quiet }, [0, 0]), Some(11));
        assert_eq!(waits_for(&Does { textures: &[7], moved: &[7], ..quiet }, [0, 0]), Some(10));
        // Steps on the card that read what flight 10 may write.
        assert_eq!(waits_for(&Does { reads: &writing, ..quiet }, [0, 0]), Some(10));
        // Everything on the other queue; and once the card ran flight 11, nothing of it.
        assert_eq!(waits_for(&Does { all: true, ..quiet }, [0, 0]), Some(11));
        assert_eq!(waits_for(&Does { all: true, ..quiet }, [11, 0]), None);
        // A direct flight weighs the compute flight; a send up, every flight that may write what it sends.
        let near = in_pieces([(0x20_0040, 0x20_0050)]);
        assert_eq!(waits_for(&Does { side: Side::Direct, writes: &near, ..quiet }, [0, 0]), Some(3));
        air().clear();
        sent(Aired { side: Side::Direct, value: 20, writes: in_pieces([(0x10_0000, 0x10_0100)]), textures: vec![], moved: vec![], all: false });
        sent(Aired { side: Side::Compute, value: 4, writes: in_pieces([(0x10_0000, 0x10_0100)]), textures: vec![], moved: vec![], all: false });
        // A list of ours alone, which every later flight on the other queue waits for.
        sent(Aired { side: Side::Direct, value: 21, writes: vec![], textures: vec![], moved: vec![], all: true });
        let nothing: [(usize, usize); 0] = [];
        assert_eq!(
            waits_for(&Does { side: Side::Compute, writes: &nothing, textures: &[], moved: &[], reads: &nothing, all: false }, [0, 0]),
            Some(21)
        );
        assert_eq!(sends_wait_for(&in_pieces([(0x10_0000, 0x10_0001)]), [0, 0]), [Some(20), Some(4)]);
        assert_eq!(sends_wait_for(&in_pieces([(0x30_0000, 0x30_0001)]), [0, 0]), [None, None]);
        air().clear();
    }

    #[test]
    fn met_waits_go_with_their_queues_next_submission() {
        wait_behind(1, Side::Direct, 5);
        wait_behind(2, Side::Compute, 7);
        wait_behind(1, Side::Direct, 9);
        assert_eq!(take_behind(1), [Some(9), None]);
        assert_eq!(take_behind(1), [None, None]);
        assert_eq!(take_behind(2), [None, Some(7)]);
    }
}
