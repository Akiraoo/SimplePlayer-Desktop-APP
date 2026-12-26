//! The spectrum of what is being heard, for the bars above the progress bar (律動條).
//!
//! The audio output copies every frame it plays into a [`Tap`]: one store per frame, no lock
//! and no allocation, and not even that while no bars are shown. The UI looks at the newest
//! samples each time it draws, so a spectrum is computed only when somebody sees it, and it
//! follows the sound instead of the decoder, which works seconds ahead.
//!
//! 2048-point FFT on 44.1/48 kHz (higher rates are averaged down to that), then one level per
//! bar from 40 Hz to 16 kHz. The scale and the ranges below were chosen by comparing a dozen
//! songs of different styles: every part of the row moves, few bars stick to the top.

use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

const FFT: usize = 2048;
const MIN_FREQ: f64 = 40.0;
const MAX_FREQ: f64 = 16_000.0;
/// The bars are spaced like hearing: evenly (linear) well below this frequency, by octaves
/// above. By octaves all the way, a third of the bars would share a dozen bass bins of the FFT
/// and move as one block.
const BEND: f64 = 200.0;
/// Bars hit the top too often → raise the ceiling; quiet passages look dead → lower the floor.
const DB_FLOOR: f32 = -60.0;
const DB_CEILING: f32 = -14.0;
/// Time constants of the bars' movement, seconds: up at once, down a little slower.
const ATTACK: f32 = 0.035;
const RELEASE: f32 = 0.13;
/// No output callback for this long: paused, stopped or no device.
const STALE_NS: u64 = 200_000_000;
/// Samples kept by the tap: the FFT's window plus one callback, also at 384 kHz.
const KEPT: usize = 1 << 15;

/// The last moments of what the output played, as mono samples. One writer (the audio
/// callback), one reader (the UI). A sample overwritten while it is read does no harm here.
pub struct Tap {
    on: AtomicBool,
    buf: Box<[AtomicU32]>, // f32 bits
    /// frames written so far
    written: AtomicU64,
    /// `written` when the last callback came, and when that was
    before: AtomicU64,
    at_ns: AtomicU64,
}

impl Default for Tap {
    fn default() -> Self {
        Tap {
            on: AtomicBool::new(false),
            buf: (0..KEPT).map(|_| AtomicU32::new(0)).collect(),
            written: AtomicU64::new(0),
            before: AtomicU64::new(0),
            at_ns: AtomicU64::new(0),
        }
    }
}

/// What the audio callback writes through; the frames count once this is dropped.
pub struct Writer<'a> {
    tap: &'a Tap,
    pos: u64,
}

impl Writer<'_> {
    #[inline]
    pub fn push(&mut self, l: f32, r: f32) {
        self.tap.buf[self.pos as usize & (KEPT - 1)]
            .store(((l + r) * 0.5).to_bits(), Ordering::Relaxed);
        self.pos += 1;
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        self.tap.written.store(self.pos, Ordering::Release);
    }
}

impl Tap {
    /// Off (the default): the audio callback skips the tap altogether.
    pub fn set_on(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
    }

    /// Start of an audio callback at `now_ns`.
    #[inline]
    pub fn begin(&self, now_ns: u64) -> Option<Writer<'_>> {
        if !self.on.load(Ordering::Relaxed) {
            return None;
        }
        let pos = self.written.load(Ordering::Relaxed);
        self.before.store(pos, Ordering::Relaxed);
        self.at_ns.store(now_ns, Ordering::Relaxed);
        Some(Writer { tap: self, pos })
    }

    /// Fills `out` with the samples around what is heard at `now_ns`, averaged down to about
    /// 48 kHz, and returns their sample rate. `None` = nothing is playing.
    fn read(&self, out_rate: u32, now_ns: u64, out: &mut [f32]) -> Option<f64> {
        let written = self.written.load(Ordering::Acquire);
        let since = now_ns.saturating_sub(self.at_ns.load(Ordering::Relaxed));
        if written == 0 || since > STALE_NS || out_rate == 0 {
            return None;
        }
        let step = (out_rate as f64 / 48_000.0).round().max(1.0) as u64;
        let need = out.len() as u64 * step;
        // The device plays what it got in the callback before the last one, and time goes on:
        // with the 40 ms steps of exclusive mode the bars would jerk without this.
        let heard = self.before.load(Ordering::Relaxed) + since * out_rate as u64 / 1_000_000_000;
        let end = (heard + need / 2).min(written);
        for (i, o) in out.iter_mut().enumerate() {
            let back = need - i as u64 * step; // distance of this sample's first frame from `end`
            let mut sum = 0.0;
            for k in 0..step {
                // before the very first frame there was silence
                if let Some(pos) = (end + k).checked_sub(back) {
                    let s = self.buf[pos as usize & (KEPT - 1)].load(Ordering::Relaxed);
                    sum += f32::from_bits(s);
                }
            }
            *o = sum / step as f32;
        }
        Some(out_rate as f64 / step as f64)
    }
}

/// Turns the tap's samples into the power of each frequency.
pub struct Spectrum {
    window: Vec<f32>,
    cos: Vec<f32>,
    sin: Vec<f32>,
    rev: Vec<u32>,
    input: Vec<f32>,
    re: Vec<f32>,
    im: Vec<f32>,
    /// per bin, 1.0 = a full-scale sine
    power: Vec<f32>,
    rate: f64,
}

impl Default for Spectrum {
    fn default() -> Self {
        let bits = FFT.trailing_zeros();
        let turn = |i: usize| -2.0 * PI * i as f64 / FFT as f64;
        Spectrum {
            window: (0..FFT)
                .map(|i| (0.5 - 0.5 * (2.0 * PI * i as f64 / (FFT - 1) as f64).cos()) as f32)
                .collect(),
            cos: (0..FFT / 2).map(|i| turn(i).cos() as f32).collect(),
            sin: (0..FFT / 2).map(|i| turn(i).sin() as f32).collect(),
            rev: (0..FFT as u32).map(|i| i.reverse_bits() >> (32 - bits)).collect(),
            input: vec![0.0; FFT],
            re: vec![0.0; FFT],
            im: vec![0.0; FFT],
            power: vec![0.0; FFT / 2],
            rate: 48_000.0,
        }
    }
}

impl Spectrum {
    /// Looks at what `tap` plays at this moment. False = nothing is playing.
    pub fn listen(&mut self, tap: &Tap, out_rate: u32, now_ns: u64) -> bool {
        let Some(rate) = tap.read(out_rate, now_ns, &mut self.input) else {
            return false;
        };
        self.rate = rate;
        // windowing + bit-reversal permutation in one pass
        for i in 0..FFT {
            let j = self.rev[i] as usize;
            self.re[j] = self.input[i] * self.window[i];
            self.im[j] = 0.0;
        }
        self.fft();
        // a full-scale sine under this window peaks at FFT / 4
        let norm = (4.0 / FFT as f32).powi(2);
        for (i, p) in self.power.iter_mut().enumerate() {
            *p = (self.re[i] * self.re[i] + self.im[i] * self.im[i]) * norm;
        }
        true
    }

    /// In-place radix-2 FFT on already bit-reversed data, using the precomputed twiddles.
    fn fft(&mut self) {
        let (re, im) = (&mut self.re[..FFT], &mut self.im[..FFT]);
        let mut length = 2;
        while length <= FFT {
            let half = length / 2;
            let step = FFT / length;
            for i in (0..FFT).step_by(length) {
                for k in 0..half {
                    let (wr, wi) = (self.cos[k * step], self.sin[k * step]);
                    let (a, b) = (i + k, i + k + half);
                    let xr = re[b] * wr - im[b] * wi;
                    let xi = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - xr;
                    im[b] = im[a] - xi;
                    re[a] += xr;
                    im[a] += xi;
                }
            }
            length *= 2;
        }
    }

    /// How loud the band `lo`..`hi` (Hz) is, 0..1.
    fn level(&self, lo: f64, hi: f64) -> f32 {
        let last = self.power.len() - 1;
        let bin = |hz: f64| (hz * FFT as f64 / self.rate).clamp(1.0, last as f64);
        let (lo, hi) = (bin(lo), bin(hi));
        let (first, end) = (lo.ceil() as usize, hi.floor() as usize);
        let power = if end > first {
            // everything in the band; the window spreads each tone over 1.5 bins
            self.power[first..=end].iter().sum::<f32>() / 1.5
        } else {
            // bass: the bars are closer together than the FFT's bins, so go in between
            let mid = (lo + hi) / 2.0;
            let i = (mid as usize).min(last - 1);
            let f = (mid - i as f64) as f32;
            self.power[i] * (1.0 - f) + self.power[i + 1] * f
        };
        let db = 10.0 * power.max(1e-12).log10();
        ((db - DB_FLOOR) / (DB_CEILING - DB_FLOOR)).clamp(0.0, 1.0)
    }
}

/// The bars of one window: their heights (0..1), moving towards the spectrum.
#[derive(Default)]
pub struct Bars {
    pub levels: Vec<f32>,
    /// Hz; bar `i` shows `edges[i]..edges[i + 1]`
    edges: Vec<f64>,
}

impl Bars {
    /// Moves `count` bars on by `dt` seconds, towards `spectrum` or (`None`) down to rest.
    /// Returns false once they are all at rest.
    pub fn step(&mut self, spectrum: Option<&Spectrum>, count: usize, dt: f32) -> bool {
        if self.levels.len() != count {
            self.levels = vec![0.0; count];
            let (a, b) = ((MIN_FREQ / BEND).ln_1p(), (MAX_FREQ / BEND).ln_1p());
            self.edges = (0..=count)
                .map(|i| BEND * (a + (b - a) * i as f64 / count as f64).exp_m1())
                .collect();
        }
        let (up, down) = (1.0 - (-dt / ATTACK).exp(), 1.0 - (-dt / RELEASE).exp());
        let mut moving = false;
        for (i, v) in self.levels.iter_mut().enumerate() {
            let goal = spectrum.map_or(0.0, |s| s.level(self.edges[i], self.edges[i + 1]));
            *v += (goal - *v) * if goal > *v { up } else { down };
            if goal == 0.0 && *v < 0.004 {
                *v = 0.0;
            }
            moving |= *v > 0.0;
        }
        moving
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// Plays `secs` of a sine through the tap in callbacks of `chunk` frames; returns the time
    /// of the last one.
    fn play(tap: &Tap, rate: u32, hz: f64, amp: f64, secs: f64, chunk: usize, from: u64) -> u64 {
        let total = (secs * rate as f64) as usize;
        let mut now = from;
        for start in (0..total).step_by(chunk) {
            now = from + (start as f64 / rate as f64 * 1e9) as u64;
            let mut w = tap.begin(now).unwrap();
            for i in start..start + chunk {
                let x = ((2.0 * PI * hz * i as f64 / rate as f64).sin() * amp) as f32;
                w.push(x, x);
            }
        }
        now
    }

    fn peak(levels: &[f32]) -> usize {
        (0..levels.len()).max_by(|a, b| levels[*a].total_cmp(&levels[*b])).unwrap()
    }

    #[test]
    fn a_tone_lights_its_bar_at_every_rate() {
        // on 48 bars 1 kHz is at 48 * (ln 6 - ln 1.2) / (ln 81 - ln 1.2) = 18.3
        for (rate, chunk) in [(44_100, 441), (48_000, 480), (96_000, 3840), (192_000, 7680)] {
            let tap = Tap::default();
            tap.set_on(true);
            let now = play(&tap, rate, 1000.0, 0.5, 0.5, chunk, MS);
            let (mut s, mut bars) = (Spectrum::default(), Bars::default());
            assert!(s.listen(&tap, rate, now + 5 * MS));
            assert!(bars.step(Some(&s), 48, 10.0));
            let p = peak(&bars.levels);
            assert!((17..=19).contains(&p), "{rate} Hz: peak at {p}");
            assert!(bars.levels[p] > 0.8, "{rate} Hz: {}", bars.levels[p]);
            assert!(bars.levels[5] < 0.2 && bars.levels[44] < 0.2, "{:?}", bars.levels);
        }
    }

    #[test]
    fn bars_rest_when_nothing_plays() {
        let tap = Tap::default();
        let mut s = Spectrum::default();
        assert!(tap.begin(MS).is_none(), "off until bars are shown");
        assert!(!s.listen(&tap, 48_000, MS), "nothing played yet");

        tap.set_on(true);
        let now = play(&tap, 48_000, 200.0, 0.5, 0.2, 480, MS);
        assert!(s.listen(&tap, 48_000, now));
        let mut bars = Bars::default();
        assert!(bars.step(Some(&s), 32, 0.033));
        // paused: no more callbacks
        assert!(!s.listen(&tap, 48_000, now + STALE_NS + 1));
        let mut frames = 0;
        while bars.step(None, 32, 0.033) {
            frames += 1;
            assert!(frames < 60, "the bars never come to rest");
        }
        assert!(frames > 5, "they fall, they don't vanish");
        assert!(bars.levels.iter().all(|v| *v == 0.0));

        // another window size: another number of bars
        bars.step(None, 80, 0.033);
        assert_eq!(bars.levels.len(), 80);
    }

    #[test]
    fn follows_what_is_heard_within_a_long_callback() {
        // The output can hand over a lot at once. Here 100 ms, with a tone in the second half:
        // it must not show before the device has got that far.
        let (tap, rate, chunk) = (Tap::default(), 48_000, 4800);
        tap.set_on(true);
        let now = play(&tap, rate, 1000.0, 0.0, 0.4, chunk, MS) + 100 * MS;
        let mut w = tap.begin(now).unwrap();
        for i in 0..chunk {
            let tone = (2.0 * PI * 1000.0 * i as f64 / rate as f64).sin() * 0.5;
            let x = if i < chunk / 2 { 0.0 } else { tone as f32 };
            w.push(x, x);
        }
        drop(w);
        let mut s = Spectrum::default();
        let mut at = |ms: u64| {
            assert!(s.listen(&tap, rate, now + ms * MS));
            s.level(950.0, 1050.0)
        };
        assert_eq!(at(0), 0.0, "still the silence");
        assert!(at(75) > 0.8, "now the tone");
    }
}
