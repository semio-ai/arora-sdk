//! The driver of the module's players: the remote client that sends them
//! commands, and whether contact with it holds in both directions.
use crate::*;

/// The functions through which a remote client that drives players keeps
/// contact with the module. They are a contract of their own, beside
/// [`AnimationContract`]: an implementation of that one owes nothing here.
///
/// Monitoring is opted into: until a driver sends its first beat, and once it
/// released, the module watches nobody, and what it plays is autonomous.
#[arora_module::contract(name = "driver")]
pub trait DriverContract {
    /// The driver's beat number `beat`, counted from 1: it drives `players`,
    /// and the last beat of the module's it received is `acknowledged` (0:
    /// none). Contact is lost once `timeout_ns` of the module's clock pass
    /// without `acknowledged` advancing, and `stop_ns` is how long an eased
    /// stop on that loss is to take. The players and the durations of the
    /// latest beat hold.
    ///
    /// Answers the module's own beat number, counted from 1, which the
    /// driver acknowledges in its next beats: a beat whose answer never
    /// arrives does not refresh the contact, so a link that carries one
    /// direction only is a loss on both ends.
    ///
    /// Beat 1 opens the contact, in place of any other driver's: `driver`
    /// names one contact, so a client opening another takes another name. A
    /// later beat opens it too while there is none, so a driver whose first
    /// beat was lost, or whose module started again, needs no new name.
    /// Answers 0, changing nothing, to a later beat while another driver is
    /// the current one, to a driver that released last, to an empty name, and
    /// to a beat or a timeout of 0.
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
}

/// The current driver's contact, on the module's clock.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Contact {
    driver: String,
    /// The greatest beat received from the driver.
    beat: u64,
    /// The greatest beat of the module's the driver acknowledged.
    acknowledged: u64,
    /// How many beats the module answered.
    sent: u64,
    players: Vec<u32>,
    timeout: i64,
    stop: i64,
    /// When the driver opened the contact or last acknowledged a new beat:
    /// the first step from then on, whose clock is the first to be sure not
    /// to come before it, the module's standing still between steps. None
    /// until that step.
    fresh: Option<i64>,
}

impl Contact {
    /// Takes a beat into `contact`, and answers it
    /// ([`DriverContract::heartbeat`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn beat(
        contact: &mut Option<Contact>,
        driver: String,
        beat: u64,
        acknowledged: u64,
        players: Vec<u32>,
        timeout: i64,
        stop: i64,
    ) -> u64 {
        if driver.is_empty() || beat == 0 || timeout == 0 {
            return 0;
        }
        let opens = match contact {
            Some(current) => beat == 1 && current.driver != driver,
            None => true,
        };
        if opens {
            *contact = Some(Contact {
                driver: driver.clone(),
                beat: 0,
                acknowledged: 0,
                sent: 0,
                players: Vec::new(),
                timeout,
                stop,
                fresh: None,
            });
        }
        let Some(contact) = contact.as_mut().filter(|c| c.driver == driver) else {
            return 0;
        };
        // Beats may arrive out of order: an older one states older players.
        if beat > contact.beat {
            contact.beat = beat;
            contact.players = players;
            contact.timeout = timeout;
            contact.stop = stop;
        }
        // An acknowledgement of a beat never sent acknowledges nothing.
        if acknowledged > contact.acknowledged && acknowledged <= contact.sent {
            contact.acknowledged = acknowledged;
            contact.fresh = None;
        }
        contact.sent += 1;
        contact.sent
    }

    pub(crate) fn is_of(&self, driver: &str) -> bool {
        self.driver == driver
    }

    /// Moves the contact to the module's clock `now`.
    pub(crate) fn step(&mut self, now: i64) {
        // A clock set back starts the silence again, rather than hide it
        // until the clock is past where it was.
        self.fresh = Some(self.fresh.map_or(now, |fresh| fresh.min(now)));
    }

    /// The contact at the module's clock `now`; `exists` tells which of the
    /// driver's players the module still holds.
    pub(crate) fn state(&self, now: Option<i64>, exists: impl Fn(u32) -> bool) -> DriverContact {
        let silent = match (now, self.fresh) {
            (Some(now), Some(fresh)) => now.saturating_sub(fresh).max(0),
            _ => 0,
        };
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
            silent_ns: silent as u64,
            timeout_ns: self.timeout as u64,
            stop_ns: self.stop as u64,
            lost: silent >= self.timeout,
        }
    }
}
