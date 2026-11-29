use super::{db_gain, program::GateMode};

/// Envelope and gain state for one linked-stereo compressor.
#[derive(Debug, Clone)]
pub(super) struct CompressorState {
    envelope: f64,
    gain: f64,
    gain_reduction_db: f32,
}

impl CompressorState {
    pub(super) const fn new() -> Self {
        Self {
            envelope: 0.0,
            gain: 1.0,
            gain_reduction_db: 0.0,
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn process(
        &mut self,
        sample: [f32; 2],
        sidechain: Option<[f32; 2]>,
        threshold: f64,
        ratio: f64,
        attack: f64,
        release: f64,
        knee: f64,
        makeup: f64,
        mix: f64,
        rms: bool,
        sample_rate: u32,
    ) -> [f32; 2] {
        let detector_sample = sidechain.unwrap_or(sample);
        let detector = if rms {
            ((f64::from(detector_sample[0]).powi(2) + f64::from(detector_sample[1]).powi(2)) * 0.5)
                .sqrt()
        } else {
            f64::from(detector_sample[0].abs().max(detector_sample[1].abs()))
        };
        let attack_coefficient = time_coefficient(attack, sample_rate);
        let release_coefficient = time_coefficient(release, sample_rate);
        let coefficient = if detector > self.envelope {
            attack_coefficient
        } else {
            release_coefficient
        };
        self.envelope = detector + coefficient * (self.envelope - detector);
        let level_db = 20.0 * self.envelope.max(1.0e-12).log10();
        let compressed_over = compressor_curve_reduction_db(level_db, threshold, ratio, knee);
        self.gain = f64::from(db_gain(-compressed_over));
        self.gain_reduction_db = compressed_over as f32;
        let mix = mix.clamp(0.0, 1.0) as f32;
        let wet_gain = self.gain as f32 * db_gain(makeup);
        [
            sample[0] + (sample[0] * wet_gain - sample[0]) * mix,
            sample[1] + (sample[1] * wet_gain - sample[1]) * mix,
        ]
    }

    pub(super) const fn gain_reduction_db(&self) -> f32 {
        self.gain_reduction_db
    }
}

/// Detector, Schmitt, hold, and gain state for one linked-stereo gate/expander.
#[derive(Debug, Clone)]
pub(super) struct GateState {
    gain: f64,
    open: bool,
    hold_remaining: u32,
    gain_reduction_db: f32,
}

impl GateState {
    pub(super) const fn new() -> Self {
        Self {
            gain: 1.0,
            open: true,
            hold_remaining: 0,
            gain_reduction_db: 0.0,
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn process(
        &mut self,
        sample: [f32; 2],
        sidechain: Option<[f32; 2]>,
        mode: GateMode,
        threshold_db: f64,
        ratio: f64,
        attack_seconds: f64,
        hold_seconds: f64,
        release_seconds: f64,
        range_db: f64,
        hysteresis_db: f64,
        rms: bool,
        mix: f64,
        sample_rate: u32,
    ) -> [f32; 2] {
        let detector_sample = sidechain.unwrap_or(sample);
        let detector = if rms {
            ((f64::from(detector_sample[0]).powi(2) + f64::from(detector_sample[1]).powi(2)) * 0.5)
                .sqrt()
        } else {
            f64::from(detector_sample[0].abs().max(detector_sample[1].abs()))
        };
        let level_db = 20.0 * detector.max(1.0e-12).log10();
        let hold_frames = (hold_seconds.clamp(0.0, 2.0) * f64::from(sample_rate))
            .round()
            .min(f64::from(u32::MAX)) as u32;
        if level_db >= threshold_db {
            self.open = true;
            self.hold_remaining = hold_frames;
        } else if level_db > threshold_db - hysteresis_db.clamp(0.0, 24.0) {
            if self.open {
                self.hold_remaining = hold_frames;
            }
        } else if self.open {
            if self.hold_remaining == 0 {
                self.open = false;
            } else {
                self.hold_remaining -= 1;
            }
        }

        let range_db = range_db.clamp(0.0, 96.0);
        let reduction_db = if self.open {
            0.0
        } else {
            match mode {
                GateMode::Gate => range_db,
                GateMode::Expander => ((threshold_db - level_db).max(0.0)
                    * (ratio.clamp(1.0, 20.0) - 1.0))
                    .min(range_db),
            }
        };
        let target_gain = f64::from(db_gain(-reduction_db));
        let coefficient = if target_gain > self.gain {
            time_coefficient(attack_seconds, sample_rate)
        } else {
            time_coefficient(release_seconds, sample_rate)
        };
        self.gain = target_gain + coefficient * (self.gain - target_gain);
        self.gain_reduction_db = (-20.0 * self.gain.max(1.0e-12).log10()) as f32;
        let mix = mix.clamp(0.0, 1.0) as f32;
        let wet_gain = self.gain as f32;
        [
            sample[0] + (sample[0] * wet_gain - sample[0]) * mix,
            sample[1] + (sample[1] * wet_gain - sample[1]) * mix,
        ]
    }

    pub(super) const fn gain_reduction_db(&self) -> f32 {
        self.gain_reduction_db
    }

    #[cfg(test)]
    pub(super) const fn is_open(&self) -> bool {
        self.open
    }
}

pub(super) const TRANSIENT_SHAPER_WORK_UNITS: u64 = 48;

const TRANSIENT_GAIN_SMOOTH_SECONDS: f64 = 0.001;
// Well below the smallest input sample, even after one follower step.
const TRANSIENT_ENVELOPE_FLOOR: f64 = 1.0e-60;

/// Linked differential envelopes and smoothed applied gain for a transient shaper.
#[derive(Debug, Clone)]
pub(super) struct TransientShaperState {
    fast_envelope: f64,
    slow_envelope: f64,
    gain: Option<f64>,
    gain_coefficient: f64,
}

impl TransientShaperState {
    pub(super) fn new(sample_rate: u32) -> Self {
        Self {
            fast_envelope: 0.0,
            slow_envelope: 0.0,
            gain: None,
            gain_coefficient: time_coefficient(TRANSIENT_GAIN_SMOOTH_SECONDS, sample_rate),
        }
    }

    pub(super) fn reset(&mut self) {
        self.fast_envelope = 0.0;
        self.slow_envelope = 0.0;
        self.gain = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn process(
        &mut self,
        sample: [f32; 2],
        attack_db: f64,
        sustain_db: f64,
        fast_seconds: f64,
        slow_seconds: f64,
        mix: f64,
        output_db: f64,
        sample_rate: u32,
    ) -> [f32; 2] {
        let detector = f64::from(sample[0].abs().max(sample[1].abs()));
        self.fast_envelope = follow(self.fast_envelope, fast_seconds, detector, sample_rate);
        self.slow_envelope = follow(self.slow_envelope, slow_seconds, detector, sample_rate);
        let difference = (self.fast_envelope - self.slow_envelope)
            / self
                .fast_envelope
                .max(self.slow_envelope)
                .max(TRANSIENT_ENVELOPE_FLOOR);
        let shape_db = attack_db * difference.max(0.0) + sustain_db * (-difference).max(0.0);
        let wet_gain = f64::from(db_gain(shape_db));
        let output_gain = f64::from(db_gain(output_db));
        let target_gain = (1.0 + mix * (wet_gain - 1.0)) * output_gain;
        let gain =
            target_gain + self.gain_coefficient * (self.gain.unwrap_or(output_gain) - target_gain);
        self.gain = Some(gain);

        // Apply one positive gain to both channels. Clamp only at the float limit.
        let limit = f64::from(f32::MAX);
        sample.map(|value| (f64::from(value) * gain).clamp(-limit, limit) as f32)
    }
}

fn follow(envelope: f64, seconds: f64, detector: f64, sample_rate: u32) -> f64 {
    let coefficient = time_coefficient(seconds, sample_rate);
    let next = coefficient * envelope + (1.0 - coefficient) * detector;
    if next < TRANSIENT_ENVELOPE_FLOOR {
        0.0
    } else {
        next
    }
}

pub(super) fn time_coefficient(seconds: f64, sample_rate: u32) -> f64 {
    (-1.0 / (seconds.max(1.0e-6) * f64::from(sample_rate))).exp()
}

pub(super) fn compressor_curve_reduction_db(
    level_db: f64,
    threshold: f64,
    ratio: f64,
    knee: f64,
) -> f64 {
    let ratio = ratio.max(1.0);
    let knee = knee.max(0.0);
    let slope = 1.0 - 1.0 / ratio;
    let over = level_db - threshold;
    if knee == 0.0 || over >= knee * 0.5 {
        over.max(0.0) * slope
    } else if over <= -knee * 0.5 {
        0.0
    } else {
        let transition = over + knee * 0.5;
        transition * transition * slope / (2.0 * knee)
    }
}
