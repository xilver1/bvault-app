//! Measures a track as it is decoded, keeping a few numbers per 300th of a second
//! instead of its samples: a two-hour mix needs no special treatment.

use std::f64::consts::{FRAC_1_SQRT_2, PI};

/// Twice the resolution of the detail waveform, and fine enough to place a beat.
pub const TICKS_PER_SECOND: u32 = 300;

/// What was heard in one 300th of a second. Peaks of the signal and of its three
/// bands, and mean squares of the signal, of its lows and of all but its lows.
#[derive(Clone, Copy, Default, Debug)]
pub struct Tick {
    pub peak: f32,
    pub low: f32,
    pub mid: f32,
    pub high: f32,
    pub power: f32,
    pub low_power: f32,
    pub rest_power: f32,
}

pub struct Scan {
    sample_rate: u32,
    low: Filter,
    mid: (Filter, Filter),
    high: Filter,
    /// Samples seen, over the whole track.
    position: u64,
    /// The tick being measured, its mean squares still sums, and its samples.
    current: Tick,
    samples: u32,
    ticks: Vec<Tick>,
}

impl Scan {
    pub fn new(sample_rate: u32) -> Self {
        let rate = f64::from(sample_rate.max(1));
        Self {
            sample_rate: sample_rate.max(1),
            low: Filter::low_pass(200.0, rate),
            mid: (
                Filter::high_pass(150.0, rate),
                Filter::low_pass(1500.0, rate),
            ),
            high: Filter::high_pass(2500.0, rate),
            position: 0,
            current: Tick::default(),
            samples: 0,
            ticks: Vec::new(),
        }
    }

    /// The next mono samples of the track.
    pub fn push(&mut self, samples: &[f32]) {
        for &sample in samples {
            let low = self.low.next(sample);
            let rest = self.mid.0.next(sample);
            let mid = self.mid.1.next(rest);
            let high = self.high.next(sample);
            let tick = &mut self.current;
            tick.peak = tick.peak.max(sample.abs());
            tick.low = tick.low.max(low.abs());
            tick.mid = tick.mid.max(mid.abs());
            tick.high = tick.high.max(high.abs());
            tick.power += sample * sample;
            tick.low_power += low * low;
            tick.rest_power += rest * rest;
            self.samples += 1;
            self.position += 1;
            // From the position, not by counting: not every rate divides evenly, and
            // the difference would add up along the track.
            let due = self.position * u64::from(TICKS_PER_SECOND) / u64::from(self.sample_rate);
            if due > self.ticks.len() as u64 {
                self.close();
            }
        }
    }

    pub fn finish(mut self) -> Vec<Tick> {
        if self.samples > 0 {
            self.close();
        }
        self.ticks
    }

    fn close(&mut self) {
        let mut tick = std::mem::take(&mut self.current);
        tick.power /= self.samples as f32;
        tick.low_power /= self.samples as f32;
        tick.rest_power /= self.samples as f32;
        self.samples = 0;
        self.ticks.push(tick);
    }
}

/// Second-order Butterworth filter.
struct Filter {
    b: [f64; 3],
    a: [f64; 2],
    state: [f64; 2],
}

impl Filter {
    fn low_pass(cutoff: f64, rate: f64) -> Self {
        Self::new(cutoff, rate, |cos| [(1.0 - cos) / 2.0, 1.0 - cos])
    }

    fn high_pass(cutoff: f64, rate: f64) -> Self {
        Self::new(cutoff, rate, |cos| [(1.0 + cos) / 2.0, -(1.0 + cos)])
    }

    fn new(cutoff: f64, rate: f64, b: impl Fn(f64) -> [f64; 2]) -> Self {
        let w = 2.0 * PI * (cutoff / rate).min(0.49);
        let alpha = w.sin() * FRAC_1_SQRT_2;
        let [outer, middle] = b(w.cos());
        let a0 = 1.0 + alpha;
        Self {
            b: [outer / a0, middle / a0, outer / a0],
            a: [-2.0 * w.cos() / a0, (1.0 - alpha) / a0],
            state: [0.0; 2],
        }
    }

    fn next(&mut self, input: f32) -> f32 {
        let x = f64::from(input);
        let y = self.b[0] * x + self.state[0];
        self.state[0] = self.b[1] * x - self.a[0] * y + self.state[1];
        self.state[1] = self.b[2] * x - self.a[1] * y;
        y as f32
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn tone(secs: f32, hz: f32, level: f32, rate: u32) -> Vec<f32> {
        (0..(secs * rate as f32) as usize)
            .map(|i| level * (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin())
            .collect()
    }

    pub fn scan(samples: &[f32], rate: u32) -> Vec<Tick> {
        let mut scan = Scan::new(rate);
        // In uneven pieces, as a decoder delivers them.
        for piece in samples.chunks(1152) {
            scan.push(piece);
        }
        scan.finish()
    }

    #[test]
    fn each_band_hears_its_own() {
        for (hz, strongest) in [(60.0, 0), (600.0, 1), (6000.0, 2)] {
            let ticks = scan(&tone(1.0, hz, 0.5, 44_100), 44_100);
            // A few, to hear a low wave whole.
            let peak =
                |band: fn(&Tick) -> f32| ticks[150..160].iter().map(band).fold(0.0, f32::max);
            let bands = [peak(|t| t.low), peak(|t| t.mid), peak(|t| t.high)];
            for (band, level) in bands.into_iter().enumerate() {
                if band == strongest {
                    assert!((0.4..0.55).contains(&level), "{hz} Hz: {bands:?}");
                } else {
                    assert!(level < 0.15, "{hz} Hz: {bands:?}");
                }
            }
        }
    }

    #[test]
    fn ticks_keep_time_at_any_rate() {
        for rate in [22_050, 32_000, 44_100, 48_000, 96_000] {
            let mut samples = vec![0.0; 100 * rate as usize];
            samples[99 * rate as usize + 5] = 1.0;
            let ticks = scan(&samples, rate);
            assert_eq!(ticks.len(), 30_000, "{rate}");
            let click = ticks.iter().position(|t| t.peak > 0.9).unwrap();
            assert_eq!(click, 29_700, "{rate}");
        }
    }
}
