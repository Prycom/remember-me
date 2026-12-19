//! Local RNNoise plus a bounded, independent check for quiet voiced onsets.
use nnnoiseless::{DenoiseState, RnnModel};

// Keep the established model calibration: changing this also changes its masks.
const MODEL_SCALE: f32 = 4_096.0;

pub struct NoiseSuppressor {
    state: Option<Box<DenoiseState<'static>>>,
    dry_delay: [f32; 480],
    history: [f32; 160],
    aligned: Vec<f32>,
    speech_hold: u8,
    attack: u8,
    quiet_blocks: u16,
    dry_mix: f32,
    noise_rms: f32,
    background_mean: f32,
    background_variance: f32,
    background_age: u16,
    activity: f32,
    reference: f32,
    aggressiveness: u8,
    post: Option<Box<PostFilter>>,
}
impl Default for NoiseSuppressor {
    fn default() -> Self {
        Self {
            state: None,
            dry_delay: [0.0; 480],
            history: [0.0; 160],
            aligned: Vec::new(),
            speech_hold: 0,
            attack: 0,
            quiet_blocks: 0,
            dry_mix: 0.0,
            noise_rms: 0.0,
            background_mean: 0.0,
            background_variance: 0.0,
            background_age: 0,
            activity: 0.0,
            reference: 0.0,
            aggressiveness: 1,
            post: None,
        }
    }
}
impl NoiseSuppressor {
    pub fn reset(&mut self) {
        let aggressiveness = self.aggressiveness;
        *self = Self::default();
        self.aggressiveness = aggressiveness;
    }
    #[cfg(test)]
    pub fn aggressiveness(&self) -> u8 {
        self.aggressiveness
    }
    /// 1 = RNNoise only (fastest), 2 = moderate spectral post-filter,
    /// 3 = strong post-filter with lower dry mix. Resets filter state on change.
    pub fn set_aggressiveness(&mut self, level: u8) {
        let level = level.clamp(1, 3);
        if level != self.aggressiveness {
            self.aggressiveness = level;
            self.post = None;
        }
    }
    pub fn activity_level(&self) -> f32 {
        self.activity
    }
    pub fn reference_rms(&self) -> f32 {
        self.reference
    }
    pub fn aligned_input(&self) -> &[f32] {
        &self.aligned
    }

    /// Probability is advisory: weak RNNoise confidence must not veto a voiced
    /// onset. All evidence and the dry path refer to the same delayed samples.
    /// Disabled mode is bit-exact. Steady-state processing allocates nothing.
    pub fn process(&mut self, samples: &mut [f32], enabled: bool) -> Option<f32> {
        if !enabled {
            if self.state.is_some() {
                self.reset();
            }
            return None;
        }
        debug_assert_eq!(samples.len() % DenoiseState::FRAME_SIZE, 0);
        self.aligned.resize(samples.len(), 0.0);
        if self.state.is_none() {
            self.state = Some(DenoiseState::from_model(
                RnnModel::from_static_bytes(include_bytes!("../assets/voice.rnn"))
                    .expect("bundled voice model"),
            ));
        }
        let mut probability = 0.0_f32;
        let mut reference_energy = 0.0;
        let mut activity_energy = 0.0;
        let mut input = [0.0; 480];
        let mut output = [0.0; 480];
        for (block, chunk) in samples.chunks_exact_mut(480).enumerate() {
            for (dst, src) in input.iter_mut().zip(chunk.iter()) {
                *dst = if src.is_finite() {
                    src.clamp(-8.0, 8.0) * MODEL_SCALE
                } else {
                    0.0
                };
            }
            // RNNoise does not update its GRU on digital silence. Clear a
            // previous background's recurrent context after a quiet pause.
            if input.iter().all(|s| s.abs() < MODEL_SCALE * 0.00002) {
                self.quiet_blocks = self.quiet_blocks.saturating_add(1);
                if self.quiet_blocks == 50 {
                    self.state = Some(DenoiseState::from_model(
                        RnnModel::from_static_bytes(include_bytes!("../assets/voice.rnn"))
                            .expect("bundled voice model"),
                    ));
                }
            } else {
                self.quiet_blocks = 0;
            }
            let p = self
                .state
                .as_mut()
                .unwrap()
                .process_frame(&mut output, &input);
            probability = probability.max(p);
            let raw = (self.dry_delay.iter().map(|s| s * s).sum::<f32>() / 480.0).sqrt();
            let wet = (output
                .iter()
                .filter(|s| s.is_finite())
                .map(|s| (s / MODEL_SCALE).powi(2))
                .sum::<f32>()
                / 480.0)
                .sqrt();
            let retention = wet / raw.max(1e-9);
            // A disappearing fan must not leave a stale high floor that rejects
            // the next quiet reply. This path can only lower the estimate.
            if raw < self.noise_rms {
                let rate = if raw < self.noise_rms * 0.5 {
                    0.2
                } else {
                    0.005
                };
                self.noise_rms += (raw - self.noise_rms) * rate;
            }

            // A fan/hum may be periodic too. Learn an uncertain but sustained,
            // stationary background over 600 ms, never from a short answer.
            if self.background_mean == 0.0 {
                self.background_mean = raw;
            }
            let delta = raw - self.background_mean;
            self.background_mean += delta * 0.02;
            self.background_variance += (delta * delta - self.background_variance) * 0.02;
            let stationary = self.background_variance.sqrt() < self.background_mean * 0.35;
            if p >= 0.15 || raw < 0.00005 {
                self.background_age = 0;
            } else if stationary {
                self.background_age = (self.background_age + 1).min(200);
            } else {
                self.background_age = self.background_age.saturating_sub(4);
            }
            if self.background_age >= 60 && stationary && p < 0.15 {
                self.noise_rms = self.noise_rms.max(self.background_mean * 0.85);
            }

            self.history.copy_within(80..160, 0);
            for (dst, group) in self.history[80..]
                .iter_mut()
                .zip(self.dry_delay.chunks_exact(6))
            {
                *dst = group.iter().sum::<f32>() / 6.0;
            }
            // Skip the autocorrelation work on a confidently classified frame
            // or a strongly suppressed background. 8 kHz / 20 ms history.
            let periodicity = if p < 0.35 && raw > 0.0001 && retention > 0.04 {
                periodicity(&self.history)
            } else {
                0.0
            };
            let tonal = ((periodicity - 0.35) / 0.3).clamp(0.0, 1.0);
            let retained = ((retention - 0.04) / 0.10).clamp(0.0, 1.0);
            let snr = if self.noise_rms > 0.00001 {
                ((raw / self.noise_rms - 1.3) / 1.7).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let evidence = ((p - 0.025) / 0.25)
                .clamp(0.0, 1.0)
                .max(tonal * retained * snr);
            // Do not learn rejected, but periodic, speech as the noise floor.
            if self.background_age >= 30
                && stationary
                && p < 0.05
                && periodicity < 0.35
                && retention < 0.08
            {
                if self.noise_rms == 0.0 {
                    self.noise_rms = raw;
                } else {
                    self.noise_rms +=
                        (raw - self.noise_rms) * if raw < self.noise_rms { 0.1 } else { 0.005 };
                }
            }
            self.attack = if evidence >= 0.25 {
                (self.attack + 1).min(3)
            } else {
                self.attack.saturating_sub(1)
            };
            let voiced_onset = periodicity > 0.6 && evidence > 0.15 && snr > 0.5;
            let detected = self.attack >= 2 || p >= 0.6 || voiced_onset;
            if detected {
                self.speech_hold = 20;
            } else {
                self.speech_hold = self.speech_hold.saturating_sub(1);
            }
            reference_energy += raw * raw * 480.0;
            let activity_weight = if detected { 1.0 } else { 0.0 };
            activity_energy += raw * raw * activity_weight * activity_weight * 480.0;
            let dry_base = match self.aggressiveness {
                1 => 0.35,
                2 => 0.25,
                _ => 0.15,
            };
            let target = if self.speech_hold > 0 {
                // Keep the established cleaning during confident speech. Add
                // protection only for an independently verified weak onset.
                dry_base + 0.15 * tonal * retained * snr
            } else {
                0.0
            };
            let step = (target - self.dry_mix) / 480.0;
            let post_speech = self.speech_hold > 0;
            for (i, (dst, wet)) in chunk.iter_mut().zip(output).enumerate() {
                self.dry_mix += step;
                let dry = self.dry_delay[i];
                self.aligned[block * 480 + i] = dry;
                self.dry_delay[i] = input[i] / MODEL_SCALE;
                let wet = if wet.is_finite() {
                    wet / MODEL_SCALE
                } else {
                    0.0
                };
                *dst = wet * (1.0 - self.dry_mix) + dry * self.dry_mix;
            }
            self.dry_mix = target;
            if self.aggressiveness >= 2 {
                let post = self
                    .post
                    .get_or_insert_with(|| Box::new(PostFilter::default()));
                post.process(chunk, self.aggressiveness, post_speech);
            }
        }
        self.reference = (reference_energy / samples.len().max(1) as f32).sqrt();
        self.activity = (activity_energy / samples.len().max(1) as f32).sqrt();
        Some(probability)
    }
}

/// Overlap-add STFT Wiener post-filter after RNNoise. 960-sample sqrt-Hann
/// window, 480-sample hop, 1024-point FFT; adds 10 ms of latency when enabled
/// at aggressiveness 2 or 3. Steady-state processing allocates nothing.
struct PostFilter {
    window: [f32; 960],
    history: [f32; 480],
    overlap: [f32; 480],
    noise: [f32; 513],
    prev_gain: [f32; 513],
    initialized: bool,
}
impl Default for PostFilter {
    fn default() -> Self {
        let mut window = [0.0_f32; 960];
        for (i, value) in window.iter_mut().enumerate() {
            *value = (std::f32::consts::PI * (i as f32 + 0.5) / 960.0).sin();
        }
        Self {
            window,
            history: [0.0; 480],
            overlap: [0.0; 480],
            noise: [0.0; 513],
            prev_gain: [1.0; 513],
            initialized: false,
        }
    }
}
impl PostFilter {
    fn process(&mut self, block: &mut [f32], level: u8, speech: bool) {
        debug_assert_eq!(block.len(), 480);
        let mut incoming = [0.0_f32; 480];
        incoming.copy_from_slice(block);
        let mut re = [0.0_f32; 1024];
        let mut im = [0.0_f32; 1024];
        for i in 0..480 {
            re[i] = self.history[i] * self.window[i];
            re[i + 480] = incoming[i] * self.window[i + 480];
        }
        fft(&mut re, &mut im, false);
        let over = if level >= 3 { 2.0 } else { 1.25 };
        let floor = if level >= 3 { 0.07 } else { 0.25 };
        for k in 0..513 {
            let power = re[k] * re[k] + im[k] * im[k] + 1e-12;
            if !self.initialized {
                // Start below the observed frame so a call that begins with
                // speech is not immediately attenuated; background tracking
                // catches up within a fraction of a second.
                self.noise[k] = power * 0.15;
            } else if !speech {
                let rate = if power < self.noise[k] { 0.2 } else { 0.04 };
                self.noise[k] += (power - self.noise[k]) * rate;
            }
            self.noise[k] = self.noise[k].max(1e-12);
            let snr = power / self.noise[k];
            let desired = ((snr - over) / snr).clamp(floor, 1.0);
            let gain = (self.prev_gain[k] * 0.55 + desired * 0.45).clamp(floor, 1.0);
            self.prev_gain[k] = gain;
            re[k] *= gain;
            im[k] *= gain;
        }
        self.initialized = true;
        fft(&mut re, &mut im, true);
        for i in 0..480 {
            let out = self.overlap[i] + re[i] * self.window[i];
            self.overlap[i] = re[i + 480] * self.window[i + 480];
            block[i] = if out.is_finite() { out } else { 0.0 };
        }
        self.history = incoming;
    }
}

fn fft(re: &mut [f32; 1024], im: &mut [f32; 1024], inverse: bool) {
    let mut j = 0usize;
    for i in 1..1024 {
        let mut bit = 512usize;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= 1024 {
        let angle = if inverse {
            2.0 * std::f32::consts::PI
        } else {
            -2.0 * std::f32::consts::PI
        } / len as f32;
        let (wlen_re, wlen_im) = (angle.cos(), angle.sin());
        let half = len / 2;
        for start in (0..1024).step_by(len) {
            let (mut w_re, mut w_im) = (1.0_f32, 0.0_f32);
            for k in 0..half {
                let a = start + k;
                let b = a + half;
                let t_re = w_re * re[b] - w_im * im[b];
                let t_im = w_re * im[b] + w_im * re[b];
                re[b] = re[a] - t_re;
                im[b] = im[a] - t_im;
                re[a] += t_re;
                im[a] += t_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
        }
        len <<= 1;
    }
    if inverse {
        for i in 0..1024 {
            re[i] /= 1024.0;
            im[i] /= 1024.0;
        }
    }
}

fn periodicity(samples: &[f32; 160]) -> f32 {
    // Whiten first: a slowly changing fan/AR noise is correlated at short
    // lags too. Pre-emphasis removes that slope before measuring coherence.
    let mut whitened = [0.0_f32; 160];
    for i in 1..160 {
        whitened[i] = samples[i] - 0.95 * samples[i - 1];
    }
    let mut best = 0.0_f32;
    for lag in 12..80 {
        let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
        for (a, b) in whitened[1..].iter().zip(whitened[1 + lag..].iter()) {
            ab += a * b;
            aa += a * a;
            bb += b * b;
        }
        best = best.max(ab / (aa * bb).sqrt().max(1e-12));
    }
    best
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    include!("noise_regressions.rs");

    fn noise_frame(seed: &mut u32) -> Vec<f32> {
        (0..960)
            .map(|_| {
                let mut noise = 0.0;
                for _ in 0..4 {
                    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    noise += (*seed as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32;
                }
                noise * 0.0075
            })
            .collect()
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    pub fn reference_speech() -> Vec<f32> {
        let wav = include_bytes!("../tests/fixtures/jfk.wav");
        let mut cursor = 12;
        let data = loop {
            let size = u32::from_le_bytes(wav[cursor + 4..cursor + 8].try_into().unwrap()) as usize;
            if &wav[cursor..cursor + 4] == b"data" {
                break &wav[cursor + 8..cursor + 8 + size];
            }
            cursor += 8 + size + size % 2;
        };
        let pcm: Vec<_> = data
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes(b.try_into().unwrap()) as f32 / 32768.0)
            .collect();
        // The fixture is 16 kHz. Linear interpolation to the engine's 48 kHz.
        pcm.windows(2)
            .flat_map(|s| [s[0], (2.0 * s[0] + s[1]) / 3.0, (s[0] + 2.0 * s[1]) / 3.0])
            .collect()
    }

    #[test]
    fn clean_speech_preserves_level_and_quiet_syllables_across_input_levels() {
        let speech = reference_speech();
        let original_rms = rms(&speech);
        for target in [0.001, 0.002, 0.006, 0.02, 0.06] {
            let mut suppressor = NoiseSuppressor::default();
            let input: Vec<_> = speech.iter().map(|s| s * target / original_rms).collect();
            let mut output = Vec::new();
            for frame in input.chunks_exact(960) {
                let mut frame = frame.to_vec();
                suppressor.process(&mut frame, true);
                output.extend(frame);
            }
            let ratio = rms(&output) / target;
            assert!(
                (0.78..1.1).contains(&ratio),
                "input {target}: retained {ratio}"
            );
            // Compare aligned 100 ms syllables, rather than masking lost words
            // behind a single average over the whole recording. Exclude the
            // final second of recording tail/background rather than speech.
            let mut retained = 0;
            let mut active = 0;
            let mut envelopes = Vec::new();
            for start in (4_800..output.len() - 48_000).step_by(4_800) {
                let before = rms(&input[start..start + 4_800]);
                if before > target * 0.2 {
                    active += 1;
                    let after = rms(&output[start + 480..start + 5_280]);
                    envelopes.push((before, after));
                    if after / before > 0.5 {
                        retained += 1;
                    }
                }
            }
            envelopes.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            let quarter = envelopes.len() / 4;
            let average = |part: &[(f32, f32)]| -> (f32, f32) {
                let input = part.iter().map(|p| p.0).sum::<f32>();
                let output = part.iter().map(|p| p.1).sum::<f32>();
                (input, output)
            };
            let quiet = average(&envelopes[..quarter]);
            let loud = average(&envelopes[envelopes.len() - quarter..]);
            let dynamics_change = 20.0 * ((loud.1 / quiet.1) / (loud.0 / quiet.0)).log10();
            assert!(
                dynamics_change.abs() < 3.0,
                "dynamic range changed by {dynamics_change} dB at {target}"
            );
            println!("clean {target}: retained level {ratio:.3}, syllables {retained}/{active}");
            assert!(
                retained * 100 >= active * 95,
                "lost syllables at {target}: {retained}/{active}"
            );
        }
    }

    #[test]
    fn actual_speech_survives_while_noise_and_key_clicks_are_reduced() {
        let speech = reference_speech();
        let speech_rms = rms(&speech);
        let mut suppressor = NoiseSuppressor::default();
        let mut seed = 42;
        let mut noisy = Vec::new();
        let mut clean = Vec::new();
        let mut output = Vec::new();
        for block in 0..(speech.len() / 960 + 100) {
            let mut frame = noise_frame(&mut seed);
            for (i, sample) in frame.iter_mut().enumerate() {
                let signal = if block >= 50 {
                    speech.get((block - 50) * 960 + i).copied().unwrap_or(0.0) * 0.04 / speech_rms
                } else {
                    0.0
                };
                // Short broadband transients approximate key switch impacts.
                if block % 13 == 0 && i < 180 {
                    *sample *= 8.0 * (1.0 - i as f32 / 180.0);
                }
                clean.push(signal);
                *sample += signal;
            }
            noisy.extend_from_slice(&frame);
            suppressor.process(&mut frame, true);
            output.extend(frame);
        }
        let delay = DenoiseState::FRAME_SIZE;
        let length = clean.len() - delay;
        let noise_region = 20 * 960..45 * 960;
        let noise_reduction =
            20.0 * (rms(&output[noise_region.clone()]) / rms(&noisy[noise_region])).log10();
        let voice_region = 60 * 960..length - 60 * 960;
        let voice_gain = rms(&output[voice_region.start + delay..voice_region.end + delay])
            / rms(&clean[voice_region.clone()]);
        // Scale-invariant projection SNR accounts for benign level changes.
        let projection_snr = |signal: &[f32]| {
            let reference = &clean[voice_region.clone()];
            let scale = reference
                .iter()
                .zip(signal)
                .map(|(a, b)| a * b)
                .sum::<f32>()
                / reference.iter().map(|a| a * a).sum::<f32>();
            let error = reference
                .iter()
                .zip(signal)
                .map(|(a, b)| (b - scale * a).powi(2))
                .sum::<f32>();
            10.0 * ((scale * scale * reference.iter().map(|a| a * a).sum::<f32>()) / error).log10()
        };
        let before = projection_snr(&noisy[voice_region.clone()]);
        let after = projection_snr(&output[voice_region.start + delay..voice_region.end + delay]);
        println!(
            "noise {noise_reduction:.1} dB, speech gain {voice_gain:.2}, noisy SI-SNR {before:.1} dB -> {after:.1} dB"
        );
        assert!(noise_reduction < -12.0);
        assert!(
            voice_gain > 0.4 && voice_gain < 1.2,
            "speech lost or amplified: {voice_gain}"
        );
        assert!(
            after > before + 2.0,
            "did not improve speech/noise separation"
        );
    }

    #[test]
    fn stationary_noise_is_reduced_without_turning_up_the_input() {
        let mut suppressor = NoiseSuppressor::default();
        let mut seed = 17;
        let mut input_power = 0.0;
        let mut output_power = 0.0;
        for i in 0..200 {
            let mut frame = noise_frame(&mut seed);
            let before = rms(&frame);
            suppressor.process(&mut frame, true);
            assert!(frame.iter().all(|s| s.is_finite()));
            if i >= 100 {
                input_power += before * before;
                output_power += rms(&frame).powi(2);
            }
        }
        let reduction = 10.0 * (output_power / input_power).log10();
        assert!(
            reduction < -12.0,
            "stationary noise reduction only {reduction:.1} dB"
        );
    }

    #[test]
    fn disabled_is_bit_exact_and_releases_stream_state() {
        let mut suppressor = NoiseSuppressor::default();
        let mut seed = 4;
        let original = noise_frame(&mut seed);
        let mut frame = original.clone();
        assert_eq!(suppressor.process(&mut frame, false), None);
        assert_eq!(frame, original);
        assert!(suppressor.state.is_none());
        suppressor.process(&mut frame, true);
        assert!(suppressor.state.is_some());
        frame.copy_from_slice(&original);
        suppressor.process(&mut frame, false);
        assert_eq!(frame, original);
        assert!(suppressor.state.is_none());
    }

    #[test]
    fn spectral_post_filter_levels_reduce_residual_noise_and_keep_clean_speech() {
        for level in [2, 3] {
            let mut suppressor = NoiseSuppressor::default();
            suppressor.set_aggressiveness(level);
            assert_eq!(suppressor.aggressiveness(), level);
            let mut seed = 19;
            let mut input_power = 0.0;
            let mut output_power = 0.0;
            for i in 0..260 {
                let mut frame = noise_frame(&mut seed);
                let before = rms(&frame);
                suppressor.process(&mut frame, true);
                assert!(frame.iter().all(|s| s.is_finite()));
                if i >= 120 {
                    input_power += before * before;
                    output_power += rms(&frame).powi(2);
                }
            }
            let reduction = 10.0 * (output_power / input_power).log10();
            assert!(
                reduction < -18.0,
                "post-filter level {level} reduction only {reduction:.1} dB"
            );
            assert!(
                suppressor.post.as_ref().is_some_and(|post| post.initialized),
                "post-filter was not engaged for level {level}"
            );
            // Clean speech must survive the extra 10 ms STFT delay.
            let speech = reference_speech();
            let target = 0.01;
            let original_rms = rms(&speech);
            let input: Vec<_> = speech
                .iter()
                .map(|s| s * target / original_rms)
                .collect();
            let mut suppressor = NoiseSuppressor::default();
            suppressor.set_aggressiveness(level);
            let mut output = Vec::new();
            for frame in input.chunks_exact(960) {
                let mut frame = frame.to_vec();
                suppressor.process(&mut frame, true);
                output.extend(frame);
            }
            let delay = DenoiseState::FRAME_SIZE + 480;
            let ratio = rms(&output[delay..]) / rms(&input[..input.len() - delay]);
            assert!(
                (0.7..1.15).contains(&ratio),
                "level {level} clean speech ratio {ratio}"
            );
        }
    }

    #[test]
    fn fft_roundtrip_is_exact_within_float_precision() {
        let mut re = [0.0f32; 1024];
        let mut im = [0.0f32; 1024];
        let original: Vec<f32> = (0..1024)
            .map(|i| ((i as f32) * 0.13).sin() + 0.4 * ((i as f32) * 0.31).cos())
            .collect();
        re.copy_from_slice(&original);
        fft(&mut re, &mut im, false);
        fft(&mut re, &mut im, true);
        for (actual, expected) in re.iter().zip(&original) {
            assert!((actual - expected).abs() < 1e-3, "{actual} vs {expected}");
        }
        assert!(im.iter().all(|v| v.abs() < 1e-3));
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "manual denoiser CPU and RSS measurement in a release build"]
    fn denoiser_cpu_and_memory() {
        fn rss_kib() -> usize {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .find_map(|line| {
                    line.strip_prefix("VmRSS:")
                        .and_then(|v| v.split_whitespace().next())
                        .and_then(|v| v.parse().ok())
                })
                .unwrap()
        }
        fn cpu_seconds() -> f64 {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) },
                0
            );
            ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9
        }
        let before = rss_kib();
        let mut suppressor = NoiseSuppressor::default();
        let mut seed = 4;
        let mut input = noise_frame(&mut seed);
        for (i, s) in input.iter_mut().enumerate() {
            for h in 1..=8 {
                *s += 0.04 / h as f32
                    * (i as f32 * 135.0 * h as f32 * std::f32::consts::TAU / 48_000.0).sin();
            }
        }
        let mut frame = input.clone();
        for _ in 0..30 {
            frame.copy_from_slice(&input);
            suppressor.process(&mut frame, true);
        }
        let extra_rss = rss_kib().saturating_sub(before);
        let start = cpu_seconds();
        for _ in 0..5000 {
            frame.copy_from_slice(&input);
            suppressor.process(std::hint::black_box(&mut frame), true);
            std::hint::black_box(&frame);
        }
        println!(
            "RNNoise: {:.3} s thread CPU / 100 s audio; RSS delta {extra_rss} KiB; stream struct {} bytes",
            cpu_seconds() - start,
            std::mem::size_of::<DenoiseState>()
        );
    }
}
