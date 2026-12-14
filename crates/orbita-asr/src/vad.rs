//! Streaming VAD buffer, ported from `asr_core/processors/vad_processor.py`.
//!
//! TEN VAD is behind [`VadDetector`] (see [`crate::ten_vad`]); the energy
//! detector remains an explicit fallback for hosts without the native
//! library. The buffer also ports qsg's energy gate: after VAD extraction,
//! segments quieter than `peak_segment_rms * ratio` (capped at
//! `energy_gate_max_rms` raw int16 RMS) are dropped, so amplified room noise
//! does not keep an utterance open.

pub const HOP_SIZE: usize = 256;
pub const SAMPLE_RATE: usize = 16_000;

#[derive(Debug, Clone)]
pub struct VoiceSegment {
    pub start_sample: usize,
    pub end_sample: usize,
    pub audio: Vec<i16>,
}

/// qsg's `VAD_ENERGY_GATE_RATIO` / `VAD_ENERGY_GATE_MAX_RMS` pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EnergyGate {
    pub ratio: f32,
    /// Cap in raw int16 RMS, not normalized float. 900 is the stand value.
    pub max_rms: f32,
}

impl Default for EnergyGate {
    fn default() -> Self {
        Self {
            ratio: 0.0,
            max_rms: 900.0,
        }
    }
}

/// qsg's `VAD_ENERGY_FALLBACK_*` settings, used when VAD finds no segment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EnergyFallback {
    pub enabled: bool,
    pub min_rms: f32,
    pub min_peak: f32,
}

impl Default for EnergyFallback {
    fn default() -> Self {
        Self {
            enabled: true,
            min_rms: 0.06,
            min_peak: 0.25,
        }
    }
}

pub trait VadDetector: Send {
    /// Return `(speech_probability, speech_flag)` for one 16 kHz frame.
    fn process(&mut self, frame: &[i16]) -> (f32, bool);
}

#[derive(Debug, Clone)]
pub struct EnergyVad {
    threshold: f32,
}

impl EnergyVad {
    pub fn new(threshold: f32) -> Self {
        Self { threshold }
    }
}

impl VadDetector for EnergyVad {
    fn process(&mut self, frame: &[i16]) -> (f32, bool) {
        if frame.is_empty() {
            return (0.0, false);
        }
        let sum: f64 = frame
            .iter()
            .map(|sample| {
                let value = *sample as f64 / 32768.0;
                value * value
            })
            .sum();
        let rms = (sum / frame.len() as f64).sqrt() as f32;
        (rms.min(1.0), rms >= self.threshold)
    }
}

/// Frame-level segmentation on the detector's 16 kHz timeline.
pub fn detect_segments(
    detector: &mut dyn VadDetector,
    audio: &[i16],
    min_speech_ms: u64,
    min_silence_ms: u64,
    sample_rate: usize,
) -> Vec<(usize, usize)> {
    if audio.is_empty() {
        return Vec::new();
    }

    let min_speech_samples = (min_speech_ms as usize * sample_rate) / 1000;
    let min_silence_samples = (min_silence_ms as usize * sample_rate) / 1000;
    let mut speech_start: Option<usize> = None;
    let mut silence_start: Option<usize> = None;
    let mut segments = Vec::new();

    let mut frame_start = 0;
    while frame_start < audio.len() {
        let mut frame = [0_i16; HOP_SIZE];
        let available = (audio.len() - frame_start).min(HOP_SIZE);
        frame[..available].copy_from_slice(&audio[frame_start..frame_start + available]);

        let (_, speech) = detector.process(&frame);
        let frame_end = (frame_start + HOP_SIZE).min(audio.len());

        if speech {
            if speech_start.is_none() {
                speech_start = Some(frame_start);
            }
            silence_start = None;
        } else if let Some(start) = speech_start {
            let silence = *silence_start.get_or_insert(frame_start);
            if frame_end - silence >= min_silence_samples {
                if silence - start >= min_speech_samples {
                    segments.push((start, silence));
                }
                speech_start = None;
                silence_start = None;
            }
        }

        frame_start += HOP_SIZE;
    }

    if let Some(start) = speech_start {
        let end = silence_start.unwrap_or(audio.len());
        if end - start >= min_speech_samples {
            segments.push((start, end));
        }
    }

    segments
}

fn rms_and_peak(audio: &[i16]) -> (f32, f32) {
    if audio.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum = 0.0_f64;
    let mut peak = 0.0_f32;
    for sample in audio {
        let value = (*sample as f32 / 32768.0).abs();
        peak = peak.max(value);
        sum += (value as f64) * (value as f64);
    }
    ((sum / audio.len() as f64).sqrt() as f32, peak)
}

pub fn energy_fallback_segment(
    audio: &[i16],
    min_rms: f32,
    min_peak: f32,
) -> Option<(usize, usize)> {
    let (rms, peak) = rms_and_peak(audio);
    (rms >= min_rms && peak >= min_peak).then_some((0, audio.len()))
}

#[allow(clippy::too_many_arguments)]
pub fn extract_voice_segments(
    audio: &[i16],
    detector: &mut dyn VadDetector,
    threshold: f32,
    min_speech_ms: u64,
    min_silence_ms: u64,
    merge_segments: bool,
    max_gap_ms: u64,
    speech_pad_ms: u64,
    sample_rate: usize,
    fallback: EnergyFallback,
) -> Vec<VoiceSegment> {
    let _ = threshold; // the detector already applies it
    let mut segments = detect_segments(detector, audio, min_speech_ms, min_silence_ms, sample_rate);

    if segments.is_empty()
        && fallback.enabled
        && let Some(segment) = energy_fallback_segment(audio, fallback.min_rms, fallback.min_peak)
    {
        segments.push(segment);
    }

    if merge_segments && segments.len() > 1 {
        let max_gap_samples = (max_gap_ms as usize * sample_rate) / 1000;
        let mut merged = Vec::with_capacity(segments.len());
        let (mut current_start, mut current_end) = segments[0];
        for (start, end) in segments.into_iter().skip(1) {
            if start.saturating_sub(current_end) <= max_gap_samples {
                current_end = end;
            } else {
                merged.push((current_start, current_end));
                current_start = start;
                current_end = end;
            }
        }
        merged.push((current_start, current_end));
        segments = merged;
    }

    let pad = (speech_pad_ms as usize * sample_rate) / 1000;
    segments
        .into_iter()
        .filter_map(|(start, end)| {
            let start = start.saturating_sub(pad);
            let end = (end + pad).min(audio.len());
            (end > start).then(|| VoiceSegment {
                start_sample: start,
                end_sample: end,
                audio: audio[start..end].to_vec(),
            })
        })
        .collect()
}

/// Raw int16 RMS, the unit qsg's energy gate uses (`np.float32` samples
/// before normalization).
fn int16_rms(audio: &[i16]) -> f32 {
    if audio.is_empty() {
        return 0.0;
    }
    let sum: f64 = audio
        .iter()
        .map(|sample| {
            let value = *sample as f64;
            value * value
        })
        .sum();
    (sum / audio.len() as f64).sqrt() as f32
}

/// Keep/drop decision for one chunk, given the raw int16 RMS of each segment.
///
/// The peak starts at zero for every utterance. Because the threshold for the
/// first segment is `min(0 * ratio, max_rms) = 0`, the first segment is always
/// kept and seeds the peak, exactly like the Python implementation. `peak` is
/// updated only from kept segments.
fn gate_decisions(rms_values: &[f32], peak: &mut f32, gate: EnergyGate) -> Vec<bool> {
    if gate.ratio <= 0.0 {
        return vec![true; rms_values.len()];
    }

    let mut decisions = Vec::with_capacity(rms_values.len());
    for &rms in rms_values {
        let threshold = (*peak * gate.ratio).min(gate.max_rms);
        let keep = rms >= threshold;
        tracing::debug!(rms, peak = *peak, threshold, keep, "vad_energy_gate");
        if keep {
            *peak = peak.max(rms);
        }
        decisions.push(keep);
    }
    decisions
}

/// Apply `VAD_ENERGY_GATE_RATIO` to segments from one buffer chunk.
fn apply_energy_gate(
    segments: Vec<VoiceSegment>,
    peak: &mut f32,
    gate: EnergyGate,
) -> Vec<VoiceSegment> {
    let rms_values: Vec<f32> = segments
        .iter()
        .map(|segment| int16_rms(&segment.audio))
        .collect();
    let decisions = gate_decisions(&rms_values, peak, gate);
    segments
        .into_iter()
        .zip(decisions)
        .filter_map(|(segment, keep)| keep.then_some(segment))
        .collect()
}

pub struct StreamingVadBuffer {
    sample_rate: usize,
    threshold: f32,
    min_speech_ms: u64,
    min_silence_ms: u64,
    max_gap_ms: u64,
    merge_segments: bool,
    chunk_size_samples: usize,
    speech_pad_ms: u64,
    energy_gate: EnergyGate,
    energy_fallback: EnergyFallback,
    detector: Box<dyn VadDetector>,
    audio_buffer: Vec<i16>,
    total_samples_received: usize,
    total_samples_processed: usize,
    voice_segments: Vec<VoiceSegment>,
    accumulated_voice_audio: Vec<i16>,
    last_voice_segment_end: usize,
    recent_silence_gap_ms: f64,
    /// Loudest kept segment of the current utterance, raw int16 RMS.
    peak_segment_rms: f32,
}

impl StreamingVadBuffer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sample_rate: usize,
        threshold: f32,
        min_speech_ms: u64,
        min_silence_ms: u64,
        max_gap_ms: u64,
        merge_segments: bool,
        chunk_size_ms: u64,
        speech_pad_ms: u64,
        detector: Box<dyn VadDetector>,
    ) -> Self {
        Self {
            sample_rate,
            threshold,
            min_speech_ms,
            min_silence_ms,
            max_gap_ms,
            merge_segments,
            chunk_size_samples: ((chunk_size_ms as usize * sample_rate) / 1000).max(1),
            speech_pad_ms,
            energy_gate: EnergyGate::default(),
            energy_fallback: EnergyFallback::default(),
            detector,
            audio_buffer: Vec::new(),
            total_samples_received: 0,
            total_samples_processed: 0,
            voice_segments: Vec::new(),
            accumulated_voice_audio: Vec::new(),
            last_voice_segment_end: 0,
            recent_silence_gap_ms: 0.0,
            peak_segment_rms: 0.0,
        }
    }

    /// Port of qsg's `VAD_ENERGY_GATE_RATIO`/`VAD_ENERGY_GATE_MAX_RMS`.
    pub fn with_energy_gate(mut self, ratio: f32, max_rms: f32) -> Self {
        self.energy_gate = EnergyGate {
            ratio: ratio.max(0.0),
            max_rms: max_rms.max(0.0),
        };
        self
    }

    /// Port of qsg's `VAD_ENERGY_FALLBACK_*`.
    pub fn with_energy_fallback(mut self, fallback: EnergyFallback) -> Self {
        self.energy_fallback = fallback;
        self
    }

    pub fn add_audio(&mut self, audio: &[i16]) {
        self.audio_buffer.extend_from_slice(audio);
        self.total_samples_received += audio.len();
    }

    /// Process complete chunks (or everything when `is_final`).
    pub fn process_available_audio(&mut self, is_final: bool) -> Option<Vec<i16>> {
        let buffer_samples = self.audio_buffer.len();
        let samples_to_process = if is_final {
            buffer_samples
        } else {
            (buffer_samples / self.chunk_size_samples) * self.chunk_size_samples
        };
        if samples_to_process == 0 {
            return None;
        }

        let audio: Vec<i16> = self.audio_buffer.drain(..samples_to_process).collect();
        let segments = extract_voice_segments(
            &audio,
            &mut *self.detector,
            self.threshold,
            self.min_speech_ms,
            self.min_silence_ms,
            self.merge_segments,
            self.max_gap_ms,
            self.speech_pad_ms,
            self.sample_rate,
            self.energy_fallback,
        );
        // orbita: energy gate, before the silence-gap maths and accumulation,
        // matching `StreamingVADBuffer.process_available_audio` in qsg.
        let segments = apply_energy_gate(segments, &mut self.peak_segment_rms, self.energy_gate);

        if let Some(first) = segments.first() {
            let first_start = self.total_samples_processed + first.start_sample;
            if self.last_voice_segment_end > 0 {
                let gap = first_start.saturating_sub(self.last_voice_segment_end);
                self.recent_silence_gap_ms = (gap as f64 / self.sample_rate as f64) * 1000.0;
            }
            if let Some(last) = segments.last() {
                self.last_voice_segment_end = self.total_samples_processed + last.end_sample;
            }
        } else if self.last_voice_segment_end > 0 {
            let gap =
                self.total_samples_processed + samples_to_process - self.last_voice_segment_end;
            self.recent_silence_gap_ms = (gap as f64 / self.sample_rate as f64) * 1000.0;
        }

        let mut new_audio = Vec::new();
        for segment in segments {
            new_audio.extend_from_slice(&segment.audio);
            self.accumulated_voice_audio
                .extend_from_slice(&segment.audio);
            self.voice_segments.push(VoiceSegment {
                start_sample: self.total_samples_processed + segment.start_sample,
                end_sample: self.total_samples_processed + segment.end_sample,
                audio: segment.audio,
            });
        }
        self.total_samples_processed += samples_to_process;

        (!new_audio.is_empty()).then_some(new_audio)
    }

    pub fn has_recent_silence_gap(&self, min_gap_ms: f64) -> bool {
        self.recent_silence_gap_ms >= min_gap_ms
    }

    pub fn accumulated_audio(&self) -> &[i16] {
        &self.accumulated_voice_audio
    }

    pub fn duration_seconds(&self) -> f64 {
        self.accumulated_voice_audio.len() as f64 / self.sample_rate as f64
    }

    pub fn voice_segments(&self) -> &[VoiceSegment] {
        &self.voice_segments
    }

    /// Loudest kept segment of the current utterance, raw int16 RMS.
    pub fn peak_segment_rms(&self) -> f32 {
        self.peak_segment_rms
    }

    /// Samples handed to the detector so far (complete chunks plus flushes).
    pub fn total_samples_processed(&self) -> usize {
        self.total_samples_processed
    }

    /// Silence after the last voiced segment, used for EOU.
    pub fn recent_silence_gap_ms(&self) -> f64 {
        self.recent_silence_gap_ms
    }

    pub fn clear_accumulated_audio(&mut self) {
        self.accumulated_voice_audio.clear();
        self.voice_segments.clear();
        // The next phrase must not measure its silence gap from the end of the
        // previous utterance.
        self.last_voice_segment_end = 0;
        self.recent_silence_gap_ms = 0.0;
        self.peak_segment_rms = 0.0;
    }

    pub fn clear(&mut self) {
        self.audio_buffer.clear();
        self.voice_segments.clear();
        self.accumulated_voice_audio.clear();
        self.total_samples_received = 0;
        self.total_samples_processed = 0;
        self.last_voice_segment_end = 0;
        self.recent_silence_gap_ms = 0.0;
        self.peak_segment_rms = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScriptedVad {
        frame: usize,
        speech_from: usize,
        speech_to: usize,
    }

    impl VadDetector for ScriptedVad {
        fn process(&mut self, _frame: &[i16]) -> (f32, bool) {
            let speech = self.frame >= self.speech_from && self.frame < self.speech_to;
            self.frame += 1;
            (if speech { 1.0 } else { 0.0 }, speech)
        }
    }

    fn tone(samples: usize, amplitude: f32) -> Vec<i16> {
        (0..samples)
            .map(|index| {
                let value = (index as f32 * 0.1).sin() * amplitude;
                (value * 32767.0) as i16
            })
            .collect()
    }

    #[test]
    fn detects_a_scripted_speech_region() {
        let audio = vec![0_i16; HOP_SIZE * 20];
        let mut detector = ScriptedVad {
            frame: 0,
            speech_from: 5,
            speech_to: 15,
        };
        let segments = detect_segments(&mut detector, &audio, 100, 100, SAMPLE_RATE);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].0, HOP_SIZE * 5);
        assert_eq!(segments[0].1, HOP_SIZE * 15);
    }

    #[test]
    fn energy_vad_sees_a_loud_tone() {
        let mut detector = EnergyVad::new(0.1);
        let (_, speech) = detector.process(&tone(HOP_SIZE, 0.5));
        assert!(speech);
        let (_, silence) = detector.process(&vec![0_i16; HOP_SIZE]);
        assert!(!silence);
    }

    #[test]
    fn streaming_buffer_accumulates_voice() {
        let speech = tone(8_000, 0.5);
        let silence = vec![0_i16; 8_000];
        let mut buffer = StreamingVadBuffer::new(
            SAMPLE_RATE,
            0.1,
            100,
            100,
            300,
            true,
            500,
            0,
            Box::new(EnergyVad::new(0.1)),
        );
        buffer.add_audio(&speech);
        buffer.process_available_audio(false);
        buffer.add_audio(&silence);
        buffer.process_available_audio(false);
        assert!(!buffer.accumulated_audio().is_empty());
        assert!(buffer.has_recent_silence_gap(100.0));
    }

    fn constant_segment(amplitude: i16, samples: usize) -> VoiceSegment {
        VoiceSegment {
            start_sample: 0,
            end_sample: samples,
            audio: vec![amplitude; samples],
        }
    }

    #[test]
    fn energy_gate_keeps_the_first_segment_and_drops_quiet_ones() {
        let gate = EnergyGate {
            ratio: 0.3,
            max_rms: 900.0,
        };
        let mut peak = 0.0;
        let kept = apply_energy_gate(
            vec![
                constant_segment(1_000, 800),
                constant_segment(200, 800),
                constant_segment(900, 800),
                constant_segment(100, 800),
            ],
            &mut peak,
            gate,
        );
        let amplitudes: Vec<i16> = kept.iter().map(|segment| segment.audio[0]).collect();
        assert_eq!(amplitudes, vec![1_000, 900]);
        assert_eq!(peak, 1_000.0);
    }

    #[test]
    fn energy_gate_caps_the_threshold() {
        let gate = EnergyGate {
            ratio: 0.3,
            max_rms: 900.0,
        };
        // peak * ratio would be 1500, but the stand cap is 900 raw int16 RMS.
        let mut peak = 5_000.0;
        let kept = apply_energy_gate(
            vec![constant_segment(950, 800), constant_segment(850, 800)],
            &mut peak,
            gate,
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].audio[0], 950);
    }

    #[test]
    fn energy_gate_ratio_zero_keeps_everything() {
        let mut peak = 0.0;
        let kept = apply_energy_gate(
            vec![constant_segment(10, 800), constant_segment(1, 800)],
            &mut peak,
            EnergyGate {
                ratio: 0.0,
                max_rms: 900.0,
            },
        );
        assert_eq!(kept.len(), 2);
        assert_eq!(peak, 0.0, "a disabled gate must not learn a peak");
    }

    struct FlagVad {
        flags: Vec<u8>,
        index: usize,
    }

    impl FlagVad {
        fn new(flags: Vec<u8>) -> Self {
            Self { flags, index: 0 }
        }
    }

    impl VadDetector for FlagVad {
        fn process(&mut self, _frame: &[i16]) -> (f32, bool) {
            let flag = self.flags.get(self.index).copied().unwrap_or(0);
            self.index += 1;
            (if flag == 0 { 0.0 } else { 1.0 }, flag != 0)
        }
    }

    fn pairs(value: &serde_json::Value) -> Vec<(usize, usize)> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_u64().unwrap() as usize,
                    pair[1].as_u64().unwrap() as usize,
                )
            })
            .collect()
    }

    #[test]
    fn matches_the_python_ten_vad_fixture() {
        // Captured on CT106 with qsg's `StreamingVADBuffer`, ten_vad 1.0.6.10
        // (native 2.1.0). Frame flags replay the real TEN VAD decisions; the
        // fixture locks the segmenter, merge/pad and energy gate to Python.
        const FIXTURE: &str = include_str!("../tests/fixtures/ten_vad_python.json");
        let fixture: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        let sample_rate = fixture["sample_rate"].as_u64().unwrap() as usize;
        let chunk_samples = fixture["chunk_samples"].as_u64().unwrap() as usize;
        let gate = EnergyGate {
            ratio: fixture["gate_ratio"].as_f64().unwrap() as f32,
            max_rms: fixture["gate_max_rms"].as_f64().unwrap() as f32,
        };
        let fallback = EnergyFallback {
            enabled: false,
            ..EnergyFallback::default()
        };

        for file in fixture["files"].as_array().unwrap() {
            let id = file["id"].as_str().unwrap();
            let samples = file["samples"].as_u64().unwrap() as usize;
            let chunks = file["chunks"].as_array().unwrap();
            let mut offset = 0_usize;
            let mut peak = 0.0_f32;
            let mut kept_global = Vec::new();

            for (index, chunk) in chunks.iter().enumerate() {
                let chunk_len = (samples - offset).min(chunk_samples);
                let audio = vec![0_i16; chunk_len];
                let flags: Vec<u8> = chunk["flags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|flag| flag.as_u64().unwrap() as u8)
                    .collect();

                let raw = detect_segments(
                    &mut FlagVad::new(flags.clone()),
                    &audio,
                    200,
                    100,
                    sample_rate,
                );
                assert_eq!(raw, pairs(&chunk["raw"]), "{id} chunk {index} raw");

                let voice = extract_voice_segments(
                    &audio,
                    &mut FlagVad::new(flags),
                    0.3,
                    200,
                    100,
                    true,
                    300,
                    200,
                    sample_rate,
                    fallback,
                );
                let voice_ranges: Vec<(usize, usize)> = voice
                    .iter()
                    .map(|segment| (segment.start_sample, segment.end_sample))
                    .collect();
                let expected_voice: Vec<(usize, usize)> = chunk["voice"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|segment| {
                        (
                            segment["start"].as_u64().unwrap() as usize - offset,
                            segment["end"].as_u64().unwrap() as usize - offset,
                        )
                    })
                    .collect();
                assert_eq!(
                    voice_ranges, expected_voice,
                    "{id} chunk {index} merged/padded segments"
                );

                let rms_values: Vec<f32> = chunk["voice"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|segment| segment["rms"].as_f64().unwrap() as f32)
                    .collect();
                let expected_kept: Vec<bool> = chunk["kept"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|keep| keep.as_bool().unwrap())
                    .collect();
                let decisions = gate_decisions(&rms_values, &mut peak, gate);
                assert_eq!(decisions, expected_kept, "{id} chunk {index} energy gate");

                for (segment, keep) in chunk["voice"].as_array().unwrap().iter().zip(decisions) {
                    if keep {
                        kept_global.push((
                            segment["start"].as_u64().unwrap() as usize,
                            segment["end"].as_u64().unwrap() as usize,
                        ));
                    }
                }
                offset += chunk_len;
            }

            assert_eq!(
                kept_global,
                pairs(&file["kept_global"]),
                "{id} accumulated segments"
            );
            let expected_peak = file["peak_after"].as_f64().unwrap() as f32;
            assert!(
                (peak - expected_peak).abs() < 1e-3,
                "{id} peak {peak} != {expected_peak}"
            );
        }
    }

    #[test]
    fn clear_accumulated_audio_resets_the_gate_peak() {
        let speech = vec![4_000_i16; 8_000];
        let mut buffer = StreamingVadBuffer::new(
            SAMPLE_RATE,
            0.1,
            100,
            100,
            300,
            true,
            500,
            0,
            Box::new(EnergyVad::new(0.1)),
        )
        .with_energy_gate(0.3, 900.0);
        buffer.add_audio(&speech);
        buffer.process_available_audio(true);
        assert!(buffer.peak_segment_rms > 0.0);
        buffer.clear_accumulated_audio();
        assert_eq!(buffer.peak_segment_rms, 0.0);
    }
}
