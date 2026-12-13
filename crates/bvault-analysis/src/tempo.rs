//! Tempo, first beat and downbeat, from the whole track.
//!
//! A DJ's grid has to hold from the first beat to the last: 0.1 % off in the tempo is
//! most of a beat after five minutes. So the tempo is the one whose beats agree with
//! the onsets along the entire track, not just the distance between neighbours.
//!
//! Checked against the grids rekordbox made for 76 tracks: see §19 of the technical
//! design. Assumes a constant tempo, as rekordbox does by default.

use std::f64::consts::PI;

use rustfft::{num_complex::Complex, FftPlanner};

use crate::scan::{Tick, TICKS_PER_SECOND};

const RATE: f64 = TICKS_PER_SECOND as f64;
/// Beyond this it is a mix or a live set, without one tempo to find.
const LONGEST: usize = 900 * TICKS_PER_SECOND as usize;
/// Parts a beat is divided into to see what happens in each.
const PARTS: usize = 240;

/// Half- and double-time are both right answers: this picks the one DJs use.
#[derive(Debug, Clone)]
pub struct BpmRange {
    pub min: f64,
    pub max: f64,
}

impl Default for BpmRange {
    fn default() -> Self {
        Self {
            min: 90.0,
            max: 180.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Beats {
    pub bpm: f64,
    /// Less than a beat from the start.
    pub first_ms: f64,
    /// Place of that first beat in its bar, 1 to 4.
    pub first_in_bar: u8,
}

/// None in silence, or if it is too short to tell.
pub fn detect(ticks: &[Tick], range: &BpmRange) -> Option<Beats> {
    let ticks = &ticks[..ticks.len().min(LONGEST)];
    if ticks.len() < 4 * TICKS_PER_SECOND as usize || ticks.iter().all(|t| t.peak < 1e-4) {
        return None;
    }
    let full: Vec<f64> = ticks.iter().map(|t| f64::from(t.power).sqrt()).collect();
    let low: Vec<f64> = ticks
        .iter()
        .map(|t| f64::from(t.low_power).sqrt())
        .collect();
    // Without the lows: the click of the kick, claps and hats.
    let rest: Vec<f64> = ticks
        .iter()
        .map(|t| f64::from(t.rest_power).sqrt())
        .collect();
    let clicks = rises(&rest);

    let mut onsets = rises(&compressed(&full));
    scale_to_deviation(&mut onsets);
    let mut scaled = clicks.clone();
    scale_to_deviation(&mut scaled);
    for (onset, click) in onsets.iter_mut().zip(&scaled) {
        *onset += click;
    }
    let mean = onsets.iter().sum::<f64>() / onsets.len() as f64;
    for onset in &mut onsets {
        *onset -= mean;
    }

    let bpm = precise_tempo(&onsets, rough_tempo(&onsets, range));
    let first = first_beat(&clicks, &low, &full, 60.0 / bpm);
    Some(Beats {
        bpm,
        first_ms: first * 1000.0,
        first_in_bar: first_in_bar([&low, &full, &rest], 60.0 / bpm, first),
    })
}

/// How much louder it gets at each tick.
fn rises(levels: &[f64]) -> Vec<f64> {
    let mut previous = levels.first().copied().unwrap_or_default();
    levels
        .iter()
        .map(|&level| (level - std::mem::replace(&mut previous, level)).max(0.0))
        .collect()
}

/// As loudness is heard: an onset in a quiet part counts as one in a loud part.
fn compressed(levels: &[f64]) -> Vec<f64> {
    let mut sorted = levels.to_vec();
    sorted.sort_by(f64::total_cmp);
    let loud = sorted[sorted.len() * 95 / 100].max(1e-6);
    levels.iter().map(|l| (100.0 * l / loud).ln_1p()).collect()
}

fn scale_to_deviation(values: &mut [f64]) {
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let deviation = (values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt();
    for value in values {
        *value /= deviation.max(1e-9);
    }
}

/// To a few hundredths: the tempo, its double and its quadruple all have to be there.
fn rough_tempo(onsets: &[f64], range: &BpmRange) -> f64 {
    let size = (onsets.len() * 2).next_power_of_two();
    let mut spectrum: Vec<Complex<f32>> = onsets
        .iter()
        .map(|&o| Complex::new(o as f32, 0.0))
        .collect();
    spectrum.resize(size, Complex::default());
    FftPlanner::new()
        .plan_fft_forward(size)
        .process(&mut spectrum);
    let strength = |bpm: f64| {
        let bin = (bpm / 60.0 * size as f64 / RATE).round() as usize;
        spectrum.get(bin).map_or(0.0, |c| f64::from(c.norm()))
    };
    best(steps(range.min, range.max, 0.02), |bpm| {
        let total = strength(bpm) + 0.5 * strength(2.0 * bpm) + 0.25 * strength(4.0 * bpm);
        // All else being equal, a common tempo for dance music.
        let octaves_away = (bpm / 138.0).log2();
        total * (-0.5 * (octaves_away / 0.6).powi(2)).exp()
    })
}

/// To a few thousandths, listening up to half a quarter of a beat.
fn precise_tempo(onsets: &[f64], rough: f64) -> f64 {
    let agreement = |bpm: f64| {
        [(1.0, 1.0), (2.0, 1.0), (4.0, 1.0), (8.0, 0.5)]
            .iter()
            .map(|(multiple, weight)| weight * strength_at(onsets, multiple * bpm / 60.0))
            .sum::<f64>()
    };
    let near = best(steps(rough - 0.2, rough + 0.2, 0.01), agreement);
    let bpm = best(steps(near - 0.01, near + 0.01, 0.002), agreement);
    // Tracks are made at round tempos: what is left is the error of measuring.
    if (bpm - bpm.round()).abs() < 0.012 {
        bpm.round()
    } else {
        bpm
    }
}

/// How much of a frequency there is in `values`.
fn strength_at(values: &[f64], hz: f64) -> f64 {
    let turn = Complex::from_polar(1.0, -2.0 * PI * hz / RATE);
    let mut angle = Complex::new(1.0, 0.0);
    let mut sum = Complex::new(0.0, 0.0);
    for value in values {
        sum += angle * *value;
        angle *= turn;
    }
    sum.norm()
}

fn steps(from: f64, to: f64, step: f64) -> impl Iterator<Item = f64> {
    let count = ((to - from) / step).round() as usize;
    (0..=count).map(move |i| from + i as f64 * step)
}

fn best(candidates: impl Iterator<Item = f64>, score: impl Fn(f64) -> f64) -> f64 {
    candidates
        .map(|candidate| (candidate, score(candidate)))
        .fold((0.0, f64::MIN), |a, b| if b.1 > a.1 { b } else { a })
        .0
}

/// Seconds from the start to the first beat. A kick clicks and then the level stays
/// up, above all in the lows; a hat between beats only clicks.
fn first_beat(clicks: &[f64], low: &[f64], full: &[f64], beat: f64) -> f64 {
    let mut score = smooth(&fold(clicks, beat));
    let mut sorted = score.clone();
    sorted.sort_by(f64::total_cmp);
    let usual = sorted[PARTS / 2];
    let top = (sorted[PARTS - 1] - usual).max(1e-12);
    for value in &mut score {
        *value = (*value - usual) / top;
    }
    for (levels, weight) in [(low, 0.75), (full, 0.5)] {
        let steps = step_up(&fold(levels, beat));
        let top = steps.iter().fold(1e-12, |a: f64, s| a.max(s.abs()));
        for (value, step) in score.iter_mut().zip(steps) {
            *value += weight * step / top;
        }
    }
    let part = best((0..PARTS).map(|i| i as f64), |i| score[i as usize]);
    part / PARTS as f64 * beat
}

/// All the beats of the track one on top of the other: the average of each part.
fn fold(values: &[f64], beat: f64) -> [f64; PARTS] {
    let mut sums = [0.0; PARTS];
    let mut counts = [0u32; PARTS];
    for (i, value) in values.iter().enumerate() {
        let part = ((i as f64 / RATE / beat).fract() * PARTS as f64) as usize % PARTS;
        sums[part] += value;
        counts[part] += 1;
    }
    std::array::from_fn(|i| sums[i] / f64::from(counts[i].max(1)))
}

/// A beat has no beginning or end: neighbours are taken around it.
fn around(beat: &[f64; PARTS], at: usize, offset: isize) -> f64 {
    beat[(at as isize + offset).rem_euclid(PARTS as isize) as usize]
}

fn smooth(beat: &[f64; PARTS]) -> Vec<f64> {
    (0..PARTS)
        .map(|i| {
            (-12..=12)
                .map(|d| around(beat, i, d) * (-0.5 * (d as f64 / 4.0).powi(2)).exp())
                .sum()
        })
        .collect()
}

/// The level right after each part, less the one right before.
fn step_up(beat: &[f64; PARTS]) -> Vec<f64> {
    (0..PARTS)
        .map(|i| {
            (2..28)
                .map(|d| around(beat, i, d) - around(beat, i, -1 - d))
                .sum()
        })
        .collect()
}

/// Music changes at the start of a bar. Compares every four beats with the four before,
/// and sees on which beat of the bar the big changes fall.
fn first_in_bar(levels: [&[f64]; 3], beat: f64, first: f64) -> u8 {
    const BAR: usize = 4;
    let count = ((levels[0].len() as f64 / RATE - first) / beat) as usize;
    if count < 2 * BAR {
        return 1;
    }
    let mut changes = vec![0.0; count];
    for levels in levels {
        let beats: Vec<f64> = (0..count)
            .map(|i| {
                let at = |i: usize| ((first + i as f64 * beat) * RATE) as usize;
                let beat = &levels[at(i)..at(i + 1).min(levels.len())];
                beat.iter().sum::<f64>() / beat.len().max(1) as f64
            })
            .collect();
        let mean = (beats.iter().sum::<f64>() / count as f64).max(1e-9);
        for i in BAR..=count - BAR {
            let after: f64 = beats[i..i + BAR].iter().sum();
            let before: f64 = beats[i - BAR..i].iter().sum();
            changes[i] += (after - before).abs() / mean;
        }
    }
    let mut totals = [0.0; BAR];
    for (i, change) in changes.iter().enumerate() {
        totals[i % BAR] += change * change;
    }
    let downbeat = best((0..BAR).map(|i| i as f64), |i| totals[i as usize]) as usize;
    ((BAR - downbeat) % BAR) as u8 + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::tests::scan;

    const SR: u32 = 44_100;

    /// A kick on every beat, a hat between them, and something new every four bars.
    fn track(bpm: f64, first: f64, first_in_bar: usize, secs: f64) -> Vec<f32> {
        let mut samples = vec![0.0f32; (secs * f64::from(SR)) as usize];
        let mut noise = 1u32;
        let mut add = |at: f64, length: f64, sound: &mut dyn FnMut(f64) -> f64| {
            let from = (at * f64::from(SR)) as usize;
            for i in 0..(length * f64::from(SR)) as usize {
                if let Some(sample) = samples.get_mut(from + i) {
                    *sample += sound(i as f64 / f64::from(SR)) as f32;
                }
            }
        };
        let beat = 60.0 / bpm;
        for i in 0..((secs - first) / beat) as usize {
            let at = first + i as f64 * beat;
            add(at, 0.15, &mut |t| {
                0.6 * (2.0 * PI * (50.0 * t + 8.0 * (1.0 - (-t * 60.0).exp()))).sin()
                    * (-t * 14.0).exp()
            });
            let mut hiss = |t: f64| {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                0.15 * (f64::from(noise) / f64::from(u32::MAX) - 0.5) * (-t * 60.0).exp()
            };
            add(at + beat / 2.0, 0.05, &mut hiss);
            let bar = (i + first_in_bar - 1) / 4;
            if (bar / 4) % 2 == 1 {
                add(at, beat, &mut |t| 0.2 * (2.0 * PI * 440.0 * t).sin());
            }
        }
        samples
    }

    #[test]
    fn finds_tempo_first_beat_and_downbeat() {
        for (bpm, first, in_bar) in [
            (140.0, 0.1, 1),
            (128.0, 0.31, 3),
            (139.07, 0.2, 4),
            (174.0, 0.05, 2),
            (98.5, 0.4, 1),
        ] {
            let found = detect(
                &scan(&track(bpm, first, in_bar, 120.0), SR),
                &Default::default(),
            );
            let found = found.unwrap();
            assert!((found.bpm - bpm).abs() < 0.005, "{bpm}: {found:?}");
            let beat = 60_000.0 / bpm;
            let off = (found.first_ms - first * 1000.0 + beat / 2.0).rem_euclid(beat) - beat / 2.0;
            assert!(off.abs() < 8.0, "{bpm}: {found:?}");
            assert_eq!(found.first_in_bar, in_bar as u8, "{bpm}: {found:?}");
        }
    }

    /// The grid used to be off by a whole beat before the end of the track.
    #[test]
    fn the_last_beat_is_in_place_too() {
        let (bpm, secs) = (139.0, 420.0);
        let found = detect(&scan(&track(bpm, 0.2, 1, secs), SR), &Default::default()).unwrap();
        let drift = (60.0 / found.bpm - 60.0 / bpm) * (secs / 60.0 * bpm);
        assert!(drift.abs() < 0.005, "{found:?}");
    }

    #[test]
    fn nothing_to_find() {
        assert_eq!(detect(&[], &Default::default()), None);
        let silence = vec![Tick::default(); 9000];
        assert_eq!(detect(&silence, &Default::default()), None);
        let blip = scan(&track(140.0, 0.0, 1, 1.0), SR);
        assert_eq!(detect(&blip, &Default::default()), None);
    }
}
