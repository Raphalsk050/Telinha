//! Keeps a person from hearing their own voice come back through someone else's microphone.
//!
//! Two people in one room: the microphone of each also hears the other speak, and that voice
//! comes back over the network a moment later. The echo canceller of the other app cannot take it
//! out, because it never played on its speakers. An echo canceller here, with this microphone as
//! the reference, would not do either: this microphone hears the other person too, with the same
//! delay, and the canceller would learn to take their voice out as well.
//!
//! What works is loudness. This microphone hears its own person loud and the other one faint;
//! the other microphone the other way round. So for each person, what arrives from them is
//! compared with how loud this microphone was a moment earlier:
//!
//! - That moment is measured, not assumed. The network and the voice buffer of the other side
//!   set it, from tens of milliseconds to over a second, and it changes during the call. The
//!   loudness of both is lined up at every lag up to 2 s, four times a second, and the lag where
//!   they rise and fall together is the delay of the echo. Each piece is then compared with the
//!   loudest moment of this microphone within 60 ms of that lag, so a delay that wanders a little
//!   between two measures still lines up.
//! - Nothing is done until their sound clearly follows this microphone, so a call with someone
//!   in another place stays as it was.
//! - Then a piece of theirs that is no louder than the echo of what was said here is turned
//!   down. When they speak over it, their voice is well above the echo and goes through.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::audio::{decibels, level_of};

/// Each piece of sound is 10 ms; the history is kept in slots of that size.
const SLOT: Duration = Duration::from_millis(10);
/// The quietest loudness that counts, in decibels. Silence sent by a closed gate reads as this.
const QUIET: f32 = -70.0;
/// The longest delay of the echo that is searched, in slots: 2 s.
const MAX_LAG: usize = 200;
/// How much of what arrived from someone is lined up with this microphone, in slots: 8 s.
const WINDOW: usize = 800;
/// Slots of this microphone kept: the window, the longest lag and some room.
const HISTORY: usize = 1_200;
/// Pieces between two measures of the delay: 250 ms.
const MEASURE_EVERY: usize = 25;
/// The fewest pieces of the window that must have both sides known for a measure to count.
const LEAST_PAIRS: usize = 300;
/// How far around the measured delay a piece looks for this microphone, in slots: 60 ms.
const SLACK: usize = 6;
/// How closely their sound must follow this microphone before anything is turned down, and how
/// far it must fall before that stops. Speech that only happens to line up stays well below.
const COUPLED_AT: f32 = 0.6;
const FOLLOWED_AT: f32 = 0.45;
const UNCOUPLED_AT: f32 = 0.3;
/// Measures in a row below `UNCOUPLED_AT` before it lets go: 3 s.
const UNCOUPLED_AFTER: u32 = 12;
/// How much quieter the echo is first taken to arrive, until it has been heard.
const FIRST_LOSS: f32 = 20.0;
/// How much louder than the expected echo a piece may be and still count as echo, in dB.
const MARGIN: f32 = 8.0;
/// The echo is never taken to come back less than this much quieter, in dB.
const MIN_LOSS: f32 = 10.0;
/// A piece is only echo when it is at least this much quieter than this microphone was, in dB,
/// so two people speaking at once are never turned down.
const MIN_GAP: f32 = 6.0;
/// What an echo is turned down to: -30 dB.
const DOWN: f32 = 0.03;
/// Pieces it stays down after the last one that was echo: the tail of a word in the room.
const HOLD: u32 = 12;

/// How loud this microphone was, slot by slot, and what it usually sounds like.
struct Heard {
    origin: Instant,
    levels: Vec<f32>,
    /// Which slot each place of `levels` holds now, so an old value is not read as new.
    slots: Vec<u64>,
    last: Option<u64>,
    /// The noise of the room, as the quietest it has been lately.
    floor: f32,
    /// How loud its person speaks, as the loudest it has been lately.
    peak: f32,
}

impl Heard {
    fn slot_of(&self, at: Instant) -> u64 {
        (at.saturating_duration_since(self.origin).as_millis() / SLOT.as_millis()) as u64
    }

    fn level(&self, slot: u64) -> Option<f32> {
        let place = (slot % HISTORY as u64) as usize;
        (self.slots[place] == slot).then(|| self.levels[place])
    }

    /// The loudest it was in the slots around `slot`.
    fn loudest_near(&self, slot: u64, slack: usize) -> Option<f32> {
        let from = slot.saturating_sub(slack as u64);
        (from..=slot + slack as u64).filter_map(|slot| self.level(slot)).reduce(f32::max)
    }
}

/// What arrives from one person, and what is known about how this microphone comes back in it.
struct Listener {
    arrived: VecDeque<(u64, f32)>,
    since_measure: usize,
    coupled: bool,
    weak_measures: u32,
    /// The delay of the echo, in slots.
    lag: usize,
    /// How much quieter this microphone arrives in their sound, in dB.
    loss: f32,
    hold: u32,
    gain: f32,
}

impl Listener {
    fn new() -> Self {
        Self { arrived: VecDeque::with_capacity(WINDOW), since_measure: 0, coupled: false, weak_measures: 0, lag: 0, loss: FIRST_LOSS, hold: 0, gain: 1.0 }
    }

    /// Lines up what arrived with this microphone at every lag and keeps the one where they
    /// follow each other best.
    fn measure(&mut self, heard: &Heard) {
        let mut best: Option<(usize, f32)> = None;
        for lag in 0..=MAX_LAG {
            let (mut count, mut sum_x, mut sum_y, mut sum_xx, mut sum_yy, mut sum_xy) = (0usize, 0f64, 0f64, 0f64, 0f64, 0f64);
            for &(slot, theirs) in &self.arrived {
                let Some(ours) = slot.checked_sub(lag as u64).and_then(|slot| heard.level(slot)) else { continue };
                let (x, y) = (f64::from(ours), f64::from(theirs));
                count += 1;
                sum_x += x;
                sum_y += y;
                sum_xx += x * x;
                sum_yy += y * y;
                sum_xy += x * y;
            }
            if count < LEAST_PAIRS {
                continue;
            }
            let n = count as f64;
            let var_x = sum_xx / n - (sum_x / n).powi(2);
            let var_y = sum_yy / n - (sum_y / n).powi(2);
            // Both sides must move: a quiet room on either one says nothing about the delay.
            if var_x < 9.0 || var_y < 9.0 {
                continue;
            }
            let correlation = ((sum_xy / n - sum_x / n * sum_y / n) / (var_x * var_y).sqrt()) as f32;
            if best.is_none_or(|(_, top)| correlation > top) {
                best = Some((lag, correlation));
            }
        }
        let Some((lag, correlation)) = best else { return };
        if correlation >= COUPLED_AT || (self.coupled && correlation >= FOLLOWED_AT) {
            if !self.coupled {
                self.loss = FIRST_LOSS;
            }
            self.coupled = true;
            self.weak_measures = 0;
            self.lag = lag;
        } else if correlation < UNCOUPLED_AT && self.coupled {
            self.weak_measures += 1;
            if self.weak_measures >= UNCOUPLED_AFTER {
                self.coupled = false;
            }
        }
    }
}

/// The own voice of this app's person, kept out of what arrives from each of the others.
pub struct OwnEcho {
    heard: Mutex<Heard>,
    listeners: Mutex<HashMap<String, Listener>>,
}

impl Default for OwnEcho {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnEcho {
    pub fn new() -> Self {
        Self::starting_at(Instant::now())
    }

    fn starting_at(origin: Instant) -> Self {
        let heard = Heard { origin, levels: vec![QUIET; HISTORY], slots: vec![u64::MAX; HISTORY], last: None, floor: -60.0, peak: -30.0 };
        Self { heard: Mutex::new(heard), listeners: Mutex::new(HashMap::new()) }
    }

    /// One piece of 10 ms of this microphone, after its own cleaning and before the gate, so the
    /// voice counts even while the microphone is muted for the call.
    pub fn heard(&self, piece: &[i16]) {
        self.heard_at(piece, Instant::now());
    }

    fn heard_at(&self, piece: &[i16], at: Instant) {
        let db = decibels(level_of(piece)).max(QUIET);
        let mut heard = self.heard.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // The sound card hands pieces over in bunches, so each takes the slot after the last one,
        // as long as that stays within 50 ms of the clock; past that it starts again from now.
        let now = heard.slot_of(at);
        let slot = match heard.last {
            Some(last) if last + 1 + 5 >= now && last < now + 5 => last + 1,
            _ => now,
        };
        heard.last = Some(slot);
        let place = (slot % HISTORY as u64) as usize;
        heard.levels[place] = db;
        heard.slots[place] = slot;
        // The floor falls at once to a quieter moment and creeps up 1 dB a second; the peak
        // jumps to a louder one and sinks 0.5 dB a second.
        heard.floor = if db < heard.floor { db } else { (heard.floor + 0.01).min(-20.0) };
        heard.peak = if db > heard.peak { db } else { heard.peak - 0.005 };
        heard.peak = heard.peak.max(heard.floor + 10.0);
    }

    /// Turns down, in place, what in one piece from `id` is only the echo of this microphone.
    pub fn clean(&self, id: &str, piece: &mut [i16]) {
        self.clean_at(id, piece, Instant::now());
    }

    fn clean_at(&self, id: &str, piece: &mut [i16], at: Instant) {
        let theirs = decibels(level_of(piece)).max(QUIET);
        let heard = self.heard.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = heard.slot_of(at);
        let mut listeners = self.listeners.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let listener = listeners.entry(id.to_owned()).or_insert_with(Listener::new);
        listener.arrived.push_back((slot, theirs));
        while listener.arrived.len() > WINDOW {
            listener.arrived.pop_front();
        }
        listener.since_measure += 1;
        if listener.since_measure >= MEASURE_EVERY {
            listener.since_measure = 0;
            listener.measure(&heard);
        }

        let mut target = 1.0;
        if listener.coupled {
            let then = slot.checked_sub(listener.lag as u64);
            let ours = then.and_then(|then| heard.loudest_near(then, SLACK));
            if let Some(ours) = ours {
                let speaking = ours > heard.floor + 12.0;
                // While only this person speaks, learn how much quieter they come back. It follows
                // the louder readings quickly and the quieter ones slowly, so the moments when the
                // other person speaks too do not pull it down.
                if speaking && ours > heard.peak - 12.0 && theirs > QUIET + 6.0 {
                    let gap = ours - theirs;
                    let step = if gap > listener.loss { 0.05 } else { 0.01 };
                    listener.loss = (listener.loss + (gap - listener.loss).clamp(-2.0, 2.0) * step).clamp(MIN_LOSS, 40.0);
                }
                let expected = ours - listener.loss;
                if speaking && theirs <= (expected + MARGIN).min(ours - MIN_GAP) {
                    listener.hold = HOLD;
                } else if theirs > expected + MARGIN + 6.0 {
                    // Well above any echo: they started speaking, and the tail of the last word
                    // here no longer needs covering.
                    listener.hold = 0;
                }
            }
            if listener.hold > 0 {
                listener.hold -= 1;
                target = DOWN;
            }
        } else {
            listener.hold = 0;
        }
        drop(heard);

        // The change fades over the piece, so it makes no click.
        let start = listener.gain;
        if start != target || target != 1.0 {
            let count = piece.len() as f32;
            for (index, sample) in piece.iter_mut().enumerate() {
                let gain = start + (target - start) * (index as f32 + 1.0) / count;
                *sample = (f32::from(*sample) * gain) as i16;
            }
            listener.gain = target;
        }
    }

    /// Someone left the call.
    pub fn forget(&self, id: &str) {
        self.listeners.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(id);
    }

    /// The delay of the echo of this microphone in the sound of `id`, in milliseconds, while it
    /// is being taken out.
    pub fn delay_of(&self, id: &str) -> Option<u32> {
        let listeners = self.listeners.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        listeners.get(id).filter(|listener| listener.coupled).map(|listener| (listener.lag * SLOT.as_millis() as usize) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::FRAME;

    /// Something that sounds like a voice to a loudness meter: noise that rises and falls in
    /// syllables of 120 to 300 ms, with pauses.
    struct Talker {
        seed: u32,
        left: u32,
        loudness: f32,
    }

    impl Talker {
        fn new(seed: u32) -> Self {
            Self { seed, left: 0, loudness: 0.0 }
        }

        fn random(&mut self) -> f32 {
            self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.seed >> 8) as f32 / (1u32 << 24) as f32
        }

        /// The next 10 ms, at full voice when `talking`.
        fn piece(&mut self, talking: bool) -> Vec<f32> {
            if self.left == 0 {
                self.left = 12 + (self.random() * 18.0) as u32;
                self.loudness = if self.random() < 0.2 { 0.0 } else { 0.4 + self.random() * 0.6 };
            }
            self.left -= 1;
            let loudness = if talking { self.loudness * 0.3 } else { 0.0 };
            (0..FRAME).map(|_| (self.random() * 2.0 - 1.0) * loudness).collect()
        }
    }

    fn to_pcm(samples: &[f32]) -> Vec<i16> {
        samples.iter().map(|sample| (sample.clamp(-1.0, 1.0) * 32767.0) as i16).collect()
    }

    fn energy(samples: &[i16]) -> f64 {
        samples.iter().map(|sample| f64::from(*sample).powi(2)).sum()
    }

    /// Who speaks at second `t` of the made-up conversation: me, them, both, or nobody.
    fn turns(t: f32) -> (bool, bool) {
        match (t % 20.0) as u32 {
            0..=5 => (true, false),
            6 => (false, false),
            7..=12 => (false, true),
            13 => (false, false),
            14..=16 => (true, false),
            _ => (true, true),
        }
    }

    #[derive(Default)]
    struct Result {
        /// How much of the echo of my voice was left, in dB, while only I spoke.
        echo_left_db: f64,
        /// How much of their voice was lost, in dB, while only they spoke.
        their_loss_db: f64,
        /// How much of their voice was lost, in dB, while both spoke.
        double_talk_loss_db: f64,
        /// Whether anything at all was changed.
        touched: bool,
        /// When the echo was first found, in seconds of the call.
        found_at: Option<f32>,
    }

    /// Two people in a room: each microphone hears the other person `cross` times as loud (0.1 is
    /// 20 dB down, 0 is another room), and their sound reaches me `delay(t)` milliseconds after it
    /// was said. Their app sends silence while its gate is closed. Scores the last `scored`
    /// seconds of `seconds`.
    fn same_room(seconds: f32, scored: f32, delay: impl Fn(f32) -> usize, cross: f32) -> Result {
        let origin = Instant::now();
        let echo = OwnEcho::starting_at(origin);
        let mut me = Talker::new(7);
        let mut them = Talker::new(99);
        // What their microphone sent, piece by piece, with the parts kept apart for the score.
        let mut sent: Vec<(Vec<f32>, Vec<f32>)> = Vec::new();
        let mut gate_open_for = 0u32;
        let pieces = (seconds * 100.0) as usize;
        let mut result = Result::default();
        let (mut echo_in, mut echo_out, mut voice_in, mut voice_out, mut both_in, mut both_out) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for index in 0..pieces {
            let t = index as f32 / 100.0;
            let at = origin + SLOT * index as u32;
            let (i_talk, they_talk) = turns(t);
            let mine = me.piece(i_talk);
            let theirs = them.piece(they_talk);
            // My microphone, with a little room noise, handed over in bunches of three.
            let mic: Vec<f32> = mine.iter().zip(&theirs).enumerate().map(|(n, (a, b))| a + b * cross + if n % 7 == 0 { 0.001 } else { 0.0 }).collect();
            echo.heard_at(&to_pcm(&mic), origin + SLOT * (index as u32 / 3 * 3 + 2));
            // Their microphone and its gate.
            let their_mic: Vec<f32> = theirs.iter().zip(&mine).map(|(b, a)| b + a * cross).collect();
            if decibels(level_of(&to_pcm(&their_mic))) > -50.0 {
                gate_open_for = 32;
            }
            let open = gate_open_for > 0;
            gate_open_for = gate_open_for.saturating_sub(1);
            let voice: Vec<f32> = if open { theirs.clone() } else { vec![0.0; FRAME] };
            let leak: Vec<f32> = if open { mine.iter().map(|a| a * cross).collect() } else { vec![0.0; FRAME] };
            sent.push((voice, leak));
            // What reaches me now was said `delay` ms ago.
            let back = delay(t) / 10;
            let Some((voice, leak)) = index.checked_sub(back).map(|said| sent[said].clone()) else { continue };
            let arrived: Vec<i16> = to_pcm(&voice.iter().zip(&leak).map(|(a, b)| a + b).collect::<Vec<_>>());
            let mut cleaned = arrived.clone();
            echo.clean_at("them", &mut cleaned, at);
            result.touched |= cleaned != arrived;
            if result.found_at.is_none() && echo.delay_of("them").is_some() {
                result.found_at = Some(t);
            }
            if t < seconds - scored {
                continue;
            }
            // Scored by what was said back then.
            let said = (index - back) as f32 / 100.0;
            let gain = if energy(&arrived) > 0.0 { energy(&cleaned) / energy(&arrived) } else { 1.0 };
            let (voice_energy, leak_energy) = (energy(&to_pcm(&voice)), energy(&to_pcm(&leak)));
            match turns(said) {
                (true, false) => {
                    echo_in += leak_energy;
                    echo_out += leak_energy * gain;
                }
                (false, true) => {
                    voice_in += voice_energy;
                    voice_out += voice_energy * gain;
                }
                (true, true) => {
                    both_in += voice_energy;
                    both_out += voice_energy * gain;
                }
                _ => {}
            }
        }
        let db = |out: f64, input: f64| if input > 0.0 { 10.0 * (out.max(1e-9) / input).log10() } else { 0.0 };
        result.echo_left_db = db(echo_out, echo_in);
        result.their_loss_db = -db(voice_out, voice_in);
        result.double_talk_loss_db = -db(both_out, both_in);
        result
    }

    fn check(name: &str, result: &Result) {
        println!(
            "{name}: found at {:.1} s, echo left {:.1} dB, their voice lost {:.2} dB alone and {:.2} dB over me",
            result.found_at.unwrap_or(f32::NAN),
            result.echo_left_db,
            result.their_loss_db,
            result.double_talk_loss_db
        );
        assert!(result.echo_left_db < -20.0, "{name}: the echo of my voice stayed");
        assert!(result.their_loss_db < 0.5, "{name}: their voice was turned down while only they spoke");
        assert!(result.double_talk_loss_db < 3.0, "{name}: their voice was lost while both spoke");
    }

    #[test]
    fn the_echo_of_my_voice_goes_away_at_short_and_long_delays() {
        for delay in [80, 300, 700, 1_500] {
            check(&format!("{delay} ms"), &same_room(80.0, 50.0, |_| delay, 0.1));
        }
    }

    #[test]
    fn the_echo_goes_away_when_they_sit_close_to_my_microphone() {
        // Each hears the other only 12 dB down.
        check("close by", &same_room(80.0, 50.0, |_| 300, 0.25));
    }

    #[test]
    fn a_delay_that_jumps_in_the_middle_is_found_again() {
        // The voice buffer of the other side grows from 200 to 650 ms at second 40, then
        // wanders by 30 ms up and down.
        let delay = |t: f32| if t < 40.0 { 200 } else { 650 + if (t * 2.0) as u32 % 2 == 0 { 30 } else { 0 } };
        // Scored from 5 s after the jump.
        check("200 to 650 ms", &same_room(85.0, 40.0, delay, 0.1));
    }

    #[test]
    fn someone_in_another_room_is_left_untouched() {
        let result = same_room(60.0, 40.0, |_| 300, 0.0);
        assert!(!result.touched, "a call with nobody in the same room was changed");
    }
}
