//! A player: a playhead on a timeline, moved by a device clock.
//!
//! **The clock.** A player measures how far it has travelled from the
//! device time it last started or changed speed at, as
//! `round((now − anchor) × |speed|)` whole nanoseconds, computed exactly in
//! integers. Nothing is summed step by step, so a player stepped at 60 Hz and
//! one stepped at 1 kHz stand at the same place at the same device time,
//! however long they run.
//!
//! **The bounds.** A player plays within its window (by default its whole
//! length). One that starts outside the window, or whose window is changed
//! to one it is outside, plays over its whole length, `[0, length]`, until
//! it enters the window; from then on the window holds it. Reaching a bound,
//! the loop mode decides:
//!
//! | Mode | At a bound |
//! |---|---|
//! | [`LoopMode::Once`] | stops on it: the player has ended |
//! | [`LoopMode::Loop`] | wraps to the other bound |
//! | [`LoopMode::Bounce`] | turns back the first time, then stops at the other bound |
//! | [`LoopMode::PingPong`] | turns back every time |
//!
//! These are Semio Studio's transport rules. Where Studio drops the part of a
//! frame's travel that passes a bound, a player carries it on past the wrap
//! or the turn, so its position at a device time does not depend on how the
//! device steps.
//!
//! **Direction.** The speed is signed: a negative speed plays backwards. A
//! turn at a bound reverses the heading without changing the speed; a new
//! speed of the other sign, `play` and `seek` start the rules afresh — no
//! turn taken, the window not yet entered, not ended. `set_reversed` gives a
//! player the heading another has after a turn, so a player started late
//! plays alongside it — to within a nanosecond at a speed that rounds, as
//! each player's travel is rounded from its own start.
//!
//! **Coming to rest.** `pause` holds the playhead at once. `ease_to_rest`
//! slows it evenly to a stop along its path, by the same rules at the
//! bounds: over a duration `D` from the speed `v`, it stands
//! `v × t(2D − t) / 2D` past where it was at `t`, short of it by no more than
//! a nanosecond's travel, and holds from `D` on, paused, half of `v × D` on.
//! Its own travel wraps and turns at the bounds as it does while it plays.

use crate::time::Nanos;

/// The fastest a player plays, either way: 2^20 times device time. The
/// engine refuses a faster speed; at or below it a player's travel is exact
/// for any elapsed time.
pub const MAX_SPEED: f64 = 1_048_576.0;

/// What a player does at the bounds of its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoopMode {
    Once,
    Loop,
    Bounce,
    PingPong,
}

impl LoopMode {
    /// The names the animation module's `set_loop` takes.
    pub fn name(self) -> &'static str {
        match self {
            LoopMode::Once => "once",
            LoopMode::Loop => "loop",
            LoopMode::Bounce => "bounce",
            LoopMode::PingPong => "ping_pong",
        }
    }

    pub fn named(name: &str) -> Option<LoopMode> {
        [
            LoopMode::Once,
            LoopMode::Loop,
            LoopMode::Bounce,
            LoopMode::PingPong,
        ]
        .into_iter()
        .find(|m| m.name() == name)
    }
}

/// Whether a player's playhead advances.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    Playing,
    Paused,
    Stopped,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Playing => "playing",
            State::Paused => "paused",
            State::Stopped => "stopped",
        }
    }
}

/// Where a playing player's travel is measured from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Clock {
    /// Not playing.
    Idle,
    /// Playing, and travelling from the device time `from`: `travelled`
    /// nanoseconds of timeline so far.
    From { from: Nanos, travelled: i128 },
    /// Playing from the device time `at`, which is still to come.
    Waiting { at: Nanos },
}

/// An eased stop under way: the playhead slows evenly from `speed` to rest
/// over the `duration` that follows the start of its clock.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Braking {
    duration: Nanos,
    /// The speed it began at, without its sign, apart from the player's: a
    /// speed set meanwhile is the next play's.
    speed: f64,
}

impl Braking {
    /// How much of the duration is left, from 1 to 0, `elapsed` after it
    /// began.
    fn left(&self, elapsed: i128) -> f64 {
        let duration = i128::from(self.duration);
        (duration - elapsed.clamp(0, duration)) as f64 / duration as f64
    }

    /// The time at full speed that travels as far as `elapsed` of braking.
    fn at_speed(&self, elapsed: i128) -> i128 {
        let duration = i128::from(self.duration);
        let elapsed = elapsed.clamp(0, duration);
        elapsed * (2 * duration - elapsed) / (2 * duration)
    }
}

/// A playhead and its transport.
#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    position: Nanos,
    state: State,
    speed: f64,
    mode: LoopMode,
    window: (Nanos, Option<Nanos>),
    /// Heading against the speed's sign, after a turn at a bound.
    reversed: bool,
    /// Turned at a bound since the rules last started afresh.
    turned: bool,
    /// Inside its window since the rules last started afresh.
    entered: bool,
    /// Stopped at a bound by the loop mode.
    ended: bool,
    clock: Clock,
    /// Slowing to rest, while its clock runs.
    braking: Option<Braking>,
    /// The device time the player was last moved to.
    now: Option<Nanos>,
}

impl Default for Player {
    fn default() -> Self {
        Player::new()
    }
}

impl Player {
    /// A player at 0, paused, at speed 1, playing once over its whole
    /// length.
    pub fn new() -> Player {
        Player {
            position: 0,
            state: State::Paused,
            speed: 1.0,
            mode: LoopMode::Once,
            window: (0, None),
            reversed: false,
            turned: false,
            entered: false,
            ended: false,
            clock: Clock::Idle,
            braking: None,
            now: None,
        }
    }

    pub fn position(&self) -> Nanos {
        self.position
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// The speed as it was set: the multiplier of device time, negative
    /// backwards.
    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// The speed the playhead moves at now, signed: the set speed, reversed
    /// after a turn at a bound, less what an eased stop has taken off; 0
    /// while it does not move.
    pub fn velocity(&self) -> f64 {
        if !self.is_moving() {
            return 0.0;
        }
        let speed = match (self.braking, self.clock, self.now) {
            (Some(braking), Clock::From { from, .. }, Some(now)) => {
                let left = braking.left(i128::from(now) - i128::from(from));
                (braking.speed * left).copysign(self.speed)
            }
            _ => self.speed,
        };
        if self.reversed {
            -speed
        } else {
            speed
        }
    }

    pub fn mode(&self) -> LoopMode {
        self.mode
    }

    /// The window as set: its start, and its end, `None` to end at the
    /// player's length.
    pub fn window(&self) -> (Nanos, Option<Nanos>) {
        self.window
    }

    /// Whether the loop mode stopped the player at a bound. It holds there
    /// until it is played, sought, or given a speed of the other sign.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Whether the player heads against its speed's sign: it turned back at
    /// a bound.
    pub fn reversed(&self) -> bool {
        self.reversed
    }

    /// Whether the player is waiting for the device time it was told to
    /// start at.
    pub fn waiting(&self) -> bool {
        matches!(self.clock, Clock::Waiting { .. })
    }

    /// Whether the playhead advances with the clock: playing, started, and
    /// not ended.
    pub fn is_moving(&self) -> bool {
        self.state == State::Playing && !self.ended && !self.waiting()
    }

    /// Starts playing from where the player is, at device time `at`.
    pub fn play(&mut self, at: Nanos, length: Nanos) {
        self.advance(at, length);
        self.state = State::Playing;
        self.afresh();
        self.braking = None;
        self.clock = Clock::From {
            from: at,
            travelled: 0,
        };
    }

    /// Starts playing at device time `start`: until then the player holds,
    /// and from then on it stands where it would had it started at that
    /// instant, however its steps fall around it. `at` is when the command
    /// is given.
    pub fn play_at(&mut self, at: Nanos, start: Nanos, length: Nanos) {
        self.advance(at, length);
        self.state = State::Playing;
        self.afresh();
        self.braking = None;
        self.clock = Clock::Waiting { at: start };
    }

    /// Holds the playhead where it is at device time `at`.
    pub fn pause(&mut self, at: Nanos, length: Nanos) {
        self.advance(at, length);
        self.hold();
    }

    /// Slows the playhead evenly to rest over `duration` nanoseconds of
    /// device time from `at`, along its path and under its loop mode, then
    /// holds it, paused. It counts as playing until it rests. Meanwhile
    /// `play` starts it again, and `play_at` holds it until its instant;
    /// `pause`, `stop`, `seek`, a speed of 0 or of the other sign and a change
    /// of heading end the stop at once, and hold it; another speed is kept for
    /// the next play. A loop mode that stops it at a bound rests it there, and
    /// so do bounds of no width once it reaches them.
    ///
    /// A player that does not move, one within bounds of no width included,
    /// and a `duration` of 0 or less, are paused at once; so is one that has
    /// not started, where it waits, although the instant it was given may be
    /// past; and so is a player whose
    /// clock is set back, before the stop or during it: slowing resumes only
    /// once the clock has caught up, which would move it long after it was
    /// told to stop. One already coming to rest slows from the speed it is
    /// left with, when that rests it sooner; otherwise nothing changes, so
    /// asking again never prolongs a stop.
    pub fn ease_to_rest(&mut self, at: Nanos, duration: Nanos, length: Nanos) {
        let waits = matches!(self.clock, Clock::Waiting { .. });
        if waits && self.now.is_some_and(|last| at <= last) {
            // Advancing would start it, from its instant on.
            self.hold();
            return;
        }
        self.advance(at, length);
        let speed = self.velocity().abs();
        let set_back = self.now.is_some_and(|last| at < last);
        if speed == 0.0 || self.confined(length) || duration <= 0 || set_back {
            self.hold();
            return;
        }
        if let (Some(braking), Clock::From { from, .. }) = (self.braking, self.clock) {
            let end = i128::from(from) + i128::from(braking.duration);
            if i128::from(at) + i128::from(duration) >= end {
                return;
            }
        }
        self.restart_clock(at);
        self.braking = Some(Braking { duration, speed });
    }

    /// Holds the playhead at its window's start.
    pub fn stop(&mut self, at: Nanos, length: Nanos) {
        self.advance(at, length);
        self.hold();
        self.state = State::Stopped;
        self.position = self.bounds_of_window(length).0;
        self.afresh();
    }

    /// Moves the playhead to `position` at device time `at`; a playing
    /// player plays on from there, and one coming to rest holds there.
    pub fn seek(&mut self, at: Nanos, position: Nanos, length: Nanos) {
        self.advance(at, length);
        if self.braking.is_some() {
            self.hold();
        }
        self.position = position;
        self.afresh();
        self.restart_clock(at);
    }

    /// Sets the speed from device time `at`. A speed of the other sign is a
    /// new direction: the rules start afresh. While the player comes to
    /// rest, see [`Player::ease_to_rest`].
    pub fn set_speed(&mut self, at: Nanos, speed: f64, length: Nanos) {
        self.advance(at, length);
        let turns = (speed < 0.0) != (self.speed < 0.0);
        if self.braking.is_some() && (turns || speed == 0.0) {
            self.hold();
        }
        if turns {
            self.afresh();
        }
        self.speed = speed;
        if self.braking.is_none() {
            self.restart_clock(at);
        }
    }

    pub fn set_mode(&mut self, mode: LoopMode) {
        self.mode = mode;
    }

    /// Sets the window: from `start` to `end`, or to the player's length.
    /// The playhead stays where it is; outside the new window, it plays over
    /// the whole length until it enters it, as from a start outside.
    pub fn set_window(&mut self, at: Nanos, start: Nanos, end: Option<Nanos>, length: Nanos) {
        self.advance(at, length);
        self.window = (start, end);
        self.entered = false;
    }

    /// Heads the player against its speed's sign, as after a turn at a
    /// bound, or with it: the heading of another player that turned, for one
    /// that is to play alongside it. Reversed, it counts as having turned, so
    /// a bounce stops at the next bound.
    pub fn set_reversed(&mut self, at: Nanos, reversed: bool, length: Nanos) {
        self.advance(at, length);
        if self.braking.is_some() && reversed != self.reversed {
            self.hold();
        }
        self.reversed = reversed;
        self.turned = self.turned || reversed;
    }

    /// The window as it bounds a player of `length`, its ends in order.
    pub fn bounds_of_window(&self, length: Nanos) -> (Nanos, Nanos) {
        let (start, end) = (self.window.0, self.window.1.unwrap_or(length));
        (start.min(end), start.max(end))
    }

    /// Whether bounds of no width hold the playhead: it stands still whatever
    /// its speed.
    fn confined(&self, length: Nanos) -> bool {
        let (lo, hi) = self.bounds_of_window(length);
        lo == hi && self.position == lo
    }

    /// Moves the playhead with the clock to device time `now`, under the
    /// bounds of a player `length` long. A time before the last one the
    /// player was moved to moves nothing, and ends an eased stop.
    pub fn advance(&mut self, now: Nanos, length: Nanos) {
        if self.now.is_some_and(|last| now < last) {
            if self.braking.is_some() {
                self.hold();
            }
            return;
        }
        self.now = Some(now);
        if self.state != State::Playing {
            return;
        }
        if let Clock::Waiting { at } = self.clock {
            if now < at {
                return;
            }
            self.clock = Clock::From {
                from: at,
                travelled: 0,
            };
        }
        let Clock::From { from, travelled } = self.clock else {
            return;
        };
        let elapsed = i128::from(now) - i128::from(from);
        let total = match self.braking {
            Some(braking) => travel(braking.at_speed(elapsed), braking.speed),
            None => travel(elapsed, self.speed),
        };
        self.clock = Clock::From {
            from,
            travelled: total,
        };
        self.travel(total - travelled, length);
        let confined = self.confined(length);
        let rests =
            |braking: Braking| self.ended || confined || elapsed >= i128::from(braking.duration);
        if self.braking.is_some_and(rests) {
            self.hold();
        }
    }

    /// Pauses the playhead where it is.
    fn hold(&mut self) {
        self.state = State::Paused;
        self.clock = Clock::Idle;
        self.braking = None;
    }

    /// The rules start afresh: no turn taken, the window not entered, not
    /// ended, heading with the speed.
    fn afresh(&mut self) {
        self.reversed = false;
        self.turned = false;
        self.entered = false;
        self.ended = false;
    }

    fn restart_clock(&mut self, at: Nanos) {
        if let Clock::From { .. } = self.clock {
            self.clock = Clock::From {
                from: at,
                travelled: 0,
            };
        }
    }

    fn heading(&self) -> i64 {
        let forward = self.speed >= 0.0;
        if forward != self.reversed {
            1
        } else {
            -1
        }
    }

    /// Moves the playhead `distance` nanoseconds of timeline along its
    /// heading, applying the loop mode at every bound it reaches. The
    /// arithmetic is in `i128`, so no position, bound or distance a player
    /// can hold overflows it.
    fn travel(&mut self, mut distance: i128, length: Nanos) {
        let length = i128::from(length.max(0));
        let mut position = i128::from(self.position);
        while distance > 0 && !self.ended {
            let window = self.bounds_of_window(length as Nanos);
            let window = (i128::from(window.0), i128::from(window.1));
            if !self.entered && window.0 <= position && position <= window.1 {
                self.entered = true;
            }
            let (lo, hi) = if self.entered {
                window
            } else {
                (window.0.min(0), window.1.max(length))
            };
            let heading = i128::from(self.heading());
            if position < lo || position > hi {
                let toward = (position < lo) == (heading > 0);
                if toward {
                    let gap = if position < lo {
                        lo - position
                    } else {
                        position - hi
                    };
                    let step = distance.min(gap);
                    position += heading * step;
                    distance -= step;
                } else {
                    // Heading away from the bounds: the bound it left is
                    // where the rules take it from.
                    position = if heading > 0 { hi } else { lo };
                    distance = self.at_bound(heading, lo, hi, distance, &mut position);
                }
                continue;
            }
            if !self.entered {
                // The window ahead is entered on the way, at its near end.
                let gap = if heading > 0 && position < window.0 {
                    Some(window.0 - position)
                } else if heading < 0 && position > window.1 {
                    Some(position - window.1)
                } else {
                    None
                };
                if let Some(gap) = gap.filter(|gap| distance >= *gap) {
                    position += heading * gap;
                    distance -= gap;
                    self.entered = true;
                    continue;
                }
            }
            let room = if heading > 0 {
                hi - position
            } else {
                position - lo
            };
            if distance <= room {
                position += heading * distance;
                distance = 0;
                if position == if heading > 0 { hi } else { lo } && self.stops_at_bound() {
                    self.ended = true;
                }
            } else {
                position += heading * room;
                distance = self.at_bound(heading, lo, hi, distance - room, &mut position);
            }
        }
        self.position = position as Nanos;
    }

    /// Whether the loop mode stops the player at the next bound it reaches.
    fn stops_at_bound(&self) -> bool {
        match self.mode {
            LoopMode::Once => true,
            LoopMode::Bounce => self.turned,
            LoopMode::Loop | LoopMode::PingPong => false,
        }
    }

    /// The loop mode's rule at the bound `position` reached heading
    /// `heading`, with `remaining` nanoseconds still to travel; returns what
    /// is left to travel.
    fn at_bound(
        &mut self,
        heading: i128,
        lo: i128,
        hi: i128,
        remaining: i128,
        position: &mut i128,
    ) -> i128 {
        let span = hi - lo;
        if self.stops_at_bound() {
            self.ended = true;
            return 0;
        }
        if span == 0 {
            // A window of no length holds the playhead.
            return 0;
        }
        // Whole periods travel to where they started, so only the part of
        // the travel past them is left; a travel landing on a bound stays on
        // it. Before the window is entered they would not: the playhead
        // enters it on the way, within one period.
        let periods = |period: i128| {
            if self.entered {
                (remaining - 1) % period + 1
            } else {
                remaining
            }
        };
        match self.mode {
            LoopMode::Loop => {
                *position = if heading > 0 { lo } else { hi };
                periods(span)
            }
            LoopMode::Bounce | LoopMode::PingPong => {
                let left = if self.mode == LoopMode::PingPong {
                    periods(2 * span)
                } else {
                    remaining
                };
                self.reversed = !self.reversed;
                self.turned = true;
                left
            }
            LoopMode::Once => unreachable!("stops at its bound"),
        }
    }
}

/// How far a player travels in `elapsed` nanoseconds of device time at
/// `speed`: whole nanoseconds of timeline, the exact product rounded once
/// (half away from zero). It is computed in integers, so it neither loses a
/// nanosecond nor saturates however long the player runs, at any speed up
/// to [`MAX_SPEED`] (and up to 2^10 times faster still).
fn travel(elapsed: i128, speed: f64) -> i128 {
    if elapsed <= 0 || speed == 0.0 || !speed.is_finite() {
        return 0;
    }
    // |speed| = mantissa × 2^exponent, the mantissa an integer below 2^53.
    let bits = speed.abs().to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (mantissa, exponent) = if biased == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), biased - 1075)
    };
    // Below 2^64 × 2^53.
    let product = elapsed * i128::from(mantissa);
    if exponent >= 0 {
        // A speed of 2^52 or more, far past what the engine accepts.
        return if exponent <= 9 {
            product << exponent
        } else {
            i128::MAX / 4
        };
    }
    let shift = -exponent;
    if shift > 118 {
        // The product is below 2^117: less than half a nanosecond.
        return 0;
    }
    (product + (1 << (shift - 1))) >> shift
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Nanos = 1_000_000;

    /// A player playing over `[0, 5 s]` at speed 1 from device time 0.
    fn playing(mode: LoopMode) -> Player {
        let mut p = Player::new();
        p.set_mode(mode);
        p.play(0, 5_000 * MS);
        p
    }

    fn at(p: &mut Player, ms: i64) -> Nanos {
        p.advance(ms * MS, 5_000 * MS);
        p.position() / MS
    }

    #[test]
    fn a_once_player_stops_at_the_end_on_the_step_that_reaches_it() {
        let mut p = playing(LoopMode::Once);
        assert_eq!(at(&mut p, 4_990), 4_990);
        assert!(!p.ended());
        assert_eq!(at(&mut p, 5_000), 5_000);
        assert!(p.ended());
        assert_eq!(at(&mut p, 9_000), 5_000);
        assert!(!p.is_moving());
    }

    #[test]
    fn a_loop_wraps_carrying_its_overshoot() {
        let mut p = playing(LoopMode::Loop);
        assert_eq!(at(&mut p, 5_000), 5_000);
        assert_eq!(at(&mut p, 5_016), 16);
        assert_eq!(at(&mut p, 23_000), 3_000);
    }

    #[test]
    fn a_bounce_turns_once_and_stops_at_the_start() {
        let mut p = playing(LoopMode::Bounce);
        assert_eq!(at(&mut p, 6_000), 4_000);
        assert!(p.reversed());
        assert_eq!(at(&mut p, 9_000), 1_000);
        assert_eq!(at(&mut p, 11_000), 0);
        assert!(p.ended());
    }

    #[test]
    fn a_ping_pong_turns_at_every_bound() {
        let mut p = playing(LoopMode::PingPong);
        assert_eq!(at(&mut p, 12_000), 2_000);
        assert!(!p.reversed());
        assert_eq!(at(&mut p, 17_000), 3_000);
        assert!(p.reversed());
    }

    #[test]
    fn a_player_outside_its_window_plays_the_whole_length_until_it_enters() {
        let mut p = Player::new();
        p.set_mode(LoopMode::Loop);
        p.set_window(0, 1_000 * MS, Some(2_000 * MS), 5_000 * MS);
        p.seek(0, 4_000 * MS, 5_000 * MS);
        p.play(0, 5_000 * MS);
        // Wraps over [0, 5 s] first, enters the window at 1 s, then loops in it.
        assert_eq!(at(&mut p, 1_500), 500);
        assert_eq!(at(&mut p, 2_500), 1_500);
        assert_eq!(at(&mut p, 3_600), 1_600);
    }

    #[test]
    fn a_speed_scales_the_travel_and_its_sign_plays_backwards() {
        let mut p = playing(LoopMode::Once);
        p.set_speed(1_000 * MS, 0.5, 5_000 * MS);
        assert_eq!(at(&mut p, 3_000), 2_000);
        p.set_speed(3_000 * MS, -2.0, 5_000 * MS);
        assert_eq!(at(&mut p, 3_500), 1_000);
        assert_eq!(at(&mut p, 4_500), 0);
        assert!(p.ended());
    }

    /// Eased to rest over 400 ms from speed 1, a player goes 200 ms further:
    /// 87.5 after 100 ms, 150 after 200, 187.5 after 300.
    #[test]
    fn eased_stop_holds() {
        for (speed, start, sign) in [(1.0, 0, 1), (-1.0, 5_000, -1)] {
            let length = 5_000 * MS;
            let mut p = Player::new();
            p.set_speed(0, speed, length);
            p.seek(0, start * MS, length);
            p.play(0, length);
            p.ease_to_rest(1_000 * MS, 400 * MS, length);
            let from = (start + sign * 1_000) * MS;
            assert_eq!((p.position(), p.velocity()), (from, speed));
            let (mut last, mut fastest) = (0, 1.0);
            for ms in 1_000..1_400 {
                p.advance(ms * MS, length);
                let gone = sign * (p.position() - from);
                let velocity = p.velocity() * speed;
                assert!(gone >= last && velocity <= fastest && velocity > 0.0);
                assert_eq!(p.state(), State::Playing);
                (last, fastest) = (gone, velocity);
                match ms {
                    1_100 => assert_eq!((gone, velocity), (87_500_000, 0.75)),
                    1_200 => assert_eq!((gone, velocity), (150 * MS, 0.5)),
                    1_300 => assert_eq!((gone, velocity), (187_500_000, 0.25)),
                    _ => {}
                }
            }
            let rest = from + sign * 200 * MS;
            for ms in [1_400, 1_401, 9_000] {
                p.advance(ms * MS, length);
                assert_eq!((p.position(), p.state()), (rest, State::Paused));
                assert_eq!((p.velocity(), p.speed()), (0.0, speed));
            }
            // It plays on at its speed.
            p.play(9_000 * MS, length);
            p.advance(9_100 * MS, length);
            assert_eq!(p.position(), rest + sign * 100 * MS);
        }
    }

    #[test]
    fn an_eased_stop_does_not_depend_on_the_steps_and_follows_the_bounds() {
        let length = 5_000 * MS;
        for (mode, rest, reversed) in [
            (LoopMode::Loop, 100, false),
            (LoopMode::PingPong, 4_900, true),
            (LoopMode::Once, 5_000, false),
        ] {
            let ease = |steps: i64| {
                let mut p = playing(mode);
                p.ease_to_rest(4_900 * MS, 400 * MS, length);
                for step in 1..=steps {
                    p.advance(4_900 * MS + 700 * MS * step / steps, length);
                }
                p
            };
            let p = ease(1);
            assert_eq!((p.position(), p.reversed()), (rest * MS, reversed));
            assert_eq!(p.state(), State::Paused);
            assert_eq!(p.ended(), mode == LoopMode::Once);
            assert_eq!(p, ease(701), "{mode:?}");
        }
    }

    #[test]
    fn a_player_that_does_not_move_or_is_given_no_time_pauses_at_once() {
        let length = 5_000 * MS;
        let mut now = playing(LoopMode::Once);
        now.ease_to_rest(1_000 * MS, 0, length);
        let mut waiting = Player::new();
        waiting.play_at(0, 2_000 * MS, length);
        waiting.ease_to_rest(1_000 * MS, 400 * MS, length);
        let mut late = Player::new();
        late.play_at(1_000 * MS, 200 * MS, length);
        late.ease_to_rest(1_000 * MS, 400 * MS, length);
        let mut still = playing(LoopMode::Once);
        still.set_speed(0, 0.0, length);
        still.ease_to_rest(1_000 * MS, 400 * MS, length);
        let mut empty = playing(LoopMode::Loop);
        empty.ease_to_rest(1_000 * MS, 400 * MS, 0);
        for (mut p, at) in [
            (now, 1_000),
            (waiting, 0),
            (late, 0),
            (still, 0),
            (empty, 0),
        ] {
            assert_eq!((p.state(), p.waiting()), (State::Paused, false));
            p.advance(9_000 * MS, length);
            assert_eq!(p.position(), at * MS);
        }
    }

    #[test]
    fn a_second_eased_stop_only_brings_the_rest_forward() {
        let length = 5_000 * MS;
        let mut p = playing(LoopMode::Once);
        p.ease_to_rest(1_000 * MS, 400 * MS, length);
        let first = p.clone();
        p.ease_to_rest(1_000 * MS, 400 * MS, length);
        assert_eq!(p, first);
        // Half its speed is left at 1.2 s: 50 ms further over 200 ms, and
        // 25 over 100.
        p.ease_to_rest(1_200 * MS, 500 * MS, length);
        let mut longer = p.clone();
        longer.advance(1_400 * MS, length);
        let rest = (longer.position(), longer.state());
        assert_eq!(rest, (1_200 * MS, State::Paused));
        p.ease_to_rest(1_200 * MS, 100 * MS, length);
        assert_eq!(p.velocity(), 0.5);
        p.advance(1_300 * MS, length);
        assert_eq!((p.position(), p.state()), (1_175 * MS, State::Paused));
    }

    #[test]
    fn a_clock_set_back_before_or_during_an_eased_stop_holds_the_player() {
        let length = 60_000 * MS;
        let mut before = Player::new();
        before.play(0, length);
        before.advance(10_000 * MS, length);
        let mut during = before.clone();
        before.advance(5_000 * MS, length);
        before.ease_to_rest(5_000 * MS, 400 * MS, length);
        during.ease_to_rest(10_000 * MS, 400 * MS, length);
        during.advance(5_000 * MS, length);
        for mut p in [before, during] {
            assert_eq!(p.state(), State::Paused);
            p.advance(20_000 * MS, length);
            assert_eq!(p.position(), 10_000 * MS);
        }
    }

    #[test]
    fn a_player_stopped_by_its_loop_mode_while_slowing_rests_there() {
        let mut p = playing(LoopMode::Once);
        p.ease_to_rest(4_900 * MS, 400 * MS, 5_000 * MS);
        p.advance(5_100 * MS, 5_000 * MS);
        assert_eq!((p.position(), p.state()), (5_000 * MS, State::Paused));
        assert!(p.ended());
    }

    #[test]
    fn a_player_coming_to_rest_rests_in_a_window_of_no_width_it_reaches() {
        let length = 5_000 * MS;
        let mut p = playing(LoopMode::Loop);
        p.set_window(0, 100 * MS, Some(100 * MS), length);
        p.ease_to_rest(0, 400 * MS, length);
        p.advance(100 * MS, length);
        assert_eq!(p.state(), State::Playing);
        p.advance(200 * MS, length);
        assert_eq!((p.position(), p.state()), (100 * MS, State::Paused));
    }

    #[test]
    fn commands_during_an_eased_stop_hold_or_play_and_none_resumes_it() {
        const AT: Nanos = 1_200 * MS;
        const LEN: Nanos = 5_000 * MS;
        let length = 5_000 * MS;
        let after = |command: fn(&mut Player)| {
            let mut p = playing(LoopMode::Once);
            p.ease_to_rest(1_000 * MS, 400 * MS, length);
            p.advance(1_200 * MS, length);
            command(&mut p);
            let state = p.state();
            p.advance(3_200 * MS, length);
            (state, p.position() / MS)
        };
        let held = (State::Paused, 1_150);
        assert_eq!(after(|p| p.pause(AT, LEN)), held);
        assert_eq!(after(|p| p.set_speed(AT, 0.0, LEN)), held);
        assert_eq!(after(|p| p.set_speed(AT, -1.0, LEN)), held);
        assert_eq!(after(|p| p.set_reversed(AT, true, LEN)), held);
        assert_eq!(
            after(|p| p.seek(AT, 3_000 * MS, LEN)),
            (State::Paused, 3_000)
        );
        assert_eq!(after(|p| p.stop(AT, LEN)), (State::Stopped, 0));
        let stopped_then_sought = after(|p| {
            p.stop(AT, LEN);
            p.seek(AT, 3_000 * MS, LEN);
        });
        assert_eq!(stopped_then_sought, (State::Stopped, 3_000));
        // Held until its instant, then away for the second that is left.
        let waited = after(|p| p.play_at(AT, 2_200 * MS, LEN));
        assert_eq!(waited, (State::Playing, 2_150));
        assert_eq!(after(|p| p.play(AT, LEN)), (State::Playing, 3_150));
        // Another speed the same way changes no stop under way.
        assert_eq!(
            after(|p| p.set_speed(AT, 9.0, LEN)),
            (State::Playing, 1_200)
        );
        assert_eq!(
            after(|p| p.set_reversed(AT, false, LEN)),
            (State::Playing, 1_200)
        );
    }

    #[test]
    fn play_at_holds_until_its_instant_then_stands_where_it_would_have() {
        let mut p = Player::new();
        p.play_at(0, 1_000 * MS + 3, 5_000 * MS);
        p.advance(990 * MS, 5_000 * MS);
        assert_eq!(p.position(), 0);
        assert!(p.waiting());
        p.advance(1_010 * MS, 5_000 * MS);
        assert_eq!(p.position(), 10 * MS - 3);
    }

    #[test]
    fn a_window_changed_while_playing_is_entered_on_the_way() {
        let mut p = playing(LoopMode::Loop);
        assert_eq!(at(&mut p, 4_000), 4_000);
        p.set_window(4_000 * MS, 1_000 * MS, Some(2_000 * MS), 5_000 * MS);
        // Outside the new window: on over the whole length, then into it.
        assert_eq!(at(&mut p, 4_100), 4_100);
        assert_eq!(at(&mut p, 6_500), 1_500);
        assert_eq!(at(&mut p, 7_200), 1_200);
        // Inside the new window, the window holds it at once.
        p.set_window(7_200 * MS, 0, Some(3_000 * MS), 5_000 * MS);
        assert_eq!(at(&mut p, 9_000), 3_000);
        assert_eq!(at(&mut p, 9_500), 500);
    }

    #[test]
    fn whole_periods_before_the_window_is_entered_do_not_skip_it() {
        let start = |p: &mut Player| {
            p.set_mode(LoopMode::Loop);
            p.set_window(0, 1_000 * MS, Some(3_000 * MS), 5_000 * MS);
            p.seek(0, 4_000 * MS, 5_000 * MS);
            p.play(0, 5_000 * MS);
        };
        let (mut once, mut twice) = (Player::new(), Player::new());
        start(&mut once);
        start(&mut twice);
        // 1 s to the end, a wrap, 1 s into the window, then 5 s in it.
        assert_eq!(at(&mut once, 7_000), 2_000);
        at(&mut twice, 2_000);
        assert_eq!(at(&mut twice, 7_000), 2_000);
    }

    #[test]
    fn the_clock_is_exact_however_long_and_fast_a_player_runs() {
        let period: i128 = 1_000_000_000;
        // The position a looping player over [0, 1 s] has after travelling
        // `travel` nanoseconds from 0: a travel landing on the end stays.
        let expected = |travel: i128| -> Nanos {
            if travel > 0 && travel % period == 0 {
                period as Nanos
            } else {
                (travel % period) as Nanos
            }
        };
        // Past 2^53 nanoseconds (104 days), at speed 1.
        let mut p = Player::new();
        p.set_mode(LoopMode::Loop);
        p.play(0, period as Nanos);
        let late = 9_007_199_254_740_993;
        p.advance(late, period as Nanos);
        assert_eq!(p.position(), expected(i128::from(late)));
        // Fast enough that a second of travel overflows i64.
        let speed = 3e9 + 0.25;
        let mut p = Player::new();
        p.set_mode(LoopMode::Loop);
        p.set_speed(0, speed, period as Nanos);
        p.play(0, period as Nanos);
        for elapsed in [1_000_000_000_i64, 1_000_000_001, 5_000_000_003] {
            p.advance(elapsed, period as Nanos);
            // The exact product, rounded half away from zero.
            let travel = (i128::from(elapsed) * 12_000_000_001 + 2) / 4;
            assert_eq!(p.position(), expected(travel), "at {elapsed}");
        }
        // The fastest speed, over the longest elapsed time a clock can give.
        let mut p = Player::new();
        p.set_mode(LoopMode::Loop);
        p.set_speed(i64::MIN, MAX_SPEED, period as Nanos);
        p.play(i64::MIN, period as Nanos);
        for now in [-1, 0, 1, i64::MAX] {
            p.advance(now, period as Nanos);
            let elapsed = i128::from(now) - i128::from(i64::MIN);
            assert_eq!(p.position(), expected(elapsed << 20), "at {now}");
        }
    }

    #[test]
    fn a_turn_near_the_largest_length_does_not_overflow() {
        let length = 1 << 62;
        let mut p = Player::new();
        p.set_mode(LoopMode::PingPong);
        p.seek(0, length, length);
        p.play(0, length);
        p.advance(1, length);
        assert_eq!(p.position(), length - 1);
        assert!(p.reversed());
        // Back to the start and 3 ns on: a period of twice the length is
        // past i64.
        p.advance(length + 3, length);
        assert_eq!(p.position(), 3);
        assert!(!p.reversed());
    }

    #[test]
    fn a_player_given_another_ones_heading_plays_alongside_it() {
        let mut leader = playing(LoopMode::PingPong);
        assert_eq!(at(&mut leader, 6_000), 4_000);
        assert!(leader.reversed());
        let mut late = Player::new();
        late.set_mode(LoopMode::PingPong);
        late.seek(6_000 * MS, 4_000 * MS, 5_000 * MS);
        late.play(6_000 * MS, 5_000 * MS);
        late.set_reversed(6_000 * MS, leader.reversed(), 5_000 * MS);
        for ns in [6_500 * MS + 3, 10_000 * MS, 11_250 * MS - 7, 17_000 * MS] {
            late.advance(ns, 5_000 * MS);
            leader.advance(ns, 5_000 * MS);
            assert_eq!(late.position(), leader.position(), "at {ns} ns");
            assert_eq!(late.reversed(), leader.reversed());
        }
        // And back to heading with its speed.
        late.set_reversed(17_000 * MS, false, 5_000 * MS);
        assert!(!late.reversed());
        assert_eq!(late.position(), 3_000 * MS);
        assert_eq!(at(&mut late, 17_500), 3_500);
        // A bounce given a turn's heading stops at the next bound.
        let mut bounce = Player::new();
        bounce.set_mode(LoopMode::Bounce);
        bounce.seek(0, 4_000 * MS, 5_000 * MS);
        bounce.play(0, 5_000 * MS);
        bounce.set_reversed(0, true, 5_000 * MS);
        assert_eq!(at(&mut bounce, 5_000), 0);
        assert!(bounce.ended());
    }

    #[test]
    fn the_position_at_a_device_time_does_not_depend_on_the_steps() {
        for mode in [LoopMode::Loop, LoopMode::PingPong, LoopMode::Bounce] {
            let length = 1_234_567_891;
            let mut fast = Player::new();
            let mut slow = Player::new();
            for p in [&mut fast, &mut slow] {
                p.set_mode(mode);
                p.set_window(0, 100_000_000, Some(1_100_000_017), length);
                p.set_speed(0, 1.75, length);
                p.play(0, length);
            }
            let hour = 3_600 * 1_000 * MS;
            let mut t = 0;
            while t < hour {
                t += 1_000_000; // 1 kHz
                fast.advance(t, length);
                if t % 16_666_667 == 0 || t % 7 == 3 {
                    slow.advance(t, length);
                }
            }
            slow.advance(hour, length);
            assert_eq!(fast, slow, "{mode:?}");
        }
    }
}
