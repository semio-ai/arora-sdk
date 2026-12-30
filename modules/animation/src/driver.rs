//! The driver of the module's players: the remote client that sends them
//! commands, and whether contact with it holds in both directions.
use crate::*;
use std::collections::VecDeque;

/// The functions through which a remote client that drives players keeps
/// contact with the module. They are a contract of their own, beside
/// [`AnimationContract`]: an implementation of that one owes nothing here.
///
/// Monitoring is opted into: until a driver sends its first beat, and once it
/// released, the module watches nobody, and what it plays is autonomous.
#[arora_module::contract(name = "driver")]
pub trait DriverContract {
    /// The driver's beat number `beat`, counted from 1: it drives `players`,
    /// and the last answer it received is `acknowledged` (0: none). Contact
    /// is lost once `timeout_ns` of the module's clock pass without
    /// `acknowledged` advancing. The players and the durations of the latest
    /// beat hold.
    ///
    /// On the step that finds the loss, the driver's players that play slow
    /// to rest over `stop_ns` and hold, as
    /// [`ease_to_rest`](crate::EaseContract::ease_to_rest) does. They stay at
    /// rest once contact returns: only a new command starts them. A player no
    /// driver states is left alone.
    ///
    /// Contact returns once the driver acknowledges an answer given after the
    /// loss was found, or another driver replaces it. Until then, what would
    /// start one of the driver's players or take it elsewhere is refused:
    /// `play`, `play_at`, `seek`, `stop`, `set_start_offset`, `set_rate`,
    /// `set_time_scale`, `set_length`, an instance added or weighed above 0,
    /// and `reload_clip` and `reload_animation` of what one of them plays; so
    /// are `set_loop` and `set_window` until the player rests, which would lead
    /// its stop elsewhere.
    /// Those are the players stated when the loss was found and in every beat
    /// received since, whatever its number. A link that was silent may deliver at once all that it kept, and
    /// nothing sent before the driver heard of the module again acknowledges
    /// such an answer, so no command from before the loss moves a player after
    /// it. A refused `stop` still has the player rest where it is. A driver
    /// sends its next command after the beat that acknowledges.
    ///
    /// A module that was not stepped for `timeout_ns` finds the loss on its
    /// next step, whatever beats it received meanwhile, and its players hold
    /// where the last one left them, one that was slowing to rest included. What reached it before that step was not
    /// refused: a play among it starts nothing, but a command that places a
    /// player, as `seek` or `stop` does, is applied.
    ///
    /// The players of a driver that never returns stay held until another
    /// contact replaces it.
    ///
    /// Answers the greatest beat received from the driver, which the driver
    /// acknowledges in its next beats: a beat whose answer never arrives does
    /// not refresh the contact, so a link that carries one direction only is
    /// a loss on both ends. An answer sent before the contact opened, by a
    /// module that started again since, acknowledges nothing: it is of an
    /// earlier beat than the one that opened it.
    ///
    /// Beat 1 opens the contact, in place of any other driver's: `driver`
    /// names one contact, so a client opening another takes another name. A
    /// later beat opens it too while there is none, so a driver whose first
    /// beat was lost, or whose module started again, needs no new name.
    /// Answers 0, changing nothing, to a later beat while another driver is
    /// the current one, to a beat 1 of the current driver, to a driver that
    /// was replaced or that released, also once nobody holds the contact, to
    /// an empty name, and to a beat or a timeout of 0. The last 64 names
    /// replaced or released are remembered.
    #[export(id = "76697a69-6a00-0000-0f00-000000000020")]
    fn heartbeat(
        &mut self,
        #[param(id = "76697a69-6a00-0000-0f20-000000000001")] driver: String,
        #[param(id = "76697a69-6a00-0000-0f20-000000000002")] beat: u64,
        #[param(id = "76697a69-6a00-0000-0f20-000000000003")] acknowledged: u64,
        #[param(id = "76697a69-6a00-0000-0f20-000000000004")] players: Vec<u32>,
        #[param(id = "76697a69-6a00-0000-0f20-000000000005")] timeout_ns: u64,
        #[param(id = "76697a69-6a00-0000-0f20-000000000006")] stop_ns: u64,
    ) -> u64;
    /// Ends the contact of `driver`; `false` when it is not the current one.
    #[export(id = "76697a69-6a00-0000-0f00-000000000021")]
    fn release_driver(
        &mut self,
        #[param(id = "76697a69-6a00-0000-0f21-000000000001")] driver: String,
    ) -> bool;
    /// The contact as it stands at the last step; none without a driver.
    #[export(id = "76697a69-6a00-0000-0f00-000000000022")]
    fn driver_contact(&mut self) -> Option<DriverContact>;
    /// Whether the module brings a lost driver's players to rest by itself,
    /// as [`heartbeat`](DriverContract::heartbeat) describes: a client reads
    /// the capability here, since taking beats alone promises to tell of a
    /// loss, not to stop for it. A module that does not describe this
    /// function is to be taken for one that plays on.
    #[export(id = "76697a69-6a00-0000-0f00-000000000024")]
    fn stops_on_loss(&mut self) -> bool;
}

/// How many former drivers are remembered: a beat that arrives
/// later than this many contacts is no longer told from a new driver's.
const REMEMBERED: usize = 64;

/// The current driver, and those before it, whose late beats are told from a
/// new driver's by their names.
#[derive(Debug, Default)]
pub(crate) struct Drivers {
    contact: Option<Contact>,
    /// The names replaced or released. A late beat of theirs opens nothing:
    /// it would hold to its timeout players that others have by then, a
    /// client that sends no beats among them.
    former: VecDeque<String>,
}

impl Drivers {
    pub(crate) fn contact(&self) -> Option<&Contact> {
        self.contact.as_ref()
    }

    /// Takes a beat, and answers it ([`DriverContract::heartbeat`]).
    pub(crate) fn beat(
        &mut self,
        driver: String,
        beat: u64,
        acknowledged: u64,
        players: Vec<u32>,
        timeout: i64,
        stop: i64,
    ) -> u64 {
        if driver.is_empty() || beat == 0 || timeout == 0 || self.former.contains(&driver) {
            return 0;
        }
        match &self.contact {
            // A beat 1 of the current driver is a late one, or a client's that
            // started again under a name it is to change.
            Some(current) if current.driver == driver => {
                if beat == 1 {
                    return 0;
                }
            }
            Some(current) => {
                if beat != 1 {
                    return 0;
                }
                let replaced = current.driver.clone();
                self.leave(replaced);
            }
            None => {}
        }
        self.contact
            .get_or_insert_with(|| Contact::new(driver, beat, timeout, stop))
            .beat(beat, acknowledged, players, timeout, stop)
    }

    pub(crate) fn release(&mut self, driver: String) -> bool {
        let current = self.contact.as_ref().is_some_and(|c| c.driver == driver);
        if current {
            self.leave(driver);
        }
        current
    }

    /// Ends the contact of `driver`, whose beats are refused from then on.
    fn leave(&mut self, driver: String) {
        self.contact = None;
        self.former.push_back(driver);
        if self.former.len() > REMEMBERED {
            self.former.pop_front();
        }
    }

    /// Whether `player` is one whose driver is lost: nothing moves it until the
    /// contact returns.
    pub(crate) fn holds(&self, player: u32) -> bool {
        self.contact
            .as_ref()
            .and_then(|c| c.lost.as_ref())
            .is_some_and(|loss| loss.players.contains(&player))
    }

    /// Moves the contact from the module's clock `last` to `now`, and tells
    /// whether it is lost then: the players to slow to rest, and how long
    /// from `last` is left of the stop, 0 or less once it is over.
    pub(crate) fn step(&mut self, last: i64, now: i64) -> Option<(&[u32], i64)> {
        let loss = self.contact.as_mut()?.step(last, now)?;
        Some((loss.players.as_slice(), loss.rests.saturating_sub(last)))
    }
}

/// The current driver's contact, on the module's clock.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Contact {
    driver: String,
    /// The beat that opened the contact.
    opened: u64,
    /// The greatest beat received from the driver, and answered.
    beat: u64,
    /// The greatest answer the driver acknowledged.
    acknowledged: u64,
    players: Vec<u32>,
    timeout: i64,
    stop: i64,
    /// When the driver opened the contact or last acknowledged a new answer:
    /// the first step from then on, whose clock is the first to be sure not
    /// to come before it, the module's standing still between steps. None
    /// until that step.
    fresh: Option<i64>,
    /// Whether a step came since the contact opened, so that the next one tells
    /// how long the module was not stepped during it.
    stepped: bool,
    lost: Option<Loss>,
}

/// A loss of contact, from the step that finds it until the driver
/// acknowledges a later answer.
#[derive(Debug, Clone, PartialEq)]
struct Loss {
    /// When the players are to be at rest.
    rests: i64,
    /// The greatest beat answered before it was found.
    beat: u64,
    /// The players it holds: those the driver stated when it was found, and in
    /// any beat since. A late beat that states others frees none.
    players: Vec<u32>,
}

impl Contact {
    fn new(driver: String, opened: u64, timeout: i64, stop: i64) -> Contact {
        Contact {
            driver,
            opened,
            beat: 0,
            acknowledged: 0,
            players: Vec::new(),
            timeout,
            stop,
            fresh: None,
            stepped: false,
            lost: None,
        }
    }

    fn beat(
        &mut self,
        beat: u64,
        acknowledged: u64,
        players: Vec<u32>,
        timeout: i64,
        stop: i64,
    ) -> u64 {
        // Beats may arrive out of order: an older one states older players, and
        // acknowledges nothing the newest does not.
        if beat > self.beat {
            let answered = self.opened..=self.beat;
            if answered.contains(&acknowledged) && acknowledged > self.acknowledged {
                self.acknowledged = acknowledged;
                // What a silent link kept acknowledges answers from before.
                if (self.lost.as_ref()).is_none_or(|loss| acknowledged > loss.beat) {
                    self.fresh = None;
                    self.lost = None;
                }
            }
            self.beat = beat;
            self.hold_during_loss(&players);
            self.players = players;
            self.timeout = timeout;
            self.stop = stop;
        } else {
            // It drove these when it was sent, and what it then sent them may
            // follow.
            self.hold_during_loss(&players);
        }
        self.beat
    }

    /// Adds `players` to those a loss holds, while there is one.
    fn hold_during_loss(&mut self, players: &[u32]) {
        let Some(loss) = &mut self.lost else { return };
        for player in players {
            if !loss.players.contains(player) {
                loss.players.push(*player);
            }
        }
    }

    /// The loss as it stands at `now`, if the contact is lost then.
    fn step(&mut self, last: i64, now: i64) -> Option<&Loss> {
        // A clock set back starts the silence again, rather than hide it
        // until the clock is past where it was.
        self.fresh = Some(self.fresh.map_or(now, |fresh| fresh.min(now)));
        // The beats received while the module was not stepped may all have been
        // kept by a silent link: they do not tell when they were sent.
        let unstepped = self.stepped && now.saturating_sub(last) >= self.timeout;
        self.stepped = true;
        if self.lost.is_none() && (unstepped || self.silent(now) >= self.timeout) {
            self.lost = Some(Loss {
                rests: last.saturating_add(self.stop),
                beat: self.beat,
                players: self.players.clone(),
            });
        }
        if let (Some(loss), true) = (&mut self.lost, unstepped) {
            // What the players drive has stood still since that step: it
            // rests there, rather than go on by the way of an eased stop, one
            // under way included.
            loss.rests = loss.rests.min(last);
        }
        self.lost.as_ref()
    }

    /// How long ago, at the module's clock `now`, the driver last
    /// acknowledged a new answer.
    fn silent(&self, now: i64) -> i64 {
        self.fresh
            .map_or(0, |fresh| now.saturating_sub(fresh).max(0))
    }

    /// The contact at the module's clock `now`; `exists` tells which of the
    /// driver's players the module still holds.
    pub(crate) fn state(&self, now: Option<i64>, exists: impl Fn(u32) -> bool) -> DriverContact {
        DriverContact {
            driver: self.driver.clone(),
            beat: self.beat,
            acknowledged: self.acknowledged,
            players: self
                .players
                .iter()
                .copied()
                .filter(|&p| exists(p))
                .collect(),
            silent_ns: now.map_or(0, |now| self.silent(now)) as u64,
            timeout_ns: self.timeout as u64,
            stop_ns: self.stop as u64,
            lost: self.lost.is_some(),
        }
    }
}
