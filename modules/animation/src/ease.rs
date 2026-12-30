//! Slowing a player to rest, beside the commands that act at once.

/// The eased stop. It is a contract of its own, beside
/// [`AnimationContract`](crate::AnimationContract): an implementation of that
/// one owes nothing here.
#[arora_module::contract(name = "ease")]
pub trait EaseContract {
    /// Slows `player` evenly to rest over `duration_ns` of the module's
    /// clock, along its animation and under its loop mode, then holds it. Its
    /// state is `playing` until it rests, then `paused`. Meanwhile `play`
    /// starts it again and `play_at` holds it until its instant; `pause`,
    /// `stop`, `seek`, a speed of 0 or of the other sign, a change of heading
    /// and a clock set back hold it at once.
    ///
    /// A duration of 0 pauses it at once, and so does any on a player that
    /// does not move. Asked again before it rests, it rests at the sooner of
    /// the two. Answers `player`, or `u32::MAX` for an unknown one.
    #[export(id = "76697a69-6a00-0000-0f00-000000000023")]
    fn ease_to_rest(
        &mut self,
        #[param(id = "76697a69-6a00-0000-0f23-000000000001")] player: u32,
        #[param(id = "76697a69-6a00-0000-0f23-000000000002")] duration_ns: u64,
    ) -> u32;
}
