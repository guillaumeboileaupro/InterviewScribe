use std::path::Path;
use std::sync::Once;

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use super::{RawSegment, Transcriber};
use crate::error::AppError;
use crate::evaluation::TimedText;

pub struct WhisperCppTranscriber {
    context: WhisperContext,
}

impl WhisperCppTranscriber {
    pub fn load(model_path: &Path) -> Result<Self, AppError> {
        // Native debug logs may include transcript tokens. No logging adapter
        // features are enabled, so these hooks discard whisper.cpp/GGML logs.
        static LOGGING: Once = Once::new();
        LOGGING.call_once(whisper_rs::install_logging_hooks);
        let path = model_path
            .to_str()
            .ok_or_else(|| AppError::Model("chemin de modele invalide (UTF-8)".into()))?;
        let context = WhisperContext::new_with_params(path, WhisperContextParameters::default())
            .map_err(|err| AppError::Model(format!("echec de chargement du modele: {err}")))?;
        Ok(Self { context })
    }
}

impl Transcriber for WhisperCppTranscriber {
    fn transcribe(&self, pcm: &[f32], language: Option<&str>) -> Result<Vec<RawSegment>, AppError> {
        self.run(Self::base_params(language), pcm, false)
            .map(|(segments, _)| segments)
    }
}

impl WhisperCppTranscriber {
    // BeamSearch{beam_size: 5} was the previous choice here, but whisper-rs's
    // own doc comment on that field is explicit: "at the cost of exponential
    // CPU time." That combined with sustained heavy system load is the
    // confirmed real-world cause of transcription effectively never
    // finishing (180s+ observed for a 3s clip even with the smallest bundled
    // model - see docs/TEST_IMPLEMENTATION_PLAN.md item 2.4, and real user
    // reports of the same on both installed .deb and .exe builds). `patience`
    // was never doing anything either way: whisper-rs documents it as "not
    // implemented in whisper.cpp". A single greedy candidate is intentional
    // here: `best_of` reruns the
    // decoder and made short recordings look hung on CPU-only machines.
    fn base_params(language: Option<&str>) -> FullParams<'_, 'static> {
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        let available_threads = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1);
        params.set_n_threads(available_threads.min(8) as i32);
        params.set_language(language);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        // Request native token boundaries rather than interpolating word times
        // from the duration of a segment.
        params.set_token_timestamps(true);
        params
    }

    fn run(
        &self,
        params: FullParams<'_, '_>,
        pcm: &[f32],
        collect_word_timestamps: bool,
    ) -> Result<(Vec<RawSegment>, Vec<TimedText>), AppError> {
        let mut state = self
            .context
            .create_state()
            .map_err(|err| AppError::Transcription(format!("echec de creation d'etat: {err}")))?;

        state
            .full(params, pcm)
            .map_err(|err| AppError::Transcription(format!("echec de la transcription: {err}")))?;

        let mut segments = Vec::new();
        let mut words = Vec::new();
        for segment in state.as_iter() {
            let text = segment
                .to_str_lossy()
                .map_err(|err| AppError::Transcription(format!("texte invalide: {err}")))?
                .trim()
                .to_string();
            if text.is_empty() {
                continue;
            }
            if collect_word_timestamps {
                let mut tokens = Vec::new();
                for index in 0..segment.n_tokens() {
                    let token = segment
                        .get_token(index)
                        .ok_or_else(|| AppError::Transcription("missing Whisper token".into()))?;
                    if token.token_id() >= self.context.token_eot() {
                        continue;
                    }
                    let data = token.token_data();
                    let bytes = token
                        .to_bytes()
                        .map_err(|err| AppError::Transcription(format!("invalid token: {err}")))?;
                    tokens.push(TimedToken {
                        bytes: bytes.to_vec(),
                        start_ms: centiseconds_to_ms(data.t0),
                        end_ms: centiseconds_to_ms(data.t1),
                    });
                }
                words.extend(words_from_timed_tokens(&tokens)?);
            }
            segments.push(RawSegment {
                start_ms: centiseconds_to_ms(segment.start_timestamp()),
                end_ms: centiseconds_to_ms(segment.end_timestamp()),
                text,
                confidence: Some(1.0 - segment.no_speech_probability() as f64),
            });
        }
        Ok((segments, words))
    }
}

/// A native text token and its original audio interval.
struct TimedToken {
    bytes: Vec<u8>,
    start_ms: i64,
    end_ms: i64,
}

/// Reassemble the UTF-8 token stream before splitting into words. Whisper's
/// BPE tokens can split a word or even a UTF-8 character. Preserve the union
/// of the original token intervals for each word, excluding punctuation and
/// whitespace; never distribute text uniformly over a segment or a pause.
fn words_from_timed_tokens(tokens: &[TimedToken]) -> Result<Vec<TimedText>, AppError> {
    let mut bytes = Vec::new();
    let mut timestamps = Vec::new();
    for token in tokens {
        bytes.extend_from_slice(&token.bytes);
        timestamps.resize(bytes.len(), (token.start_ms, token.end_ms));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| AppError::Transcription("invalid UTF-8 in timed tokens".into()))?;
    let mut words = Vec::new();
    let mut current: Option<TimedText> = None;
    for (offset, character) in text.char_indices() {
        // Match evaluation::normalize_text's word boundaries.
        if character.is_alphanumeric() || matches!(character, '\'' | '\u{2019}' | '\u{02bc}') {
            for &(start_ms, end_ms) in &timestamps[offset..offset + character.len_utf8()] {
                if start_ms < 0 || end_ms < start_ms {
                    return Err(AppError::Transcription(
                        "missing or invalid Whisper token timestamps".into(),
                    ));
                }
                let word = current.get_or_insert_with(|| TimedText {
                    start_ms,
                    end_ms,
                    text: String::new(),
                });
                word.start_ms = word.start_ms.min(start_ms);
                word.end_ms = word.end_ms.max(end_ms);
            }
            if let Some(word) = current.as_mut() {
                word.text.push(character);
            }
        } else if let Some(word) = current.take() {
            words.push(word);
        }
    }
    if let Some(word) = current {
        words.push(word);
    }
    Ok(words)
}

/// whisper.cpp reports timestamps in centiseconds (10ms units); the app stores milliseconds.
fn centiseconds_to_ms(centiseconds: i64) -> i64 {
    centiseconds * 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_centiseconds_to_milliseconds() {
        assert_eq!(centiseconds_to_ms(0), 0);
        assert_eq!(centiseconds_to_ms(150), 1_500);
    }

    fn timed_token(bytes: &[u8], start_ms: i64, end_ms: i64) -> TimedToken {
        TimedToken {
            bytes: bytes.to_vec(),
            start_ms,
            end_ms,
        }
    }

    #[test]
    fn word_timestamps_preserve_token_boundaries_and_silence() {
        let tokens = [
            timed_token(b" hel", 100, 180),
            timed_token(b"lo", 180, 300),
            timed_token(b",", 300, 400),
            timed_token(b" world", 1_500, 1_900),
        ];

        let words = words_from_timed_tokens(&tokens).unwrap();
        assert_eq!(
            words,
            vec![
                TimedText {
                    start_ms: 100,
                    end_ms: 300,
                    text: "hello".into(),
                },
                TimedText {
                    start_ms: 1_500,
                    end_ms: 1_900,
                    text: "world".into(),
                },
            ]
        );
    }

    #[test]
    fn word_timestamps_reassemble_split_utf8_characters() {
        let tokens = [
            timed_token(b" caf\xc3", 100, 200),
            timed_token(b"\xa9", 200, 250),
        ];
        let words = words_from_timed_tokens(&tokens).unwrap();
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "caf\u{e9}");
        assert_eq!((words[0].start_ms, words[0].end_ms), (100, 250));
    }

    #[test]
    fn word_timestamps_reject_missing_or_reversed_intervals() {
        for (start, end) in [(-10, 100), (100, 50)] {
            let tokens = [timed_token(b"word", start, end)];
            assert!(words_from_timed_tokens(&tokens).is_err());
        }
    }

    /// One-off manual GPU-vs-CPU comparison for the Vulkan backend
    /// (whisper-rs "vulkan" feature). Loads the same model twice in the same
    /// process, back to back, once with `use_gpu: true` (whisper-rs's own
    /// default once any GPU feature is compiled in) and once forced to
    /// `false` - minimizes noise from unrelated system load versus comparing
    /// two separate process runs. Not a permanent fixture: temporary
    /// verification only, and only meaningful on a build actually compiled
    /// with a GPU backend feature.
    ///
    ///   INTERVIEWSCRIBE_TEST_MODEL=/path/to/ggml-base-q5_1.bin \
    ///   INTERVIEWSCRIBE_TEST_WAV=/path/to/fixture.wav \
    ///   cargo test --manifest-path src-tauri/Cargo.toml --lib -- --ignored --nocapture gpu_vs_cpu_timing_check
    #[test]
    #[ignore]
    fn gpu_vs_cpu_timing_check() {
        let model_path = std::env::var("INTERVIEWSCRIBE_TEST_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_MODEL to a local ggml model path");
        let wav_path = std::env::var("INTERVIEWSCRIBE_TEST_WAV")
            .expect("set INTERVIEWSCRIBE_TEST_WAV to a local wav path");
        let pcm = crate::audio::decode::decode_to_mono_pcm16k(std::path::Path::new(&wav_path))
            .expect("failed to decode test wav");

        static LOGGING: std::sync::Once = std::sync::Once::new();
        LOGGING.call_once(whisper_rs::install_logging_hooks);

        let run_once = |use_gpu: bool| -> std::time::Duration {
            let mut params = whisper_rs::WhisperContextParameters::default();
            params.use_gpu(use_gpu);
            let context = whisper_rs::WhisperContext::new_with_params(&model_path, params)
                .expect("failed to load model");
            let mut state = context.create_state().expect("failed to create state");
            let full_params =
                whisper_rs::FullParams::new(whisper_rs::SamplingStrategy::Greedy { best_of: 1 });
            let start = std::time::Instant::now();
            state.full(full_params, &pcm).expect("transcribe");
            start.elapsed()
        };

        let gpu_time = run_once(true);
        let cpu_time = run_once(false);
        println!(
            "gpu_vs_cpu_timing_check: {:.1}s audio -> GPU {gpu_time:?}, CPU {cpu_time:?} (ratio {:.2}x)",
            pcm.len() as f64 / 16_000.0,
            cpu_time.as_secs_f64() / gpu_time.as_secs_f64().max(0.001)
        );
    }

    /// One-off manual timing check for the BeamSearch -> Greedy switch (see
    /// the comment on `transcribe`): confirms a short clip actually finishes
    /// in a reasonable time instead of the 180s+ observed with beam search.
    /// Not a permanent fixture of the suite - temporary verification only.
    ///
    ///   INTERVIEWSCRIBE_TEST_MODEL=/path/to/ggml-base-q5_1.bin \
    ///   INTERVIEWSCRIBE_TEST_WAV=/path/to/fixture.wav \
    ///   cargo test --manifest-path src-tauri/Cargo.toml --lib -- --ignored --nocapture timing_check
    #[test]
    #[ignore]
    fn timing_check() {
        let model_path = std::env::var("INTERVIEWSCRIBE_TEST_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_MODEL to a local ggml model path");
        let wav_path = std::env::var("INTERVIEWSCRIBE_TEST_WAV")
            .expect("set INTERVIEWSCRIBE_TEST_WAV to a local wav path");

        let pcm = crate::audio::decode::decode_to_mono_pcm16k(std::path::Path::new(&wav_path))
            .expect("failed to decode test wav");
        let transcriber = WhisperCppTranscriber::load(std::path::Path::new(&model_path))
            .expect("failed to load model");
        let start = std::time::Instant::now();
        let segments = transcriber.transcribe(&pcm, None).expect("transcribe");
        println!(
            "timing_check: {} samples ({:.1}s audio) -> {} segments in {:?}",
            pcm.len(),
            pcm.len() as f64 / 16_000.0,
            segments.len(),
            start.elapsed()
        );
    }

    /// Manual end-to-end smoke test against a real model and real speech audio.
    /// Never runs in CI (AGENTS.md: never commit a Whisper model or real recording).
    /// Run with:
    ///   INTERVIEWSCRIBE_TEST_MODEL=/path/to/ggml-large-v3-turbo-q5_0.bin \
    ///   INTERVIEWSCRIBE_TEST_WAV=/path/to/jfk.wav \
    ///   cargo test --manifest-path src-tauri/Cargo.toml -- --ignored whisper_smoke
    #[test]
    #[ignore]
    fn whisper_smoke() {
        let model_path = std::env::var("INTERVIEWSCRIBE_TEST_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_MODEL to a local ggml model path");
        let wav_path = std::env::var("INTERVIEWSCRIBE_TEST_WAV")
            .expect("set INTERVIEWSCRIBE_TEST_WAV to a local wav path");

        let pcm = crate::audio::decode::decode_to_mono_pcm16k(std::path::Path::new(&wav_path))
            .expect("failed to decode test wav");
        let transcriber = WhisperCppTranscriber::load(std::path::Path::new(&model_path))
            .expect("failed to load model");
        let segments = transcriber
            .transcribe(&pcm, Some("en"))
            .expect("failed to transcribe");

        assert!(!segments.is_empty(), "expected at least one segment");
        for segment in &segments {
            println!(
                "[{} - {}] {}",
                segment.start_ms, segment.end_ms, segment.text
            );
            assert!(segment.end_ms > segment.start_ms);
        }
        let full_text: String = segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            full_text.to_lowercase().contains("country"),
            "expected the well-known JFK sample to mention 'country', got: {full_text}"
        );
    }

    /// Manual QA tool for docs/ROADMAP.md's "tester plusieurs accents francais et
    /// niveaux de bruit" checklist item. No content assertion: inputs vary (accent,
    /// noise, language), so the point is printing the transcript for human review,
    /// not automated pass/fail. Never runs in CI; never commits a model or a real
    /// recording (AGENTS.md).
    ///
    /// Optionally mixes in synthetic white noise at a target SNR (dB) to test noise
    /// robustness reproducibly, instead of hunting for real noisy recordings with
    /// unknown ground truth.
    ///
    /// Run with:
    ///   INTERVIEWSCRIBE_TEST_MODEL=/path/to/model.bin \
    ///   INTERVIEWSCRIBE_TEST_WAV=/path/to/sample.mp3 \
    ///   INTERVIEWSCRIBE_TEST_LANG=fr \
    ///   [INTERVIEWSCRIBE_TEST_NOISE_DB=10] \
    ///   cargo test --manifest-path src-tauri/Cargo.toml --release -- --ignored --nocapture whisper_qa_sample
    #[test]
    #[ignore]
    fn whisper_qa_sample() {
        let model_path = std::env::var("INTERVIEWSCRIBE_TEST_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_MODEL to a local ggml model path");
        let wav_path = std::env::var("INTERVIEWSCRIBE_TEST_WAV")
            .expect("set INTERVIEWSCRIBE_TEST_WAV to a local audio path");
        let language = std::env::var("INTERVIEWSCRIBE_TEST_LANG").ok();
        let noise_db: Option<f32> = std::env::var("INTERVIEWSCRIBE_TEST_NOISE_DB")
            .ok()
            .and_then(|value| value.parse().ok());

        let mut pcm = crate::audio::decode::decode_to_mono_pcm16k(std::path::Path::new(&wav_path))
            .expect("failed to decode test audio");
        if let Some(snr_db) = noise_db {
            pcm = add_white_noise(&pcm, snr_db, 42);
            println!("-- mixed in white noise at {snr_db} dB SNR --");
        }

        let transcriber = WhisperCppTranscriber::load(std::path::Path::new(&model_path))
            .expect("failed to load model");
        let segments = transcriber
            .transcribe(&pcm, language.as_deref())
            .expect("failed to transcribe");

        println!(
            "-- {} segment(s), language hint: {:?} --",
            segments.len(),
            language
        );
        for segment in &segments {
            println!(
                "[{} - {}] (confidence {:?}) {}",
                segment.start_ms, segment.end_ms, segment.confidence, segment.text
            );
        }
    }

    /// Reproducible public-corpus qualification. Unlike `whisper_qa_sample`,
    /// this never prints recognized or reference text: only aggregate WER/CER.
    /// Run manually/nightly with the pinned files from tests/corpus/manifest.json.
    #[test]
    #[ignore]
    fn whisper_public_french_quality_thresholds() {
        let model_path = std::env::var("INTERVIEWSCRIBE_TEST_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_MODEL to a local ggml model path");
        let audio_path = std::env::var("INTERVIEWSCRIBE_TEST_WAV")
            .expect("set INTERVIEWSCRIBE_TEST_WAV to the pinned public French audio");
        let pcm = crate::audio::decode::decode_to_mono_pcm16k(std::path::Path::new(&audio_path))
            .expect("failed to decode public corpus audio");
        let transcriber = WhisperCppTranscriber::load(std::path::Path::new(&model_path))
            .expect("failed to load model");
        let segments = transcriber
            .transcribe(&pcm, Some("fr"))
            .expect("failed to transcribe public corpus audio");
        let hypothesis = segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let reference = "avoir un chat dans la gorge";
        let wer = crate::evaluation::word_error_rate(reference, &hypothesis).rate;
        let cer = crate::evaluation::character_error_rate(reference, &hypothesis).rate;
        println!("public-fr metrics: wer={wer:.4}, cer={cer:.4}");
        let violations = crate::evaluation::quality_threshold_violations(
            crate::evaluation::QualitySnapshot {
                wer,
                cer,
                der: 0.0,
                duplicate_rate: 0.0,
                max_timestamp_drift_ms: 0,
            },
            crate::evaluation::QualityThresholds {
                max_wer: 0.45,
                max_cer: 0.30,
                max_der: 0.50,
                max_duplicate_rate: 0.02,
                max_timestamp_drift_ms: 500,
            },
        );
        assert!(
            violations.is_empty(),
            "quality thresholds exceeded: {violations:?}"
        );
    }

    #[cfg(not(target_os = "android"))]
    #[derive(serde::Deserialize)]
    struct AmiReference {
        words: Vec<AmiWord>,
    }

    #[cfg(not(target_os = "android"))]
    #[derive(serde::Deserialize)]
    struct AmiWord {
        speaker: String,
        start_ms: i64,
        end_ms: i64,
        text: String,
    }

    /// Full opt-in qualification of the desktop Whisper + WeSpeaker pipeline.
    /// Inputs are generated from the pinned AMI source by `pnpm corpus:prepare`.
    /// Only aggregate metrics are printed: neither transcript nor reference text.
    #[cfg(not(target_os = "android"))]
    #[test]
    #[ignore]
    fn ami_four_speaker_quality_metrics() {
        let model_path = std::env::var("INTERVIEWSCRIBE_TEST_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_MODEL to the local Whisper model");
        let diarization_path = std::env::var("INTERVIEWSCRIBE_TEST_DIARIZATION_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_DIARIZATION_MODEL to the local WeSpeaker model");
        let audio_path = std::env::var("INTERVIEWSCRIBE_TEST_WAV")
            .expect("set INTERVIEWSCRIBE_TEST_WAV to generated multi-clean-4.wav");
        let reference_path = std::env::var("INTERVIEWSCRIBE_TEST_AMI_REFERENCE")
            .expect("set INTERVIEWSCRIBE_TEST_AMI_REFERENCE to generated ami-reference.json");
        let reference: AmiReference = serde_json::from_slice(
            &std::fs::read(reference_path).expect("failed to read AMI reference"),
        )
        .expect("failed to parse AMI reference");
        let pcm = crate::audio::decode::decode_to_mono_pcm16k(std::path::Path::new(&audio_path))
            .expect("failed to decode AMI audio");
        let transcriber = WhisperCppTranscriber::load(std::path::Path::new(&model_path))
            .expect("failed to load Whisper model");
        let (segments, hypothesis_words) = transcriber
            .run(WhisperCppTranscriber::base_params(Some("en")), &pcm, true)
            .expect("failed to transcribe AMI audio with native word timestamps");

        let mut extractor =
            crate::diarization::EmbeddingExtractor::load(std::path::Path::new(&diarization_path))
                .expect("failed to load WeSpeaker model");
        let mut clusterer = crate::diarization::Clusterer::new(Some(4));
        let assignments = segments
            .iter()
            .map(|segment| {
                let audio =
                    crate::diarization::slice_pcm_ms(&pcm, segment.start_ms, segment.end_ms);
                let embedding = extractor.extract(audio).expect("embedding failed");
                clusterer.assign(&embedding)
            })
            .collect::<Vec<_>>();

        let labels = best_ami_cluster_labels(&segments, &assignments, &reference.words);
        let word_regions = reference
            .words
            .iter()
            .map(|word| crate::evaluation::SpeakerRegion {
                start_ms: word.start_ms,
                end_ms: word.end_ms,
                speaker: Some(word.speaker.clone()),
                uncertain: false,
            })
            .collect::<Vec<_>>();
        let reference_regions = ami_speaker_turns(&reference.words, 500);
        let hypothesis_regions = segments
            .iter()
            .zip(&assignments)
            .map(|(segment, assignment)| crate::evaluation::SpeakerRegion {
                start_ms: segment.start_ms,
                end_ms: segment.end_ms,
                speaker: labels.get(assignment.speaker_index).cloned(),
                uncertain: assignment.uncertain,
            })
            .collect::<Vec<_>>();
        let word_diarization =
            crate::evaluation::diarization_metrics(&word_regions, &hypothesis_regions);
        let diarization =
            crate::evaluation::diarization_metrics(&reference_regions, &hypothesis_regions);
        let reference_text = reference
            .words
            .iter()
            .map(|word| word.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let hypothesis_text = segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let wer = crate::evaluation::word_error_rate(&reference_text, &hypothesis_text).rate;
        let cer = crate::evaluation::character_error_rate(&reference_text, &hypothesis_text).rate;
        let timed_text = hypothesis_words
            .iter()
            .map(|word| word.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        // Never allow missing token timings to drop words from the score.
        // Do not print either transcript when this check fails.
        assert!(
            crate::evaluation::normalize_text(&timed_text)
                == crate::evaluation::normalize_text(&hypothesis_text),
            "native timing must cover every decoded word"
        );
        let (aligned_reference, aligned_hypothesis) =
            align_ami_words(&reference.words, &hypothesis_words);
        let boundaries =
            crate::evaluation::boundary_metrics(&aligned_reference, &aligned_hypothesis);
        assert!(
            boundaries.compared_segments > 0,
            "no aligned word boundaries"
        );
        let duplicate_rate = boundaries.duplicate_count as f64
            / segments.len().saturating_sub(1).max(1) as f64;
        let max_timestamp_drift_ms = boundaries.max_drift_ms;
        // Report the worst boundary without logging recognized/reference text.
        if let Some((index, (expected, actual))) = aligned_reference
            .iter()
            .zip(&aligned_hypothesis)
            .enumerate()
            .max_by_key(|(_, (expected, actual))| {
                expected
                    .start_ms
                    .abs_diff(actual.start_ms)
                    .max(expected.end_ms.abs_diff(actual.end_ms))
            })
        {
            println!(
                "ami worst boundary: pair={index}, reference={}..{} ms, actual={}..{} ms",
                expected.start_ms, expected.end_ms, actual.start_ms, actual.end_ms
            );
        }

        println!(
            "ami metrics: segments={}, clusters={}, wer={wer:.4}, cer={cer:.4}, der={:.4}, word_region_der={:.4}, missed_ms={}, false_alarm_ms={}, confusion_ms={}, uncertain={:.4}, duplicates={duplicate_rate:.4}, aligned_boundaries={}/{}, max_drift_ms={max_timestamp_drift_ms}",
            segments.len(),
            clusterer.speaker_count(),
            diarization.der,
            word_diarization.der,
            diarization.missed_speech_ms,
            diarization.false_alarm_ms,
            diarization.speaker_confusion_ms,
            diarization.uncertain_coverage,
            boundaries.compared_segments,
            reference.words.len(),
        );
        assert!(!segments.is_empty(), "expected speech segments");
        assert_eq!(
            clusterer.speaker_count(),
            4,
            "the four-speaker fixture must yield four clusters"
        );
        let violations = crate::evaluation::quality_threshold_violations(
            crate::evaluation::QualitySnapshot {
                wer,
                cer,
                der: diarization.der,
                duplicate_rate,
                max_timestamp_drift_ms,
            },
            crate::evaluation::QualityThresholds {
                max_wer: 0.45,
                max_cer: 0.30,
                max_der: 0.50,
                max_duplicate_rate: 0.02,
                max_timestamp_drift_ms: 500,
            },
        );
        assert!(
            violations.is_empty(),
            "AMI quality thresholds exceeded: {violations:?}"
        );
    }

    /// Transcribes each PCM range in order, offsetting timestamps the same
    /// way `transcribe_local` does, and returns the total duration accounted
    /// for afterwards - shared by `posteriori_stop_resume_smoke` to drive
    /// both a straight-through pass and a stop/resume pass over the same
    /// audio without duplicating the offset bookkeeping.
    fn transcribe_ranges(
        transcriber: &WhisperCppTranscriber,
        pcm: &[f32],
        ranges: &[std::ops::Range<usize>],
        mut offset_ms: i64,
        ms_per_sample: f64,
    ) -> (Vec<crate::evaluation::TimedText>, i64) {
        let mut out = Vec::new();
        for range in ranges {
            let chunk = &pcm[range.clone()];
            let segments = transcriber
                .transcribe(chunk, None)
                .expect("transcribe chunk");
            for segment in segments {
                out.push(crate::evaluation::TimedText {
                    start_ms: segment.start_ms + offset_ms,
                    end_ms: segment.end_ms + offset_ms,
                    text: segment.text,
                });
            }
            offset_ms += (chunk.len() as f64 * ms_per_sample).round() as i64;
        }
        (out, offset_ms)
    }

    /// Manual end-to-end validation for the a posteriori "arreter puis
    /// reprendre" design (docs/TRANSCRIPTION_RESUME_PLAN.md): transcribes
    /// real speech in one uninterrupted chunked pass, then again split into
    /// a "before a stop" chunk and a "resumed" run over the remainder - the
    /// exact same re-chunk-from-the-boundary path `transcribe_local` takes
    /// on a real resume - and checks both passes cover the same total audio
    /// duration with no overlapping/duplicate segment at the boundary. Pure
    /// index-slicing already makes double-transcription of the same audio
    /// structurally impossible (see `chunk_ranges_cover_audio_without_
    /// retaining_chunk_copies`); what only a real model can show is whether
    /// splitting real speech at a VAD boundary and resuming produces the
    /// same coherent text as one continuous pass. Never runs in CI; needs a
    /// real model and real speech (AGENTS.md: never commit either).
    ///
    /// Run with:
    ///   INTERVIEWSCRIBE_TEST_MODEL=/path/to/model.bin \
    ///   INTERVIEWSCRIBE_TEST_WAV=/path/to/real-speech.wav \
    ///   cargo test --manifest-path src-tauri/Cargo.toml -- --ignored --nocapture posteriori_stop_resume_smoke
    #[test]
    #[ignore]
    fn posteriori_stop_resume_smoke() {
        let model_path = std::env::var("INTERVIEWSCRIBE_TEST_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_MODEL to a local ggml model path");
        let wav_path = std::env::var("INTERVIEWSCRIBE_TEST_WAV")
            .expect("set INTERVIEWSCRIBE_TEST_WAV to a local wav path with real speech");

        let pcm = crate::audio::decode::decode_to_mono_pcm16k(std::path::Path::new(&wav_path))
            .expect("failed to decode test wav");
        let transcriber = WhisperCppTranscriber::load(std::path::Path::new(&model_path))
            .expect("failed to load model");
        let ms_per_sample = 1000.0 / crate::audio::decode::WHISPER_SAMPLE_RATE as f64;

        // A small cap forces even a short fixture to split into several
        // chunks, exercising the same boundary math `transcribe_local` uses
        // in production (which defaults to a 30s cap).
        let max_chunk_ms = 6_000;
        let silence_ms = 800;
        let ranges = crate::transcription::chunk_pcm_ranges(&pcm, max_chunk_ms, silence_ms);
        assert!(
            ranges.len() >= 2,
            "expected the fixture to split into multiple chunks with a {max_chunk_ms}ms cap, got {}",
            ranges.len()
        );

        // Pass 1: every chunk transcribed in one uninterrupted run - the
        // "never stopped" baseline.
        let (straight_through, straight_total_ms) =
            transcribe_ranges(&transcriber, &pcm, &ranges, 0, ms_per_sample);

        // Pass 2: stop right after the first chunk, then resume exactly like
        // `transcribe_local` does on a real resume - re-chunk the remainder
        // from scratch (a fresh `Vad`/`Chunker`, same as a real app restart)
        // and keep going from the boundary the first pass stopped at.
        let boundary_sample = ranges[0].end;
        let boundary_ms = (boundary_sample as f64 * ms_per_sample).round() as i64;
        let (mut stop_then_resume, _) =
            transcribe_ranges(&transcriber, &pcm, &ranges[..1], 0, ms_per_sample);
        let remaining_pcm = &pcm[boundary_sample..];
        let resumed_ranges =
            crate::transcription::chunk_pcm_ranges(remaining_pcm, max_chunk_ms, silence_ms);
        let (resumed, resumed_total_ms) = transcribe_ranges(
            &transcriber,
            remaining_pcm,
            &resumed_ranges,
            boundary_ms,
            ms_per_sample,
        );
        stop_then_resume.extend(resumed);

        assert_eq!(
            straight_total_ms, resumed_total_ms,
            "stop+resume must account for the exact same total duration as a straight-through pass"
        );

        let overlaps_within = |segments: &[crate::evaluation::TimedText]| {
            segments
                .windows(2)
                .filter(|pair| pair[1].start_ms < pair[0].end_ms)
                .count()
        };
        assert_eq!(
            overlaps_within(&straight_through),
            0,
            "straight-through pass produced overlapping segments"
        );
        assert_eq!(
            overlaps_within(&stop_then_resume),
            0,
            "stop+resume pass produced overlapping segments at the boundary"
        );
        let boundaries = crate::evaluation::boundary_metrics(&[], &stop_then_resume);
        assert_eq!(
            boundaries.duplicate_count, 0,
            "stop+resume repeated the same text with overlapping timestamps at the boundary"
        );

        println!(
            "-- straight-through ({} segments, {straight_total_ms}ms total) --",
            straight_through.len()
        );
        for segment in &straight_through {
            println!(
                "[{} - {}] {}",
                segment.start_ms, segment.end_ms, segment.text
            );
        }
        println!(
            "-- stopped after chunk 1, resumed ({} segments, {resumed_total_ms}ms total) --",
            stop_then_resume.len()
        );
        for segment in &stop_then_resume {
            println!(
                "[{} - {}] {}",
                segment.start_ms, segment.end_ms, segment.text
            );
        }

        let straight_text: String = straight_through
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let resumed_text: String = stop_then_resume
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let wer = crate::evaluation::word_error_rate(&straight_text, &resumed_text).rate;
        println!("straight-through vs stop+resume word error rate: {wer:.4}");
    }

    /// Same idea as `posteriori_stop_resume_smoke`, but longer and with two
    /// successive stop/resume cycles instead of one - the exact gap that
    /// test's own doc comment (and docs/TRANSCRIPTION_RESUME_PLAN.md) flags
    /// as unverified: "plusieurs cycles d'arret/reprise successifs" and more
    /// than a 20s clip. Real speech fixtures this short are the only ones
    /// available locally (AGENTS.md: never commit real audio), so the real
    /// AMI clip is repeated with a silence gap between each copy to get a
    /// longer, still-real-speech buffer - the repetition only affects word
    /// content, not the acoustic signal a chunk boundary actually has to
    /// cope with. The gap matters: an earlier version of this test spliced
    /// copies back to back with zero silence, which is not how real
    /// recordings ever sound (no pause, no room tone) - the VAD and Whisper
    /// both treated that artificial hard cut as speech continuing
    /// mid-sentence and produced a genuinely overlapping segment right at
    /// the splice, a false positive caused by the test fixture, not
    /// `chunk_pcm_ranges` or `transcribe_local`. Never runs in CI; needs a
    /// real model and real speech.
    ///
    /// Run with:
    ///   INTERVIEWSCRIBE_TEST_MODEL=/path/to/model.bin \
    ///   INTERVIEWSCRIBE_TEST_WAV=/path/to/real-speech.wav \
    ///   cargo test --manifest-path src-tauri/Cargo.toml -- --ignored --nocapture posteriori_multi_stop_resume_smoke
    #[test]
    #[ignore]
    fn posteriori_multi_stop_resume_smoke() {
        let model_path = std::env::var("INTERVIEWSCRIBE_TEST_MODEL")
            .expect("set INTERVIEWSCRIBE_TEST_MODEL to a local ggml model path");
        let wav_path = std::env::var("INTERVIEWSCRIBE_TEST_WAV")
            .expect("set INTERVIEWSCRIBE_TEST_WAV to a local wav path with real speech");

        let clip = crate::audio::decode::decode_to_mono_pcm16k(std::path::Path::new(&wav_path))
            .expect("failed to decode test wav");
        let repeats = 4;
        // A real pause between repeats, not a hard splice - see the doc
        // comment above. A tiny noise floor rather than exact digital
        // silence: an earlier version used `vec![0.0; ...]` and Whisper
        // hallucinated a short spurious word ("you") right at the edge of
        // every one of those absolute-silence gaps - a well-known Whisper
        // quirk with true digital silence, and again a property of this
        // test's synthetic fixture, not of `chunk_pcm_ranges` or
        // `transcribe_local`. Real recordings always have some noise floor
        // (room tone, mic self-noise), so this generates one instead of
        // reproducing a case whisper.cpp is known to mishandle.
        let mut noise_state = 42u64;
        let silence_gap: Vec<f32> = (0..crate::audio::decode::WHISPER_SAMPLE_RATE as usize)
            .map(|_| {
                noise_state = noise_state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let uniform = ((noise_state >> 40) as f32) / (1u64 << 24) as f32;
                (uniform * 2.0 - 1.0) * 0.0015
            })
            .collect();
        let mut pcm = Vec::with_capacity((clip.len() + silence_gap.len()) * repeats);
        for i in 0..repeats {
            if i > 0 {
                pcm.extend_from_slice(&silence_gap);
            }
            pcm.extend_from_slice(&clip);
        }
        let transcriber = WhisperCppTranscriber::load(std::path::Path::new(&model_path))
            .expect("failed to load model");
        let ms_per_sample = 1000.0 / crate::audio::decode::WHISPER_SAMPLE_RATE as f64;
        let max_chunk_ms = 6_000;
        let silence_ms = 800;

        let ranges = crate::transcription::chunk_pcm_ranges(&pcm, max_chunk_ms, silence_ms);
        assert!(
            ranges.len() >= 6,
            "expected the repeated fixture to split into several chunks, got {}",
            ranges.len()
        );

        // Baseline: every chunk transcribed in one uninterrupted run.
        let (straight_through, straight_total_ms) =
            transcribe_ranges(&transcriber, &pcm, &ranges, 0, ms_per_sample);

        // Two successive stop/resume cycles: transcribe a couple of chunks,
        // "stop", re-chunk and transcribe the remainder from scratch a first
        // time, "stop" again partway through that remainder, then re-chunk
        // and transcribe what is left a second time - exactly what a second
        // interruption during an already-resumed session does in production.
        let cycles = [2usize, 2usize];
        let mut multi_cycle = Vec::new();
        let mut cursor_pcm: &[f32] = &pcm;
        let mut cursor_ms = 0i64;
        for &chunks_before_stop in &cycles {
            let cycle_ranges =
                crate::transcription::chunk_pcm_ranges(cursor_pcm, max_chunk_ms, silence_ms);
            let take = chunks_before_stop.min(cycle_ranges.len());
            let (segments, advanced_ms) = transcribe_ranges(
                &transcriber,
                cursor_pcm,
                &cycle_ranges[..take],
                cursor_ms,
                ms_per_sample,
            );
            multi_cycle.extend(segments);
            let boundary_sample = cycle_ranges[..take]
                .last()
                .map(|range| range.end)
                .unwrap_or(0);
            cursor_pcm = &cursor_pcm[boundary_sample..];
            cursor_ms = advanced_ms;
        }
        // Final resume: whatever is left after both simulated stops.
        let final_ranges =
            crate::transcription::chunk_pcm_ranges(cursor_pcm, max_chunk_ms, silence_ms);
        let (final_segments, final_total_ms) = transcribe_ranges(
            &transcriber,
            cursor_pcm,
            &final_ranges,
            cursor_ms,
            ms_per_sample,
        );
        multi_cycle.extend(final_segments);

        println!(
            "-- straight-through ({} segments, {straight_total_ms}ms total, {repeats}x real clip) --",
            straight_through.len()
        );
        for segment in &straight_through {
            println!(
                "[{} - {}] {}",
                segment.start_ms, segment.end_ms, segment.text
            );
        }
        println!(
            "-- two stop/resume cycles ({} segments, {final_total_ms}ms total) --",
            multi_cycle.len()
        );
        for segment in &multi_cycle {
            println!(
                "[{} - {}] {}",
                segment.start_ms, segment.end_ms, segment.text
            );
        }

        assert_eq!(
            straight_total_ms, final_total_ms,
            "two stop/resume cycles must still account for the exact same total duration"
        );

        // The property that actually matters for the resume feature is
        // parity with the straight-through baseline, not a blanket "zero
        // overlaps ever": with an aggressive 6s cap forcing several
        // mid-utterance cuts on a short repeated fixture, Whisper itself
        // occasionally hallucinates a short spurious word right at a forced
        // chunk boundary and reports a timestamp for it that overruns the
        // chunk's own audio - a real whisper.cpp quirk with hard-capped
        // chunks (production uses a much less aggressive 30s cap), and one
        // that shows up identically whether the audio is processed in one
        // continuous run or via two stop/resume cycles. What resuming must
        // never do is introduce a *new* discrepancy versus never having
        // stopped at all - so compare the two passes directly instead of
        // asserting an idealized zero that even the baseline does not meet.
        let overlaps_within = |segments: &[crate::evaluation::TimedText]| {
            segments
                .windows(2)
                .filter(|pair| pair[1].start_ms < pair[0].end_ms)
                .count()
        };
        let straight_overlaps = overlaps_within(&straight_through);
        let multi_cycle_overlaps = overlaps_within(&multi_cycle);
        println!(
            "overlap count - straight-through: {straight_overlaps}, stop+resume: {multi_cycle_overlaps}"
        );
        assert_eq!(
            straight_overlaps, multi_cycle_overlaps,
            "stopping and resuming changed the number of overlapping segments versus never stopping"
        );
        assert_eq!(
            straight_through.len(),
            multi_cycle.len(),
            "stopping and resuming changed the segment count versus never stopping"
        );

        let straight_text: String = straight_through
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let multi_cycle_text: String = multi_cycle
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let wer = crate::evaluation::word_error_rate(&straight_text, &multi_cycle_text).rate;
        println!("straight-through vs two-cycle stop+resume word error rate: {wer:.4}");
        assert_eq!(
            wer, 0.0,
            "two stop/resume cycles must reproduce the exact same text as never stopping"
        );
    }

    /// Converts word-level NXT annotations into speech turns. Whisper emits
    /// continuous segment spans, so treating every natural inter-word pause as
    /// non-speech would incorrectly count those pauses as false alarms. A 500 ms
    /// maximum gap is fixed here and reported as part of the qualification
    /// protocol; speaker changes always start a separate turn.
    #[cfg(not(target_os = "android"))]
    fn ami_speaker_turns(
        words: &[AmiWord],
        maximum_gap_ms: i64,
    ) -> Vec<crate::evaluation::SpeakerRegion> {
        let mut turns = Vec::<crate::evaluation::SpeakerRegion>::new();
        for speaker in ["A", "B", "C", "D"] {
            for word in words.iter().filter(|word| word.speaker == speaker) {
                if let Some(turn) = turns.last_mut().filter(|turn| {
                    turn.speaker.as_deref() == Some(speaker)
                        && word.start_ms - turn.end_ms <= maximum_gap_ms
                }) {
                    turn.end_ms = turn.end_ms.max(word.end_ms);
                } else {
                    turns.push(crate::evaluation::SpeakerRegion {
                        start_ms: word.start_ms,
                        end_ms: word.end_ms,
                        speaker: Some(speaker.to_string()),
                        uncertain: false,
                    });
                }
            }
        }
        turns.sort_by_key(|turn| turn.start_ms);
        turns
    }

    #[cfg(not(target_os = "android"))]
    fn align_ami_words(
        words: &[AmiWord],
        hypothesis_words: &[crate::evaluation::TimedText],
    ) -> (
        Vec<crate::evaluation::TimedText>,
        Vec<crate::evaluation::TimedText>,
    ) {
        let reference = words
            .iter()
            .map(|word| crate::evaluation::TimedText {
                start_ms: word.start_ms,
                end_ms: word.end_ms,
                text: crate::evaluation::normalize_text(&word.text),
            })
            .filter(|word| !word.text.is_empty())
            .collect::<Vec<_>>();
        let hypothesis = hypothesis_words
            .iter()
            .map(|word| crate::evaluation::TimedText {
                start_ms: word.start_ms,
                end_ms: word.end_ms,
                text: crate::evaluation::normalize_text(&word.text),
            })
            .filter(|word| !word.text.is_empty())
            .collect::<Vec<_>>();
        let mut costs = vec![vec![0usize; hypothesis.len() + 1]; reference.len() + 1];
        for (i, row) in costs.iter_mut().enumerate() {
            row[0] = i;
        }
        for (j, cost) in costs[0].iter_mut().enumerate() {
            *cost = j;
        }
        for i in 1..=reference.len() {
            for j in 1..=hypothesis.len() {
                let substitution = costs[i - 1][j - 1]
                    + usize::from(reference[i - 1].text != hypothesis[j - 1].text);
                costs[i][j] = substitution
                    .min(costs[i - 1][j] + 1)
                    .min(costs[i][j - 1] + 1);
            }
        }
        let (mut i, mut j) = (reference.len(), hypothesis.len());
        let (mut aligned_reference, mut aligned_hypothesis) = (Vec::new(), Vec::new());
        while i > 0 && j > 0 {
            if reference[i - 1].text == hypothesis[j - 1].text && costs[i][j] == costs[i - 1][j - 1]
            {
                aligned_reference.push(reference[i - 1].clone());
                aligned_hypothesis.push(hypothesis[j - 1].clone());
                i -= 1;
                j -= 1;
            } else if costs[i][j] == costs[i - 1][j] + 1 {
                i -= 1;
            } else if costs[i][j] == costs[i][j - 1] + 1 {
                j -= 1;
            } else {
                i -= 1;
                j -= 1;
            }
        }
        aligned_reference.reverse();
        aligned_hypothesis.reverse();
        (aligned_reference, aligned_hypothesis)
    }

    #[cfg(not(target_os = "android"))]
    fn best_ami_cluster_labels(
        segments: &[RawSegment],
        assignments: &[crate::diarization::Assignment],
        words: &[AmiWord],
    ) -> Vec<String> {
        let cluster_count = assignments
            .iter()
            .map(|assignment| assignment.speaker_index + 1)
            .max()
            .unwrap_or(0);
        let speakers = ["A", "B", "C", "D"];
        let mut overlap = vec![vec![0i64; speakers.len()]; cluster_count];
        for (segment, assignment) in segments.iter().zip(assignments) {
            for word in words {
                let duration =
                    segment.end_ms.min(word.end_ms) - segment.start_ms.max(word.start_ms);
                if duration > 0 {
                    if let Some(speaker_index) = speakers.iter().position(|s| *s == word.speaker) {
                        overlap[assignment.speaker_index][speaker_index] += duration;
                    }
                }
            }
        }
        let mut best_score = -1;
        let mut best = Vec::new();
        assign_ami_labels(&overlap, 0, &mut Vec::new(), &mut best_score, &mut best);
        best.into_iter()
            .map(|index| speakers[index].to_string())
            .collect()
    }

    #[cfg(not(target_os = "android"))]
    fn assign_ami_labels(
        overlap: &[Vec<i64>],
        cluster: usize,
        current: &mut Vec<usize>,
        best_score: &mut i64,
        best: &mut Vec<usize>,
    ) {
        if cluster == overlap.len() {
            let score = current
                .iter()
                .enumerate()
                .map(|(index, speaker)| overlap[index][*speaker])
                .sum();
            if score > *best_score {
                *best_score = score;
                *best = current.clone();
            }
            return;
        }
        for speaker in 0..4 {
            if !current.contains(&speaker) {
                current.push(speaker);
                assign_ami_labels(overlap, cluster + 1, current, best_score, best);
                current.pop();
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn ami_word_annotations_are_grouped_into_speaker_turns() {
        let words = vec![
            AmiWord {
                speaker: "A".into(),
                start_ms: 100,
                end_ms: 300,
                text: String::new(),
            },
            AmiWord {
                speaker: "A".into(),
                start_ms: 600,
                end_ms: 800,
                text: String::new(),
            },
            AmiWord {
                speaker: "A".into(),
                start_ms: 1_400,
                end_ms: 1_600,
                text: String::new(),
            },
            AmiWord {
                speaker: "B".into(),
                start_ms: 400,
                end_ms: 500,
                text: String::new(),
            },
        ];

        let turns = ami_speaker_turns(&words, 500);

        assert_eq!(turns.len(), 3);
        assert_eq!((turns[0].start_ms, turns[0].end_ms), (100, 800));
        assert_eq!(turns[1].speaker.as_deref(), Some("B"));
        assert_eq!((turns[2].start_ms, turns[2].end_ms), (1_400, 1_600));
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn ami_word_alignment_ignores_insertions_without_shifting_timestamps() {
        let words = vec![AmiWord {
            speaker: "A".into(),
            start_ms: 100,
            end_ms: 300,
            text: "hello".into(),
        }];
        let hypothesis = vec![
            crate::evaluation::TimedText {
                start_ms: 0,
                end_ms: 50,
                text: "extra".into(),
            },
            crate::evaluation::TimedText {
                start_ms: 100,
                end_ms: 300,
                text: "hello".into(),
            },
        ];
        let (reference, aligned) = align_ami_words(&words, &hypothesis);
        assert_eq!(reference.len(), 1);
        assert_eq!(aligned.len(), 1);
        assert_eq!(aligned[0].text, "hello");
        assert_eq!((aligned[0].start_ms, aligned[0].end_ms), (100, 300));
        assert_eq!(
            crate::evaluation::boundary_metrics(&reference, &aligned).max_drift_ms,
            0
        );
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn ami_word_alignment_keeps_out_of_tolerance_native_timestamps() {
        let words = vec![AmiWord {
            speaker: "A".into(),
            start_ms: 100,
            end_ms: 300,
            text: "hello".into(),
        }];
        let hypothesis = vec![TimedText {
            start_ms: 1_380,
            end_ms: 1_580,
            text: "hello".into(),
        }];
        let (reference, aligned) = align_ami_words(&words, &hypothesis);

        assert_eq!(
            crate::evaluation::boundary_metrics(&reference, &aligned).max_drift_ms,
            1_280
        );
    }

    /// Deterministic PRNG-based white noise, scaled to hit a target SNR against the
    /// given signal. No external `rand` dependency needed for a test-only helper.
    #[cfg(test)]
    fn add_white_noise(pcm: &[f32], snr_db: f32, seed: u64) -> Vec<f32> {
        let signal_power = pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len().max(1) as f32;
        let noise_power = signal_power / 10f32.powf(snr_db / 10.0);
        let noise_amplitude = noise_power.sqrt();

        let mut state = seed.max(1);
        pcm.iter()
            .map(|sample| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let uniform = ((state >> 40) as f32) / (1u64 << 24) as f32; // [0, 1)
                let noise = (uniform * 2.0 - 1.0) * noise_amplitude;
                sample + noise
            })
            .collect()
    }
}
