//! The sherpa-onnx engines behind the worker: offline speech-to-text (the TS
//! `sherpa-offline-recognizer.ts` and `sherpa-parakeet-stt.ts`), offline text-to-speech
//! (`sherpa-tts.ts`) and Silero voice activity (`silero-vad-session.ts`).

use std::collections::HashMap;
use std::path::Path;

use sherpa_onnx::{
    GenerationConfig, OfflineDolphinModelConfig, OfflineNemoEncDecCtcModelConfig,
    OfflineRecognizer, OfflineRecognizerConfig, OfflineSenseVoiceModelConfig,
    OfflineTransducerModelConfig, OfflineTts, OfflineTtsConfig, OfflineWhisperModelConfig,
    SileroVadModelConfig, VadModelConfig, VoiceActivityDetector,
};

use super::{encode_pcm16, pcm16};
use crate::catalog::{self, Engine, ModelKind, SttEngine, TtsEngine};
use crate::protocol::{Op, SynthesizeResult, TranscribeResult, VadPushResult};
use crate::turn::{Boundaries, SAMPLE_RATE, WINDOW};

/// Below this PCM peak the utterance is silence (`silencePeakThreshold`).
const SILENCE_PEAK: i16 = 300;
/// Quiet speech is raised toward this peak, by at most `MAX_GAIN`.
const TARGET_PEAK: f32 = 0.6;
const MAX_GAIN: f32 = 50.0;
const STT_THREADS: i32 = 1;
const TTS_THREADS: i32 = 2;
/// Silero's own durations stay short so `detected()` follows the sound; [`Boundaries`] decides
/// where turns start and end.
const SILERO_THRESHOLD: f32 = 0.5;
const SILERO_MIN_SILENCE: f32 = 0.2;
const SILERO_MIN_SPEECH: f32 = 0.1;
const SILERO_MAX_SPEECH: f32 = 20.0;
const VAD_BUFFER_SECONDS: f32 = 60.0;

fn path(dir: &str, file: &str) -> Option<String> {
    Some(Path::new(dir).join(file).to_string_lossy().into_owned())
}

fn require_files(dir: &str, files: &[&str]) -> anyhow::Result<()> {
    for f in files {
        let p = Path::new(dir).join(f);
        if !p.exists() {
            anyhow::bail!("local speech model file is missing: {}", p.display());
        }
    }
    Ok(())
}

fn spec(model: &str, kind: ModelKind) -> anyhow::Result<&'static catalog::ModelSpec> {
    catalog::get_kind(model, kind)
        .ok_or_else(|| anyhow::anyhow!("Unknown local speech model: {model}"))
}

#[derive(Default)]
pub struct SttSlot {
    loaded: Option<(String, String, OfflineRecognizer)>,
}

impl SttSlot {
    fn recognizer(&mut self, model: &str, dir: &str) -> anyhow::Result<&OfflineRecognizer> {
        let fresh = !matches!(&self.loaded, Some((m, d, _)) if m == model && d == dir);
        if fresh {
            self.loaded = None;
            let spec = spec(model, ModelKind::Stt)?;
            require_files(dir, &spec.required_files())?;
            let Engine::Stt(engine) = spec.engine else {
                anyhow::bail!("{model} is not a speech-to-text model");
            };
            let mut config = OfflineRecognizerConfig::default();
            let m = &mut config.model_config;
            let tokens = match engine {
                SttEngine::Transducer {
                    encoder,
                    decoder,
                    joiner,
                    tokens,
                } => {
                    m.transducer = OfflineTransducerModelConfig {
                        encoder: path(dir, encoder),
                        decoder: path(dir, decoder),
                        joiner: path(dir, joiner),
                    };
                    m.model_type = Some("nemo_transducer".into());
                    tokens
                }
                SttEngine::Whisper {
                    encoder,
                    decoder,
                    tokens,
                } => {
                    m.whisper = OfflineWhisperModelConfig {
                        encoder: path(dir, encoder),
                        decoder: path(dir, decoder),
                        language: Some(String::new()),
                        task: Some("transcribe".into()),
                        ..Default::default()
                    };
                    tokens
                }
                SttEngine::SenseVoice { model, tokens } => {
                    m.sense_voice = OfflineSenseVoiceModelConfig {
                        model: path(dir, model),
                        language: Some(String::new()),
                        use_itn: true,
                    };
                    tokens
                }
                SttEngine::Dolphin { model, tokens } => {
                    m.dolphin = OfflineDolphinModelConfig {
                        model: path(dir, model),
                    };
                    tokens
                }
                SttEngine::NemoCtc { model, tokens } => {
                    m.nemo_ctc = OfflineNemoEncDecCtcModelConfig {
                        model: path(dir, model),
                    };
                    tokens
                }
            };
            m.tokens = path(dir, tokens);
            m.num_threads = STT_THREADS;
            m.provider = Some("cpu".into());
            config.decoding_method = Some("greedy_search".into());
            let recognizer = OfflineRecognizer::create(&config)
                .ok_or_else(|| anyhow::anyhow!("sherpa-onnx could not load {model}"))?;
            eprintln!("speech worker: loaded speech-to-text model {model}");
            self.loaded = Some((model.to_string(), dir.to_string(), recognizer));
        }
        match &self.loaded {
            Some((_, _, r)) => Ok(r),
            None => anyhow::bail!("speech-to-text model {model} is not loaded"),
        }
    }

    pub fn handle(&mut self, op: Op) -> anyhow::Result<serde_json::Value> {
        if let Op::Load { model, model_dir } = &op {
            self.recognizer(model, model_dir)?;
            return Ok(serde_json::Value::Null);
        }
        let Op::Transcribe {
            model,
            model_dir,
            pcm,
        } = op
        else {
            anyhow::bail!("not a transcription request");
        };
        let samples = pcm16(&pcm)?;
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        if peak < SILENCE_PEAK.unsigned_abs() {
            return Ok(serde_json::to_value(TranscribeResult::default())?);
        }
        let peak = f32::from(peak) / 32768.0;
        let gain = if peak > 0.0 && peak < TARGET_PEAK {
            (TARGET_PEAK / peak).min(MAX_GAIN)
        } else {
            1.0
        };
        let floats: Vec<f32> = samples
            .iter()
            .map(|&s| (f32::from(s) / 32768.0 * gain).clamp(-1.0, 1.0))
            .collect();
        let recognizer = self.recognizer(&model, &model_dir)?;
        let stream = recognizer.create_stream();
        stream.accept_waveform(SAMPLE_RATE as i32, &floats);
        recognizer.decode(&stream);
        let text = stream
            .get_result()
            .map(|r| r.text.trim().to_string())
            .unwrap_or_default();
        Ok(serde_json::to_value(TranscribeResult {
            text,
            language: None,
        })?)
    }
}

#[derive(Default)]
pub struct TtsSlot {
    loaded: Option<(String, String, OfflineTts)>,
}

impl TtsSlot {
    fn tts(&mut self, model: &str, dir: &str) -> anyhow::Result<&OfflineTts> {
        let fresh = !matches!(&self.loaded, Some((m, d, _)) if m == model && d == dir);
        if fresh {
            self.loaded = None;
            let spec = spec(model, ModelKind::Tts)?;
            require_files(dir, &spec.required_files())?;
            let Engine::Tts(engine) = spec.engine else {
                anyhow::bail!("{model} is not a text-to-speech model");
            };
            let mut config = OfflineTtsConfig {
                max_num_sentences: 1,
                ..Default::default()
            };
            let m = &mut config.model;
            match engine {
                TtsEngine::Kokoro {
                    model,
                    voices,
                    tokens,
                    data_dir,
                    lexicons,
                    dict_dir,
                    rule_fsts,
                } => {
                    m.kokoro.model = path(dir, model);
                    m.kokoro.voices = path(dir, voices);
                    m.kokoro.tokens = path(dir, tokens);
                    m.kokoro.data_dir = path(dir, data_dir);
                    m.kokoro.length_scale = 1.0;
                    if !lexicons.is_empty() {
                        m.kokoro.lexicon = Some(
                            lexicons
                                .iter()
                                .filter_map(|l| path(dir, l))
                                .collect::<Vec<_>>()
                                .join(","),
                        );
                    }
                    m.kokoro.dict_dir = dict_dir.and_then(|d| path(dir, d));
                    if !rule_fsts.is_empty() {
                        config.rule_fsts = Some(
                            rule_fsts
                                .iter()
                                .filter_map(|f| path(dir, f))
                                .collect::<Vec<_>>()
                                .join(","),
                        );
                    }
                }
                TtsEngine::Kitten {
                    model,
                    voices,
                    tokens,
                    data_dir,
                } => {
                    m.kitten.model = path(dir, model);
                    m.kitten.voices = path(dir, voices);
                    m.kitten.tokens = path(dir, tokens);
                    m.kitten.data_dir = path(dir, data_dir);
                    m.kitten.length_scale = 1.0;
                }
                TtsEngine::Vits {
                    model,
                    tokens,
                    data_dir,
                } => {
                    m.vits.model = path(dir, model);
                    m.vits.tokens = path(dir, tokens);
                    m.vits.data_dir = path(dir, data_dir);
                    m.vits.length_scale = 1.0;
                }
            }
            m.num_threads = TTS_THREADS;
            m.provider = Some("cpu".into());
            let tts = OfflineTts::create(&config)
                .ok_or_else(|| anyhow::anyhow!("sherpa-onnx could not load {model}"))?;
            eprintln!("speech worker: loaded text-to-speech model {model}");
            self.loaded = Some((model.to_string(), dir.to_string(), tts));
        }
        match &self.loaded {
            Some((_, _, t)) => Ok(t),
            None => anyhow::bail!("text-to-speech model {model} is not loaded"),
        }
    }

    pub fn handle(&mut self, op: Op) -> anyhow::Result<serde_json::Value> {
        if let Op::Load { model, model_dir } = &op {
            self.tts(model, model_dir)?;
            return Ok(serde_json::Value::Null);
        }
        let Op::Synthesize {
            model,
            model_dir,
            text,
            speaker_id,
            speed,
        } = op
        else {
            anyhow::bail!("not a synthesis request");
        };
        let text = text.replace('\0', "");
        let text = text.trim();
        if text.is_empty() {
            anyhow::bail!("Cannot synthesize empty text");
        }
        let tts = self.tts(&model, &model_dir)?;
        let config = GenerationConfig {
            sid: speaker_id,
            speed: if speed.is_finite() && speed > 0.0 {
                speed
            } else {
                1.0
            },
            ..Default::default()
        };
        let audio = tts
            .generate_with_config(text, &config, None::<fn(&[f32], f32) -> bool>)
            .ok_or_else(|| anyhow::anyhow!("sherpa-onnx produced no audio"))?;
        let rate = match audio.sample_rate() {
            r if r > 0 => r,
            _ => tts.sample_rate(),
        };
        let samples: Vec<i16> = audio
            .samples()
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
            .collect();
        Ok(serde_json::to_value(SynthesizeResult {
            pcm: encode_pcm16(&samples),
            sample_rate: u32::try_from(rate).unwrap_or(24_000),
        })?)
    }
}

struct VadSession {
    vad: VoiceActivityDetector,
    pending: Vec<f32>,
    boundaries: Boundaries,
}

#[derive(Default)]
pub struct Engines {
    vad: HashMap<String, VadSession>,
}

impl Engines {
    pub fn vad(&mut self, op: Op) -> anyhow::Result<serde_json::Value> {
        match op {
            Op::VadCreate { session, vad_model } => {
                if !Path::new(&vad_model).exists() {
                    anyhow::bail!("Silero VAD model is missing: {vad_model}");
                }
                let config = VadModelConfig {
                    silero_vad: SileroVadModelConfig {
                        model: Some(vad_model),
                        threshold: SILERO_THRESHOLD,
                        min_silence_duration: SILERO_MIN_SILENCE,
                        min_speech_duration: SILERO_MIN_SPEECH,
                        window_size: WINDOW as i32,
                        max_speech_duration: SILERO_MAX_SPEECH,
                    },
                    sample_rate: SAMPLE_RATE as i32,
                    num_threads: 1,
                    provider: Some("cpu".into()),
                    ..Default::default()
                };
                let vad = VoiceActivityDetector::create(&config, VAD_BUFFER_SECONDS)
                    .ok_or_else(|| anyhow::anyhow!("sherpa-onnx could not load Silero VAD"))?;
                self.vad.insert(
                    session,
                    VadSession {
                        vad,
                        pending: Vec::new(),
                        boundaries: Boundaries::default(),
                    },
                );
                Ok(serde_json::json!({"sampleRate": SAMPLE_RATE}))
            }
            Op::VadPush { session, pcm } => {
                let s = self
                    .vad
                    .get_mut(&session)
                    .ok_or_else(|| anyhow::anyhow!("no VAD session {session}"))?;
                s.pending
                    .extend(pcm16(&pcm)?.iter().map(|&v| f32::from(v) / 32768.0));
                let mut events = Vec::new();
                let mut start = 0;
                while s.pending.len() - start >= WINDOW {
                    s.vad.accept_waveform(&s.pending[start..start + WINDOW]);
                    start += WINDOW;
                    let detected = s.vad.detected();
                    // Finished segments are not used; drop them so the buffer stays small.
                    while !s.vad.is_empty() {
                        s.vad.pop();
                    }
                    events.extend(s.boundaries.step(detected));
                }
                s.pending.drain(..start);
                Ok(serde_json::to_value(VadPushResult { events })?)
            }
            Op::VadReset { session } => {
                if let Some(s) = self.vad.get_mut(&session) {
                    s.vad.reset();
                    s.pending.clear();
                    s.boundaries.reset();
                }
                Ok(serde_json::Value::Null)
            }
            Op::VadClose { session } => {
                self.vad.remove(&session);
                Ok(serde_json::Value::Null)
            }
            _ => anyhow::bail!("not a voice activity request"),
        }
    }
}
