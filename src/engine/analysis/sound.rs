//! Envelope, spectrum, and pitch of the mono fold of a finalized WAV.

use std::{collections::VecDeque, f64::consts::TAU};

use serde::{Deserialize, Serialize};

use super::{SUPPORTED_SAMPLE_RATE, close_optional_analysis_value};
use crate::engine::fft::{Complex, fft};

pub(super) const RMS_BLOCK: usize = 240;
const MIN_HOP_BLOCKS: usize = 2;
const MAX_SERIES_POINTS: usize = 256;
const SILENCE_POWER: f64 = 1.0e-8;
const ACTIVE_POWER_RATIO: f64 = 1.0e-4;
const MIN_FRAME_POWER: f64 = SILENCE_POWER * ACTIVE_POWER_RATIO;
const SPECTRUM_WINDOW: usize = 2048;
const PITCH_WINDOW: usize = 2880;
const PITCH_FFT: usize = 4096;
const MIN_LAG: usize = 24;
const MAX_LAG: usize = 1200;
const _: () = assert!(PITCH_FFT > PITCH_WINDOW + MAX_LAG);

/// Time-domain, spectral, and periodicity measurements of the finalized file's mono fold.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FinalizedSoundAnalysis {
    /// Versioned channel folding method.
    pub mono_fold_method: String,
    /// Duration of a time-series bucket. Bucket `i` starts at `i * series_hop_seconds`.
    pub series_hop_seconds: f64,
    /// Short-window RMS timing.
    pub envelope: EnvelopeAnalysis,
    /// Frequency distribution across representative active frames.
    pub spectrum: SpectrumAnalysis,
    /// Estimates of periodicity across representative active frames.
    pub pitch: PitchAnalysis,
}

/// Timing measured on the short-window RMS envelope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvelopeAnalysis {
    /// Versioned RMS window, activity gate, and decay method.
    pub method: String,
    /// Start of the first active RMS block, in seconds from WAV start.
    pub onset_seconds: Option<f64>,
    /// Start of the strongest RMS block, in seconds from WAV start.
    pub peak_time_seconds: Option<f64>,
    /// Time from peak to the first block after the last at or above peak minus 20 dB.
    pub decay_20db_seconds: Option<f64>,
    /// Time from peak to the first block after the last at or above peak minus 40 dB.
    pub decay_40db_seconds: Option<f64>,
    /// Total duration of active RMS blocks in seconds, excluding gaps.
    pub active_duration_seconds: Option<f64>,
}

/// Spectral measurements over representative active frames with measurable AC energy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpectrumAnalysis {
    /// Versioned window, transform, descriptors, and bucket selection method.
    pub method: String,
    /// Arithmetic mean of spectral centroids, in Hz.
    pub centroid_mean_hz: Option<f64>,
    /// Lowest spectral centroid, in Hz.
    pub centroid_min_hz: Option<f64>,
    /// Highest spectral centroid, in Hz.
    pub centroid_max_hz: Option<f64>,
    /// Mean frequency bin containing the 85% cumulative power crossing, in Hz.
    pub rolloff_85_mean_hz: Option<f64>,
    /// Mean geometric-to-arithmetic power ratio, between zero and one.
    pub flatness_mean: Option<f64>,
    /// Spectral centroid per bucket in Hz, or `null` for inactive or unmeasurable frames.
    pub centroid_series_hz: Vec<Option<f64>>,
}

/// Single-fundamental estimates over representative active frames.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PitchAnalysis {
    /// Versioned normalized autocorrelation, voicing, and bucket selection method.
    pub method: String,
    /// Median of voiced frame estimates, in Hz.
    pub median_f0_hz: Option<f64>,
    /// Fraction of active frames that have a fundamental, or `null` without activity.
    pub voiced_fraction: Option<f64>,
    /// First voiced frame estimate, in Hz.
    pub start_f0_hz: Option<f64>,
    /// Last voiced frame estimate, in Hz.
    pub end_f0_hz: Option<f64>,
    /// Fundamental per bucket in Hz, or `null` for inactive or unvoiced frames.
    pub f0_series_hz: Vec<Option<f64>>,
}

impl FinalizedSoundAnalysis {
    pub(super) fn matches(&self, actual: &Self) -> bool {
        self.mono_fold_method == actual.mono_fold_method
            && self.envelope.method == actual.envelope.method
            && self.spectrum.method == actual.spectrum.method
            && self.pitch.method == actual.pitch.method
            && values_match(&self.values(), &actual.values())
            && values_match(
                &self.spectrum.centroid_series_hz,
                &actual.spectrum.centroid_series_hz,
            )
            && values_match(&self.pitch.f0_series_hz, &actual.pitch.f0_series_hz)
    }

    fn values(&self) -> [Option<f64>; 15] {
        [
            Some(self.series_hop_seconds),
            self.envelope.onset_seconds,
            self.envelope.peak_time_seconds,
            self.envelope.decay_20db_seconds,
            self.envelope.decay_40db_seconds,
            self.envelope.active_duration_seconds,
            self.spectrum.centroid_mean_hz,
            self.spectrum.centroid_min_hz,
            self.spectrum.centroid_max_hz,
            self.spectrum.rolloff_85_mean_hz,
            self.spectrum.flatness_mean,
            self.pitch.median_f0_hz,
            self.pitch.voiced_fraction,
            self.pitch.start_f0_hz,
            self.pitch.end_f0_hz,
        ]
    }
}

fn values_match(expected: &[Option<f64>], actual: &[Option<f64>]) -> bool {
    expected.len() == actual.len()
        && expected
            .iter()
            .zip(actual)
            .all(|(&expected, &actual)| close_optional_analysis_value(expected, actual))
}

/// Holds RMS history and enough mono samples for the current bucket and its analysis windows.
pub(super) struct SoundAnalyzer {
    total_frames: usize,
    total_blocks: usize,
    hop_blocks: usize,
    block_powers: Vec<f64>,
    audio: VecDeque<f64>,
    audio_start: usize,
    available_frames: usize,
    buckets: Vec<Bucket>,
    transforms: FrameTransforms,
}

#[derive(Default)]
struct Bucket {
    power: f64,
    spectrum: Option<FrameSpectrum>,
    f0: Option<f64>,
}

impl SoundAnalyzer {
    pub(super) fn new(total_frames: usize) -> Self {
        let total_blocks = total_frames.div_ceil(RMS_BLOCK);
        let hop_blocks = total_blocks.div_ceil(MAX_SERIES_POINTS).max(MIN_HOP_BLOCKS);
        Self {
            total_frames,
            total_blocks,
            hop_blocks,
            block_powers: Vec::with_capacity(total_blocks),
            audio: VecDeque::new(),
            audio_start: 0,
            available_frames: 0,
            buckets: Vec::with_capacity(total_blocks.div_ceil(hop_blocks)),
            transforms: FrameTransforms::default(),
        }
    }

    pub(super) fn push_block(&mut self, samples: &[f64]) {
        self.block_powers.push(mean_square(samples));
        self.audio.extend(samples);
        self.available_frames += samples.len();

        let mut start = self.buckets.len() * self.hop_blocks;
        while start < self.total_blocks {
            let end = (start + self.hop_blocks).min(self.total_blocks);
            // Wait for the whole bucket and the right side of any window it can select.
            let ready_at = (end * RMS_BLOCK + PITCH_WINDOW / 2)
                .max(PITCH_WINDOW)
                .min(self.total_frames);
            if self.available_frames < ready_at {
                break;
            }

            let (index, power) = strongest_block(&self.block_powers[start..end]).unwrap();
            let mut bucket = Bucket {
                power,
                ..Bucket::default()
            };
            if power >= MIN_FRAME_POWER {
                let block_start = (start + index) * RMS_BLOCK;
                let block_end = (block_start + RMS_BLOCK).min(self.total_frames);
                let center = block_start.midpoint(block_end);
                let pitch_range = window_range(center, PITCH_WINDOW, self.total_frames);
                let spectrum_range = window_range(center, SPECTRUM_WINDOW, self.total_frames);
                let mut samples = [0.0; PITCH_WINDOW];
                let audio_range =
                    (pitch_range.start - self.audio_start)..(pitch_range.end - self.audio_start);
                for (target, &sample) in samples.iter_mut().zip(self.audio.range(audio_range)) {
                    *target = sample;
                }
                bucket.spectrum = self.transforms.spectrum(
                    &samples[spectrum_range.start - pitch_range.start
                        ..spectrum_range.end - pitch_range.start],
                );
                bucket.f0 = self.transforms.pitch(&samples[..pitch_range.len()]);
            }
            self.buckets.push(bucket);
            start += self.hop_blocks;
            // A window at the end of the file can shift left by up to a full window.
            let keep_from = (start * RMS_BLOCK)
                .min(self.total_frames)
                .saturating_sub(PITCH_WINDOW);
            self.audio.drain(..keep_from - self.audio_start);
            self.audio_start = keep_from;
        }
    }

    pub(super) fn finish(self) -> FinalizedSoundAnalysis {
        let (envelope, active_power) = measure_envelope(&self.block_powers, self.total_frames);

        let mut active_count = 0;
        let mut rolloff_sum = 0.0;
        let mut flatness_sum = 0.0;
        let mut centroid_series_hz = Vec::with_capacity(self.buckets.len());
        let mut f0_series_hz = Vec::with_capacity(self.buckets.len());
        let mut fundamentals = Vec::with_capacity(self.buckets.len());
        for bucket in self.buckets {
            let active = active_power.is_some_and(|threshold| bucket.power >= threshold);
            active_count += usize::from(active);
            let spectrum = bucket.spectrum.filter(|_| active);
            if let Some(spectrum) = spectrum {
                rolloff_sum += spectrum.rolloff;
                flatness_sum += spectrum.flatness;
            }
            centroid_series_hz.push(spectrum.map(|spectrum| spectrum.centroid));
            let f0 = bucket.f0.filter(|_| active);
            f0_series_hz.push(f0);
            fundamentals.extend(f0);
        }
        let start_f0_hz = fundamentals.first().copied();
        let end_f0_hz = fundamentals.last().copied();
        fundamentals.sort_by(f64::total_cmp);
        let voiced_count = fundamentals.len();
        let median_f0_hz = (voiced_count > 0)
            .then(|| (fundamentals[(voiced_count - 1) / 2] + fundamentals[voiced_count / 2]) * 0.5);
        let centroids = centroid_series_hz.iter().copied().flatten();
        let spectrum_count = centroids.clone().count() as f64;
        FinalizedSoundAnalysis {
            mono_fold_method: "crump-stereo-average-v1".to_owned(),
            series_hop_seconds: block_seconds(self.hop_blocks),
            envelope,
            spectrum: SpectrumAnalysis {
                method: "crump-hann-2048-power-peak-block-v1".to_owned(),
                centroid_mean_hz: (spectrum_count > 0.0)
                    .then(|| centroids.clone().sum::<f64>() / spectrum_count),
                centroid_min_hz: centroids.clone().min_by(f64::total_cmp),
                centroid_max_hz: centroids.max_by(f64::total_cmp),
                rolloff_85_mean_hz: (spectrum_count > 0.0).then(|| rolloff_sum / spectrum_count),
                flatness_mean: (spectrum_count > 0.0).then(|| flatness_sum / spectrum_count),
                centroid_series_hz,
            },
            pitch: PitchAnalysis {
                method: "crump-nccf-60ms-40hz-2khz-peak-block-v1".to_owned(),
                median_f0_hz,
                voiced_fraction: (active_count > 0)
                    .then(|| voiced_count as f64 / active_count as f64),
                start_f0_hz,
                end_f0_hz,
                f0_series_hz,
            },
        }
    }
}

fn measure_envelope(block_powers: &[f64], total_frames: usize) -> (EnvelopeAnalysis, Option<f64>) {
    let mut envelope = EnvelopeAnalysis {
        method: "crump-rms-5ms-peak-relative-v1".to_owned(),
        onset_seconds: None,
        peak_time_seconds: None,
        decay_20db_seconds: None,
        decay_40db_seconds: None,
        active_duration_seconds: None,
    };
    let Some((peak_block, peak_power)) =
        strongest_block(block_powers).filter(|&(_, power)| power >= SILENCE_POWER)
    else {
        return (envelope, None);
    };

    let active_power = peak_power * ACTIVE_POWER_RATIO;
    let active_blocks = block_powers
        .iter()
        .enumerate()
        .filter_map(|(i, &power)| (power >= active_power).then_some(i));
    let active_frames = active_blocks
        .clone()
        .map(|i| RMS_BLOCK.min(total_frames - i * RMS_BLOCK))
        .sum();
    envelope.onset_seconds = active_blocks.clone().next().map(block_seconds);
    envelope.peak_time_seconds = Some(block_seconds(peak_block));
    envelope.decay_20db_seconds = decay(block_powers, peak_block, peak_power * 1.0e-2);
    envelope.decay_40db_seconds = decay(block_powers, peak_block, active_power);
    envelope.active_duration_seconds = Some(frame_seconds(active_frames));
    (envelope, Some(active_power))
}

fn strongest_block(block_powers: &[f64]) -> Option<(usize, f64)> {
    block_powers
        .iter()
        .copied()
        .enumerate()
        .reduce(|peak, candidate| {
            if candidate.1 > peak.1 {
                candidate
            } else {
                peak
            }
        })
}

fn mean_square(samples: &[f64]) -> f64 {
    samples.iter().map(|sample| sample * sample).sum::<f64>() / samples.len() as f64
}

fn window_range(center: usize, window: usize, total: usize) -> std::ops::Range<usize> {
    let begin = center
        .saturating_sub(window / 2)
        .min(total.saturating_sub(window));
    begin..begin + window.min(total)
}

fn decay(block_powers: &[f64], peak_block: usize, threshold: f64) -> Option<f64> {
    let last_at_or_above = block_powers.iter().rposition(|&value| value >= threshold)?;
    let crossing = last_at_or_above + 1;
    (crossing < block_powers.len()).then(|| block_seconds(crossing - peak_block))
}

fn block_seconds(blocks: usize) -> f64 {
    frame_seconds(blocks * RMS_BLOCK)
}

fn frame_seconds(frames: usize) -> f64 {
    frames as f64 / f64::from(SUPPORTED_SAMPLE_RATE)
}

#[derive(Clone, Copy)]
struct FrameSpectrum {
    centroid: f64,
    rolloff: f64,
    flatness: f64,
}

#[derive(Default)]
struct FrameTransforms {
    bins: Vec<Complex>,
    hann: Vec<f64>,
    energy_prefix: Vec<f64>,
    correlations: Vec<f64>,
}

impl FrameTransforms {
    fn spectrum(&mut self, samples: &[f64]) -> Option<FrameSpectrum> {
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        if self.hann.len() != samples.len() {
            let length = samples.len() as f64;
            self.hann = (0..samples.len())
                .map(|i| 0.5 - 0.5 * (TAU * (i as f64 + 0.5) / length).cos())
                .collect();
        }
        self.bins.resize(SPECTRUM_WINDOW, Complex::default());
        self.bins.fill(Complex::default());
        for ((bin, &sample), &weight) in self.bins.iter_mut().zip(samples).zip(&self.hann) {
            bin.re = (sample - mean) * weight;
        }
        fft(&mut self.bins, false);
        let powers = &mut self.bins[1..=SPECTRUM_WINDOW / 2];
        for bin in powers.iter_mut() {
            bin.re = bin.re * bin.re + bin.im * bin.im;
        }
        powers.last_mut().unwrap().re *= 0.5;
        let max_power = powers.iter().map(|bin| bin.re).fold(0.0, f64::max);
        if max_power <= 0.0 {
            return None;
        }
        let mut power_sum = 0.0;
        let mut moment = 0.0;
        let mut log_sum = 0.0;
        for (i, bin) in powers.iter().enumerate() {
            let power = bin.re / max_power;
            power_sum += power;
            moment += (i + 1) as f64 * power;
            log_sum += power.max(1.0e-12).ln();
        }
        let mut cumulative = 0.0;
        let rolloff_bin = powers
            .iter()
            .take_while(|bin| {
                cumulative += bin.re / max_power;
                cumulative < power_sum * 0.85
            })
            .count()
            + 1;
        let bin_hz = f64::from(SUPPORTED_SAMPLE_RATE) / SPECTRUM_WINDOW as f64;
        let bin_count = powers.len() as f64;
        Some(FrameSpectrum {
            centroid: moment / power_sum * bin_hz,
            rolloff: rolloff_bin as f64 * bin_hz,
            flatness: ((log_sum / bin_count).exp() / (power_sum / bin_count)).min(1.0),
        })
    }

    fn pitch(&mut self, samples: &[f64]) -> Option<f64> {
        // Observe at least two periods, including for short finalized files.
        let last_lag = MAX_LAG.min(samples.len() / 2);
        if last_lag < MIN_LAG {
            return None;
        }
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        self.bins.resize(PITCH_FFT, Complex::default());
        self.bins.fill(Complex::default());
        self.energy_prefix.clear();
        self.energy_prefix.push(0.0);
        let mut energy = 0.0;
        for (bin, &sample) in self.bins.iter_mut().zip(samples) {
            bin.re = sample - mean;
            energy += bin.re * bin.re;
            self.energy_prefix.push(energy);
        }
        // Suppress periodicity estimates when AC energy is negligible compared with DC.
        if energy <= 1.0e-6 * mean * mean * samples.len() as f64 {
            return None;
        }
        // Zero padding makes these lags linear. The inverse power spectrum supplies the
        // cross-products, and the prefix sums normalize each pair of overlapping windows.
        fft(&mut self.bins, false);
        for bin in &mut self.bins {
            *bin = Complex {
                re: bin.re * bin.re + bin.im * bin.im,
                im: 0.0,
            };
        }
        fft(&mut self.bins, true);
        self.correlations.clear();
        for lag in MIN_LAG - 1..=last_lag + 1 {
            let left = self.energy_prefix[samples.len() - lag];
            let right = energy - self.energy_prefix[lag];
            let denominator = (left * right).sqrt();
            let correlation = if denominator > 0.0 {
                (self.bins[lag].re / denominator).clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.correlations.push(correlation);
        }
        let threshold = (0.9
            * self.correlations[1..self.correlations.len() - 1]
                .iter()
                .copied()
                .fold(0.0, f64::max))
        .max(0.8);
        let (index, peak) =
            self.correlations.windows(3).enumerate().find(|(_, peak)| {
                peak[1] >= threshold && peak[1] > peak[0] && peak[1] >= peak[2]
            })?;
        let left_drop = peak[1] - peak[0];
        let right_drop = peak[1] - peak[2];
        let offset = 0.5 * (left_drop - right_drop) / (left_drop + right_drop);
        let lag = ((index + MIN_LAG) as f64 + offset).clamp(MIN_LAG as f64, MAX_LAG as f64);
        Some(f64::from(SUPPORTED_SAMPLE_RATE) / lag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyze(samples: &[f64]) -> FinalizedSoundAnalysis {
        let mut analyzer = SoundAnalyzer::new(samples.len());
        for block in samples.chunks(RMS_BLOCK) {
            analyzer.push_block(block);
        }
        analyzer.finish()
    }

    #[test]
    fn exponential_decay_crossings_follow_the_known_time_constant() {
        let tau = 0.1;
        let delay_frames = 10 * RMS_BLOCK;
        let samples = (0_usize..24_000)
            .map(|frame| {
                frame.checked_sub(delay_frames).map_or(0.0, |frame| {
                    let t = frame_seconds(frame);
                    0.5 * (-t / tau).exp() * (TAU * 1000.0 * t).sin()
                })
            })
            .collect::<Vec<_>>();
        let envelope = analyze(&samples).envelope;
        assert_eq!(envelope.onset_seconds, Some(0.05));
        assert_eq!(envelope.peak_time_seconds, Some(0.05));
        let decay_20 = envelope.decay_20db_seconds.unwrap();
        assert!(
            (decay_20 - tau * 10.0_f64.ln()).abs() <= 0.005,
            "{decay_20}"
        );
        assert!(envelope.decay_40db_seconds.is_none());

        let mut samples = samples;
        samples.extend((24_000..36_000).map(|frame| {
            let t = frame_seconds(frame - delay_frames);
            0.5 * (-t / tau).exp() * (TAU * 1000.0 * t).sin()
        }));
        let envelope = analyze(&samples).envelope;
        let decay_40 = envelope.decay_40db_seconds.unwrap();
        assert!(
            (decay_40 - tau * 100.0_f64.ln()).abs() <= 0.005,
            "{decay_40}"
        );
        assert_eq!(envelope.active_duration_seconds, Some(decay_40));

        // A late echo invalidates the earlier crossings.
        samples[34_800..35_040].fill(0.2);
        let envelope = analyze(&samples).envelope;
        assert_eq!(envelope.decay_20db_seconds, Some(0.68));
        assert_eq!(envelope.decay_40db_seconds, Some(0.68));
        assert_eq!(envelope.active_duration_seconds, Some(0.47));
    }

    #[test]
    fn sine_sweep_tracks_fundamental_and_centroid() {
        let samples = (0..48_000)
            .map(|frame| {
                let t = frame_seconds(frame);
                0.5 * (TAU * (160.0 * t + 0.5 * 740.0 * t * t)).sin()
            })
            .collect::<Vec<_>>();
        let analysis = analyze(&samples);
        let pitch = analysis.pitch;
        assert!(
            (160.0..195.0).contains(&pitch.start_f0_hz.unwrap()),
            "{pitch:?}"
        );
        assert!(
            (865.0..900.0).contains(&pitch.end_f0_hz.unwrap()),
            "{pitch:?}"
        );
        assert!(
            (510.0..550.0).contains(&pitch.median_f0_hz.unwrap()),
            "{pitch:?}"
        );
        assert_eq!(pitch.voiced_fraction, Some(1.0));
        let spectrum = analysis.spectrum;
        let centroids = spectrum
            .centroid_series_hz
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(centroids.len(), 100);
        assert!(centroids.windows(2).all(|pair| pair[1] >= pair[0] - 1.0));
        assert!(centroids.last().unwrap() - centroids.first().unwrap() > 690.0);
        assert!((500.0..560.0).contains(&spectrum.centroid_mean_hz.unwrap()));
        assert!(spectrum.flatness_mean.unwrap() < 0.01);
    }

    #[test]
    fn white_noise_is_broadband_and_unvoiced() {
        let mut state = 0x8ac6_d1af_u32;
        let samples = (0..24_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                f64::from(state) / f64::from(u32::MAX) - 0.5
            })
            .collect::<Vec<_>>();
        let analysis = analyze(&samples);
        assert_eq!(analysis.pitch.voiced_fraction, Some(0.0));
        assert!(analysis.pitch.median_f0_hz.is_none());
        assert!(analysis.pitch.f0_series_hz.iter().all(Option::is_none));
        assert!((0.49..0.62).contains(&analysis.spectrum.flatness_mean.unwrap()));
        assert!((11_500.0..12_500.0).contains(&analysis.spectrum.centroid_mean_hz.unwrap()));
        assert!((19_500.0..21_300.0).contains(&analysis.spectrum.rolloff_85_mean_hz.unwrap()));
    }

    #[test]
    fn silence_and_near_silence_have_null_measurements() {
        for samples in [vec![], vec![0.0; 481], vec![0.000_01; 481]] {
            let analysis = analyze(&samples);
            assert!(analysis.values()[1..].iter().all(Option::is_none));
            assert_eq!(analysis.series_hop_seconds, 0.01);
            assert_eq!(
                analysis.pitch.f0_series_hz.len(),
                samples.len().div_ceil(480)
            );
            assert!(analysis.pitch.f0_series_hz.iter().all(Option::is_none));
            assert!(
                analysis
                    .spectrum
                    .centroid_series_hz
                    .iter()
                    .all(Option::is_none)
            );
        }
    }

    #[test]
    fn long_sparse_audio_retains_activity_in_bounded_buckets() {
        let mut samples = vec![0.0; 960_011];
        let start = 483_600;
        for (frame, sample) in samples[start..start + 2880].iter_mut().enumerate() {
            *sample = 0.5 * (TAU * 400.0 * frame_seconds(frame)).sin();
        }
        let analysis = analyze(&samples);
        assert_eq!(analysis.envelope.onset_seconds, Some(frame_seconds(start)));
        assert_eq!(analysis.envelope.active_duration_seconds, Some(0.06));
        assert!((399.0..401.0).contains(&analysis.pitch.median_f0_hz.unwrap()));
        assert_eq!(analysis.series_hop_seconds, 0.08);
        assert_eq!(analysis.pitch.f0_series_hz.len(), 251);
        assert_eq!(analysis.spectrum.centroid_series_hz.len(), 251);
        assert_eq!(
            analysis.pitch.f0_series_hz.iter().position(Option::is_some),
            Some(125)
        );
    }
}
